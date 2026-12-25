//! MCP tool handlers for JIRA operations (extensions: sprints, watchers,
//! worklogs, fields, boards, attachments, projects, changelogs, delete).
//!
//! Each tool is a thin handler that constructs an [`AtlassianClient`] via
//! `create_client` and delegates to a `*_yaml` helper. The helpers do the
//! actual work — call the client method, serialise the result as YAML — and
//! are the unit-tested surface (via `wiremock`).
//!
//! The split exists because `create_client` reads credentials from the
//! filesystem; the `*_yaml` helpers accept an [`AtlassianClient`] directly so
//! tests can wire one to a `wiremock::MockServer`.

use super::truncate::{
    build_truncated_result, newest_entries_per_issue_result, newest_entries_result,
    opening_record_result, write_result,
};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::catalogue_cache::CatalogueCache;
use super::dry_run::{
    dry_run_delete_yaml, dry_run_no_change_yaml, dry_run_outcome_yaml, dry_run_request_yaml,
};
use super::error::tool_error;
use super::local_path::resolve_local_path;
use super::server::JiraiyaServer;
use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::client::{
    board_types, confluence_remote_link_application, confluence_remote_link_global_id,
    remote_issue_link_body, text_filter, AtlassianClient,
};
use crate::atlassian::delete_target::{capitalised, with_worklog_effects};
use crate::atlassian::error::with_subtask_delete_hint;
use crate::atlassian::jira_assign::JiraAssignment;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_hierarchy::{check_changed_parent, check_parent_removal};
use crate::atlassian::jira_label::{
    add_issue_labels, plan_label_removal, remove_planned_labels, requested_labels,
};
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_notify::{JiraNotification, NotifyRecipients, NotifyRole, NotifySent};
use crate::atlassian::jira_picker::IssuePickerOptions;
use crate::atlassian::jira_release_notes::{ReleaseNotesGroupBy, ReleaseNotesOptions};
use crate::atlassian::jira_sprint::{SprintClosePlan, SprintDestination, SprintPosition};
use crate::atlassian::jira_types::{
    AgileBoard, AgileIssueResults, JiraAttachment, JiraComponentAssigneeType, JiraComponentEdit,
    JiraComponentLeadChange, JiraNewComponent, JiraProject, JiraRemoteIssueLinkApplication,
    RankPosition, CONFLUENCE_DEFAULT_RELATIONSHIP,
};
use crate::atlassian::jira_types::{
    JiraVersionDateChange, JiraVersionEdit, JiraVersionRelease, JiraVisibilityChange, JiraWorklog,
    WorklogEstimate, WorklogEstimateMode, WorklogWrite, WorklogWriteOptions,
};
use crate::atlassian::media_embed::{describe_uploaded, EmbeddableAttachment};
use crate::atlassian::request_url::{path_segment, query_value};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::changelog::collect_changelogs;
use crate::cli::atlassian::jira::link::NewLink;
use crate::cli::atlassian::jira::read::dedupe_keys;
use crate::cli::atlassian::jira::visibility::Caller;
use crate::cli::atlassian::jira::worklog::{check_worklog_added, check_worklog_edited};
use crate::mcp::jira_core_tools::{visibility_change, JiraVisibilityParam};
use crate::utils::download::{ensure_nothing_overwritten, save_download, unwritten_destination};
use crate::utils::path::attachment_destinations;

// ─────────────────────────────────────────────────────────────────────────
// Attachment tools
// ─────────────────────────────────────────────────────────────────────────

/// Image MIME types recognised by [`attachment_images_yaml`].
const IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/svg+xml",
    "image/webp",
];

/// Result of downloading one attachment to disk.
#[derive(Debug, Clone, Serialize)]
struct DownloadedAttachment {
    /// JIRA attachment ID.
    id: String,
    /// Original filename.
    filename: String,
    /// MIME type (e.g., `image/png`).
    mime_type: String,
    /// File size in bytes.
    size: u64,
    /// Absolute path on disk where the attachment was written.
    path: String,
}

/// Result returned by [`attachment_download_yaml`] / [`attachment_images_yaml`].
#[derive(Debug, Clone, Serialize)]
struct DownloadResult {
    /// Output directory (absolute path) where files were written.
    output_dir: String,
    /// Files downloaded.
    files: Vec<DownloadedAttachment>,
}

/// Parameters for the `jira_attachment_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AttachmentListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}

/// Parameters for the `jira_attachment_download` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AttachmentDownloadParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Output directory. A leading `~` names the home directory and a
    /// relative path resolves against the server's working directory.
    /// Defaults to a fresh temp directory. The result reports the absolute
    /// path, so the assistant can read the files via its filesystem tool.
    #[serde(default)]
    pub output_dir: Option<String>,
    /// Case-insensitive filename substring filter.
    #[serde(default)]
    pub filter: Option<String>,
    /// Replaces files that already exist in `output_dir`. Without it nothing
    /// is downloaded if one does. Defaults to false.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Parameters for the `jira_attachment_images` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AttachmentImagesParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Output directory. A leading `~` names the home directory and a
    /// relative path resolves against the server's working directory.
    /// Defaults to a fresh temp directory.
    #[serde(default)]
    pub output_dir: Option<String>,
    /// Replaces files that already exist in `output_dir`. Without it nothing
    /// is downloaded if one does. Defaults to false.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Parameters for the `jira_attachment_upload` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AttachmentUploadParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Local filesystem path(s) to the file(s) to upload. A leading `~` names
    /// the home directory and a relative path resolves against the server's
    /// working directory. Each is streamed from disk (never fully buffered in
    /// memory) and rides a single multipart request.
    pub file_paths: Vec<String>,
}

/// Parameters for the `jira_attachment_delete` tool.
///
/// `confirm` must be `true` for the deletion to proceed. This is the
/// MCP-side guard for an irreversible operation; the assistant must
/// explicitly opt in.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AttachmentDeleteParams {
    /// Attachment ID to delete.
    pub attachment_id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the attachment and return the would-be request
    /// (`outcome` naming it, method, path) without deleting it (and without
    /// requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Result returned by [`attachment_upload_yaml`].
#[derive(Debug, Serialize)]
struct UploadResult {
    /// Issue the files were attached to.
    key: String,
    /// Metadata for each created attachment, with what embeds it in JFM.
    uploaded: Vec<EmbeddableAttachment<JiraAttachment>>,
}

/// Lists an issue's attachments (without downloading them) as YAML.
pub(crate) async fn attachment_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let attachments = client.get_attachments(key).await?;
    serde_norway::to_string(&attachments).context("Failed to serialize attachments as YAML")
}

/// Downloads matching attachments to disk and returns YAML metadata
/// describing each downloaded file (including its on-disk path).
pub(crate) async fn attachment_download_yaml(
    client: &AtlassianClient,
    key: &str,
    output_dir: &Path,
    filter: Option<&str>,
    overwrite: bool,
) -> Result<String> {
    let attachments = client.get_attachments(key).await?;
    let selected = match filter {
        Some(pattern) => {
            let needle = pattern.to_lowercase();
            attachments
                .into_iter()
                .filter(|a| a.filename.to_lowercase().contains(&needle))
                .collect::<Vec<_>>()
        }
        None => attachments,
    };
    download_to_yaml(client, output_dir, &selected, overwrite).await
}

/// Downloads only image attachments and returns YAML metadata.
pub(crate) async fn attachment_images_yaml(
    client: &AtlassianClient,
    key: &str,
    output_dir: &Path,
    overwrite: bool,
) -> Result<String> {
    let attachments = client.get_attachments(key).await?;
    let selected: Vec<JiraAttachment> = attachments
        .into_iter()
        .filter(|a| IMAGE_MIME_TYPES.contains(&a.mime_type.as_str()))
        .collect();
    download_to_yaml(client, output_dir, &selected, overwrite).await
}

async fn download_to_yaml(
    client: &AtlassianClient,
    output_dir: &Path,
    attachments: &[JiraAttachment],
    overwrite: bool,
) -> Result<String> {
    let destinations = attachment_destinations(
        output_dir,
        attachments
            .iter()
            .map(|a| (a.filename.as_str(), a.id.as_str())),
    );
    if !overwrite {
        ensure_nothing_overwritten(&destinations)?;
    }
    fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "Failed to create output directory: {}",
            output_dir.display()
        )
    })?;
    let mut files = Vec::with_capacity(attachments.len());
    let mut written = Vec::with_capacity(destinations.len());
    for (a, destination) in attachments.iter().zip(destinations) {
        let bytes = client.get_bytes(&a.content_url).await?;
        let path = unwritten_destination(&destination, &a.id, &written);
        save_download(&path, &bytes, overwrite)?;
        written.push(path.clone());
        files.push(DownloadedAttachment {
            id: a.id.clone(),
            filename: a.filename.clone(),
            mime_type: a.mime_type.clone(),
            size: a.size,
            path: path.to_string_lossy().into_owned(),
        });
    }
    let result = DownloadResult {
        output_dir: output_dir.to_string_lossy().into_owned(),
        files,
    };
    serde_norway::to_string(&result).context("Failed to serialize download result as YAML")
}

/// Resolves [`AttachmentDownloadParams::output_dir`] / [`AttachmentImagesParams::output_dir`]
/// to an absolute [`PathBuf`] with [`resolve_local_path`], creating a fresh
/// tempdir when the caller did not supply a path.
fn resolve_output_dir(requested: Option<&str>) -> Result<PathBuf> {
    if let Some(dir) = requested {
        resolve_local_path(dir, "output_dir")
    } else {
        let tmp = tempfile::Builder::new()
            .prefix("jiraiya-jira-attachment-")
            .tempdir()
            .context("Failed to create temp dir for attachment download")?;
        Ok(tmp.keep())
    }
}

/// Uploads the given files to an issue and returns YAML metadata for each
/// created attachment. Each path is resolved with [`resolve_local_path`], so a
/// file that cannot be read is reported by its absolute path.
///
/// Each attachment also gets its `media_id`, `collection` and a `jfm` image
/// that embeds it ([`describe_uploaded`]); when the media ID cannot be read
/// they are null and a warning says so, and the upload still succeeds.
pub(crate) async fn attachment_upload_yaml(
    client: &AtlassianClient,
    key: &str,
    file_paths: &[String],
) -> Result<String> {
    let files = file_paths
        .iter()
        .map(|path| resolve_local_path(path, "file_paths"))
        .collect::<Result<Vec<PathBuf>>>()?;
    let uploaded = client.upload_attachments(key, &files).await?;
    let uploaded = describe_uploaded(client, uploaded).await;
    let result = UploadResult {
        key: key.to_string(),
        uploaded,
    };
    serde_norway::to_string(&result).context("Failed to serialize upload result as YAML")
}

/// Deletes an attachment by ID (guarded by `confirm`) and returns YAML
/// `{status: ok}` on success. A dry run needs no `confirm`: it reads the
/// attachment and previews the delete.
pub(crate) async fn attachment_delete_yaml(
    client: &AtlassianClient,
    attachment_id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.attachment_delete_url(attachment_id)?;
        let target = client.attachment_delete_target(attachment_id).await?;
        return dry_run_delete_yaml(&target, client.path_of(&url));
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to delete attachment {attachment_id}: pass `confirm: true` to authorise this irreversible operation."
        ));
    }
    client.delete_attachment(attachment_id).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Board tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_board_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardListParams {
    /// List the boards relevant to this project, by key or numeric ID (e.g.
    /// `PROJ` or `10000`): Jira's `projectKeyOrId`, which includes boards
    /// located in another project whose filter covers this one.
    #[serde(default)]
    pub project: Option<String>,
    /// Filter by board type: `scrum`, `kanban`, `simple`, or a
    /// comma-separated list (e.g. `scrum,kanban`). Any other type is an error.
    #[serde(default)]
    pub board_type: Option<String>,
    /// Filter by board name: boards whose name contains this text. A blank
    /// value filters nothing.
    #[serde(default)]
    pub name: Option<String>,
    /// Maximum number of boards to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_board_issues` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardIssuesParams {
    /// Board ID.
    pub board_id: u64,
    /// Optional JQL to further filter issues.
    #[serde(default)]
    pub jql: Option<String>,
    /// Maximum number of issues to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
    /// Fields to return for each issue on top of the standard ones, each a
    /// field ID (e.g. `duedate`, `customfield_10016`) or name (e.g.
    /// `Story Points`). They come back under each issue's `custom_fields`
    /// with their ID, name and raw value.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
}

/// Lists boards as `jira board list` does.
///
/// A `project` filter goes to Jira as `projectKeyOrId`, which returns the
/// boards *relevant* to the project (their filter references it), not only
/// the boards located in it; the cached catalogue (ADR-0004) knows only each
/// board's location, so it cannot answer that. A `name` goes to Jira too,
/// which decides what matches it. Other calls filter the cached catalogue by
/// type.
pub(crate) async fn board_list_yaml(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    project: Option<&str>,
    board_type: Option<&str>,
    name: Option<&str>,
    limit: u32,
) -> Result<String> {
    let name = text_filter(name);
    let view = if project.is_some() || name.is_some() {
        // `search_boards` reads the types as `board_types` does.
        client
            .search_boards(project, board_type, name, limit)
            .await?
    } else {
        let types = board_types(board_type)?;
        let cached = cache.boards(client).await?;
        let effective_limit = if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        };
        let matching: Vec<&AgileBoard> = cached
            .boards
            .iter()
            .filter(|b| {
                types.is_empty() || types.iter().any(|t| b.board_type.eq_ignore_ascii_case(t))
            })
            .collect();
        let total = u32::try_from(matching.len()).unwrap_or(u32::MAX);
        let has_more = matching.len() > effective_limit;
        let boards: Vec<AgileBoard> = matching
            .into_iter()
            .take(effective_limit)
            .cloned()
            .collect();
        crate::atlassian::jira_types::AgileBoardList {
            boards,
            total,
            has_more,
        }
    };
    serde_norway::to_string(&view).context("Failed to serialize boards as YAML")
}

pub(crate) async fn board_issues_yaml(
    client: &AtlassianClient,
    board_id: u64,
    jql: Option<&str>,
    limit: u32,
    fields: &[String],
) -> Result<String> {
    let fields = client.resolve_field_ids(fields).await?;
    let result = client
        .get_board_issues(board_id, jql, limit, &fields)
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize board issues as YAML")
}

/// Parameters for the `jira_board_backlog` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardBacklogParams {
    /// Board ID.
    pub board_id: u64,
    /// Optional JQL to further filter issues. An `ORDER BY` replaces the rank
    /// order.
    #[serde(default)]
    pub jql: Option<String>,
    /// Maximum number of issues to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_board_config` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardConfigParams {
    /// Board ID.
    pub board_id: u64,
}

/// Parameters for the `jira_board_epics` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardEpicsParams {
    /// Board ID.
    pub board_id: u64,
    /// `true` lists only the epics that are done, `false` only those not
    /// done. Omit to list every epic.
    #[serde(default)]
    pub done: Option<bool>,
    /// Maximum number of epics to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_board_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardAddParams {
    /// Board ID.
    pub board_id: u64,
    /// Issue keys or IDs to move from the board's backlog onto the board.
    pub issue_keys: Vec<String>,
    /// Rank the moved issues immediately before this issue.
    #[serde(default)]
    pub before: Option<String>,
    /// Rank the moved issues immediately after this issue.
    #[serde(default)]
    pub after: Option<String>,
}

pub(crate) async fn board_backlog_yaml(
    client: &AtlassianClient,
    board_id: u64,
    jql: Option<&str>,
    limit: u32,
) -> Result<String> {
    let result = client.get_board_backlog(board_id, jql, limit).await?;
    serde_norway::to_string(&result).context("Failed to serialize board backlog as YAML")
}

pub(crate) async fn board_config_yaml(client: &AtlassianClient, board_id: u64) -> Result<String> {
    let config = client.get_board_configuration(board_id).await?;
    serde_norway::to_string(&config).context("Failed to serialize board configuration as YAML")
}

pub(crate) async fn board_epics_yaml(
    client: &AtlassianClient,
    board_id: u64,
    done: Option<bool>,
    limit: u32,
) -> Result<String> {
    let epics = client.get_board_epics(board_id, done, limit).await?;
    serde_norway::to_string(&epics).context("Failed to serialize board epics as YAML")
}

pub(crate) async fn board_add_yaml(
    client: &AtlassianClient,
    board_id: u64,
    issue_keys: &[String],
    before: Option<String>,
    after: Option<String>,
) -> Result<String> {
    let issues = issue_refs(issue_keys)?;
    let position = optional_rank_position(before, after)?;
    let results = client
        .move_issues_to_board(board_id, &issues, position.as_ref())
        .await?;
    agile_results_yaml(&results)
}

// ─────────────────────────────────────────────────────────────────────────
// Backlog and rank tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_backlog_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BacklogAddParams {
    /// Issue keys or IDs to move to the backlog.
    pub issue_keys: Vec<String>,
    /// Move to this board's backlog (the issues must be on the board). Without
    /// it, the issues just leave their active and future sprints.
    #[serde(default)]
    pub board_id: Option<u64>,
    /// Rank the moved issues immediately before this issue (needs `board_id`).
    #[serde(default)]
    pub before: Option<String>,
    /// Rank the moved issues immediately after this issue (needs `board_id`).
    #[serde(default)]
    pub after: Option<String>,
}

/// Parameters for the `jira_issue_rank` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueRankParams {
    /// Issue keys or IDs, in the order they should end up.
    pub issue_keys: Vec<String>,
    /// Rank the issues immediately before this issue. Give this or `after`.
    #[serde(default)]
    pub before: Option<String>,
    /// Rank the issues immediately after this issue. Give this or `before`.
    #[serde(default)]
    pub after: Option<String>,
}

/// The results of a move or rank as YAML, noted as well for the record of a
/// cancelled call (rust-works/jiraiya#582).
fn agile_results_yaml(results: &AgileIssueResults) -> Result<String> {
    TaskCall::current().record(results.progress());
    serde_norway::to_string(results).context("Failed to serialize results as YAML")
}

/// The issue list as `&str`s, refusing an empty one.
fn issue_refs(issue_keys: &[String]) -> Result<Vec<&str>> {
    let issues: Vec<&str> = issue_keys
        .iter()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .collect();
    if issues.is_empty() {
        return Err(anyhow!("`issue_keys` names no issue."));
    }
    Ok(issues)
}

/// The rank position named by `before` or `after`, refusing both.
fn optional_rank_position(
    before: Option<String>,
    after: Option<String>,
) -> Result<Option<RankPosition>> {
    let anchor = |name: &str, value: Option<String>| -> Result<Option<String>> {
        match value.map(|v| v.trim().to_string()) {
            Some(v) if v.is_empty() => Err(anyhow!("`{name}` names no issue.")),
            other => Ok(other),
        }
    };
    match (anchor("before", before)?, anchor("after", after)?) {
        (Some(_), Some(_)) => Err(anyhow!("Give `before` or `after`, not both.")),
        (Some(anchor), None) => Ok(Some(RankPosition::Before(anchor))),
        (None, Some(anchor)) => Ok(Some(RankPosition::After(anchor))),
        (None, None) => Ok(None),
    }
}

pub(crate) async fn backlog_add_yaml(
    client: &AtlassianClient,
    issue_keys: &[String],
    board_id: Option<u64>,
    before: Option<String>,
    after: Option<String>,
) -> Result<String> {
    let issues = issue_refs(issue_keys)?;
    let position = optional_rank_position(before, after)?;
    let results = match board_id {
        Some(board_id) => {
            client
                .move_issues_to_board_backlog(board_id, &issues, position.as_ref())
                .await?
        }
        None if position.is_some() => {
            return Err(anyhow!(
                "Ranking while moving to the backlog needs `board_id`."
            ))
        }
        None => client.move_issues_to_backlog(&issues).await?,
    };
    agile_results_yaml(&results)
}

pub(crate) async fn issue_rank_yaml(
    client: &AtlassianClient,
    issue_keys: &[String],
    before: Option<String>,
    after: Option<String>,
) -> Result<String> {
    let issues = issue_refs(issue_keys)?;
    let position = optional_rank_position(before, after)?
        .ok_or_else(|| anyhow!("Give `before` or `after`: the issue to rank next to."))?;
    let results = client.rank_issues(&issues, &position).await?;
    agile_results_yaml(&results)
}

// ─────────────────────────────────────────────────────────────────────────
// Sprint tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_sprint_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintListParams {
    /// Board ID.
    pub board_id: u64,
    /// Filter by state: `active`, `future`, `closed`, or a comma-separated
    /// list (e.g. `active,future`).
    #[serde(default)]
    pub state: Option<String>,
    /// Maximum number of sprints to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_sprint_read` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintReadParams {
    /// Sprint ID. Give this, or `board_id` and `position`.
    #[serde(default)]
    pub sprint_id: Option<u64>,
    /// Board whose current, previous or next sprint to read (with
    /// `position`, in place of `sprint_id`).
    #[serde(default)]
    pub board_id: Option<u64>,
    /// Which of the board's sprints: `current` (the active one), `previous`
    /// (the one closed last) or `next` (the first future one in backlog
    /// order).
    #[serde(default)]
    pub position: Option<SprintPosition>,
}

/// The ID of the sprint a call names, by itself or as a board's `position`.
pub(super) async fn chosen_sprint(
    client: &AtlassianClient,
    sprint_id: Option<u64>,
    board_id: Option<u64>,
    position: Option<SprintPosition>,
) -> Result<u64> {
    match (sprint_id, board_id, position) {
        (Some(id), None, None) => Ok(id),
        (None, Some(board_id), Some(position)) => {
            Ok(client.select_sprint(board_id, position).await?.id)
        }
        _ => Err(anyhow!(
            "Give `sprint_id` alone, or `board_id` and `position` together."
        )),
    }
}

pub(crate) async fn sprint_read_yaml(client: &AtlassianClient, sprint_id: u64) -> Result<String> {
    let sprint = client.get_sprint(sprint_id).await?;
    serde_norway::to_string(&sprint).context("Failed to serialize sprint as YAML")
}

/// Parameters for the `jira_sprint_issues` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintIssuesParams {
    /// Sprint ID. Give this, or `board_id` and `position`.
    #[serde(default)]
    pub sprint_id: Option<u64>,
    /// Board whose current, previous or next sprint to list (with
    /// `position`, in place of `sprint_id`).
    #[serde(default)]
    pub board_id: Option<u64>,
    /// Which of the board's sprints: `current`, `previous` or `next`, as for
    /// `jira_sprint_read`.
    #[serde(default)]
    pub position: Option<SprintPosition>,
    /// Optional JQL to further filter issues.
    #[serde(default)]
    pub jql: Option<String>,
    /// Maximum number of issues to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
    /// Fields to return for each issue on top of the standard ones, each a
    /// field ID (e.g. `duedate`, `customfield_10016`) or name (e.g.
    /// `Story Points`). They come back under each issue's `custom_fields`
    /// with their ID, name and raw value.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
}

/// Parameters for the `jira_sprint_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintAddParams {
    /// Sprint ID.
    pub sprint_id: u64,
    /// Issue keys to add to the sprint, sent at most 50 per request.
    pub issue_keys: Vec<String>,
}

/// Parameters for the `jira_sprint_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintCreateParams {
    /// Origin board ID.
    pub board_id: u64,
    /// Sprint name.
    pub name: String,
    /// ISO 8601 start date.
    #[serde(default)]
    pub start_date: Option<String>,
    /// ISO 8601 end date.
    #[serde(default)]
    pub end_date: Option<String>,
    /// Sprint goal.
    #[serde(default)]
    pub goal: Option<String>,
}

/// Parameters for the `jira_sprint_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintUpdateParams {
    /// Sprint ID.
    pub sprint_id: u64,
    /// New sprint name.
    #[serde(default)]
    pub name: Option<String>,
    /// New sprint state (`future`, `active`, `closed`).
    #[serde(default)]
    pub state: Option<String>,
    /// New start date.
    #[serde(default)]
    pub start_date: Option<String>,
    /// New end date.
    #[serde(default)]
    pub end_date: Option<String>,
    /// New goal.
    #[serde(default)]
    pub goal: Option<String>,
}

/// Status payload returned by mutating sprint tools that don't have a
/// natural body (like add-to-sprint).
#[derive(Debug, Serialize)]
struct StatusOk {
    status: &'static str,
}

const STATUS_OK: StatusOk = StatusOk { status: "ok" };

pub(crate) async fn sprint_list_yaml(
    client: &AtlassianClient,
    board_id: u64,
    state: Option<&str>,
    limit: u32,
) -> Result<String> {
    let result = client.get_sprints(board_id, state, limit).await?;
    serde_norway::to_string(&result).context("Failed to serialize sprints as YAML")
}

pub(crate) async fn sprint_issues_yaml(
    client: &AtlassianClient,
    sprint_id: u64,
    jql: Option<&str>,
    limit: u32,
    fields: &[String],
) -> Result<String> {
    let fields = client.resolve_field_ids(fields).await?;
    let result = client
        .get_sprint_issues(sprint_id, jql, limit, &fields)
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize sprint issues as YAML")
}

pub(crate) async fn sprint_add_yaml(
    client: &AtlassianClient,
    sprint_id: u64,
    issue_keys: &[String],
) -> Result<String> {
    let issues = issue_refs(issue_keys)?;
    let results = client.add_issues_to_sprint(sprint_id, &issues).await?;
    agile_results_yaml(&results)
}

pub(crate) async fn sprint_create_yaml(
    client: &AtlassianClient,
    board_id: u64,
    name: &str,
    start_date: Option<&str>,
    end_date: Option<&str>,
    goal: Option<&str>,
) -> Result<String> {
    let sprint = client
        .create_sprint(board_id, name, start_date, end_date, goal)
        .await?;
    serde_norway::to_string(&sprint).context("Failed to serialize sprint as YAML")
}

pub(crate) async fn sprint_update_yaml(
    client: &AtlassianClient,
    sprint_id: u64,
    name: Option<&str>,
    state: Option<&str>,
    start_date: Option<&str>,
    end_date: Option<&str>,
    goal: Option<&str>,
) -> Result<String> {
    if [name, state, start_date, end_date, goal]
        .iter()
        .all(Option::is_none)
    {
        return Err(anyhow!(
            "Nothing to update: supply at least one of `name`, `state`, `start_date`, \
             `end_date`, or `goal`."
        ));
    }
    client
        .update_sprint(sprint_id, name, state, start_date, end_date, goal)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

/// Parameters for the `jira_sprint_close` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintCloseParams {
    /// ID of the active sprint to close.
    pub sprint_id: u64,
    /// Where the open issues go: `next` (the board's first future sprint, the
    /// default), `backlog`, or the ID of an active or future sprint, as a
    /// string.
    #[serde(default)]
    pub move_to: Option<String>,
    /// Board whose last column says which issues are done, and whose next
    /// sprint is used (default: the board the sprint was created on).
    #[serde(default)]
    pub board_id: Option<u64>,
    /// Must be `true` to authorise the irreversible close; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the sprint, the board and the issues and return what
    /// would be closed and moved, without changing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_sprint_swap` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintSwapParams {
    /// Sprint ID.
    pub sprint_id: u64,
    /// The sprint to swap it with.
    pub with_sprint_id: u64,
}

/// A dry run of a close, as YAML.
#[derive(Serialize)]
struct SprintCloseDryRun<'a> {
    dry_run: bool,
    #[serde(flatten)]
    plan: &'a SprintClosePlan,
}

pub(crate) async fn sprint_close_yaml(
    client: &AtlassianClient,
    params: &SprintCloseParams,
) -> Result<String> {
    let destination = match params.move_to.as_deref() {
        Some(value) => value
            .parse::<SprintDestination>()
            .map_err(|e| anyhow!("invalid parameter \"move_to\": {e}"))?,
        None => SprintDestination::default(),
    };
    if !params.confirm && !params.dry_run {
        return Err(anyhow!(
            "Refusing to close sprint {}: pass `confirm: true` to authorise this irreversible \
             operation.",
            params.sprint_id
        ));
    }
    let plan = client
        .plan_sprint_close(params.sprint_id, params.board_id, destination)
        .await?;
    if params.dry_run {
        return serde_norway::to_string(&SprintCloseDryRun {
            dry_run: true,
            plan: &plan,
        })
        .context("Failed to serialize the planned close as YAML");
    }
    let result = client.close_sprint(&plan).await?;
    // Noted for the record of a cancelled call (rust-works/jiraiya#582).
    let mut done = format!(
        "Closed sprint {}; {} of {} open issues moved",
        plan.sprint_id,
        result.moved.len(),
        plan.open_issues.len()
    );
    if let Some(command) = &result.move_them_with {
        done.push_str(&format!("; move the rest with {command}"));
    }
    TaskCall::current().record(done);
    serde_norway::to_string(&result).context("Failed to serialize the close as YAML")
}

pub(crate) async fn sprint_swap_yaml(
    client: &AtlassianClient,
    sprint_id: u64,
    with_sprint_id: u64,
) -> Result<String> {
    let swap = client.swap_sprints(sprint_id, with_sprint_id).await?;
    serde_norway::to_string(&swap).context("Failed to serialize the swap as YAML")
}

/// Parameters for the `jira_sprint_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SprintDeleteParams {
    /// Sprint ID.
    pub sprint_id: u64,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the sprint and return the would-be request (`outcome`
    /// naming it, method, path) without deleting it (and without requiring
    /// `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn sprint_delete_yaml(
    client: &AtlassianClient,
    sprint_id: u64,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.sprint_delete_url(sprint_id);
        let target = client.sprint_delete_target(sprint_id).await?;
        return dry_run_delete_yaml(&target.name, client.path_of(&url));
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to delete sprint {sprint_id}: pass `confirm: true` to authorise this irreversible operation."
        ));
    }
    client.delete_sprint(sprint_id).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Project version tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_version_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionListParams {
    /// Project key (e.g., `PROJ`).
    pub project: String,
    /// Filter to only released (`true`) or only unreleased (`false`) versions.
    /// Omit for both.
    #[serde(default)]
    pub released: Option<bool>,
    /// Filter to only archived (`true`) or only non-archived (`false`)
    /// versions. Omit for both.
    #[serde(default)]
    pub archived: Option<bool>,
}

/// Parameters for the `jira_version_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionCreateParams {
    /// Project key (e.g., `PROJ`).
    pub project: String,
    /// Version name (e.g., `1.0.0`).
    pub name: String,
    /// Version description.
    #[serde(default)]
    pub description: Option<String>,
    /// Release date (ISO 8601, `YYYY-MM-DD`). Validated client-side.
    #[serde(default)]
    pub release_date: Option<String>,
    /// Start date (ISO 8601, `YYYY-MM-DD`). Validated client-side.
    #[serde(default)]
    pub start_date: Option<String>,
    /// Whether the version is released. Defaults to `false`.
    #[serde(default)]
    pub released: bool,
    /// Whether the version is archived. Defaults to `false`.
    #[serde(default)]
    pub archived: bool,
}

pub(crate) async fn version_list_yaml(
    client: &AtlassianClient,
    project: &str,
    released: Option<bool>,
    archived: Option<bool>,
) -> Result<String> {
    let result = client
        .get_project_versions(project, released, archived)
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize project versions as YAML")
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn version_create_yaml(
    client: &AtlassianClient,
    project: &str,
    name: &str,
    description: Option<&str>,
    release_date: Option<&str>,
    start_date: Option<&str>,
    released: bool,
    archived: bool,
) -> Result<String> {
    let version = client
        .create_project_version(
            project,
            name,
            description,
            release_date,
            start_date,
            released,
            archived,
        )
        .await?;
    serde_norway::to_string(&version).context("Failed to serialize project version as YAML")
}

/// Parameters for the `jira_version_release` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionReleaseParams {
    /// Version ID (e.g., `10000`, from `jira_version_list`).
    pub version_id: String,
    /// Release date (ISO 8601, `YYYY-MM-DD`, e.g., `2027-02-01`). Validated
    /// client-side. Without it the version keeps the release date it has, if any.
    #[serde(default)]
    pub release_date: Option<String>,
    /// When `true`, refuse to release (changing nothing) while any of the
    /// version's issues are unresolved, or when they cannot be counted. Cannot
    /// be combined with `move_unfixed_issues_to`. Defaults to `false`.
    #[serde(default)]
    pub require_resolved: bool,
    /// Target version ID (e.g., `10001`, from `jira_version_list`) to move
    /// unresolved issues to when releasing. Cannot be combined with
    /// `require_resolved`; when omitted, unresolved issues stay on `version_id`
    /// and the reply carries a `warning`.
    #[serde(default)]
    pub move_unfixed_issues_to: Option<String>,
    /// When `true`, validate inputs, read the version (and any
    /// `move_unfixed_issues_to` target) plus its unresolved count, and return
    /// the would-be `PUT` request (`outcome`, `method`, `path`, `body`) as YAML
    /// without releasing. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_version_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionGetParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
}

/// Parameters for the `jira_version_related_work` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionRelatedWorkParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
}

/// Parameters for the `jira_version_release_notes` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionReleaseNotesParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
    /// How to group issues: `"type"` (default, issue type), `"status"`,
    /// `"priority"`, or `"none"` (single flat list).
    #[serde(default)]
    pub group_by: Option<String>,
    /// Include only issues with a resolution set (`resolution IS NOT EMPTY`).
    /// Defaults to `false`.
    #[serde(default)]
    pub resolved_only: bool,
    /// Whether to fetch and include related work links. Defaults to `true`.
    #[serde(default)]
    pub include_related_work: Option<bool>,
    /// Maximum number of issues to include (`0` for all). Defaults to `0`.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Output format: `"jfm"` (default: ready-to-publish JFM markdown) or
    /// `"yaml"` (structured version metadata, grouped issues, related work and
    /// `markdown`).
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the `jira_version_edit` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionEditParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
    /// New version name.
    #[serde(default)]
    pub name: Option<String>,
    /// New description.
    #[serde(default)]
    pub description: Option<String>,
    /// New start date (ISO 8601, `YYYY-MM-DD`). Validated client-side.
    #[serde(default)]
    pub start_date: Option<String>,
    /// New release date (ISO 8601, `YYYY-MM-DD`). Validated client-side.
    #[serde(default)]
    pub release_date: Option<String>,
    /// `true` removes the start date. Not with `start_date`.
    #[serde(default)]
    pub clear_start_date: bool,
    /// `true` removes the release date. Not with `release_date`.
    #[serde(default)]
    pub clear_release_date: bool,
}

/// What `<field>` and `clear_<field>` ask to do with a version's date.
fn version_date_change<'a>(
    date: Option<&'a str>,
    clear: bool,
    field: &str,
) -> Result<JiraVersionDateChange<'a>> {
    JiraVersionDateChange::from_request(date, clear)
        .with_context(|| format!("Pass `{field}` or `clear_{field}`, not both."))
}

/// Parameters for the `jira_version_unrelease` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionUnreleaseParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
}

/// Parameters for the `jira_version_unarchive` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionUnarchiveParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
}

/// Parameters for the `jira_version_archive` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionArchiveParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
}

/// Parameters for the `jira_version_rename` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionRenameParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
    /// New version name.
    pub name: String,
    /// New description (optional).
    #[serde(default)]
    pub description: Option<String>,
}

/// Parameters for the `jira_version_merge` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionMergeParams {
    /// Source version ID to merge and permanently delete (e.g., `10000`, from
    /// `jira_version_list`).
    pub version_id: String,
    /// Destination version ID to merge into and keep (e.g., `10001`, from
    /// `jira_version_list`). Issues whose `fixVersion` holds `version_id` have
    /// it replaced with `move_issues_to`; occurrences in `affectedVersion` are
    /// cleared (use `jira_version_delete` to also reassign `affectedVersion` or
    /// custom fields).
    pub move_issues_to: String,
    /// Must be `true` to authorise merging (which permanently deletes
    /// `version_id`); the tool refuses without calling the API when `false`.
    /// Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When `true`, validate the IDs, read both versions and return the
    /// would-be `PUT` request (`outcome` naming both versions, `method`, `path`)
    /// without merging (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_version_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VersionDeleteParams {
    /// Version ID (from `jira_version_list`).
    pub version_id: String,
    /// Reassign the `fixVersion` of affected issues to this version id before
    /// deleting (otherwise the references are dropped).
    #[serde(default)]
    pub move_fix_issues_to: Option<String>,
    /// Reassign the `affectedVersion` of affected issues to this version id.
    #[serde(default)]
    pub move_affected_issues_to: Option<String>,
    /// Reassign version-picker custom fields that hold the version: a map of
    /// custom field ID (`customfield_10010` or `10010`) to target version
    /// ID. Jira Cloud only; refused on Server and Data Center.
    #[serde(default)]
    pub move_custom_fields: std::collections::BTreeMap<String, String>,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, check the moves, read the version and return the would-be
    /// request (`outcome` naming it, method, path, body) without deleting it
    /// (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// The reply of `jira_version_release`: `status: ok` plus what the release
/// found about unresolved issues.
#[derive(Serialize)]
struct VersionReleaseReply {
    status: &'static str,
    #[serde(flatten)]
    release: JiraVersionRelease,
}

pub(crate) async fn version_release_yaml(
    client: &AtlassianClient,
    version_id: &str,
    release_date: Option<&str>,
    require_resolved: bool,
    move_unfixed_issues_to: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let preview = client
            .preview_release_project_version(
                version_id,
                release_date,
                require_resolved,
                move_unfixed_issues_to,
            )
            .await?;
        let clause = preview.release.move_clause(false).unwrap_or_default();
        let outcome = format!(
            "{} would be released{clause}.",
            capitalised(&preview.version)
        );
        let yaml = dry_run_outcome_yaml(outcome, "PUT", preview.path, Some(preview.body))?;
        let warnings: Vec<String> = preview.release.warning.into_iter().collect();
        return Ok(super::warnings_yaml::prepend_warnings_key(&warnings, yaml));
    }
    let release = client
        .release_project_version(
            version_id,
            release_date,
            require_resolved,
            move_unfixed_issues_to,
        )
        .await?;
    serde_norway::to_string(&VersionReleaseReply {
        status: "ok",
        release,
    })
    .context("Failed to serialize version release as YAML")
}

pub(crate) async fn version_get_yaml(client: &AtlassianClient, version_id: &str) -> Result<String> {
    let details = client.get_project_version_details(version_id).await?;
    serde_norway::to_string(&details).context("Failed to serialize project version as YAML")
}

pub(crate) async fn version_related_work_yaml(
    client: &AtlassianClient,
    version_id: &str,
) -> Result<String> {
    let list = client.get_version_related_work(version_id).await?;
    serde_norway::to_string(&list).context("Failed to serialize version related work as YAML")
}

/// Parses `group_by` and `format` for `jira_version_release_notes` without
/// touching credentials so invalid inputs fail fast.
fn parse_release_notes_request(
    params: &VersionReleaseNotesParams,
) -> Result<(ReleaseNotesOptions, bool)> {
    let group_by = match params.group_by.as_deref() {
        Some(raw) => ReleaseNotesGroupBy::parse(raw)?,
        None => ReleaseNotesGroupBy::Type,
    };
    let as_yaml = match params.format.as_deref().map(str::trim) {
        None | Some("") => false,
        Some(f) if f.eq_ignore_ascii_case("jfm") => false,
        Some(f) if f.eq_ignore_ascii_case("yaml") => true,
        Some(other) => {
            return Err(anyhow!(
                "Invalid format {other:?}: expected `jfm` or `yaml`."
            ));
        }
    };
    Ok((
        ReleaseNotesOptions {
            group_by,
            resolved_only: params.resolved_only,
            include_related_work: params.include_related_work.unwrap_or(true),
            limit: params.limit.unwrap_or(0),
        },
        as_yaml,
    ))
}

pub(crate) async fn version_release_notes_text(
    client: &AtlassianClient,
    version_id: &str,
    options: ReleaseNotesOptions,
    as_yaml: bool,
) -> Result<String> {
    let notes = client
        .get_version_release_notes(version_id, options)
        .await?;
    if as_yaml {
        serde_norway::to_string(&notes).context("Failed to serialize release notes as YAML")
    } else {
        Ok(notes.markdown)
    }
}

pub(crate) async fn version_edit_yaml(
    client: &AtlassianClient,
    params: &VersionEditParams,
) -> Result<String> {
    let edit = JiraVersionEdit {
        name: params.name.as_deref(),
        description: params.description.as_deref(),
        start_date: version_date_change(
            params.start_date.as_deref(),
            params.clear_start_date,
            "start_date",
        )?,
        release_date: version_date_change(
            params.release_date.as_deref(),
            params.clear_release_date,
            "release_date",
        )?,
        ..JiraVersionEdit::default()
    };
    if edit == JiraVersionEdit::default() {
        return Err(anyhow!(
            "Nothing to change: pass at least one of `name`, `description`, `start_date`, \
             `release_date`, `clear_start_date` or `clear_release_date`."
        ));
    }
    client
        .edit_project_version(&params.version_id, &edit)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

pub(crate) async fn version_unrelease_yaml(
    client: &AtlassianClient,
    version_id: &str,
) -> Result<String> {
    client
        .update_project_version(version_id, None, None, Some(false), None, None, None)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

pub(crate) async fn version_unarchive_yaml(
    client: &AtlassianClient,
    version_id: &str,
) -> Result<String> {
    client
        .update_project_version(version_id, None, None, None, None, Some(false), None)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

pub(crate) async fn version_archive_yaml(
    client: &AtlassianClient,
    version_id: &str,
) -> Result<String> {
    client
        .update_project_version(version_id, None, None, None, None, Some(true), None)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

pub(crate) async fn version_rename_yaml(
    client: &AtlassianClient,
    version_id: &str,
    name: &str,
    description: Option<&str>,
) -> Result<String> {
    client
        .update_project_version(version_id, Some(name), description, None, None, None, None)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

fn check_version_merge_confirm(version_id: &str, confirm: bool, dry_run: bool) -> Result<()> {
    if !dry_run && !confirm {
        return Err(anyhow!(
            "Refusing to merge version {version_id}: pass `confirm: true` to authorise this irreversible operation."
        ));
    }
    Ok(())
}

pub(crate) async fn version_merge_yaml(
    client: &AtlassianClient,
    version_id: &str,
    move_issues_to: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.version_merge_url(version_id, move_issues_to)?;
        let (source_id, target_num) = client.check_version_merge(version_id, move_issues_to)?;
        let target_id = target_num.to_string();
        let source = client.version_merge_target(source_id).await?;
        let into = client.version_merge_target(&target_id).await?;
        return dry_run_outcome_yaml(
            format!(
                "{} would be merged into {}, deleting version {source_id}.",
                capitalised(&source.name),
                into.name
            ),
            "PUT",
            client.path_of(&url),
            None,
        );
    }
    check_version_merge_confirm(version_id, confirm, false)?;
    client
        .merge_project_version(version_id, move_issues_to)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

pub(crate) async fn version_delete_yaml(
    client: &AtlassianClient,
    version_id: &str,
    move_fix_issues_to: Option<&str>,
    move_affected_issues_to: Option<&str>,
    move_custom_fields: &std::collections::BTreeMap<String, String>,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    let moves: Vec<(String, String)> = move_custom_fields
        .iter()
        .map(|(field, to)| (field.clone(), to.clone()))
        .collect();
    if dry_run {
        // Bad moves are refused as the delete refuses them, before the read.
        let request = client.version_delete_request(
            version_id,
            move_fix_issues_to,
            move_affected_issues_to,
            &moves,
        )?;
        let target = client.version_delete_target(version_id).await?;
        return dry_run_outcome_yaml(
            format!("{} would be deleted.", capitalised(&target.name)),
            request.method,
            client.path_of(&request.url),
            request.body,
        );
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to delete version {version_id}: pass `confirm: true` to authorise this irreversible operation."
        ));
    }
    client
        .delete_project_version(
            version_id,
            move_fix_issues_to,
            move_affected_issues_to,
            &moves,
        )
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Component tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_component_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ComponentListParams {
    /// Project key (e.g., `PROJ`).
    pub project: String,
}

/// Parameters for the `jira_component_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ComponentCreateParams {
    /// Project key (e.g., `PROJ`).
    pub project: String,
    /// Component name.
    pub name: String,
    /// Component description.
    #[serde(default)]
    pub description: Option<String>,
    /// Component lead: an account ID (a user name on Jira Server and Data
    /// Center) or `me`.
    #[serde(default)]
    pub lead: Option<String>,
    /// Whom new issues of the component are assigned by default.
    #[serde(default)]
    pub assignee_type: Option<ComponentAssigneeType>,
}

/// Parameters for the `jira_component_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ComponentUpdateParams {
    /// Component ID (from `jira_component_list`).
    pub component_id: String,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// New lead: an account ID (a user name on Jira Server and Data Center)
    /// or `me`. Omit to leave unchanged.
    #[serde(default)]
    pub lead: Option<String>,
    /// `true` removes the lead. Not with `lead`.
    #[serde(default)]
    pub clear_lead: bool,
    /// Whom new issues of the component are assigned by default. Omit to
    /// leave unchanged.
    #[serde(default)]
    pub assignee_type: Option<ComponentAssigneeType>,
}

/// Whom Jira assigns a component's new issues by default.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ComponentAssigneeType {
    /// The project's default assignee.
    ProjectDefault,
    /// The component's lead.
    ComponentLead,
    /// The project's lead.
    ProjectLead,
    /// Nobody.
    Unassigned,
}

impl From<ComponentAssigneeType> for JiraComponentAssigneeType {
    fn from(value: ComponentAssigneeType) -> Self {
        match value {
            ComponentAssigneeType::ProjectDefault => Self::ProjectDefault,
            ComponentAssigneeType::ComponentLead => Self::ComponentLead,
            ComponentAssigneeType::ProjectLead => Self::ProjectLead,
            ComponentAssigneeType::Unassigned => Self::Unassigned,
        }
    }
}

/// Parameters for the `jira_component_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ComponentDeleteParams {
    /// Component ID (from `jira_component_list`).
    pub component_id: String,
    /// Reassign issues referencing this component to this component id before
    /// deleting (otherwise the references are dropped).
    #[serde(default)]
    pub move_issues_to: Option<String>,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the component and return the would-be request
    /// (`outcome` naming it, method, path) without deleting it (and without
    /// requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn component_list_yaml(client: &AtlassianClient, project: &str) -> Result<String> {
    let components = client.get_project_components(project).await?;
    serde_norway::to_string(&components).context("Failed to serialize components as YAML")
}

pub(crate) async fn component_create_yaml(
    client: &AtlassianClient,
    params: &ComponentCreateParams,
) -> Result<String> {
    let new = JiraNewComponent {
        name: &params.name,
        description: params.description.as_deref(),
        lead: params.lead.as_deref(),
        assignee_type: params.assignee_type.map(Into::into),
    };
    let component = client.create_component_with(&params.project, &new).await?;
    serde_norway::to_string(&component).context("Failed to serialize component as YAML")
}

pub(crate) async fn component_update_yaml(
    client: &AtlassianClient,
    params: &ComponentUpdateParams,
) -> Result<String> {
    let lead = JiraComponentLeadChange::from_request(params.lead.as_deref(), params.clear_lead)
        .context("Pass `lead` or `clear_lead`, not both.")?;
    let edit = JiraComponentEdit {
        name: params.name.as_deref(),
        description: params.description.as_deref(),
        lead,
        assignee_type: params.assignee_type.map(Into::into),
    };
    if edit == JiraComponentEdit::default() {
        return Err(anyhow!(
            "Nothing to update: supply at least one of `name`, `description`, `lead`, \
             `clear_lead` or `assignee_type`."
        ));
    }
    client.edit_component(&params.component_id, &edit).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

pub(crate) async fn component_delete_yaml(
    client: &AtlassianClient,
    component_id: &str,
    move_issues_to: Option<&str>,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.component_delete_url(component_id, move_issues_to)?;
        let target = client.component_delete_target(component_id).await?;
        return dry_run_delete_yaml(&target.name, client.path_of(&url));
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to delete component {component_id}: pass `confirm: true` to authorise this irreversible operation."
        ));
    }
    client
        .delete_component(component_id, move_issues_to)
        .await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Watcher tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_watcher_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WatcherListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}

/// Parameters for the `jira_watcher_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WatcherMutateParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Atlassian `accountId` of the user (not a display name or email); on
    /// Jira Server/Data Center, their user name. Use `jira_user_search` to
    /// resolve a name or email to one.
    pub account_id: String,
}

/// Parameters for the `jira_watcher_remove` tool.
///
/// `confirm` must be `true` for the removal to proceed. This is the
/// MCP-side guard for a destructive operation; the assistant must
/// explicitly opt in.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WatcherRemoveParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Atlassian `accountId` of the user (not a display name or email); on
    /// Jira Server/Data Center, their user name. Use `jira_user_search` to
    /// resolve a name or email to one.
    pub account_id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the watchers and return the would-be request (method,
    /// path), or say there is nothing to remove, without removing anyone (and
    /// without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn watcher_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let watchers = client.get_watchers(key).await?;
    serde_norway::to_string(&watchers).context("Failed to serialize watchers as YAML")
}

pub(crate) async fn watcher_add_yaml(
    client: &AtlassianClient,
    key: &str,
    account_id: &str,
) -> Result<String> {
    let changed = client.add_watcher_if_absent(key, account_id).await?;
    watcher_change_yaml(changed)
}

/// The YAML answer of a watcher or vote add or remove: `changed: false` when
/// the account already was (add) or was not (remove) watching or voting, so
/// nothing was sent.
fn watcher_change_yaml(changed: bool) -> Result<String> {
    #[derive(Serialize)]
    struct WatcherStatus {
        status: &'static str,
        changed: bool,
    }
    serde_norway::to_string(&WatcherStatus {
        status: "ok",
        changed,
    })
    .context("Failed to serialize status as YAML")
}

pub(crate) async fn watcher_remove_yaml(
    client: &AtlassianClient,
    key: &str,
    account_id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        // A dry run previews the request, so it neither mutates nor needs the
        // destructive `confirm` guard. It reads the watchers to name the
        // watcher, and fails on an issue that does not exist
        // (rust-works/jiraiya#542).
        let target = client.watcher_removal_target(key, account_id).await?;
        let path = client.jira_api_path(&format!(
            "issue/{}/watchers?{}={}",
            path_segment("issue key", key)?,
            client.jira_user_id().param(),
            query_value(account_id)
        ));
        return match target {
            Some(target) => dry_run_outcome_yaml(
                format!("{} would be removed from {key}.", capitalised(&target)),
                "DELETE",
                path,
                None,
            ),
            None => dry_run_no_change_yaml(format!(
                "{account_id} is not watching {key}; nothing would be removed."
            )),
        };
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to remove watcher {account_id} from {key}: pass `confirm: true` to authorise this destructive operation."
        ));
    }
    let changed = client.remove_watcher_if_present(key, account_id).await?;
    watcher_change_yaml(changed)
}

// ─────────────────────────────────────────────────────────────────────────
// Notification tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_notify` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NotifyParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// The email's subject.
    pub subject: String,
    /// The body as JFM markdown, sent as plain text and as HTML, both
    /// rendered from it. Omit it to send only the subject.
    #[serde(default)]
    pub body: Option<String>,
    /// The issue's people to notify: any of `reporter`, `assignee`,
    /// `watchers` and `voters`.
    #[serde(default)]
    pub to: Vec<NotifyRole>,
    /// Users to notify, by Atlassian account ID, or on Jira Server/Data
    /// Center by user name (not a display name or email; resolve one with
    /// `jira_user_search`).
    #[serde(default)]
    pub users: Vec<String>,
    /// Groups to notify, by name.
    #[serde(default)]
    pub groups: Vec<String>,
    /// When true, return the request (method, path, body) without sending
    /// it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn notify_yaml(client: &AtlassianClient, params: &NotifyParams) -> Result<String> {
    let to = NotifyRecipients::new(&params.to, &params.users, &params.groups);
    let notification =
        JiraNotification::from_jfm(&params.subject, params.body.as_deref().unwrap_or(""), to)?;
    if params.dry_run {
        return dry_run_request_yaml(
            "POST",
            client.notify_issue_path(&params.key, &notification)?,
            Some(notification.body_for(client.jira_user_id())),
        );
    }
    client.notify_issue(&params.key, &notification).await?;
    serde_norway::to_string(&NotifySent::new(&params.key, &notification))
        .context("Failed to serialize the notification report as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Assign tool
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_assign` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AssignParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// The assignee: a display name or email (looked up among the users who
    /// can be assigned the issue), an Atlassian account ID (a user name on
    /// Server and Data Center), `me`, `none` (unassign) or `default` (the
    /// project's default assignee).
    pub user: String,
    /// When true, return the request (method, path, body) without sending
    /// it. A name, email or `me` is still looked up; nothing else is checked,
    /// not even that the issue exists. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// The `jira_assign` tool's answer: `status: ok` and the assignment made.
#[derive(Serialize)]
struct AssignReport<'a> {
    /// Always `"ok"`, a stable marker for callers.
    status: &'static str,
    /// The assignment.
    #[serde(flatten)]
    assignment: &'a JiraAssignment,
}

pub(crate) async fn assign_yaml(client: &AtlassianClient, params: &AssignParams) -> Result<String> {
    let assignment = client.resolve_assignment(&params.key, &params.user).await?;
    if params.dry_run {
        return dry_run_request_yaml(
            "PUT",
            client.assign_issue_path(&params.key)?,
            Some(assignment.body()),
        );
    }
    client.assign_issue(&assignment).await?;
    serde_norway::to_string(&AssignReport {
        status: "ok",
        assignment: &assignment,
    })
    .context("Failed to serialize the assignment as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Vote tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_vote_list` and `jira_vote_add` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VoteParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}

/// Parameters for the `jira_vote_remove` tool.
///
/// `confirm` must be `true` for the withdrawal to proceed. This is the
/// MCP-side guard for a destructive operation; the assistant must
/// explicitly opt in.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VoteRemoveParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the votes and return the would-be request (method,
    /// path), or say there is no vote to withdraw, without withdrawing it (and
    /// without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn vote_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let votes = client.get_votes(key).await?;
    serde_norway::to_string(&votes).context("Failed to serialize votes as YAML")
}

pub(crate) async fn vote_add_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let changed = client.add_vote_if_absent(key).await?;
    watcher_change_yaml(changed)
}

pub(crate) async fn vote_remove_yaml(
    client: &AtlassianClient,
    key: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        // As for a watcher: it reads the votes, so an issue that does not
        // exist fails and one not voted for has nothing to withdraw
        // (rust-works/jiraiya#542).
        let path =
            client.jira_api_path(&format!("issue/{}/votes", path_segment("issue key", key)?));
        return if client.vote_removal_target(key).await? {
            dry_run_outcome_yaml(
                format!("Your vote on {key} would be withdrawn."),
                "DELETE",
                path,
                None,
            )
        } else {
            dry_run_no_change_yaml(format!(
                "You have not voted for {key}; nothing would be withdrawn."
            ))
        };
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to withdraw your vote from {key}: pass `confirm: true` to authorise this destructive operation."
        ));
    }
    let changed = client.remove_vote_if_present(key).await?;
    watcher_change_yaml(changed)
}

// ─────────────────────────────────────────────────────────────────────────
// Link tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_link_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}

/// Parameters for the `jira_link_types` tool (none).
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct LinkTypesParams {}

/// Parameters for the `jira_link_remove` tool.
///
/// `confirm` must be `true` for the removal to proceed. This is the
/// MCP-side guard for a destructive operation; the assistant must
/// explicitly opt in.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkRemoveParams {
    /// Link ID to remove (returned by `jira_link_list`).
    pub link_id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, validate and return the would-be request (method, path)
    /// without removing the link (and without requiring `confirm`). Defaults
    /// to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn link_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let links = client.get_issue_links(key).await?;
    serde_norway::to_string(&links).context("Failed to serialize issue links as YAML")
}

pub(crate) async fn link_types_yaml(
    client: &AtlassianClient,
    cache: &CatalogueCache,
) -> Result<String> {
    let types = cache.link_types(client).await?;
    serde_norway::to_string(&*types).context("Failed to serialize link types as YAML")
}

pub(crate) async fn link_remove_yaml(
    client: &AtlassianClient,
    link_id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        // A dry run previews the request, so it neither mutates nor needs
        // the destructive `confirm` guard. It reads the link to name it, and
        // fails on one that does not exist (rust-works/jiraiya#490).
        let path =
            client.jira_api_path(&format!("issueLink/{}", path_segment("link ID", link_id)?));
        let target = client.issue_link_delete_target(link_id).await?;
        return dry_run_outcome_yaml(
            format!("{} would be removed.", capitalised(&target)),
            "DELETE",
            path,
            None,
        );
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to remove link {link_id}: pass `confirm: true` to authorise this destructive operation."
        ));
    }
    client.remove_issue_link(link_id).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

/// Parameters for the `jira_link_remote_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkRemoteListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}

pub(crate) async fn link_remote_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let links = client.get_remote_issue_links(key).await?;
    serde_norway::to_string(&links).context("Failed to serialize remote issue links as YAML")
}

/// Parameters for the `jira_link_remote_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkRemoteCreateParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// External URL to link to.
    pub url: String,
    /// Link title (display text).
    pub title: String,
    /// Optional summary shown under the title.
    #[serde(default)]
    pub summary: Option<String>,
    /// Optional relationship label (e.g., `relates to`).
    #[serde(default)]
    pub relationship: Option<String>,
    /// Optional global id — reusing an existing one updates that link rather
    /// than creating a duplicate, replacing every field (a `summary` or
    /// `relationship` left out is removed).
    #[serde(default)]
    pub global_id: Option<String>,
    /// Optional application type (e.g., `com.atlassian.confluence`).
    #[serde(default)]
    pub application_type: Option<String>,
    /// Optional application display name (e.g., `System Confluence`).
    #[serde(default)]
    pub application_name: Option<String>,
    /// When true, validate and return the would-be request without creating
    /// the link. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_link_confluence` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkConfluenceParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Confluence page ID (e.g., `123456`).
    pub page_id: String,
    /// Override the link title (defaults to the Confluence page's title).
    #[serde(default)]
    pub title: Option<String>,
    /// Optional summary shown under the title.
    #[serde(default)]
    pub summary: Option<String>,
    /// Relationship label (defaults to `Wiki Page`).
    #[serde(default)]
    pub relationship: Option<String>,
    /// Confluence application link UUID for the `globalId` (`appId=<id>&pageId=<page_id>`).
    /// Omit to use `pageId=<page_id>`.
    #[serde(default)]
    pub app_id: Option<String>,
    /// Application display name (defaults to `System Confluence`).
    #[serde(default)]
    pub application_name: Option<String>,
    /// When true, read the Confluence page metadata and return the would-be
    /// request without creating the link. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_link_remote_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkRemoteDeleteParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Remote link ID to delete (from `jira_link_remote_list`).
    pub link_id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, preview the request without deleting (and without requiring
    /// `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn link_remote_create_yaml(
    client: &AtlassianClient,
    key: &str,
    url: &str,
    title: &str,
    summary: Option<&str>,
    relationship: Option<&str>,
    global_id: Option<&str>,
    application: Option<&JiraRemoteIssueLinkApplication>,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let body =
            remote_issue_link_body(url, title, summary, relationship, global_id, application);
        return dry_run_request_yaml(
            "POST",
            client.jira_api_path(&format!(
                "issue/{}/remotelink",
                path_segment("issue key", key)?
            )),
            Some(body),
        );
    }
    let link = client
        .create_remote_issue_link_with_application(
            key,
            url,
            title,
            summary,
            relationship,
            global_id,
            application,
        )
        .await?;
    /// `updated: true` when Jira replaced an existing link with this global ID.
    #[derive(Serialize)]
    struct RemoteLinkStatus {
        status: &'static str,
        id: String,
        updated: bool,
    }
    serde_norway::to_string(&RemoteLinkStatus {
        status: "ok",
        id: link.id,
        updated: link.updated,
    })
    .context("Failed to serialize status as YAML")
}

pub(crate) async fn link_confluence_yaml(
    client: &AtlassianClient,
    params: &LinkConfluenceParams,
) -> Result<String> {
    let mut target = client.resolve_confluence_page_link(&params.page_id).await?;
    if let Some(title) = &params.title {
        target.title.clone_from(title);
    }
    let relationship = params
        .relationship
        .as_deref()
        .unwrap_or(CONFLUENCE_DEFAULT_RELATIONSHIP);
    let global_id = confluence_remote_link_global_id(&target.page_id, params.app_id.as_deref());
    let application = confluence_remote_link_application(params.application_name.as_deref());

    if params.dry_run {
        let body = remote_issue_link_body(
            &target.url,
            &target.title,
            params.summary.as_deref(),
            Some(relationship),
            Some(&global_id),
            Some(&application),
        );
        return dry_run_request_yaml(
            "POST",
            client.jira_api_path(&format!(
                "issue/{}/remotelink",
                path_segment("issue key", &params.key)?
            )),
            Some(body),
        );
    }

    let link = client
        .link_confluence_page(
            &params.key,
            &target,
            params.summary.as_deref(),
            params.relationship.as_deref(),
            params.app_id.as_deref(),
            params.application_name.as_deref(),
        )
        .await?;
    #[derive(Serialize)]
    struct ConfluenceLinkStatus {
        status: &'static str,
        id: String,
        updated: bool,
        page_id: String,
        url: String,
        title: String,
        global_id: String,
    }
    serde_norway::to_string(&ConfluenceLinkStatus {
        status: "ok",
        id: link.id,
        updated: link.updated,
        page_id: target.page_id,
        url: target.url,
        title: target.title,
        global_id,
    })
    .context("Failed to serialize status as YAML")
}

pub(crate) async fn link_remote_delete_yaml(
    client: &AtlassianClient,
    key: &str,
    link_id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        // The dry run reads the link to name it, and fails on one that does
        // not exist (rust-works/jiraiya#490).
        let path = client.jira_api_path(&format!(
            "issue/{}/remotelink/{}",
            path_segment("issue key", key)?,
            path_segment("remote link ID", link_id)?
        ));
        let target = client.remote_link_delete_target(key, link_id).await?;
        return dry_run_outcome_yaml(
            format!("{} would be deleted.", capitalised(&target.name)),
            "DELETE",
            path,
            None,
        );
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to delete remote link {link_id} on {key}: pass `confirm: true` to authorise this destructive operation."
        ));
    }
    client.delete_remote_issue_link(key, link_id).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

/// Parameters for the `jira_link_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkCreateParams {
    /// Link type name, e.g. `Blocks` (use `jira_link_types` to list options).
    pub link_type: String,
    /// Source (inward) issue key — e.g. for `Blocks`, the issue doing the blocking.
    pub inward: String,
    /// Target (outward) issue key — e.g. for `Blocks`, the issue being blocked.
    pub outward: String,
    /// Optional comment (JFM markdown) to add with the link, in the same
    /// request; Jira adds it to the `inward` issue. `""` adds none; one that
    /// is otherwise blank is refused before anything is sent. Asking again adds
    /// the comment again, even when the link exists, and Jira may create the
    /// link though it refuses the comment. On a Jira Service Management project
    /// it is public (customers can see it); for a note to the team, leave it
    /// out and use `jira_comment` with `internal: true`.
    #[serde(default)]
    pub comment: Option<String>,
    /// When true, validate and return the would-be request (method, path,
    /// body) without creating the link. With a `comment`, reads the project
    /// types of both issues, and warns as the call would. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

pub(crate) async fn link_create_yaml(
    client: &AtlassianClient,
    link_type: &str,
    inward: &str,
    outward: &str,
    comment: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    let link = NewLink::new(link_type, inward, outward, comment, Caller::Mcp)?;
    if dry_run {
        let preview = link.preview(client, Caller::Mcp).await?;
        return match preview.commented {
            Some(key) => dry_run_outcome_yaml(
                format!("The link would be created, and the comment added to {key}."),
                "POST",
                preview.path,
                Some(preview.body),
            ),
            None => dry_run_request_yaml("POST", preview.path, Some(preview.body)),
        };
    }
    link.create(client, Caller::Mcp).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

/// Parameters for the `jira_link_parent` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LinkParentParams {
    /// Parent issue key (e.g. the epic). Required unless `remove` is true.
    #[serde(default)]
    pub parent: Option<String>,
    /// Child issue key to place under the parent.
    pub child: String,
    /// When true, remove the child's parent instead of setting one (taking a
    /// story out of its epic); `parent` must then be omitted. A sub-task's
    /// parent cannot be removed. Defaults to `false`.
    #[serde(default)]
    pub remove: bool,
    /// When true, check the change against the two issues and return the
    /// would-be request (method, path, body) without changing the parent.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Sets the parent of `child`, or removes it when `remove` is true. Exactly
/// one of `parent` and `remove` must be given.
pub(crate) async fn link_parent_yaml(
    client: &AtlassianClient,
    parent: Option<&str>,
    child: &str,
    remove: bool,
    dry_run: bool,
) -> Result<String> {
    // An empty key names no parent, rather than one Jira cannot find.
    let parent = parent.map(str::trim).filter(|key| !key.is_empty());
    let parent = match (parent, remove) {
        (Some(_), true) => {
            return Err(anyhow!(
                "Give `parent` to set the parent, or `remove: true` to remove it, not both."
            ))
        }
        (None, false) => {
            return Err(anyhow!(
                "Give `parent` to set the parent, or `remove: true` to remove it."
            ))
        }
        (parent, _) => parent,
    };
    client.require_jira_cloud("Setting a Jira issue's parent", ServerDcGap::CloudOnlyField)?;
    if dry_run {
        let value = parent.map_or(
            serde_json::Value::Null,
            |key| serde_json::json!({ "key": key }),
        );
        match parent {
            Some(_) => check_changed_parent(client, child, &value, None).await?,
            None => check_parent_removal(client, child).await?,
        }
        return dry_run_request_yaml(
            "PUT",
            client.jira_api_path(&format!("issue/{}", path_segment("issue key", child)?)),
            Some(serde_json::json!({ "fields": { "parent": value } })),
        );
    }
    match parent {
        Some(parent) => client.set_issue_parent(child, parent).await?,
        None => client.remove_issue_parent(child).await?,
    }
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Worklog tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_worklog_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorklogListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Maximum number of worklogs to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_worklog_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorklogAddParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Time spent (e.g., `1h 30m`, `2d`).
    pub time_spent: String,
    /// When the work started: an ISO 8601 / RFC 3339 date-time (e.g.
    /// `2026-11-29T09:00:00+10:00`, `2026-11-29T09:00Z`) or Jira's own
    /// `2026-11-29T09:00:00.000+1000`. A time without an offset
    /// (`2026-11-29T09:00`) is in the user's Jira profile time zone, and a bare
    /// date (`2026-11-29`) is the start of that day there.
    #[serde(default)]
    pub started: Option<String>,
    /// Optional comment in JFM markdown, the form `jira_worklog_list` returns.
    #[serde(default)]
    pub comment: Option<String>,
    /// How to change the issue's remaining estimate: `auto` (Jira's default)
    /// reduces it by the time logged, `leave` keeps it, `new` sets it to
    /// `new_estimate`, `manual` reduces it by `reduce_by`.
    #[serde(default)]
    pub adjust_estimate: Option<WorklogAdjustEstimate>,
    /// The remaining estimate to set (e.g., `2d`). Needs `adjust_estimate: new`.
    #[serde(default)]
    pub new_estimate: Option<String>,
    /// How much to reduce the remaining estimate by (e.g., `1h`). Needs
    /// `adjust_estimate: manual`.
    #[serde(default)]
    pub reduce_by: Option<String>,
    /// Whether Jira emails the issue's watchers (default `true`).
    #[serde(default = "default_notify_users")]
    pub notify_users: bool,
    /// Restricts the worklog to a group or project role; unrestricted when
    /// omitted.
    #[serde(default)]
    pub visibility: Option<JiraVisibilityParam>,
}

impl WorklogAddParams {
    /// The estimate, notification and visibility options, validated.
    fn write_options(&self) -> Result<WorklogWriteOptions> {
        Ok(WorklogWriteOptions {
            estimate: WorklogEstimate::from_parts(
                WorklogWrite::Add,
                self.adjust_estimate.map(Into::into),
                self.new_estimate.clone(),
                self.reduce_by.clone(),
            )?,
            notify_users: self.notify_users,
            visibility: self
                .visibility
                .as_ref()
                .map(|v| v.to_visibility("worklog"))
                .transpose()?
                .map(JiraVisibilityChange::Restrict),
        })
    }
}

/// Jira's default for `notifyUsers`.
pub(crate) fn default_notify_users() -> bool {
    true
}

/// How logging or deleting work changes the issue's remaining estimate.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorklogAdjustEstimate {
    /// Adjust it by the time logged or removed (Jira's default).
    Auto,
    /// Leave it unchanged.
    Leave,
    /// Set it to `new_estimate`.
    New,
    /// Reduce it by `reduce_by` (add) or increase it by `increase_by` (delete).
    Manual,
}

impl From<WorklogAdjustEstimate> for WorklogEstimateMode {
    fn from(value: WorklogAdjustEstimate) -> Self {
        match value {
            WorklogAdjustEstimate::Auto => Self::Auto,
            WorklogAdjustEstimate::Leave => Self::Leave,
            WorklogAdjustEstimate::New => Self::New,
            WorklogAdjustEstimate::Manual => Self::Manual,
        }
    }
}

/// How editing a worklog changes the issue's remaining estimate. Jira has no
/// manual amount for an edit.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorklogUpdateAdjustEstimate {
    /// Adjust it by the change in time spent (Jira's default).
    Auto,
    /// Leave it unchanged.
    Leave,
    /// Set it to `new_estimate`.
    New,
}

impl From<WorklogUpdateAdjustEstimate> for WorklogEstimateMode {
    fn from(value: WorklogUpdateAdjustEstimate) -> Self {
        match value {
            WorklogUpdateAdjustEstimate::Auto => Self::Auto,
            WorklogUpdateAdjustEstimate::Leave => Self::Leave,
            WorklogUpdateAdjustEstimate::New => Self::New,
        }
    }
}

pub(crate) async fn worklog_list_yaml(
    client: &AtlassianClient,
    key: &str,
    limit: u32,
) -> Result<String> {
    let result = client.get_worklogs(key, limit).await?;
    serde_norway::to_string(&result).context("Failed to serialize worklogs as YAML")
}

/// Parameters for the `jira_worklog_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorklogUpdateParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Worklog ID to update (from `jira_worklog_list`).
    pub worklog_id: String,
    /// New time spent (e.g., `1h 30m`, `2d`). Omit to leave unchanged.
    #[serde(default)]
    pub time_spent: Option<String>,
    /// New start time, in the forms `jira_worklog_add` takes: an ISO 8601 /
    /// RFC 3339 date-time, or one without an offset or a bare date in the
    /// user's Jira profile time zone. Omit to leave unchanged.
    #[serde(default)]
    pub started: Option<String>,
    /// New comment in JFM markdown, the form `jira_worklog_list` returns. Omit to
    /// leave unchanged; an empty string clears it.
    #[serde(default)]
    pub comment: Option<String>,
    /// How to change the issue's remaining estimate: `auto` (Jira's default)
    /// adjusts it by the change in time spent, `leave` keeps it, `new` sets it
    /// to `new_estimate`.
    #[serde(default)]
    pub adjust_estimate: Option<WorklogUpdateAdjustEstimate>,
    /// The remaining estimate to set (e.g., `2d`). Needs `adjust_estimate: new`.
    #[serde(default)]
    pub new_estimate: Option<String>,
    /// Whether Jira emails the issue's watchers (default `true`).
    #[serde(default = "default_notify_users")]
    pub notify_users: bool,
    /// The restriction to set; omit to keep the worklog's current one.
    #[serde(default)]
    pub visibility: Option<JiraVisibilityParam>,
    /// `true` removes the worklog's restriction, so everyone who can see the
    /// issue can see it. Not with `visibility`.
    #[serde(default)]
    pub clear_visibility: bool,
}

impl WorklogUpdateParams {
    /// The estimate, notification and visibility options, validated.
    fn write_options(&self) -> Result<WorklogWriteOptions> {
        Ok(WorklogWriteOptions {
            estimate: WorklogEstimate::from_parts(
                WorklogWrite::Update,
                self.adjust_estimate.map(Into::into),
                self.new_estimate.clone(),
                None,
            )?,
            notify_users: self.notify_users,
            visibility: visibility_change(
                "worklog",
                self.visibility.as_ref(),
                self.clear_visibility,
            )?,
        })
    }
}

/// Parameters for the `jira_worklog_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorklogDeleteParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Worklog ID to delete (from `jira_worklog_list`).
    pub worklog_id: String,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// How to change the issue's remaining estimate: `auto` (Jira's default)
    /// increases it by the time removed, `leave` keeps it, `new` sets it to
    /// `new_estimate`, `manual` increases it by `increase_by`.
    #[serde(default)]
    pub adjust_estimate: Option<WorklogAdjustEstimate>,
    /// The remaining estimate to set (e.g., `2d`). Needs `adjust_estimate: new`.
    #[serde(default)]
    pub new_estimate: Option<String>,
    /// How much to increase the remaining estimate by (e.g., `1h`). Needs
    /// `adjust_estimate: manual`.
    #[serde(default)]
    pub increase_by: Option<String>,
    /// Whether Jira emails the issue's watchers (default `true`).
    #[serde(default = "default_notify_users")]
    pub notify_users: bool,
    /// When true, read the worklog and return the would-be request (`outcome`
    /// naming it and what the options do, method, path) without deleting it
    /// (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

impl WorklogDeleteParams {
    /// The estimate and notification options, validated.
    fn write_options(&self) -> Result<WorklogWriteOptions> {
        Ok(WorklogWriteOptions {
            estimate: WorklogEstimate::from_parts(
                WorklogWrite::Delete,
                self.adjust_estimate.map(Into::into),
                self.new_estimate.clone(),
                self.increase_by.clone(),
            )?,
            notify_users: self.notify_users,
            visibility: None,
        })
    }
}

/// A JFM worklog comment as the ADF to send, refused when Jira would refuse
/// one of its marks.
fn worklog_comment_adf(comment: Option<&str>) -> Result<Option<ValidatedAdfDocument>> {
    let adf = comment.map(body_to_validated_adf).transpose()?;
    if let Some(adf) = &adf {
        check_marks(adf)?;
    }
    Ok(adf)
}

pub(crate) async fn worklog_add_yaml(
    client: &AtlassianClient,
    key: &str,
    time_spent: &str,
    started: Option<&str>,
    comment: Option<&str>,
    options: &WorklogWriteOptions,
) -> Result<String> {
    let comment = worklog_comment_adf(comment)?;
    let created = client
        .add_worklog(key, time_spent, started, comment.as_ref(), options)
        .await?;
    check_worklog_added(key, &created, options.visibility.as_ref(), Caller::Mcp)?;
    worklog_report_yaml(&created)
}

/// A worklog add's or update's answer: `status: ok` and the worklog as Jira
/// returned it, so the caller has its ID, time spent and restriction without
/// listing the issue's worklogs.
#[derive(Serialize)]
struct WorklogReport<'a> {
    /// Always `"ok"`, a stable marker for callers.
    status: &'static str,
    /// The worklog's fields, alongside `status`.
    #[serde(flatten)]
    worklog: &'a JiraWorklog,
}

/// Renders [`WorklogReport`] for `worklog`.
fn worklog_report_yaml(worklog: &JiraWorklog) -> Result<String> {
    serde_norway::to_string(&WorklogReport {
        status: "ok",
        worklog,
    })
    .context("Failed to serialize worklog as YAML")
}

pub(crate) async fn worklog_update_yaml(
    client: &AtlassianClient,
    key: &str,
    worklog_id: &str,
    time_spent: Option<&str>,
    started: Option<&str>,
    comment: Option<&str>,
    options: &WorklogWriteOptions,
) -> Result<String> {
    if time_spent.is_none()
        && started.is_none()
        && comment.is_none()
        && !options.changes_something_alone()
    {
        return Err(anyhow!(
            "Nothing to update: supply at least one of `time_spent`, `started`, `comment`, \
             `visibility`, `clear_visibility: true`, or `adjust_estimate: new`."
        ));
    }
    let comment = worklog_comment_adf(comment)?;
    let updated = client
        .update_worklog(
            key,
            worklog_id,
            time_spent,
            started,
            comment.as_ref(),
            options,
        )
        .await?;
    check_worklog_edited(key, &updated, options.visibility.as_ref(), Caller::Mcp)?;
    worklog_report_yaml(&updated)
}

pub(crate) async fn worklog_delete_yaml(
    client: &AtlassianClient,
    key: &str,
    worklog_id: &str,
    confirm: bool,
    options: &WorklogWriteOptions,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.worklog_delete_url(key, worklog_id, options)?;
        let target = client.worklog_delete_target(key, worklog_id).await?;
        return dry_run_delete_yaml(
            &with_worklog_effects(&target.name, options),
            client.path_of(&url),
        );
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to delete worklog {worklog_id} on {key}: pass `confirm: true` to authorise this irreversible operation."
        ));
    }
    client.delete_worklog(key, worklog_id, options).await?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Label tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_label_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LabelListParams {
    /// Only labels containing this text (any case).
    #[serde(default)]
    pub search: Option<String>,
    /// Maximum number of labels to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_pick` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PickParams {
    /// Partial text or issue key to match. Omit to see recent history
    /// suggestions.
    #[serde(default)]
    pub query: Option<String>,
    /// JQL expression restricting the Current Search section.
    #[serde(default)]
    pub current_jql: Option<String>,
    /// Issue key in context to exclude from suggestions.
    #[serde(default)]
    pub current_issue_key: Option<String>,
    /// Project key or numeric project ID to scope suggestions to.
    #[serde(default)]
    pub project: Option<String>,
    /// Whether to include sub-tasks (default `true`).
    #[serde(default)]
    pub show_sub_tasks: Option<bool>,
    /// Whether to include the parent when `current_issue_key` is a sub-task
    /// (default `true`).
    #[serde(default)]
    pub show_sub_task_parent: Option<bool>,
}

/// Lists site labels as YAML.
pub(crate) async fn label_list_yaml(
    client: &AtlassianClient,
    search: Option<&str>,
    limit: u32,
) -> Result<String> {
    let result = client.list_labels(search, limit).await?;
    serde_norway::to_string(&result).context("Failed to serialize site labels as YAML")
}

/// Suggests issues via the JIRA Cloud issue picker as YAML.
pub(crate) async fn pick_yaml(client: &AtlassianClient, params: &PickParams) -> Result<String> {
    let options = IssuePickerOptions {
        query: params.query.clone(),
        current_jql: params.current_jql.clone(),
        current_issue_key: params.current_issue_key.clone(),
        project: params.project.clone(),
        show_sub_tasks: params.show_sub_tasks,
        show_sub_task_parent: params.show_sub_task_parent,
    };
    let result = client.pick_issues(&options).await?;
    serde_norway::to_string(&result).context("Failed to serialize issue picker results as YAML")
}

/// Parameters for the `jira_label_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LabelMutateParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Labels to add. JIRA labels cannot contain spaces.
    pub labels: Vec<String>,
}

/// Parameters for the `jira_label_remove` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LabelRemoveParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Labels to remove. JIRA labels cannot contain spaces.
    pub labels: Vec<String>,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the issue's labels and return the would-be request
    /// (`outcome`, method, path, body), or say there is nothing to remove,
    /// without changing the issue (and without requiring `confirm`). Defaults
    /// to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// A label tool's answer: `status: ok` and what the tool did.
#[derive(Serialize)]
struct LabelReport<T> {
    /// Always `"ok"`, a stable marker for callers.
    status: &'static str,
    /// What changed.
    #[serde(flatten)]
    result: T,
}

/// Adds labels and reports `added` and `already_present`.
pub(crate) async fn label_add_yaml(
    client: &AtlassianClient,
    key: &str,
    labels: &[String],
) -> Result<String> {
    let result = add_issue_labels(client, key, labels).await?;
    serde_norway::to_string(&LabelReport {
        status: "ok",
        result,
    })
    .context("Failed to serialize label result as YAML")
}

/// The dry run of [`label_remove_yaml`].
async fn label_remove_preview(
    client: &AtlassianClient,
    key: &str,
    labels: &[String],
) -> Result<String> {
    path_segment("issue key", key)?;
    let plan = plan_label_removal(client, key, labels).await?;
    if plan.removed.is_empty() {
        return dry_run_no_change_yaml(format!(
            "No labels would be removed from {key}: it does not have {}.",
            plan.not_present.join(", ")
        ));
    }
    let request = client.issue_labels_request(&plan.key, &[], &plan.requested())?;
    let not_on = plan
        .not_present_line()
        .map(|line| format!(" {line}"))
        .unwrap_or_default();
    dry_run_outcome_yaml(
        format!("{} would be removed.{not_on}", capitalised(&plan.what())),
        request.method,
        client.path_of(&request.url),
        request.body,
    )
}

/// Removes labels and reports `removed` and `not_present`. A dry run needs no
/// `confirm`: it reads the issue's labels and previews the update, or says that
/// none of them is on the issue, so nothing would be sent.
pub(crate) async fn label_remove_yaml(
    client: &AtlassianClient,
    key: &str,
    labels: &[String],
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if requested_labels(labels).is_empty() {
        return Err(anyhow!("No labels supplied."));
    }
    if dry_run {
        return label_remove_preview(client, key, labels).await;
    }
    if !confirm {
        return Err(anyhow!(
            "Refusing to remove labels from {key}: pass `confirm: true` to authorise this destructive operation."
        ));
    }
    let result = plan_label_removal(client, key, labels).await?;
    remove_planned_labels(client, &result).await?;
    serde_norway::to_string(&LabelReport {
        status: "ok",
        result,
    })
    .context("Failed to serialize label result as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Field tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_field_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldListParams {
    /// Filter to fields whose name contains this substring (case-insensitive).
    #[serde(default)]
    pub search: Option<String>,
}

/// Parameters for the `jira_field_options` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldOptionsParams {
    /// Field ID (e.g., `customfield_10001`).
    pub field_id: String,
    /// Optional context ID. When omitted, the field's only context is used; a
    /// field with several contexts is an error listing them.
    #[serde(default)]
    pub context_id: Option<String>,
}

pub(crate) async fn field_list_yaml(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    search: Option<&str>,
) -> Result<String> {
    let cached = cache.fields(client).await?;
    let view: Vec<_> = match search {
        Some(needle) => {
            let needle_lower = needle.to_lowercase();
            cached
                .iter()
                .filter(|f| f.name.to_lowercase().contains(&needle_lower))
                .cloned()
                .collect()
        }
        None => cached.iter().cloned().collect(),
    };
    serde_norway::to_string(&view).context("Failed to serialize fields as YAML")
}

pub(crate) async fn field_options_yaml(
    client: &AtlassianClient,
    field_id: &str,
    context_id: Option<&str>,
) -> Result<String> {
    let options = client.get_field_options(field_id, context_id).await?;
    serde_norway::to_string(&options).context("Failed to serialize field options as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Project tools
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_project_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectListParams {
    /// Filter by key or name: projects whose key or name contains this text,
    /// in any case. A blank value filters nothing.
    #[serde(default)]
    pub query: Option<String>,
    /// Maximum number of projects to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_project_create_meta` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectCreateMetaParams {
    /// Project key (e.g., `PROJ`).
    pub project: String,
    /// Issue type name (e.g., `Task`, `Bug`).
    pub issue_type: String,
}

/// Parameters for the `jira_project_read`, `jira_project_issue_types` and
/// `jira_project_statuses` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectKeyParams {
    /// Project key (e.g., `PROJ`).
    pub project: String,
}

/// Parameters for the `jira_priority_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PriorityListParams {
    /// Only the priorities of this project (e.g., `PROJ`). All priorities when omitted.
    /// On Server and Data Center this needs Data Center 9 or later.
    #[serde(default)]
    pub project: Option<String>,
}

/// Parameters for the `jira_resolution_list` tool (it takes none).
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ResolutionListParams {}

pub(crate) async fn project_read_yaml(client: &AtlassianClient, project: &str) -> Result<String> {
    let details = client.get_project(project).await?;
    serde_norway::to_string(&details).context("Failed to serialize project as YAML")
}

pub(crate) async fn project_issue_types_yaml(
    client: &AtlassianClient,
    project: &str,
) -> Result<String> {
    let types = client.get_project_issue_types(project).await?;
    serde_norway::to_string(&types).context("Failed to serialize issue types as YAML")
}

pub(crate) async fn project_statuses_yaml(
    client: &AtlassianClient,
    project: &str,
) -> Result<String> {
    let statuses = client.get_project_statuses(project).await?;
    serde_norway::to_string(&statuses).context("Failed to serialize statuses as YAML")
}

pub(crate) async fn priority_list_yaml(
    client: &AtlassianClient,
    project: Option<&str>,
) -> Result<String> {
    let priorities = client.get_priorities(project).await?;
    serde_norway::to_string(&priorities).context("Failed to serialize priorities as YAML")
}

pub(crate) async fn resolution_list_yaml(client: &AtlassianClient) -> Result<String> {
    let resolutions = client.get_resolutions().await?;
    serde_norway::to_string(&resolutions).context("Failed to serialize resolutions as YAML")
}

/// Lists projects as `jira project list` does.
///
/// A `query` goes to [`AtlassianClient::search_projects`], so that Jira Cloud
/// decides what matches it; a call without one is served from the cached
/// catalogue (ADR-0004).
pub(crate) async fn project_list_yaml(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    query: Option<&str>,
    limit: u32,
) -> Result<String> {
    if let Some(query) = text_filter(query) {
        let view = client.search_projects(Some(query), limit).await?;
        return serde_norway::to_string(&view).context("Failed to serialize projects as YAML");
    }
    let cached = cache.projects(client).await?;
    let effective_limit = if limit == 0 {
        usize::MAX
    } else {
        limit as usize
    };
    let total = u32::try_from(cached.projects.len()).unwrap_or(u32::MAX);
    let has_more = cached.projects.len() > effective_limit;
    let projects: Vec<JiraProject> = cached
        .projects
        .iter()
        .take(effective_limit)
        .cloned()
        .collect();
    let view = crate::atlassian::jira_types::JiraProjectList {
        projects,
        total,
        has_more,
    };
    serde_norway::to_string(&view).context("Failed to serialize projects as YAML")
}

pub(crate) async fn project_create_meta_yaml(
    client: &AtlassianClient,
    project: &str,
    issue_type: &str,
) -> Result<String> {
    let meta = client.get_project_create_meta(project, issue_type).await?;
    serde_norway::to_string(&meta).context("Failed to serialize create metadata as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Changelog tool
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_changelog` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ChangelogParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Maximum number of entries to return, the newest kept. `0` means
    /// unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_changelog_many` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ChangelogManyParams {
    /// JIRA issue keys or IDs (e.g. `["PROJ-1", "PROJ-2"]`). Repeats are read
    /// once.
    pub keys: Vec<String>,
    /// Maximum number of entries per issue, the newest kept. `0` means
    /// unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// The changelogs of several issues as YAML: `{key, entries}` per issue read
/// and `{key, error}` per key that could not be, in the order asked, as
/// `jiraiya jira changelog -o yaml` gives them. An error that is not about
/// one issue fails the whole call.
pub(crate) async fn changelog_many_yaml(
    client: &AtlassianClient,
    keys: &[String],
    limit: u32,
) -> Result<String> {
    let keys = dedupe_keys(keys);
    if keys.is_empty() {
        anyhow::bail!("Give at least one issue key in `keys`");
    }
    let collected = collect_changelogs(client, &keys, limit).await;
    if let Some(stopped) = collected.stopped {
        return Err(stopped);
    }
    serde_norway::to_string(&collected.changelogs).context("Failed to serialize changelogs as YAML")
}

pub(crate) async fn changelog_yaml(
    client: &AtlassianClient,
    key: &str,
    limit: u32,
) -> Result<String> {
    let entries = client.get_changelog(key, limit).await?;
    serde_norway::to_string(&entries).context("Failed to serialize changelog as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Delete tool (destructive)
// ─────────────────────────────────────────────────────────────────────────

/// Parameters for the `jira_delete` tool.
///
/// `confirm` must be `true` for the deletion to proceed. This is the
/// MCP-side guard for an irreversible operation; the assistant must
/// explicitly opt in.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeleteParams {
    /// JIRA issue key to delete (e.g., `PROJ-123`).
    pub key: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Deletes the issue's sub-tasks with it. Jira refuses to delete an issue
    /// that has sub-tasks without this. Default `false`.
    #[serde(default)]
    pub delete_subtasks: bool,
    /// When true, read the issue and its sub-tasks and return the would-be
    /// request (`outcome` naming them, method, path), or fail as the delete
    /// would for sub-tasks without `delete_subtasks`, without deleting
    /// anything (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// The refusal returned when `confirm` is not `true`.
///
/// When the caller asked for the sub-tasks to be deleted too and credentials
/// are configured (`client`), the issue is read so the refusal names the
/// sub-tasks that would be deleted with it. Otherwise, or when the read fails,
/// the refusal needs no API access, so an exploratory call stays offline.
pub(crate) async fn delete_refusal(
    client: Option<&AtlassianClient>,
    key: &str,
    delete_subtasks: bool,
) -> anyhow::Error {
    let plain = format!(
        "Refusing to delete {key}: pass `confirm: true` to authorise this irreversible operation."
    );
    let issue = match client {
        Some(client) if delete_subtasks => client.get_issue_subtasks(key).await.ok(),
        _ => None,
    };
    match issue {
        Some(issue) if !issue.subtasks.is_empty() => anyhow!(
            "{plain} Its {} would be deleted with it: {}.",
            issue.subtask_count(),
            issue.subtask_list()
        ),
        _ => anyhow!(plain),
    }
}

/// The dry run of [`delete_yaml`]: the issue, and any sub-tasks that would go
/// with it, as read.
async fn delete_preview(
    client: &AtlassianClient,
    key: &str,
    delete_subtasks: bool,
) -> Result<String> {
    let url = client.issue_delete_url(key, delete_subtasks)?;
    let issue = client
        .issue_delete_target(key, delete_subtasks, "`delete_subtasks: true`")
        .await?;
    let with = issue
        .subtasks
        .map(|subtasks| format!(", and with it its {}: {}", subtasks.count, subtasks.list))
        .unwrap_or_default();
    dry_run_outcome_yaml(
        format!("{} would be deleted{with}.", issue.name),
        "DELETE",
        client.path_of(&url),
        None,
    )
}

pub(crate) async fn delete_yaml(
    client: &AtlassianClient,
    key: &str,
    confirm: bool,
    delete_subtasks: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        return delete_preview(client, key, delete_subtasks).await;
    }
    if !confirm {
        return Err(delete_refusal(Some(client), key, delete_subtasks).await);
    }
    client
        .delete_issue(key, delete_subtasks)
        .await
        .map_err(|e| {
            if delete_subtasks {
                e
            } else {
                with_subtask_delete_hint(e, key, "`delete_subtasks: true`")
            }
        })?;
    serde_norway::to_string(&STATUS_OK).context("Failed to serialize status as YAML")
}

// ─────────────────────────────────────────────────────────────────────────
// Defaults
// ─────────────────────────────────────────────────────────────────────────

const fn default_limit_50() -> u32 {
    50
}

// ─────────────────────────────────────────────────────────────────────────
// Tool router
// ─────────────────────────────────────────────────────────────────────────

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_tool_router` fn.
#[tool_router(router = jira_tool_router, vis = "pub")]
impl JiraiyaServer {
    // ── attachments ────────────────────────────────────────────────

    /// Tool: list the attachments on an issue without downloading them.
    #[tool(
        description = "List the attachments on a JIRA issue without downloading them. Returns \
                       YAML metadata (id, filename, mime_type, size, content_url) for each; the \
                       `id` is what `jira_attachment_delete` takes. Mirrors `jiraiya jira \
                       attachment list`.",
        annotations(
            title = "List Jira attachments",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_attachment_list(
        &self,
        Parameters(params): Parameters<AttachmentListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            attachment_list_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: download all attachments on an issue (optionally filtered by
    /// filename substring) to disk and return YAML metadata describing the
    /// downloaded files.
    #[tool(
        description = "Download attachments on a JIRA issue to disk. Returns YAML metadata \
                       (id, filename, mime_type, size, on-disk path) for each downloaded file. \
                       A leading `~` in `output_dir` names the home directory and a relative \
                       path resolves against the server's working directory. If `output_dir` is \
                       omitted, files are written to a fresh temp directory. The result gives \
                       the absolute `output_dir`, so the assistant can then read the files via \
                       the filesystem tool. Fails without downloading if a file is already there, \
                       unless `overwrite` is true. Mirrors `jiraiya jira attachment download`.",
        annotations(
            title = "Download Jira attachments",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_attachment_download(
        &self,
        Parameters(params): Parameters<AttachmentDownloadParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let dir = resolve_output_dir(params.output_dir.as_deref())?;
            attachment_download_yaml(
                &client,
                &params.key,
                &dir,
                params.filter.as_deref(),
                params.overwrite.unwrap_or(false),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: download only image attachments on an issue and return YAML
    /// metadata describing the files.
    #[tool(
        description = "Download image attachments (PNG, JPEG, GIF, SVG, WebP) on a JIRA issue \
                       to disk. Returns YAML metadata for each downloaded image. `output_dir` \
                       resolves as for `jira_attachment_download`; if it is omitted, files are \
                       written to a fresh temp directory. \
                       Fails without downloading if a file is already there, unless `overwrite` \
                       is true. Mirrors `jiraiya jira attachment images`.",
        annotations(
            title = "Download Jira image attachments",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_attachment_images(
        &self,
        Parameters(params): Parameters<AttachmentImagesParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let dir = resolve_output_dir(params.output_dir.as_deref())?;
            let overwrite = params.overwrite.unwrap_or(false);
            attachment_images_yaml(&client, &params.key, &dir, overwrite).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: upload one or more local files as attachments to an issue.
    #[tool(
        description = "Upload one or more local files as attachments to a JIRA issue. Provide \
                       `file_paths` as paths on the MCP server's filesystem: a leading `~` names \
                       the home directory and a relative path resolves against the server's \
                       working directory. Each is streamed from disk and rides a single \
                       multipart request. Returns YAML \
                       metadata (id, filename, mime_type, size, content_url) for each created \
                       attachment, with its `media_id`, `collection` (empty for Jira) and `jfm`, \
                       the JFM image that embeds it (e.g. \
                       `![shot.png](){type=file id=<media_id> collection=}`), to paste into a \
                       comment or description. When the media ID cannot be read they are null \
                       and a warning says so; the upload still succeeded, and \
                       `![alt](attachment:<id>)` embeds it in `jira_comment`, \
                       `jira_comment_edit` or `jira_write`. Mirrors `jiraiya jira attachment \
                       upload`.",
        annotations(
            title = "Upload Jira attachments",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_attachment_upload(
        &self,
        Parameters(params): Parameters<AttachmentUploadParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            attachment_upload_yaml(&client, &params.key, &params.file_paths).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: delete a JIRA attachment by ID. **Irreversible** — caller must
    /// pass `confirm: true`.
    #[tool(
        description = "Delete a JIRA attachment by ID. **DESTRUCTIVE AND IRREVERSIBLE** (JIRA \
                       has no trash). You must explicitly pass `confirm: true` for the deletion \
                       to proceed; otherwise the tool returns an error without contacting the \
                       API. Returns YAML `{status: ok}` on success. Set `dry_run: true` (no \
                       `confirm` needed) to read the attachment and preview the request \
                       (`outcome` naming it, method, path) without deleting it; one that does \
                       not exist fails the dry run. Mirrors `jiraiya \
                       jira attachment delete --force` (and `--dry-run`).",
        annotations(
            title = "Delete Jira attachment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_attachment_delete(
        &self,
        Parameters(params): Parameters<AttachmentDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        // Reject before loading credentials so a missing-config environment can
        // still see the destructive guard.
        if !params.confirm && !params.dry_run {
            return Err(tool_error(anyhow!(
                "Refusing to delete attachment {}: pass `confirm: true` to authorise this irreversible operation.",
                params.attachment_id
            )));
        }
        let yaml = (async {
            let (client, _) = create_client()?;
            attachment_delete_yaml(
                &client,
                &params.attachment_id,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── boards ─────────────────────────────────────────────────────

    /// Tool: list agile boards.
    #[tool(
        description = "List JIRA agile boards, optionally only those relevant to a project (key \
                       or ID; Jira's `projectKeyOrId`, which includes boards located elsewhere \
                       whose filter covers the project; an unknown project is an error), \
                       of a board type (`scrum`, `kanban`, `simple`, or a comma-separated list) \
                       and/or whose name contains `name`. \
                       Returns YAML: `boards`, `total` \
                       (how many boards match) and `has_more` (the limit cut the list). Mirrors \
                       `jiraiya jira board list`.",
        annotations(
            title = "List Jira boards",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_list(
        &self,
        Parameters(params): Parameters<BoardListParams>,
    ) -> Result<CallToolResult, McpError> {
        let cache = self.catalogue_cache.clone();
        let yaml = (async {
            let (client, _) = create_client()?;
            board_list_yaml(
                &client,
                &cache,
                params.project.as_deref(),
                params.board_type.as_deref(),
                params.name.as_deref(),
                params.limit,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list issues on an agile board.
    #[tool(
        description = "List issues on a JIRA agile board (every issue on the board, across its \
                       backlog and all its sprints). Accepts an optional JQL filter, and `fields` \
                       (IDs or names, e.g. `[\"duedate\", \"Story Points\"]`) to add to each \
                       issue under `custom_fields`. Returns YAML. \
                       To scope to a single sprint's issues instead, use `jira_sprint_issues`. \
                       Mirrors `jiraiya jira board issues`.",
        annotations(
            title = "List Jira board issues",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_issues(
        &self,
        Parameters(params): Parameters<BoardIssuesParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            board_issues_yaml(
                &client,
                params.board_id,
                params.jql.as_deref(),
                params.limit,
                params.fields.as_deref().unwrap_or_default(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list a board's backlog.
    #[tool(
        description = "List a JIRA Software board's backlog in rank order: the incomplete \
                       issues not in an active or future sprint. Accepts an optional JQL filter \
                       (an ORDER BY replaces the rank order). Returns YAML. Mirrors `jiraiya \
                       jira board backlog`.",
        annotations(
            title = "List Jira board backlog",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_backlog(
        &self,
        Parameters(params): Parameters<BoardBacklogParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            board_backlog_yaml(
                &client,
                params.board_id,
                params.jql.as_deref(),
                params.limit,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read a board's configuration.
    #[tool(
        description = "Read a JIRA agile board's configuration: its name, type and location, \
                       its columns (with the statuses mapped to each, by ID with their name and \
                       category, and any min/max), saved filter ID, kanban sub-query, \
                       estimation field and rank field. A status Jira's status list does not \
                       name has its ID alone. Returns YAML. Mirrors `jiraiya jira board config`.",
        annotations(
            title = "Show Jira board configuration",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_config(
        &self,
        Parameters(params): Parameters<BoardConfigParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            board_config_yaml(&client, params.board_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list the epics on a board.
    #[tool(
        description = "List the epics on a JIRA agile board: each epic's `id`, `key`, `name` \
                       (absent for a team-managed project's epics, whose title is the \
                       `summary`), `summary`, `color` and `done`. `done: true` or `false` keeps \
                       only the epics that are or are not done. Returns YAML: `epics`, `total` \
                       and `has_more` (the limit cut the list). Mirrors `jiraiya jira board \
                       epics`.",
        annotations(
            title = "List Jira board epics",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_epics(
        &self,
        Parameters(params): Parameters<BoardEpicsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            board_epics_yaml(&client, params.board_id, params.done, params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: move issues from a board's backlog onto the board.
    #[tool(
        description = "Move issues from a JIRA board's backlog onto the board (for a kanban \
                       board with a backlog, into its first column), optionally ranked `before` \
                       or `after` another issue. Sends at most 50 issues per request. Returns \
                       YAML `{succeeded, failed, issues: [{issue, ok, errors}]}`; check `failed`, \
                       since Jira can move some issues and not others. Mirrors `jiraiya jira \
                       board add`.",
        annotations(
            title = "Move Jira issues onto board",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_add(
        &self,
        Parameters(params): Parameters<BoardAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            board_add_yaml(
                &client,
                params.board_id,
                &params.issue_keys,
                params.before,
                params.after,
            )
            .await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(false, yaml))
    }

    // ── backlog and rank ───────────────────────────────────────────

    /// Tool: move issues to the backlog.
    #[tool(
        description = "Move JIRA issues to the backlog. Without `board_id` the issues leave \
                       their active and future sprints; with it they move to that board's \
                       backlog and can be ranked `before` or `after` another issue. Sends at \
                       most 50 issues per request. Returns YAML `{succeeded, failed, issues: \
                       [{issue, ok, errors}]}`; check `failed`. Mirrors `jiraiya jira backlog \
                       add`.",
        annotations(
            title = "Move Jira issues to backlog",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_backlog_add(
        &self,
        Parameters(params): Parameters<BacklogAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            backlog_add_yaml(
                &client,
                &params.issue_keys,
                params.board_id,
                params.before,
                params.after,
            )
            .await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: rank issues.
    #[tool(
        description = "Rank JIRA issues immediately `before` or `after` another issue (give \
                       exactly one), keeping the order of `issue_keys`. Sends at most 50 issues \
                       per request. Returns YAML `{succeeded, failed, issues: [{issue, ok, \
                       errors}]}`; check `failed`, since Jira can rank some issues and not \
                       others. Mirrors `jiraiya jira rank`.",
        annotations(
            title = "Rank Jira issues",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_rank(
        &self,
        Parameters(params): Parameters<IssueRankParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            issue_rank_yaml(&client, &params.issue_keys, params.before, params.after).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(false, yaml))
    }

    // ── sprints ────────────────────────────────────────────────────

    /// Tool: read one sprint.
    #[tool(
        description = "Read one JIRA sprint by ID: name, state, dates and goal. Returns YAML. \
                       Mirrors `jiraiya jira sprint read`.",
        annotations(
            title = "Read Jira sprint",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_read(
        &self,
        Parameters(params): Parameters<SprintReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let sprint_id =
                chosen_sprint(&client, params.sprint_id, params.board_id, params.position).await?;
            sprint_read_yaml(&client, sprint_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list sprints on a board.
    #[tool(
        description = "List sprints on an agile board, optionally filtered by state \
                       (`active`, `future`, `closed`, or a comma-separated list). Returns YAML: `sprints`, `total` (how \
                       many sprints match: Jira's count, or the number returned if Jira \
                       gives none) and `has_more` (the limit cut the list). Mirrors `jiraiya jira sprint list`.",
        annotations(
            title = "List Jira sprints",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_list(
        &self,
        Parameters(params): Parameters<SprintListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_list_yaml(
                &client,
                params.board_id,
                params.state.as_deref(),
                params.limit,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list issues in a sprint.
    #[tool(
        description = "List issues in one JIRA sprint (get sprint IDs from `jira_sprint_list`). \
                       Accepts an optional JQL filter, and `fields` (IDs or names, e.g. \
                       `[\"duedate\", \"Story Points\"]`) to add to each issue under \
                       `custom_fields`. Returns YAML. For every issue on a board \
                       regardless of sprint, use `jira_board_issues` instead. \
                       Mirrors `jiraiya jira sprint issues`.",
        annotations(
            title = "List Jira sprint issues",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_issues(
        &self,
        Parameters(params): Parameters<SprintIssuesParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let sprint_id =
                chosen_sprint(&client, params.sprint_id, params.board_id, params.position).await?;
            sprint_issues_yaml(
                &client,
                sprint_id,
                params.jql.as_deref(),
                params.limit,
                params.fields.as_deref().unwrap_or_default(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: add issues to a sprint.
    #[tool(
        description = "Add one or more issues to a JIRA sprint by issue key. Sends at most 50 \
                       issues per request. Returns YAML `{succeeded, failed, issues: [{issue, ok, \
                       errors}]}`; check `failed`, since Jira can add some issues and not others. \
                       Mirrors `jiraiya jira sprint add`.",
        annotations(
            title = "Add issues to Jira sprint",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_add(
        &self,
        Parameters(params): Parameters<SprintAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_add_yaml(&client, params.sprint_id, &params.issue_keys).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: create a sprint.
    #[tool(
        description = "Create a new sprint on a JIRA agile board. Returns YAML for the created \
                       sprint. Mirrors `jiraiya jira sprint create`.",
        annotations(
            title = "Create Jira sprint",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_create(
        &self,
        Parameters(params): Parameters<SprintCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_create_yaml(
                &client,
                params.board_id,
                &params.name,
                params.start_date.as_deref(),
                params.end_date.as_deref(),
                params.goal.as_deref(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(opening_record_result(false, 1, yaml))
    }

    /// Tool: update sprint metadata or state.
    #[tool(
        description = "Update sprint name, state (`future`/`active`/`closed`), dates, or goal. \
                       Only the supplied fields change; at least one is required. Jira changes \
                       only the name and goal of a closed sprint, so a state or date change to a \
                       closed sprint is refused without sending anything. To close a sprint \
                       and move its open issues on, use `jira_sprint_close`. Returns YAML \
                       `{status: ok}`. Mirrors `jiraiya jira sprint update`.",
        annotations(
            title = "Update Jira sprint",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_update(
        &self,
        Parameters(params): Parameters<SprintUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_update_yaml(
                &client,
                params.sprint_id,
                params.name.as_deref(),
                params.state.as_deref(),
                params.start_date.as_deref(),
                params.end_date.as_deref(),
                params.goal.as_deref(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: delete a sprint.
    #[tool(
        description = "Delete a JIRA sprint (by `sprint_id`). Irreversible: pass `confirm: true` \
                       to authorise — without it the tool refuses and makes no API call. Returns \
                       YAML `{status: ok}`. Set `dry_run: true` (no `confirm` needed) to read \
                       the sprint and preview the request (`outcome` naming it, method, path) \
                       without deleting it; one that does not exist fails the dry run. Mirrors \
                       `jiraiya jira sprint delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira sprint",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_delete(
        &self,
        Parameters(params): Parameters<SprintDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_delete_yaml(&client, params.sprint_id, params.confirm, params.dry_run).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: close a sprint and move its open issues on.
    #[tool(
        description = "Close an active JIRA sprint and move its open issues on: to the board's \
                       next sprint (its first future sprint; the default), to the sprint ID in \
                       `move_to`, or with `move_to: backlog` leave them in the backlog. An issue \
                       is open when its status is not in the board's last column; sub-tasks go \
                       where their parents go. Irreversible: pass `confirm: true`, and use \
                       `dry_run: true` (no `confirm` needed) first to see the destination and \
                       which issues would move. The sprint is closed first, then the issues are \
                       added at most 50 per request; if that fails, the error says how to move \
                       them. Returns YAML with `open_issues`, `moved` and `not_moved`; check \
                       `not_moved`, and `move_them_with` says how to add those. Mirrors \
                       `jiraiya jira sprint close`.",
        annotations(
            title = "Close Jira sprint",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_close(
        &self,
        Parameters(params): Parameters<SprintCloseParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_close_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: swap two sprints.
    #[tool(
        description = "Swap the places of two JIRA sprints in the backlog order (`sprint_id` and \
                       `with_sprint_id`); each keeps its name, dates and issues. A closed sprint \
                       is refused. Swapping again puts them back. Returns YAML with the two \
                       sprints. Mirrors `jiraiya jira sprint swap`.",
        annotations(
            title = "Swap Jira sprints",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_swap(
        &self,
        Parameters(params): Parameters<SprintSwapParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_swap_yaml(&client, params.sprint_id, params.with_sprint_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    // ── project versions ───────────────────────────────────────────

    /// Tool: list project versions.
    #[tool(
        description = "List versions for a JIRA project, optionally filtered by `released` \
                       and `archived` flags. Returns YAML. Mirrors `jiraiya jira \
                       version list`.",
        annotations(
            title = "List Jira versions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_list(
        &self,
        Parameters(params): Parameters<VersionListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_list_yaml(&client, &params.project, params.released, params.archived).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a project version.
    #[tool(
        description = "Create a new version in a JIRA project. Dates must be `YYYY-MM-DD` and \
                       are validated client-side. Returns YAML for the created version. \
                       Mirrors `jiraiya jira version create`.",
        annotations(
            title = "Create Jira version",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_create(
        &self,
        Parameters(params): Parameters<VersionCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_create_yaml(
                &client,
                &params.project,
                &params.name,
                params.description.as_deref(),
                params.release_date.as_deref(),
                params.start_date.as_deref(),
                params.released,
                params.archived,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(opening_record_result(false, 1, yaml))
    }

    /// Tool: mark a project version as released.
    #[tool(
        description = "Mark a JIRA project version as released (by `version_id` from \
                       `jira_version_list`, e.g. `10000`). Optional `release_date` (`YYYY-MM-DD`, \
                       validated client-side). Counts the version's unresolved issues first: \
                       `move_unfixed_issues_to` (e.g. `10001`) moves them to another version and \
                       reports `moved_unresolved_issues` and `moved_to`, `require_resolved: true` \
                       refuses the release while any remain, and without either the reply \
                       `{status: ok, unresolved_issues, warning}` names any left. Set \
                       `dry_run: true` to read the version and preview the `PUT` request without \
                       releasing. Mirrors `jiraiya jira version release` (and `--dry-run`).",
        annotations(
            title = "Release Jira version",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_release(
        &self,
        Parameters(params): Parameters<VersionReleaseParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_release_yaml(
                &client,
                &params.version_id,
                params.release_date.as_deref(),
                params.require_resolved,
                params.move_unfixed_issues_to.as_deref(),
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: archive a project version.
    #[tool(
        description = "Archive a JIRA project version (by `version_id` from `jira_version_list`). \
                       Returns YAML `{status: ok}`. Mirrors `jiraiya jira version \
                       archive`.",
        annotations(
            title = "Archive Jira version",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_archive(
        &self,
        Parameters(params): Parameters<VersionArchiveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_archive_yaml(&client, &params.version_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: rename a project version.
    #[tool(
        description = "Rename a JIRA project version (by `version_id` from `jira_version_list`), \
                       optionally updating its `description`. Returns YAML `{status: ok}`. \
                       Mirrors `jiraiya jira version rename`.",
        annotations(
            title = "Rename Jira version",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_rename(
        &self,
        Parameters(params): Parameters<VersionRenameParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_rename_yaml(
                &client,
                &params.version_id,
                &params.name,
                params.description.as_deref(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: show one project version with its issue counts.
    #[tool(
        description = "Get one JIRA project version (by `version_id` from `jira_version_list`) \
                       with its `issue_counts`: `fixed` (Fix versions), `affected` (Affects \
                       versions), `in_custom_fields` with a per-field `custom_fields` list, \
                       `issues` and `unresolved`. Check them before releasing or deleting a \
                       version. Returns YAML. Mirrors `jiraiya jira version show`.",
        annotations(
            title = "Get Jira version",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_get(
        &self,
        Parameters(params): Parameters<VersionGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_get_yaml(&client, &params.version_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list related work linked to a JIRA Cloud project version.
    #[tool(
        description = "List related work items (links, documentation, designs, issues) attached \
                       to a JIRA Cloud project version (by `version_id` from `jira_version_list`). \
                       Returns YAML (`version_id`, `items`, `total`). Jira Cloud only. Mirrors \
                       `jiraiya jira version related-work`.",
        annotations(
            title = "List Jira version related work",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_related_work(
        &self,
        Parameters(params): Parameters<VersionRelatedWorkParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_related_work_yaml(&client, &params.version_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: generate JFM release notes from a JIRA Cloud project version.
    #[tool(
        description = "Generate JFM release notes from a JIRA Cloud project version's issues \
                       (`fixVersion = version_id`) and related work links. Group issues by \
                       `group_by` (`type` default, `status`, `priority` or `none`), filter with \
                       `resolved_only: true`, skip related work with `include_related_work: false`, \
                       and cap issue count with `limit` (`0` for all). Returns frontmatter-free \
                       JFM markdown by default (ready to pass as `body` to `confluence_create`), \
                       or structured YAML with `format: \"yaml\"`. Jira Cloud only. Mirrors \
                       `jiraiya jira version release-notes`.",
        annotations(
            title = "Generate Jira version release notes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_release_notes(
        &self,
        Parameters(params): Parameters<VersionReleaseNotesParams>,
    ) -> Result<CallToolResult, McpError> {
        let (options, as_yaml) = parse_release_notes_request(&params).map_err(tool_error)?;
        let text = (async {
            let (client, _) = create_client()?;
            version_release_notes_text(&client, &params.version_id, options, as_yaml).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(text))
    }

    /// Tool: edit a project version's name, description or dates.
    #[tool(
        description = "Change a JIRA project version's `name`, `description`, `start_date` or \
                       `release_date` (dates `YYYY-MM-DD`, validated client-side), or remove a \
                       date with `clear_start_date` or `clear_release_date`; fields not given \
                       keep their value, and at least one change is required. Returns YAML \
                       `{status: ok}`. Mirrors `jiraiya jira version edit`.",
        annotations(
            title = "Edit Jira version",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_edit(
        &self,
        Parameters(params): Parameters<VersionEditParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_edit_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: mark a released project version as unreleased.
    #[tool(
        description = "Mark a released JIRA project version as unreleased (by `version_id` \
                       from `jira_version_list`). Returns YAML `{status: ok}`. Mirrors \
                       `jiraiya jira version unrelease`.",
        annotations(
            title = "Unrelease Jira version",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_unrelease(
        &self,
        Parameters(params): Parameters<VersionUnreleaseParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_unrelease_yaml(&client, &params.version_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: restore an archived project version.
    #[tool(
        description = "Restore an archived JIRA project version (by `version_id` from \
                       `jira_version_list`). Returns YAML `{status: ok}`. Mirrors `jiraiya \
                       jira version unarchive`.",
        annotations(
            title = "Unarchive Jira version",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_unarchive(
        &self,
        Parameters(params): Parameters<VersionUnarchiveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_unarchive_yaml(&client, &params.version_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: merge a project version into another version.
    #[tool(
        description = "Merge a JIRA project version into another version (e.g. `version_id: \
                       \"10000\"` into `move_issues_to: \"10001\"`, both from `jira_version_list`). \
                       Jira completes the merge by permanently deleting `version_id` and replacing \
                       it in `fixVersion` with `move_issues_to`; `affectedVersion` references are \
                       cleared (prefer `jira_version_delete` when you also need to reassign \
                       `affectedVersion` or version-picker custom fields). Irreversible: pass \
                       `confirm: true` to authorise — without it the tool refuses and makes no API \
                       call. Returns YAML `{status: ok}`. Set `dry_run: true` (no `confirm` needed) \
                       to validate the IDs, read both versions and preview the `PUT` request \
                       (`outcome` naming both versions, `method`, `path`) without merging; a \
                       missing version fails the dry run. Mirrors `jiraiya jira version merge` \
                       (and `--dry-run`).",
        annotations(
            title = "Merge Jira versions",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_merge(
        &self,
        Parameters(params): Parameters<VersionMergeParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            check_version_merge_confirm(&params.version_id, params.confirm, params.dry_run)?;
            let (client, _) = create_client()?;
            version_merge_yaml(
                &client,
                &params.version_id,
                &params.move_issues_to,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: delete a project version.
    #[tool(
        description = "Delete a JIRA project version (by `version_id` from `jira_version_list`). \
                       Optionally reassign affected issues first via `move_fix_issues_to` / \
                       `move_affected_issues_to` (target version ids), and version-picker \
                       custom fields via `move_custom_fields` (Jira Cloud only). \
                       Irreversible: pass \
                       `confirm: true` to authorise — without it the tool refuses and makes no \
                       API call. Returns YAML `{status: ok}`. Set `dry_run: true` (no `confirm` \
                       needed) to check the moves, read the version and preview the request \
                       (`outcome` naming it, method, path, body) without deleting it; one that \
                       does not exist fails the dry run. Mirrors `jiraiya jira \
                       version delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira version",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_version_delete(
        &self,
        Parameters(params): Parameters<VersionDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            version_delete_yaml(
                &client,
                &params.version_id,
                params.move_fix_issues_to.as_deref(),
                params.move_affected_issues_to.as_deref(),
                &params.move_custom_fields,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── components ─────────────────────────────────────────────────

    /// Tool: list a project's components.
    #[tool(
        description = "List a JIRA project's components. Returns YAML; each has `id`, `name`, \
                       and when set `description`, `lead` (display name), `lead_account_id` \
                       (`lead_user_name` on Server and Data Center), `assignee_type` and \
                       `real_assignee_type`, the one Jira applies. Mirrors `jiraiya jira \
                       component list`.",
        annotations(
            title = "List Jira components",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_component_list(
        &self,
        Parameters(params): Parameters<ComponentListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            component_list_yaml(&client, &params.project).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a project component.
    #[tool(
        description = "Create a JIRA project component (`project`, `name`, optional \
                       `description`, `lead` — an account ID, a user name on Server and Data \
                       Center, or `me` — and `assignee_type`). Returns YAML for the created \
                       component. An `assignee_type` Jira cannot apply, such as \
                       `COMPONENT_LEAD` with no lead, is kept and warned of. Mirrors \
                       `jiraiya jira component create`.",
        annotations(
            title = "Create Jira component",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_component_create(
        &self,
        Parameters(params): Parameters<ComponentCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            component_create_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(opening_record_result(false, 1, yaml))
    }

    /// Tool: update a component.
    #[tool(
        description = "Update a JIRA component's `name`, `description`, `lead` (an account ID, \
                       a user name on Server and Data Center, or `me`; `clear_lead: true` \
                       removes it) or `assignee_type`, by `component_id` from \
                       `jira_component_list`; supply at least one. Returns YAML `{status: ok}`. \
                       A change of lead or assignee type that Jira's answer does not show is \
                       an error, and an `assignee_type` Jira cannot apply is warned of. \
                       Mirrors `jiraiya jira component update`.",
        annotations(
            title = "Update Jira component",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_component_update(
        &self,
        Parameters(params): Parameters<ComponentUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            component_update_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: delete a component.
    #[tool(
        description = "Delete a JIRA component (by `component_id` from `jira_component_list`). \
                       Optionally reassign referencing issues via `move_issues_to`. \
                       Irreversible: pass `confirm: true` to authorise — without it the tool \
                       refuses and makes no API call. Returns YAML `{status: ok}`. Set \
                       `dry_run: true` (no `confirm` needed) to read the component and preview \
                       the request (`outcome` naming it, method, path) without deleting it; \
                       one that does not exist fails the dry run. Mirrors \
                       `jiraiya jira component delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira component",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_component_delete(
        &self,
        Parameters(params): Parameters<ComponentDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            component_delete_yaml(
                &client,
                &params.component_id,
                params.move_issues_to.as_deref(),
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── votes ──────────────────────────────────────────────────────

    /// Tool: read the votes on an issue.
    #[tool(
        description = "Read the votes on a JIRA issue. Returns YAML with `votes` (the count), \
                       `has_voted` (whether you have voted) and `voters`, which Jira lists \
                       only to users allowed to see them, so it may be shorter than `votes`. \
                       Mirrors `jiraiya jira vote list`.",
        annotations(
            title = "List Jira votes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_vote_list(
        &self,
        Parameters(params): Parameters<VoteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            vote_list_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: add your vote to an issue.
    #[tool(
        description = "Add your vote to a JIRA issue. Returns YAML `{status: ok, changed}`; \
                       `changed: false` means you had already voted. Jira refuses a vote on \
                       a resolved issue, and every vote when voting is turned off for the \
                       site. Mirrors `jiraiya jira vote add`.",
        annotations(
            title = "Add Jira vote",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_vote_add(
        &self,
        Parameters(params): Parameters<VoteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            vote_add_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: withdraw your vote from an issue.
    #[tool(
        description = "Withdraw your vote from a JIRA issue. Destructive operation: callers \
                       must explicitly pass `confirm: true` for the withdrawal to proceed; \
                       otherwise the tool refuses with an error. Returns YAML `{status: ok, \
                       changed}`; `changed: false` means you had not voted. With `dry_run: \
                       true` (no `confirm` needed) it reads the votes and returns the DELETE it \
                       would send, or `changed: false` when you have not voted; it fails on an \
                       issue that does not exist. Mirrors \
                       `jiraiya jira vote remove`.",
        annotations(
            title = "Remove Jira vote",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_vote_remove(
        &self,
        Parameters(params): Parameters<VoteRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            vote_remove_yaml(&client, &params.key, params.confirm, params.dry_run).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── assignee ───────────────────────────────────────────────────

    /// Tool: assign an issue.
    #[tool(
        description = "Assign a JIRA issue, unassign it, or give it the project's default \
                       assignee. `user` is a display name or email (looked up among the users \
                       who can be assigned the issue, app accounts included), an account ID \
                       (sent as written; on Server and Data Center a user name, which is \
                       always looked up), `me`, `none` (unassign) or `default`. A name or \
                       email several users match is refused with each of them listed; \
                       `jira_user_assignable` lists who can be assigned. Returns YAML \
                       `{status: ok, key, assignee: user|none|default, account_id \
                       (user_name on Server and Data Center), display_name}`; `dry_run: true` returns the request instead. Use \
                       this to change only the assignee (it takes names, `me` and \
                       `default`); use `jira_write` to change it together with other \
                       fields. Mirrors `jiraiya jira assign`.",
        annotations(
            title = "Assign Jira issue",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_assign(
        &self,
        Parameters(params): Parameters<AssignParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            assign_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── notifications ──────────────────────────────────────────────

    /// Tool: email people about an issue.
    #[tool(
        description = "Email people about a JIRA issue without adding a comment (Jira's \
                       \"share\" notification). `subject` is required; `body` is JFM markdown, \
                       sent as plain text and as HTML, both rendered from it. Name at least \
                       one recipient: `to` (any of \
                       `reporter`, `assignee`, `watchers`, `voters`), `users` (account IDs, \
                       or user names on Server/Data Center; resolve one with \
                       `jira_user_search`) or `groups` (names). Jira queues \
                       the email and reports no delivery result, and it skips recipients who \
                       may not see the issue. Each call sends another email. Returns YAML \
                       `{status: ok, key, to, note}`; `dry_run: true` returns the request \
                       instead. Mirrors `jiraiya jira notify`.",
        annotations(
            title = "Send Jira notification",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_notify(
        &self,
        Parameters(params): Parameters<NotifyParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            notify_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── watchers ───────────────────────────────────────────────────

    /// Tool: list watchers on an issue.
    #[tool(
        description = "List watchers on a JIRA issue. Returns YAML with watch_count and an \
                       array of watcher accounts. Mirrors `jiraiya jira watcher list`.",
        annotations(
            title = "List Jira watchers",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_watcher_list(
        &self,
        Parameters(params): Parameters<WatcherListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            watcher_list_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: add a watcher to an issue.
    #[tool(
        description = "Add a user (by Atlassian `accountId`, or user name on Server/Data \
                       Center; not a display name or email — resolve one with \
                       `jira_user_search`) as a watcher on a JIRA issue. \
                       Returns YAML `{status: ok, changed}`; `changed: false` means the user \
                       already watched the issue. A user Jira does not know is an error. \
                       Mirrors `jiraiya jira watcher add`.",
        annotations(
            title = "Add Jira watcher",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_watcher_add(
        &self,
        Parameters(params): Parameters<WatcherMutateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            watcher_add_yaml(&client, &params.key, &params.account_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: remove a watcher from an issue.
    #[tool(
        description = "Remove a user (by Atlassian `accountId`, or user name on Server/Data \
                       Center; not a display name or email — resolve one with \
                       `jira_user_search`) from the watchers of a JIRA \
                       issue. Destructive operation: callers must explicitly pass \
                       `confirm: true` for the removal to proceed; otherwise the tool \
                       refuses with an error. Returns YAML `{status: ok, changed}`; \
                       `changed: false` means the user was not watching the issue. A user Jira \
                       does not know is an error. With `dry_run: true` (no `confirm` needed) \
                       it reads the watchers and returns the DELETE it would send, or \
                       `changed: false` when the user is not watching; it fails on an issue \
                       that does not exist. Mirrors `jiraiya jira watcher remove`.",
        annotations(
            title = "Remove Jira watcher",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_watcher_remove(
        &self,
        Parameters(params): Parameters<WatcherRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            watcher_remove_yaml(
                &client,
                &params.key,
                &params.account_id,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── links ──────────────────────────────────────────────────────

    /// Tool: list inward and outward links on an issue.
    #[tool(
        description = "List inward and outward links on a JIRA issue. Returns YAML with one \
                       entry per link (id, link_type, direction, linked_issue_key, \
                       linked_issue_summary). Mirrors `jiraiya jira link list`.",
        annotations(
            title = "List Jira issue links",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_list(
        &self,
        Parameters(params): Parameters<LinkListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_list_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list the configured issue link-type catalogue.
    #[tool(
        description = "List the configured JIRA issue link-type catalogue (id, name, inward, \
                       outward). Global per JIRA instance — returns the configured types, not \
                       the ones used in any particular issue. Returns YAML. Mirrors `jiraiya \
                       jira link types`.",
        annotations(
            title = "List Jira link types",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_types(
        &self,
        Parameters(_params): Parameters<LinkTypesParams>,
    ) -> Result<CallToolResult, McpError> {
        let cache = self.catalogue_cache.clone();
        let yaml = (async {
            let (client, _) = create_client()?;
            link_types_yaml(&client, &cache).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: remove an issue link by its link ID.
    #[tool(
        description = "Remove a JIRA issue link by its link ID (use `jira_link_list` or \
                       `jira_read` to discover IDs). Destructive operation: callers \
                       must explicitly pass `confirm: true` for the removal to proceed; \
                       otherwise the tool refuses with an error. Returns YAML \
                       `{status: ok}`. Set `dry_run: true` to read the link and preview the \
                       request that would be sent (`outcome` naming the link, method, path) \
                       without removing it; a link that does not exist fails the dry run. No \
                       `confirm` needed for a dry-run. Mirrors `jiraiya jira link remove`.",
        annotations(
            title = "Remove Jira issue link",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_remove(
        &self,
        Parameters(params): Parameters<LinkRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_remove_yaml(&client, &params.link_id, params.confirm, params.dry_run).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: list remote (external URL) links on an issue.
    #[tool(
        description = "List remote (external URL) links on a JIRA issue — links pointing out \
                       to non-JIRA resources (Confluence pages, Bitbucket PRs, external \
                       trackers). Read-only. Returns YAML with one entry per remote link \
                       (id, optional global_id, optional relationship, object.{url, title, \
                       summary, icon}). Mirrors `jiraiya jira link remote list`.",
        annotations(
            title = "List Jira remote links",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_remote_list(
        &self,
        Parameters(params): Parameters<LinkRemoteListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_remote_list_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: add a remote (external URL) link to an issue.
    #[tool(
        description = "Add a remote (external URL) link to a JIRA issue — pointing out to a \
                       non-JIRA resource. `url` and `title` are required; `summary`, \
                       `relationship`, `global_id`, `application_type`, and `application_name` \
                       are optional (reusing an existing `global_id` updates that link instead of \
                       duplicating it, and the update replaces every field: a `summary` or \
                       `relationship` left out is removed). Returns YAML \
                       `{status: ok, id, updated}`; `updated: true` means an existing link was \
                       replaced. Set `dry_run: true` to preview the request without creating it. \
                       Mirrors `jiraiya jira link remote create`.",
        annotations(
            title = "Add Jira remote link",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_remote_create(
        &self,
        Parameters(params): Parameters<LinkRemoteCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let application =
                if params.application_type.is_some() || params.application_name.is_some() {
                    Some(JiraRemoteIssueLinkApplication {
                        app_type: params.application_type.clone(),
                        name: params.application_name.clone(),
                    })
                } else {
                    None
                };
            link_remote_create_yaml(
                &client,
                &params.key,
                &params.url,
                &params.title,
                params.summary.as_deref(),
                params.relationship.as_deref(),
                params.global_id.as_deref(),
                application.as_ref(),
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: link a Confluence page to a Jira issue in the native Confluence pages panel.
    #[tool(
        description = "Link a Confluence Cloud page to a JIRA issue so it appears in the issue's \
                       Confluence pages panel (`application.type = com.atlassian.confluence`). \
                       Resolves the page's canonical URL and title from Confluence (`page_id`). \
                       Sets `globalId` to `appId=<app_id>&pageId=<page_id>` when `app_id` is \
                       given or `pageId=<page_id>` otherwise, so repeating the call updates the \
                       existing link (`updated: true`) instead of duplicating it. Set \
                       `dry_run: true` to read the Confluence page metadata and preview the \
                       would-be request without modifying Jira. Returns YAML \
                       `{status: ok, id, updated, page_id, url, title, global_id}`. Mirrors \
                       `jiraiya jira link confluence`.",
        annotations(
            title = "Link Jira issue to Confluence page",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_confluence(
        &self,
        Parameters(params): Parameters<LinkConfluenceParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_confluence_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: delete a remote (external URL) link from an issue.
    #[tool(
        description = "Delete a remote (external URL) link from a JIRA issue (by `key` + \
                       `link_id` from `jira_link_remote_list`). Irreversible: pass \
                       `confirm: true` to authorise — without it the tool refuses and makes no \
                       API call. Set `dry_run: true` to read the link and preview the request \
                       (`outcome` naming the link, method, path) without deleting it, and without \
                       requiring `confirm`; a link that does not exist fails the dry run. Returns \
                       YAML `{status: ok}`. Mirrors `jiraiya jira link remote delete`.",
        annotations(
            title = "Delete Jira remote link",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_remote_delete(
        &self,
        Parameters(params): Parameters<LinkRemoteDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_remote_delete_yaml(
                &client,
                &params.key,
                &params.link_id,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: create a typed link between two issues.
    #[tool(
        description = "Create a typed link between two JIRA issues (e.g. `Blocks`, \
                       `Relates`). `link_type` is the type name (list options with \
                       `jira_link_types`); `inward` is the source issue and `outward` \
                       the target. To set hierarchy (Epic → Story / Story → Sub-task) \
                       use `jira_link_parent` instead. Returns YAML `{status: ok}`. \
                       Set `dry_run: true` to preview the request that would be sent (method, \
                       path, body) without creating the link. \
                       `comment` (JFM markdown) adds a comment to the `inward` issue in the \
                       same request; asking again adds it again, even when the link exists, and \
                       Jira may create the link though it refuses the comment. On an issue of a \
                       Jira Service Management project that comment is public (customers can see \
                       it), which is warned of (nothing is sent when either issue's project type \
                       cannot be read); for a note to the team, link without it and use \
                       `jira_comment` with `internal: true`. \
                       Mirrors `jiraiya jira link create`.",
        annotations(
            title = "Link Jira issues",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_create(
        &self,
        Parameters(params): Parameters<LinkCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_create_yaml(
                &client,
                &params.link_type,
                &params.inward,
                &params.outward,
                params.comment.as_deref(),
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: set an issue's parent (hierarchy link).
    #[tool(
        description = "Set or remove a JIRA issue's parent — the system `parent` field for \
                       Epic → Story / Story → Sub-task hierarchy, distinct from the \
                       relationship links created by `jira_link_create`. `parent` is \
                       the parent issue key (e.g. the epic); `child` is the issue placed \
                       under it. Set `remove: true` instead of `parent` to remove the \
                       child's parent (a story out of its epic; a sub-task's parent cannot \
                       be removed). Returns YAML `{status: ok}`. Set `dry_run: true` to \
                       preview the request that would be sent (method, path, body) without \
                       changing the parent; it fails for a parent that does not exist or \
                       cannot hold the child, and for removing a sub-task's parent. \
                       Mirrors `jiraiya jira link parent`.",
        annotations(
            title = "Set or remove Jira issue parent",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_link_parent(
        &self,
        Parameters(params): Parameters<LinkParentParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            link_parent_yaml(
                &client,
                params.parent.as_deref(),
                &params.child,
                params.remove,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── worklogs ───────────────────────────────────────────────────

    /// Tool: list worklog entries for an issue.
    #[tool(
        description = "List worklog entries on a JIRA issue. Returns YAML. Mirrors `jiraiya \
                       jira worklog list`. Each worklog gives its author by display name \
                       (`author`) and account ID (`author_account_id`). Each `comment` is \
                       JFM, the form \
                       `jira_worklog_update` takes back. A worklog whose comment cannot be \
                       rendered as JFM has `comment_unrendered` (why) instead of `comment`, \
                       and is named in the result's `warnings`: it has a comment, and \
                       updating its `comment` replaces it.",
        annotations(
            title = "List Jira worklogs",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_worklog_list(
        &self,
        Parameters(params): Parameters<WorklogListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            worklog_list_yaml(&client, &params.key, params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: log time on an issue.
    #[tool(
        description = "Log time on a JIRA issue. `time_spent` accepts JIRA's duration format \
                       (e.g., `1h 30m`, `2d`). The optional `started` is an ISO 8601 / RFC 3339 \
                       date-time (e.g. `2026-11-29T09:00:00+10:00`, `2026-11-29T09:00Z`, or \
                       Jira's own `2026-11-29T09:00:00.000+1000`); one without an offset is in \
                       the user's Jira profile time zone, and a bare date (`2026-11-29`) is the \
                       start of that day there. The optional `comment` is JFM \
                       markdown, the form \
                       `jira_worklog_list` returns. By default Jira reduces the remaining \
                       estimate by the time logged; `adjust_estimate` changes that (`leave`, \
                       `new` with `new_estimate`, `manual` with `reduce_by`). \
                       `notify_users: false` skips the watcher email. `visibility` ({type: \
                       role|group, value: NAME} or {type: group, identifier: GROUP_ID}) \
                       restricts the worklog. Returns YAML `status: ok` with the new worklog \
                       as Jira returned it: its `id` (which `jira_worklog_update` takes), \
                       `time_spent`, `started`, and the `visibility` Jira applied (absent when \
                       unrestricted); fails if Jira did not apply the `visibility` asked for. \
                       Mirrors `jiraiya jira worklog add`.",
        annotations(
            title = "Add Jira worklog",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_worklog_add(
        &self,
        Parameters(params): Parameters<WorklogAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let options = params.write_options()?;
            let (client, _) = create_client()?;
            worklog_add_yaml(
                &client,
                &params.key,
                &params.time_spent,
                params.started.as_deref(),
                params.comment.as_deref(),
                &options,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(opening_record_result(false, 2, yaml))
    }

    /// Tool: edit a worklog entry on an issue.
    #[tool(
        description = "Edit an existing JIRA worklog (by `key` + `worklog_id`; get the id from \
                       `jira_worklog_list`). Supply at least one of `time_spent` (JIRA duration, \
                       e.g. `1h 30m`), `started` (as `jira_worklog_add` takes it), `comment` \
                       (JFM markdown, the form `jira_worklog_list` returns; an empty string \
                       clears it), `visibility` \
                       ({type: role|group, value: NAME} or {type: group, identifier: \
                       GROUP_ID}), `clear_visibility: true` (removes the restriction), or \
                       `adjust_estimate: new` with `new_estimate`; omitted \
                       fields keep their current value. `adjust_estimate` (`auto` by default, \
                       `leave`, or `new`) sets how the remaining estimate changes, and \
                       `notify_users: false` skips the watcher email. Returns YAML `status: ok` \
                       with the updated worklog as Jira returned it (`id`, `time_spent`, \
                       `started`, `comment`, and `visibility` when restricted); fails if Jira \
                       did not apply the restriction change asked for. Mirrors `jiraiya jira \
                       worklog edit`.",
        annotations(
            title = "Update Jira worklog",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_worklog_update(
        &self,
        Parameters(params): Parameters<WorklogUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let options = params.write_options()?;
            let (client, _) = create_client()?;
            worklog_update_yaml(
                &client,
                &params.key,
                &params.worklog_id,
                params.time_spent.as_deref(),
                params.started.as_deref(),
                params.comment.as_deref(),
                &options,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(opening_record_result(false, 2, yaml))
    }

    /// Tool: delete a worklog entry from an issue.
    #[tool(
        description = "Delete a JIRA worklog (by `key` + `worklog_id`; get the id from \
                       `jira_worklog_list`). Irreversible: pass `confirm: true` to authorise — \
                       without it the tool refuses and makes no API call. By default Jira \
                       increases the remaining estimate by the time removed; \
                       `adjust_estimate` changes that (`leave`, `new` with `new_estimate`, \
                       `manual` with `increase_by`). `notify_users: false` skips the watcher \
                       email. Returns YAML `{status: ok}`. Set `dry_run: true` (no `confirm` \
                       needed) to read the worklog and preview the request (`outcome` naming it \
                       and what the options do, method, path) without deleting it; one that \
                       does not exist fails the dry run. Mirrors `jiraiya jira worklog \
                       delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira worklog",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_worklog_delete(
        &self,
        Parameters(params): Parameters<WorklogDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let options = params.write_options()?;
            let (client, _) = create_client()?;
            worklog_delete_yaml(
                &client,
                &params.key,
                &params.worklog_id,
                params.confirm,
                &options,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── labels ─────────────────────────────────────────────────────

    /// Tool: list all labels on the JIRA Cloud site.
    #[tool(
        description = "List labels across the JIRA Cloud site. Optional `search` filters by \
                       case-insensitive substring. `limit` defaults to 50 (`0` means unlimited). \
                       Returns YAML `{labels, total, has_more}`. Jira Cloud only. Mirrors \
                       `jiraiya jira label list`.",
        annotations(
            title = "List Jira site labels",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_label_list(
        &self,
        Parameters(params): Parameters<LabelListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            label_list_yaml(&client, params.search.as_deref(), params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: suggest JIRA Cloud issues from partial text or an issue key.
    #[tool(
        description = "Suggest JIRA Cloud issues from partial text or an issue key using Jira's \
                       issue picker. Returns YAML `{sections: [{id, label, sub, msg, issues: \
                       [{id, key, summary}]}]}` (typically History Search and Current Search). \
                       Omit `query` for recent history. Optional `current_jql`, `project` (key \
                       or numeric ID), `current_issue_key` (excluded), `show_sub_tasks` and \
                       `show_sub_task_parent` narrow the suggestions. Jira Cloud only. Mirrors \
                       `jiraiya jira pick`.",
        annotations(
            title = "Pick Jira issues",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_pick(
        &self,
        Parameters(params): Parameters<PickParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            pick_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: add labels to an issue incrementally.
    #[tool(
        description = "Add one or more labels to a JIRA issue incrementally (leaves the issue's \
                       other labels untouched, unlike `jira_edit` with a full `labels` array). \
                       JIRA labels cannot contain spaces. Reads the issue's labels first, to \
                       report what changed; returns YAML `{status: ok, key, added, \
                       already_present}`. Mirrors `jiraiya jira label add`.",
        annotations(
            title = "Add Jira labels",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_label_add(
        &self,
        Parameters(params): Parameters<LabelMutateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            label_add_yaml(&client, &params.key, &params.labels).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: remove labels from an issue incrementally.
    #[tool(
        description = "Remove one or more labels from a JIRA issue incrementally (leaves the \
                       issue's other labels untouched). Requires `confirm: true`. Reads the \
                       issue's labels first, to report what changed (nothing is sent when it \
                       has none of them); returns YAML \
                       `{status: ok, key, removed, not_present}`. Set `dry_run: true` (no \
                       `confirm` needed) to read the labels and preview the request (`outcome`, \
                       method, path, body), or `changed: false` when the issue has none of \
                       them, without changing the issue. Mirrors `jiraiya jira label \
                       remove` (and `--dry-run`).",
        annotations(
            title = "Remove Jira labels",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_label_remove(
        &self,
        Parameters(params): Parameters<LabelRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            label_remove_yaml(
                &client,
                &params.key,
                &params.labels,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    // ── fields ─────────────────────────────────────────────────────

    /// Tool: list JIRA field definitions.
    #[tool(
        description = "List JIRA field definitions, optionally filtered by name substring. \
                       Returns YAML. Mirrors `jiraiya jira field list`. \
                       The `schema_type` is `\"richtext\"` for ADF-required custom fields \
                       (e.g. Acceptance Criteria); `schema_custom`, when present, holds \
                       the raw plugin URI (e.g. \
                       `com.atlassian.jira.plugin.system.customfieldtypes:textarea`).",
        annotations(
            title = "List Jira fields",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_list(
        &self,
        Parameters(params): Parameters<FieldListParams>,
    ) -> Result<CallToolResult, McpError> {
        let cache = self.catalogue_cache.clone();
        let yaml = (async {
            let (client, _) = create_client()?;
            field_list_yaml(&client, &cache, params.search.as_deref()).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list options for a custom field.
    #[tool(
        description = "List allowed option values for a JIRA custom field. If `context_id` is \
                       omitted, the field's only context is used; a field with several \
                       contexts is an error that lists them. Returns YAML: each option's \
                       `id`, `value` and `disabled` (kept on issues, not offered for new \
                       values), and for a cascading-select child option its parent's \
                       `parent_id` and `parent_value`. Mirrors `jiraiya jira field options`.",
        annotations(
            title = "List Jira field options",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_options(
        &self,
        Parameters(params): Parameters<FieldOptionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            field_options_yaml(&client, &params.field_id, params.context_id.as_deref()).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    // ── projects ───────────────────────────────────────────────────

    /// Tool: list JIRA projects.
    #[tool(
        description = "List JIRA projects, optionally only those whose key or name contains \
                       `query` (any case). Returns YAML: `projects`, `total` (how many \
                       projects match) and `has_more` (the limit cut the list). Mirrors \
                       `jiraiya jira project list`.",
        annotations(
            title = "List Jira projects",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_list(
        &self,
        Parameters(params): Parameters<ProjectListParams>,
    ) -> Result<CallToolResult, McpError> {
        let cache = self.catalogue_cache.clone();
        let yaml = (async {
            let (client, _) = create_client()?;
            project_list_yaml(&client, &cache, params.query.as_deref(), params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: introspect the create screen for a project + issue type.
    #[tool(
        description = "Introspect which fields a JIRA issue type needs: for each field on the \
                       create screen, returns `required`, `schema_type`, allowed values \
                       (resolving option/select/cascading-select), and any default. Collapses the \
                       create→HTTP 400→`jira_field_list`→`jira_field_options` recovery loop into a \
                       single pre-flight call. Returns YAML. Mirrors `jiraiya jira \
                       project create-meta`.",
        annotations(
            title = "Show Jira create fields",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_create_meta(
        &self,
        Parameters(params): Parameters<ProjectCreateMetaParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_create_meta_yaml(&client, &params.project, &params.issue_type).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: one project's details.
    #[tool(
        description = "Show one JIRA project: ID, key, name, description, project type, style \
                       (`classic` company-managed or `next-gen` team-managed), lead and issue \
                       types. Returns YAML. Mirrors `jiraiya jira project read`.",
        annotations(
            title = "Read Jira project",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_read(
        &self,
        Parameters(params): Parameters<ProjectKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_read_yaml(&client, &params.project).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: the issue types that can be created in a project.
    #[tool(
        description = "List the issue types you may create in a JIRA project (ID, name, \
                       subtask flag, hierarchy level): the names `jira_create` and \
                       `jira_project_create_meta` take. Returns YAML. Mirrors `jiraiya jira \
                       project issue-types`.",
        annotations(
            title = "List Jira project issue types",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_issue_types(
        &self,
        Parameters(params): Parameters<ProjectKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_issue_types_yaml(&client, &params.project).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: a project's statuses by issue type.
    #[tool(
        description = "List a JIRA project's statuses, grouped by issue type, each with its ID \
                       and status category (`new`, `indeterminate`, `done`): the names JQL \
                       `status = ...` takes. Returns YAML. Mirrors `jiraiya jira project \
                       statuses`.",
        annotations(
            title = "List Jira project statuses",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_statuses(
        &self,
        Parameters(params): Parameters<ProjectKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_statuses_yaml(&client, &params.project).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    // ── priorities and resolutions ─────────────────────────────────

    /// Tool: list priorities.
    #[tool(
        description = "List JIRA issue priorities (ID, name, description, default flag), or \
                       only those of one `project`: the names the Priority field and the \
                       `priority:` frontmatter take. Returns YAML. Server and Data Center give \
                       no default flag, and list one `project`'s priorities only from Data \
                       Center 9. Mirrors `jiraiya jira priority list`.",
        annotations(
            title = "List Jira priorities",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_priority_list(
        &self,
        Parameters(params): Parameters<PriorityListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            priority_list_yaml(&client, params.project.as_deref()).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list resolutions.
    #[tool(
        description = "List JIRA issue resolutions (ID, name, description, default flag): the \
                       names `jira_transition`'s `resolution` takes. Returns YAML. Server and \
                       Data Center give no default flag. Mirrors `jiraiya jira resolution list`.",
        annotations(
            title = "List Jira resolutions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_resolution_list(
        &self,
        Parameters(_params): Parameters<ResolutionListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            resolution_list_yaml(&client).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    // ── changelog ──────────────────────────────────────────────────

    /// Tool: get the change history for an issue.
    #[tool(
        description = "Get the change history for a JIRA issue. Returns YAML with one entry \
                       per change (author, author_account_id, timestamp, items): the author's \
                       display name and account ID (null on Jira Server and Data Center, \
                       which have no account IDs and give the author's user name as \
                       `author_name`). \
                       Entries are oldest first. `limit` (default 50, `0` for all) keeps the \
                       newest, and a warning says how many older ones it left out. A reply \
                       over the response cap also drops the oldest, and says so: then use \
                       `jiraiya jira changelog --limit 0`, which does not cut, or have the \
                       user raise `mcp.max_response_bytes`. \
                       Reads one issue; `jira_changelog_many` reads several in one call. \
                       Mirrors `jiraiya jira changelog`.",
        annotations(
            title = "Show Jira issue changelog",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_changelog(
        &self,
        Parameters(params): Parameters<ChangelogParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            changelog_yaml(&client, &params.key, params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(newest_entries_result(yaml))
    }

    /// Tool: get the change history of several issues.
    #[tool(
        description = "Get the change history of several JIRA issues in one call. Returns a \
                       YAML list in the order asked: `{key, entries}` per key (two keys for \
                       one issue, such as its old and current one, each get it), each entry \
                       a change as `jira_changelog` gives it (author, author_account_id, \
                       `author_name` on Server and Data Center, timestamp, items), oldest first. \
                       `limit` (default 50, `0` for all) keeps each issue's newest, and a \
                       warning says how many older ones it left out; a reply over the response \
                       cap drops the oldest too, and says how many under `older_left_out`. \
                       There is `{key, error}` for a key that does not \
                       exist or that you cannot see, which does not fail the others. On Jira \
                       Cloud the issues are read together with Jira's bulk changelog \
                       endpoint, and times are in UTC; on Server and Data Center each issue \
                       is read in turn. Mirrors `jiraiya jira changelog KEY1,KEY2`.",
        annotations(
            title = "Show Jira changelogs in bulk",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_changelog_many(
        &self,
        Parameters(params): Parameters<ChangelogManyParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            changelog_many_yaml(&client, &params.keys, params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(newest_entries_per_issue_result(yaml))
    }

    // ── delete (destructive) ───────────────────────────────────────

    /// Tool: delete a JIRA issue. **Irreversible** — caller must pass
    /// `confirm: true`.
    #[tool(
        description = "Delete a JIRA issue. **DESTRUCTIVE AND IRREVERSIBLE.** You must \
                       explicitly pass `confirm: true` for the deletion to proceed; otherwise \
                       the tool deletes nothing and returns an error (which, with \
                       `delete_subtasks: true`, names the sub-tasks that would go too). Jira refuses to delete an issue that \
                       has sub-tasks unless `delete_subtasks: true` is also passed, which \
                       deletes them with it. Returns YAML `{status: ok}` on success. Set \
                       `dry_run: true` (no `confirm` needed) to read the issue and preview the \
                       request (`outcome` naming the issue and any sub-tasks that would go with \
                       it, method, path) without deleting anything; a missing issue fails the \
                       dry run, as do sub-tasks without `delete_subtasks`. Mirrors \
                       `jiraiya jira delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira issue",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_delete(
        &self,
        Parameters(params): Parameters<DeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            // Without `confirm` the guard refuses even when no credentials
            // are configured; with them and `delete_subtasks` it names the
            // sub-tasks.
            let client = match create_client() {
                Ok((client, _)) => client,
                Err(_) if !params.confirm && !params.dry_run => {
                    return Err(delete_refusal(None, &params.key, params.delete_subtasks).await)
                }
                Err(e) => return Err(e),
            };
            delete_yaml(
                &client,
                &params.key,
                params.confirm,
                params.delete_subtasks,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_comment_audience::mount_project_type;
    use crate::atlassian::jira_types::{JiraVisibility, JiraVisibilityTarget, JiraVisibilityType};
    use crate::mcp::jira_core_tools::JiraVisibilityKind;
    use std::collections::BTreeMap;
    use wiremock::matchers::{body_json, body_partial_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    // ── attachment helpers ─────────────────────────────────────────

    #[tokio::test]
    async fn attachment_download_yaml_success_writes_files() {
        let server = MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "attachment": [
                        {"id": "1", "filename": "note.txt", "mimeType": "text/plain", "size": 5, "content": content_url}
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/attachment/1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".as_slice()))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let yaml = attachment_download_yaml(&client, "PROJ-1", dir.path(), None, false)
            .await
            .unwrap();
        assert!(yaml.contains("note.txt"));
        assert!(yaml.contains(dir.path().to_str().unwrap()));
        assert!(dir.path().join("note.txt").exists());
    }

    #[tokio::test]
    async fn attachment_download_yaml_keeps_existing_files_without_overwrite() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {"attachment": [{
                        "id": "1", "filename": "mine.txt", "mimeType": "text/plain", "size": 6,
                        "content": format!("{}/content/1", server.uri())
                    }]}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/content/1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("theirs"))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mine.txt");
        std::fs::write(&path, "mine").unwrap();

        let error = attachment_download_yaml(&client, "PROJ-1", dir.path(), None, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("overwrite: true"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");

        attachment_download_yaml(&client, "PROJ-1", dir.path(), None, true)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
    }

    #[tokio::test]
    async fn attachment_download_yaml_sanitizes_traversal_filename() {
        let server = MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "attachment": [
                        {"id": "1", "filename": "../../escape.txt", "mimeType": "text/plain", "size": 4, "content": content_url}
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/attachment/1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"EVIL".as_slice()))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        attachment_download_yaml(&client, "PROJ-1", dir.path(), None, false)
            .await
            .unwrap();
        assert!(dir.path().join("escape.txt").exists());
        let escaped = dir.path().parent().unwrap().parent().unwrap();
        assert!(!escaped.join("escape.txt").exists());
    }

    #[tokio::test]
    async fn attachment_download_yaml_empty_filename_falls_back_to_id() {
        let server = MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "attachment": [
                        {"id": "1", "filename": "", "mimeType": "text/plain", "size": 4, "content": content_url}
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/attachment/1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"data".as_slice()))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        attachment_download_yaml(&client, "PROJ-1", dir.path(), None, false)
            .await
            .unwrap();
        assert!(dir.path().join("attachment-1").exists());
    }

    #[tokio::test]
    async fn attachment_download_yaml_filter_excludes_non_matching() {
        let server = MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "attachment": [
                        {"id": "1", "filename": "screenshot.png", "mimeType": "image/png", "size": 1, "content": content_url},
                        {"id": "2", "filename": "report.pdf", "mimeType": "application/pdf", "size": 2, "content": "http://nowhere/2"}
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/attachment/1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"x".as_slice()))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let yaml = attachment_download_yaml(&client, "PROJ-2", dir.path(), Some("screen"), false)
            .await
            .unwrap();
        assert!(yaml.contains("screenshot.png"));
        assert!(!yaml.contains("report.pdf"));
    }

    #[tokio::test]
    async fn attachment_list_yaml_lists_metadata_without_downloading() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "attachment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"attachment": [{
                    "id": "10001",
                    "filename": "a.png",
                    "mimeType": "image/png",
                    "size": 10,
                    "content": format!("{}/attachment/10001", server.uri())
                }]}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = attachment_list_yaml(&client, "PROJ-1").await.unwrap();
        assert!(yaml.contains("id: '10001'"), "{yaml}");
        assert!(yaml.contains("filename: a.png"), "{yaml}");
        assert!(yaml.contains("mime_type: image/png"), "{yaml}");
        assert!(yaml.contains("size: 10"), "{yaml}");
    }

    #[tokio::test]
    async fn attachment_download_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let err = attachment_download_yaml(&client, "NOPE-1", dir.path(), None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn attachment_images_yaml_filters_to_images() {
        let server = MockServer::start().await;
        let img_url = format!("{}/attachment/img", server.uri());
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "attachment": [
                        {"id": "img", "filename": "photo.png", "mimeType": "image/png", "size": 4, "content": img_url},
                        {"id": "doc", "filename": "spec.pdf", "mimeType": "application/pdf", "size": 8, "content": "http://nowhere/doc"}
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/attachment/img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"\x89PNG".as_slice()))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let yaml = attachment_images_yaml(&client, "PROJ-3", dir.path(), false)
            .await
            .unwrap();
        assert!(yaml.contains("photo.png"));
        assert!(!yaml.contains("spec.pdf"));
        assert!(dir.path().join("photo.png").exists());
    }

    #[tokio::test]
    async fn attachment_images_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-2"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let err = attachment_images_yaml(&client, "NOPE-2", dir.path(), false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn attachment_download_yaml_create_dir_failure_includes_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"attachment": []}
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        // A directory cannot be created under a file.
        let file = tempfile::NamedTempFile::new().unwrap();
        let bad = file.path().join("does/not/exist");
        let err = attachment_download_yaml(&client, "PROJ-1", &bad, None, false)
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Failed to create output directory"),
            "got: {msg}"
        );
    }

    #[test]
    fn resolve_output_dir_uses_supplied_path() {
        let supplied = std::env::temp_dir().join("foo");
        let dir = resolve_output_dir(supplied.to_str()).unwrap();
        assert_eq!(dir, supplied);
    }

    #[test]
    fn resolve_output_dir_creates_tempdir_when_missing() {
        let dir = resolve_output_dir(None).unwrap();
        assert!(dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_output_dir_resolves_a_relative_path_against_the_working_directory() {
        let dir = resolve_output_dir(Some("downloads/sub")).unwrap();
        assert_eq!(dir, std::env::current_dir().unwrap().join("downloads/sub"));
    }

    #[test]
    fn resolve_output_dir_expands_a_leading_tilde() {
        let home = crate::test_support::HomeGuard::new();
        let dir = resolve_output_dir(Some("~/downloads")).unwrap();
        assert_eq!(dir, home.path().join("downloads"));
    }

    #[test]
    fn resolve_output_dir_names_the_parameter_of_an_invalid_path() {
        let error = resolve_output_dir(Some("")).unwrap_err();
        assert!(error.to_string().contains("Invalid output_dir"), "{error}");
    }

    /// The upload mock for `PROJ-1`, matching a multipart body that carries
    /// `log.txt` with `contents`.
    fn upload_log_txt_mock(contents: &str) -> Mock {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .and(wiremock::matchers::body_string_contains(
                "filename=\"log.txt\"",
            ))
            .and(wiremock::matchers::body_string_contains(contents))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "log.txt", "mimeType": "text/plain", "size": 9, "content": "https://example.com/10001"}
            ])))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attachment_upload_yaml_reads_a_tilde_path_from_the_home_directory() {
        let home = crate::test_support::HomeGuard::new();
        fs::write(home.path().join("log.txt"), b"from home").unwrap();
        let server = MockServer::start().await;
        upload_log_txt_mock("from home")
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = attachment_upload_yaml(&client, "PROJ-1", &["~/log.txt".to_string()])
            .await
            .unwrap();
        assert!(yaml.contains("10001"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attachment_upload_yaml_reports_a_missing_tilde_file_by_its_absolute_path() {
        let home = crate::test_support::HomeGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let error = attachment_upload_yaml(&client, "PROJ-1", &["~/missing.txt".to_string()])
            .await
            .unwrap_err();
        let expected = home.path().join("missing.txt");
        assert!(
            error.to_string().contains(&expected.display().to_string()),
            "{error}"
        );
    }

    /// `~` alone names the home directory, which is refused before any request.
    #[tokio::test(flavor = "current_thread")]
    async fn attachment_upload_yaml_refuses_the_home_directory() {
        let home = crate::test_support::HomeGuard::new();
        let server = MockServer::start().await;

        let client = mock_client(&server.uri());
        let error = attachment_upload_yaml(&client, "PROJ-1", &["~".to_string()])
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Cannot upload {}: it is a directory", home.path().display())
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn attachment_upload_yaml_names_the_parameter_of_an_invalid_path() {
        let client = mock_client("https://example.atlassian.net");
        let error = attachment_upload_yaml(&client, "PROJ-1", &[String::new()])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Invalid file_paths"), "{error}");
    }

    #[tokio::test]
    async fn attachment_upload_yaml_returns_created_attachments() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .and(header("X-Atlassian-Token", "no-check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "log.txt", "mimeType": "text/plain", "size": 5, "content": "https://example.com/10001"}
            ])))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        fs::write(&file, b"hello").unwrap();

        let client = mock_client(&server.uri());
        let yaml =
            attachment_upload_yaml(&client, "PROJ-1", &[file.to_string_lossy().into_owned()])
                .await
                .unwrap();
        assert!(yaml.contains("key: PROJ-1"));
        assert!(yaml.contains("log.txt"));
        assert!(yaml.contains("10001"));
    }

    #[tokio::test]
    async fn attachment_upload_yaml_adds_media_id_collection_and_jfm() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "shot.png", "mimeType": "image/png", "size": 5, "content": "https://example.com/10001"}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/10001"))
            .respond_with(ResponseTemplate::new(303).insert_header(
                "Location",
                "https://api.media.atlassian.com/file/0f6c2a1e-1111-2222-3333-444455556666/binary?token=t&collection=",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shot.png");
        fs::write(&file, b"hello").unwrap();

        let client = mock_client(&server.uri());
        let (yaml, warnings) = crate::atlassian::warnings::collect(attachment_upload_yaml(
            &client,
            "PROJ-1",
            &[file.to_string_lossy().into_owned()],
        ))
        .await;
        let yaml = yaml.unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(yaml.contains("filename: shot.png"), "{yaml}");
        assert!(
            yaml.contains("media_id: 0f6c2a1e-1111-2222-3333-444455556666"),
            "{yaml}"
        );
        assert!(yaml.contains("collection: ''"), "{yaml}");
        assert!(
            yaml.contains(
                "jfm: '![shot.png](){type=file id=0f6c2a1e-1111-2222-3333-444455556666 collection=}'"
            ),
            "{yaml}"
        );
        assert!(!yaml.contains("token=t"), "{yaml}");
    }

    #[tokio::test]
    async fn attachment_upload_yaml_media_lookup_failure_still_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "shot.png", "mimeType": "image/png", "size": 5, "content": "https://example.com/10001"}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/10001"))
            .respond_with(ResponseTemplate::new(200).set_body_string("bytes"))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shot.png");
        fs::write(&file, b"hello").unwrap();

        let client = mock_client(&server.uri());
        let (yaml, warnings) = crate::atlassian::warnings::collect(attachment_upload_yaml(
            &client,
            "PROJ-1",
            &[file.to_string_lossy().into_owned()],
        ))
        .await;
        let yaml = yaml.unwrap();
        assert!(yaml.contains("id: '10001'"), "{yaml}");
        assert!(yaml.contains("media_id: null"), "{yaml}");
        assert!(yaml.contains("jfm: null"), "{yaml}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("attachment:10001"), "{warnings:?}");
    }

    #[tokio::test]
    async fn attachment_delete_yaml_requires_confirm() {
        let client = mock_client("https://example.atlassian.net");
        let err = attachment_delete_yaml(&client, "10042", false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"));
    }

    #[tokio::test]
    async fn attachment_delete_yaml_with_confirm_calls_api() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/attachment/10042"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = attachment_delete_yaml(&client, "10042", true, false)
            .await
            .unwrap();
        assert!(yaml.contains("status: ok"));
    }

    // ── attachment tool handlers (create_client boundary) ───────────

    #[tokio::test(flavor = "current_thread")]
    async fn jira_attachment_upload_handler_success_via_mock() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .and(header("X-Atlassian-Token", "no-check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "log.txt", "mimeType": "text/plain", "size": 5, "content": "https://example.com/10001"}
            ])))
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        fs::write(&file, b"hello").unwrap();

        let srv = JiraiyaServer::new();
        let result = srv
            .jira_attachment_upload(Parameters(AttachmentUploadParams {
                key: "PROJ-1".to_string(),
                file_paths: vec![file.to_string_lossy().into_owned()],
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_attachment_upload_handler_reads_a_tilde_path_from_the_home_directory() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        upload_log_txt_mock("from home")
            .expect(1)
            .mount(&server)
            .await;
        let home = guard.set_credentials(&server.uri());
        fs::write(home.path().join("log.txt"), b"from home").unwrap();

        let result = JiraiyaServer::new()
            .jira_attachment_upload(Parameters(AttachmentUploadParams {
                key: "PROJ-1".to_string(),
                file_paths: vec!["~/log.txt".to_string()],
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// The text a tool returned, parsed as YAML.
    fn result_yaml(result: &CallToolResult) -> serde_norway::Value {
        serde_norway::from_str(&result.content[0].as_text().unwrap().text).unwrap()
    }

    /// Mounts `PROJ-1` with one PNG attachment, `shot.png`.
    async fn mount_one_png(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"attachment": [{
                    "id": "1", "filename": "shot.png", "mimeType": "image/png", "size": 3,
                    "content": format!("{}/attachment/1", server.uri())
                }]}
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/attachment/1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PNG".as_slice()))
            .mount(server)
            .await;
    }

    /// `jira_attachment_download` and `jira_attachment_images` write under the
    /// home directory for a `~` `output_dir` and report the absolute paths.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_attachment_download_handlers_expand_a_tilde_output_dir() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        mount_one_png(&server).await;
        let home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        let download = srv
            .jira_attachment_download(Parameters(AttachmentDownloadParams {
                key: "PROJ-1".to_string(),
                output_dir: Some("~/all".to_string()),
                filter: None,
                overwrite: None,
            }))
            .await
            .unwrap();
        let images = srv
            .jira_attachment_images(Parameters(AttachmentImagesParams {
                key: "PROJ-1".to_string(),
                output_dir: Some("~/images".to_string()),
                overwrite: None,
            }))
            .await
            .unwrap();

        for (result, dir) in [(download, "all"), (images, "images")] {
            let expected = std::path::absolute(home.path().join(dir)).unwrap();
            let yaml = result_yaml(&result);
            assert_eq!(yaml["output_dir"].as_str(), expected.to_str());
            assert_eq!(
                yaml["files"][0]["path"].as_str(),
                expected.join("shot.png").to_str()
            );
            assert_eq!(fs::read(expected.join("shot.png")).unwrap(), b"PNG");
        }
    }

    /// A `~` `output_dir` keeps the refusal to replace an existing file.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_attachment_download_handler_refuses_an_existing_file_under_a_tilde_dir() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        mount_one_png(&server).await;
        let home = guard.set_credentials(&server.uri());
        let existing = home.path().join("all/shot.png");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"mine").unwrap();

        let error = JiraiyaServer::new()
            .jira_attachment_download(Parameters(AttachmentDownloadParams {
                key: "PROJ-1".to_string(),
                output_dir: Some("~/all".to_string()),
                filter: None,
                overwrite: None,
            }))
            .await
            .unwrap_err();
        let expected = std::path::absolute(&existing).unwrap();
        assert!(
            error.message.contains(&expected.display().to_string()),
            "{error:?}"
        );
        assert_eq!(fs::read(&existing).unwrap(), b"mine");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_attachment_delete_handler_without_confirm_returns_tool_error() {
        // Rejects before create_client, so no env/mock is needed.
        let srv = JiraiyaServer::new();
        let result = srv
            .jira_attachment_delete(Parameters(AttachmentDeleteParams {
                dry_run: false,
                attachment_id: "10042".to_string(),
                confirm: false,
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_attachment_delete_handler_success_via_mock() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/attachment/10042"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        let srv = JiraiyaServer::new();
        let result = srv
            .jira_attachment_delete(Parameters(AttachmentDeleteParams {
                dry_run: false,
                attachment_id: "10042".to_string(),
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    // ── boards ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn board_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": 1, "name": "B", "type": "scrum", "location": {"projectKey": "PROJ"}}],
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let yaml = board_list_yaml(&client, &cache, None, None, None, 50)
            .await
            .unwrap();
        assert!(yaml.contains("scrum"));
        assert!(yaml.contains("projectKey: PROJ") || yaml.contains("project_key: PROJ"));
    }

    #[tokio::test]
    async fn board_list_yaml_filters_the_cached_catalogue_by_any_listed_type() {
        // Without a project, every call is served from one unfiltered fetch.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param_is_missing("projectKeyOrId"))
            .and(wiremock::matchers::query_param_is_missing("type"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": 1, "name": "Alpha", "type": "scrum",  "location": {"projectKey": "PROJ"}},
                    {"id": 2, "name": "Beta",  "type": "kanban", "location": {"projectKey": "PROJ"}},
                    {"id": 3, "name": "Gamma", "type": "simple", "location": {"projectKey": "OTHER"}},
                    {"id": 4, "name": "Delta", "type": "scrum"}
                ],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        // One type.
        let yaml = board_list_yaml(&client, &cache, None, Some("kanban"), None, 0)
            .await
            .unwrap();
        assert!(yaml.contains("Beta"), "{yaml}");
        assert!(!yaml.contains("Alpha") && !yaml.contains("Gamma"), "{yaml}");
        assert!(yaml.contains("total: 1\nhas_more: false"), "{yaml}");

        // A comma-separated list matches any listed type, spaces, case or not.
        for types in ["scrum,kanban", " scrum , kanban ", "Scrum,KANBAN"] {
            let yaml = board_list_yaml(&client, &cache, None, Some(types), None, 0)
                .await
                .unwrap();
            assert!(
                yaml.contains("Alpha") && yaml.contains("Beta") && yaml.contains("Delta"),
                "{yaml}"
            );
            assert!(!yaml.contains("Gamma"), "{yaml}");
            assert!(yaml.contains("total: 3\nhas_more: false"), "{yaml}");
        }

        // The limit cuts the list but not the count.
        let yaml = board_list_yaml(&client, &cache, None, Some("scrum,kanban"), None, 2)
            .await
            .unwrap();
        assert!(yaml.contains("Alpha") && yaml.contains("Beta"), "{yaml}");
        assert!(!yaml.contains("Delta"), "{yaml}");
        assert!(yaml.contains("total: 3\nhas_more: true"), "{yaml}");

        // No listed type is no type filter; a board without a project shows
        // neither its key nor its ID, both as null.
        let yaml = board_list_yaml(&client, &cache, None, Some(" , "), None, 0)
            .await
            .unwrap();
        assert!(yaml.contains("Gamma"), "{yaml}");
        assert!(yaml.contains("total: 4\nhas_more: false"), "{yaml}");
        assert!(
            yaml.contains(
                "name: Delta\n  board_type: scrum\n  project_key: null\n  project_id: null"
            ),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn board_list_yaml_asks_jira_which_boards_match_a_name() {
        // What matches a name is Jira's to say, so a call with one goes to
        // Jira each time; a blank name is served from the cached catalogue.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("name", "Web Shop"))
            .and(wiremock::matchers::query_param("type", "kanban"))
            .and(wiremock::matchers::query_param_is_missing("projectKeyOrId"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": 7, "name": "Web Shop flow", "type": "kanban"}],
                "total": 3,
                "isLast": false
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param_is_missing("name"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": 1, "name": "Every", "type": "scrum"}],
                "total": 1,
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        for _ in 0..2 {
            let yaml = board_list_yaml(&client, &cache, None, Some("kanban"), Some("Web Shop"), 1)
                .await
                .unwrap();
            assert!(yaml.contains("Web Shop flow"), "{yaml}");
            assert!(yaml.contains("total: 3\nhas_more: true"), "{yaml}");
        }
        for blank in ["", "  "] {
            let yaml = board_list_yaml(&client, &cache, None, None, Some(blank), 0)
                .await
                .unwrap();
            assert!(yaml.contains("Every"), "{blank:?}: {yaml}");
        }
    }

    #[tokio::test]
    async fn board_list_yaml_sends_a_name_with_a_project() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("projectKeyOrId", "PROJ"))
            .and(wiremock::matchers::query_param("name", "flow"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [], "total": 0, "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        let yaml = board_list_yaml(&client, &cache, Some("PROJ"), None, Some("flow"), 0)
            .await
            .unwrap();
        assert!(yaml.contains("total: 0\nhas_more: false"), "{yaml}");
    }

    #[tokio::test]
    async fn board_list_yaml_asks_jira_for_the_boards_relevant_to_a_project() {
        // A project goes to Jira as projectKeyOrId, as `jira board list
        // --project` sends it, so a board located in another project whose
        // filter covers this one is listed. The cached catalogue is not used.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("projectKeyOrId", "PROJ"))
            .and(wiremock::matchers::query_param("type", "scrum,kanban"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": 1, "name": "Alpha", "type": "scrum",
                     "location": {"projectKey": "PROJ", "projectId": 10010}},
                    {"id": 5, "name": "Cross", "type": "kanban",
                     "location": {"projectKey": "OTHER", "projectId": 10020}}
                ],
                "total": 2,
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param_is_missing("projectKeyOrId"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        let yaml = board_list_yaml(
            &client,
            &cache,
            Some("PROJ"),
            Some("scrum, kanban"),
            None,
            0,
        )
        .await
        .unwrap();
        assert!(yaml.contains("Alpha") && yaml.contains("Cross"), "{yaml}");
        assert!(yaml.contains("project_key: OTHER"), "{yaml}");
        assert!(yaml.contains("total: 2\nhas_more: false"), "{yaml}");
    }

    #[tokio::test]
    async fn board_list_yaml_reports_jiras_count_for_a_project_id() {
        // A numeric ID goes to Jira as given; with no type, none is sent. The
        // limit asks for one board and Jira's total says how many match.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("projectKeyOrId", "10010"))
            .and(wiremock::matchers::query_param("maxResults", "1"))
            .and(wiremock::matchers::query_param_is_missing("type"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": 1, "name": "Alpha", "type": "scrum",
                     "location": {"projectKey": "PROJ", "projectId": 10010}}
                ],
                "total": 3,
                "isLast": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        let yaml = board_list_yaml(&client, &cache, Some("10010"), Some(","), None, 1)
            .await
            .unwrap();
        assert!(yaml.contains("Alpha"), "{yaml}");
        assert!(yaml.contains("project_id: '10010'"), "{yaml}");
        assert!(yaml.contains("total: 3\nhas_more: true"), "{yaml}");
    }

    #[tokio::test]
    async fn board_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let err = board_list_yaml(&client, &cache, None, None, None, 50)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
        let err = board_list_yaml(&client, &cache, Some("PROJ"), None, None, 50)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn board_list_yaml_rejects_an_unknown_type_before_any_request() {
        // Jira rejects an unknown type; the cached path does the same rather
        // than list nothing for it.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        for project in [None, Some("PROJ")] {
            let err = board_list_yaml(&client, &cache, project, Some("scrum,kanbn"), None, 50)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("Unknown board type `kanbn`"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn board_list_yaml_reports_jiras_error_for_an_unknown_project() {
        // As for `jira board list --project`, Jira's answer for a project it
        // cannot find is the error, not an empty list.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("projectKeyOrId", "99999"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": ["No project could be found with id '99999'."],
                "errors": {}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let err = board_list_yaml(&client, &cache, Some("99999"), None, None, 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("400"), "{err}");
        assert!(err.contains("No project could be found"), "{err}");
    }

    #[tokio::test]
    async fn board_issues_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/7/issue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"key": "PROJ-7", "fields": {"summary": "Task"}}],
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = board_issues_yaml(&client, 7, None, 50, &[]).await.unwrap();
        assert!(yaml.contains("PROJ-7"));
    }

    #[tokio::test]
    async fn board_issues_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/9/issue"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = board_issues_yaml(&client, 9, None, 50, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn board_issues_yaml_returns_selected_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "duedate", "name": "Due date", "custom": false}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/7/issue"))
            .and(query_param(
                "fields",
                "summary,status,issuetype,assignee,priority,labels,duedate",
            ))
            .and(query_param("expand", "names"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"key": "PROJ-7", "fields": {"summary": "Task", "duedate": "2027-01-31"}}],
                "names": {"duedate": "Due date"},
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = board_issues_yaml(&client, 7, None, 50, &["duedate".to_string()])
            .await
            .unwrap();
        assert!(yaml.contains("name: Due date"), "{yaml}");
        assert!(yaml.contains("2027-01-31"), "{yaml}");
    }

    // ── sprints ────────────────────────────────────────────────────

    // ── backlog, board configuration, sprint read, move and rank ───

    #[tokio::test]
    async fn board_backlog_yaml_lists_the_backlog() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/3/backlog"))
            .and(query_param("jql", "type = Bug"))
            .and(query_param("maxResults", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"key": "PROJ-2", "fields": {"summary": "Second"}}],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = board_backlog_yaml(&mock_client(&server.uri()), 3, Some("type = Bug"), 10)
            .await
            .unwrap();
        assert!(yaml.contains("key: PROJ-2"), "{yaml}");
        assert!(yaml.contains("total: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn board_config_yaml_returns_the_configuration() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/3/configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 3, "name": "Team board",
                "columnConfig": {"columns": [{"name": "To Do", "statuses": [{"id": "1"}]}]},
                "ranking": {"rankCustomFieldId": 10019}
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "1", "name": "Backlog", "statusCategory": {"key": "new"}}
            ])))
            .mount(&server)
            .await;

        let yaml = board_config_yaml(&mock_client(&server.uri()), 3)
            .await
            .unwrap();
        assert!(yaml.contains("name: To Do"), "{yaml}");
        assert!(yaml.contains("name: Backlog"), "{yaml}");
        assert!(yaml.contains("category: new"), "{yaml}");
        assert!(yaml.contains("rank_field_id: 10019"), "{yaml}");
    }

    #[tokio::test]
    async fn board_epics_yaml_lists_the_epics_asked_for() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/3/epic"))
            .and(query_param("done", "true"))
            .and(query_param("maxResults", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{"id": 11, "key": "PROJ-1", "name": "Checkout",
                            "color": {"key": "color_4"}, "done": true}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = board_epics_yaml(&mock_client(&server.uri()), 3, Some(true), 10)
            .await
            .unwrap();
        let value: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["epics"][0]["key"], "PROJ-1");
        assert_eq!(value["epics"][0]["color"], "color_4");
        assert_eq!(value["epics"][0]["done"], true);
        assert_eq!(
            (value["total"].clone(), value["has_more"].clone()),
            (1.into(), false.into())
        );
    }

    #[tokio::test]
    async fn board_epics_yaml_reports_a_missing_board() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/9/epic"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let err = board_epics_yaml(&mock_client(&server.uri()), 9, None, 50)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    fn close_params(confirm: bool, dry_run: bool) -> SprintCloseParams {
        SprintCloseParams {
            sprint_id: 1,
            move_to: None,
            board_id: None,
            confirm,
            dry_run,
        }
    }

    #[tokio::test]
    async fn sprint_close_without_confirm_makes_no_request() {
        let server = MockServer::start().await;
        let err = sprint_close_yaml(&mock_client(&server.uri()), &close_params(false, false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn sprint_close_dry_run_reports_the_plan_and_writes_nothing() {
        let server = crate::test_support::sprint::closing_site().await;
        let yaml = sprint_close_yaml(&mock_client(&server.uri()), &close_params(false, true))
            .await
            .unwrap();
        assert!(yaml.starts_with("dry_run: true\nsprint_id: 1\n"), "{yaml}");
        assert!(
            yaml.contains("move_to:\n  sprint_id: 2\n  name: Two\n"),
            "{yaml}"
        );
        assert!(yaml.contains("open_issues:\n- P-1\n"), "{yaml}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn sprint_close_closes_and_moves() {
        let server = crate::test_support::sprint::closing_site().await;
        crate::test_support::sprint::accept_writes(&server).await;
        let yaml = sprint_close_yaml(&mock_client(&server.uri()), &close_params(true, false))
            .await
            .unwrap();
        assert!(yaml.starts_with("not_moved: []\n"), "{yaml}");
        assert!(yaml.contains("moved:\n- P-1\n"), "{yaml}");
        assert_eq!(
            crate::test_support::writes_sent(&server).await,
            [
                "POST /rest/agile/1.0/sprint/1",
                "POST /rest/agile/1.0/sprint/2/issue"
            ]
        );
    }

    #[tokio::test]
    async fn sprint_close_refuses_an_unknown_destination() {
        let server = MockServer::start().await;
        let params = SprintCloseParams {
            move_to: Some("later".to_string()),
            ..close_params(true, false)
        };
        let err = sprint_close_yaml(&mock_client(&server.uri()), &params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("\"move_to\""), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn sprint_swap_returns_both_sprints() {
        let server = crate::test_support::sprint::closing_site().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1/swap"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let yaml = sprint_swap_yaml(&mock_client(&server.uri()), 1, 2)
            .await
            .unwrap();
        assert!(
            yaml.contains("name: One") && yaml.contains("name: Two"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn a_call_names_its_sprint_by_id_or_by_board_position() {
        let server = crate::test_support::sprint::closing_site().await;
        let client = mock_client(&server.uri());
        let chosen = |id, board, position| chosen_sprint(&client, id, board, position);
        assert_eq!(chosen(Some(9), None, None).await.unwrap(), 9);
        let next = Some(SprintPosition::Next);
        assert_eq!(chosen(None, Some(3), next).await.unwrap(), 2);
        for (id, board, position) in [
            (None, None, None),
            (Some(9), Some(3), next),
            (Some(9), None, next),
            (None, Some(3), None),
            (None, None, next),
        ] {
            let err = chosen(id, board, position).await.unwrap_err();
            assert!(
                err.to_string().starts_with("Give `sprint_id` alone"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn sprint_read_yaml_returns_the_sprint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/sprint/37"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 37, "name": "Sprint 37", "state": "future"
            })))
            .mount(&server)
            .await;

        let yaml = sprint_read_yaml(&mock_client(&server.uri()), 37)
            .await
            .unwrap();
        assert!(yaml.contains("state: future"), "{yaml}");
    }

    #[tokio::test]
    async fn board_add_yaml_moves_issues_onto_the_board() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/board/3/issue"))
            .and(body_json(serde_json::json!({
                "issues": ["PROJ-1"], "rankAfterIssue": "PROJ-2"
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = board_add_yaml(
            &mock_client(&server.uri()),
            3,
            &["PROJ-1".into()],
            None,
            Some("PROJ-2".into()),
        )
        .await
        .unwrap();
        assert!(yaml.contains("succeeded: 1"), "{yaml}");
        assert!(yaml.contains("failed: 0"), "{yaml}");
    }

    #[tokio::test]
    async fn backlog_add_yaml_without_a_board_leaves_the_sprints() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/backlog/issue"))
            .and(body_json(
                serde_json::json!({"issues": ["PROJ-1", "PROJ-2"]}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = backlog_add_yaml(
            &mock_client(&server.uri()),
            &["PROJ-1".into(), " PROJ-2 ".into()],
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(yaml.contains("succeeded: 2"), "{yaml}");
    }

    #[tokio::test]
    async fn backlog_add_yaml_to_a_board_reports_partial_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/backlog/7/issue"))
            .and(body_json(serde_json::json!({
                "issues": ["PROJ-1", "PROJ-2"], "rankBeforeIssue": "PROJ-9"
            })))
            .respond_with(ResponseTemplate::new(207).set_body_json(serde_json::json!({
                "entries": [
                    {"issueKey": "PROJ-1", "status": 200},
                    {"issueKey": "PROJ-2", "status": 400, "errors": ["Not on the board"]}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = backlog_add_yaml(
            &mock_client(&server.uri()),
            &["PROJ-1".into(), "PROJ-2".into()],
            Some(7),
            Some("PROJ-9".into()),
            None,
        )
        .await
        .unwrap();
        assert!(yaml.contains("failed: 1"), "{yaml}");
        assert!(yaml.contains("Not on the board"), "{yaml}");
    }

    #[tokio::test]
    async fn backlog_add_yaml_refuses_bad_input_without_calling_jira() {
        let client = mock_client("http://127.0.0.1:1");
        let rank_without_board = backlog_add_yaml(
            &client,
            &["PROJ-1".into()],
            None,
            Some("PROJ-2".into()),
            None,
        )
        .await
        .unwrap_err();
        assert!(rank_without_board.to_string().contains("needs `board_id`"));
        let no_issues = backlog_add_yaml(&client, &[" ".into()], None, None, None)
            .await
            .unwrap_err();
        assert!(no_issues.to_string().contains("names no issue"));
        let both = backlog_add_yaml(
            &client,
            &["PROJ-1".into()],
            Some(1),
            Some("A".into()),
            Some("B".into()),
        )
        .await
        .unwrap_err();
        assert!(both.to_string().contains("not both"));
        let blank = backlog_add_yaml(&client, &["PROJ-1".into()], Some(1), Some(" ".into()), None)
            .await
            .unwrap_err();
        assert!(blank.to_string().contains("`before` names no issue"));
    }

    #[tokio::test]
    async fn issue_rank_yaml_ranks_before_an_issue() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/agile/1.0/issue/rank"))
            .and(body_json(serde_json::json!({
                "issues": ["PROJ-3", "PROJ-1"], "rankBeforeIssue": "PROJ-2"
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = issue_rank_yaml(
            &mock_client(&server.uri()),
            &["PROJ-3".into(), "PROJ-1".into()],
            Some("PROJ-2".into()),
            None,
        )
        .await
        .unwrap();
        assert!(yaml.contains("succeeded: 2"), "{yaml}");
    }

    #[tokio::test]
    async fn issue_rank_yaml_needs_a_position() {
        let err = issue_rank_yaml(
            &mock_client("http://127.0.0.1:1"),
            &["PROJ-1".into()],
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("`before` or `after`"));
    }

    #[tokio::test]
    async fn sprint_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/1/sprint"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": 10, "name": "S1", "state": "active"}],
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_list_yaml(&client, 1, None, 50).await.unwrap();
        assert!(yaml.contains("S1"));
        assert!(yaml.contains("active"));
        assert!(yaml.contains("total: 1\nhas_more: false"), "{yaml}");
    }

    #[tokio::test]
    async fn sprint_list_yaml_reports_jiras_total_when_the_limit_cuts() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/1/sprint"))
            .and(query_param("maxResults", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": 10, "name": "S1", "state": "closed"}],
                "total": 4,
                "isLast": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_list_yaml(&client, 1, None, 1).await.unwrap();
        assert!(yaml.contains("total: 4\nhas_more: true"), "{yaml}");
    }

    #[tokio::test]
    async fn sprint_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/1/sprint"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_list_yaml(&client, 1, None, 50).await.unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn sprint_issues_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/5/issue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"key": "PROJ-5", "fields": {"summary": "Sprint task"}}],
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_issues_yaml(&client, 5, None, 50, &[]).await.unwrap();
        assert!(yaml.contains("PROJ-5"));
    }

    #[tokio::test]
    async fn sprint_issues_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/5/issue"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_issues_yaml(&client, 5, None, 50, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn sprint_issues_yaml_returns_selected_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/5/issue"))
            .and(query_param(
                "fields",
                "summary,status,issuetype,assignee,priority,labels,customfield_10016",
            ))
            .and(query_param("expand", "names"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "key": "PROJ-5",
                    "fields": {"summary": "Sprint task", "customfield_10016": 3}
                }],
                "names": {"customfield_10016": "Story Points"},
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_issues_yaml(&client, 5, None, 50, &["customfield_10016".to_string()])
            .await
            .unwrap();
        assert!(yaml.contains("name: Story Points"), "{yaml}");
    }

    #[tokio::test]
    async fn sprint_add_yaml_returns_the_result_per_issue() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/3/issue"))
            .and(body_json(
                serde_json::json!({"issues": ["PROJ-1", "PROJ-2"]}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_add_yaml(&client, 3, &["PROJ-1".to_string(), " PROJ-2 ".to_string()])
            .await
            .unwrap();
        let value: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["succeeded"], 2, "{yaml}");
        assert_eq!(value["failed"], 0, "{yaml}");
        assert_eq!(value["issues"][1]["issue"], "PROJ-2", "{yaml}");
    }

    #[tokio::test]
    async fn sprint_add_yaml_sends_at_most_fifty_issues_a_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/3/issue"))
            .respond_with(ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;
        let keys: Vec<String> = (1..=101).map(|n| format!("PROJ-{n}")).collect();
        let yaml = sprint_add_yaml(&mock_client(&server.uri()), 3, &keys)
            .await
            .unwrap();
        assert!(yaml.contains("succeeded: 101"), "{yaml}");
        let sizes: Vec<usize> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                body["issues"].as_array().unwrap().len()
            })
            .collect();
        assert_eq!(sizes, [50, 50, 1]);
    }

    #[tokio::test]
    async fn sprint_add_yaml_refuses_an_empty_issue_list() {
        let err = sprint_add_yaml(&mock_client("http://127.0.0.1:1"), 3, &[" ".to_string()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("names no issue"), "{err}");
    }

    #[tokio::test]
    async fn sprint_add_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/3/issue"))
            .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_add_yaml(&client, 3, &["PROJ-1".to_string()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn sprint_create_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint"))
            .and(body_json(serde_json::json!({
                "originBoardId": 1, "name": "Sprint 1", "goal": "Win"
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": 99, "name": "Sprint 1", "state": "future", "goal": "Win"
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_create_yaml(&client, 1, "Sprint 1", None, None, Some("Win"))
            .await
            .unwrap();
        assert!(yaml.contains("id: 99"));
        assert!(yaml.contains("Sprint 1"));
    }

    #[tokio::test]
    async fn sprint_create_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_create_yaml(&client, 1, "S", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn sprint_update_yaml_returns_status_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/sprint/99"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 99, "name": "S", "state": "active"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/99"))
            .and(body_json(serde_json::json!({"state": "closed"})))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_update_yaml(&client, 99, None, Some("closed"), None, None, None)
            .await
            .unwrap();
        assert!(yaml.contains("status: ok"));
    }

    /// Jira ignores date changes to a closed sprint, so none is sent.
    #[tokio::test]
    async fn sprint_update_yaml_refuses_dates_for_a_closed_sprint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/sprint/9"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 9, "name": "S", "state": "closed"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_update_yaml(
            &client,
            9,
            None,
            None,
            Some("2026-10-01"),
            Some("2026-10-10"),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().starts_with("Sprint 9 is closed"), "{err}");
    }

    #[tokio::test]
    async fn sprint_update_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/99"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_update_yaml(&client, 99, Some("Renamed"), None, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn sprint_update_yaml_without_fields_makes_no_request() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = sprint_update_yaml(&client, 99, None, None, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    #[tokio::test]
    async fn sprint_delete_yaml_without_confirm_refuses() {
        let client = mock_client("http://127.0.0.1:1");
        let err = sprint_delete_yaml(&client, 42, false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete sprint 42"));
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn sprint_delete_yaml_with_confirm_deletes() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/agile/1.0/sprint/42"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = sprint_delete_yaml(&client, 42, true, false).await.unwrap();
        assert!(yaml.contains("ok"));
    }

    // ── project versions ───────────────────────────────────────────

    #[tokio::test]
    async fn version_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "1", "name": "1.0.0", "released": true, "archived": false}
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_list_yaml(&client, "PROJ", None, None)
            .await
            .unwrap();
        assert!(yaml.contains("1.0.0"));
        assert!(yaml.contains("project_key: PROJ"));
    }

    #[tokio::test]
    async fn version_list_yaml_filters_released() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "1", "name": "1.0.0", "released": true, "archived": false},
                {"id": "2", "name": "2.0.0", "released": false, "archived": false},
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_list_yaml(&client, "PROJ", Some(false), None)
            .await
            .unwrap();
        assert!(yaml.contains("2.0.0"));
        assert!(!yaml.contains("1.0.0"));
    }

    #[tokio::test]
    async fn version_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/NONE/versions"))
            .respond_with(ResponseTemplate::new(404).set_body_string("missing"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = version_list_yaml(&client, "NONE", None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn version_create_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/version"))
            .and(body_json(serde_json::json!({
                "project": "PROJ",
                "name": "1.0.0",
                "released": false,
                "archived": false,
                "releaseDate": "2026-06-01"
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "name": "1.0.0",
                "released": false,
                "archived": false,
                "releaseDate": "2026-06-01"
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_create_yaml(
            &client,
            "PROJ",
            "1.0.0",
            None,
            Some("2026-06-01"),
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: '100'"));
        assert!(yaml.contains("1.0.0"));
    }

    #[tokio::test]
    async fn version_create_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/version"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = version_create_yaml(&client, "PROJ", "1.0", None, None, None, false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn version_create_yaml_validates_dates_client_side() {
        let server = MockServer::start().await;
        // No mock — request must short-circuit before HTTP.
        let client = mock_client(&server.uri());
        let err = version_create_yaml(
            &client,
            "PROJ",
            "1.0",
            None,
            Some("2026/06/01"),
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("YYYY-MM-DD"));
    }

    fn unresolved_count(server_unresolved: u64) -> Mock {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/100/unresolvedIssueCount"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"issuesCount": 5, "issuesUnresolvedCount": server_unresolved}),
            ))
    }

    fn version_put(body: serde_json::Value, times: u64) -> Mock {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/100"))
            .and(body_json(body))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "100", "name": "1.0"})),
            )
            .expect(times)
    }

    #[tokio::test]
    async fn version_release_yaml_names_the_unresolved_issues() {
        let server = MockServer::start().await;
        unresolved_count(2).mount(&server).await;
        version_put(
            serde_json::json!({"released": true, "releaseDate": "2026-06-01"}),
            1,
        )
        .mount(&server)
        .await;
        let client = mock_client(&server.uri());
        let yaml = version_release_yaml(&client, "100", Some("2026-06-01"), false, None, false)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "status: ok\nunresolved_issues: 2\nwarning: Version 100 still has 2 unresolved issues.\n"
        );
    }

    #[tokio::test]
    async fn version_release_yaml_with_nothing_unresolved_has_no_warning() {
        let server = MockServer::start().await;
        unresolved_count(0).mount(&server).await;
        version_put(serde_json::json!({"released": true}), 1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_release_yaml(&client, "100", None, true, None, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nunresolved_issues: 0\n");
    }

    #[tokio::test]
    async fn version_release_yaml_requiring_resolution_refuses() {
        let server = MockServer::start().await;
        unresolved_count(2).mount(&server).await;
        version_put(serde_json::json!({"released": true}), 0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = version_release_yaml(&client, "100", None, true, None, false)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Refusing to release version 100: 2 of its 5 issues are unresolved"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn version_get_yaml_returns_the_version_and_its_counts() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100", "name": "1.0", "projectId": 10001,
                "released": false, "archived": false
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/100/relatedIssueCounts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuesFixedCount": 5, "issuesAffectedCount": 1,
                "issueCountWithCustomFieldsShowingVersion": 0, "customFieldUsage": []
            })))
            .mount(&server)
            .await;
        unresolved_count(2).mount(&server).await;
        let client = mock_client(&server.uri());
        let yaml = version_get_yaml(&client, "100").await.unwrap();
        assert_eq!(
            yaml,
            "id: '100'\nname: '1.0'\ndescription: null\nproject_id: 10001\nreleased: false\n\
             archived: false\nrelease_date: null\nstart_date: null\nissue_counts:\n  \
             fixed: 5\n  affected: 1\n  in_custom_fields: 0\n  custom_fields: []\n  \
             issues: 5\n  unresolved: 2\n"
        );
    }

    /// The arguments of a `jira_version_edit` call on version 100.
    fn version_edit_params(arguments: serde_json::Value) -> VersionEditParams {
        let mut arguments = arguments;
        arguments["version_id"] = "100".into();
        serde_json::from_value(arguments).unwrap()
    }

    #[tokio::test]
    async fn version_edit_yaml_sends_only_the_given_fields() {
        let server = MockServer::start().await;
        version_put(
            serde_json::json!({
                "name": "1.1", "description": "Patch",
                "startDate": "2027-01-01", "releaseDate": "2027-01-31"
            }),
            1,
        )
        .mount(&server)
        .await;
        version_put(serde_json::json!({"description": "Only this"}), 1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_edit_yaml(
            &client,
            &version_edit_params(serde_json::json!({
                "name": "1.1", "description": "Patch",
                "start_date": "2027-01-01", "release_date": "2027-01-31"
            })),
        )
        .await
        .unwrap();
        assert_eq!(yaml, "status: ok\n");
        version_edit_yaml(
            &client,
            &version_edit_params(serde_json::json!({"description": "Only this"})),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn version_edit_yaml_removes_the_dates_asked_to() {
        let server = MockServer::start().await;
        version_put(
            serde_json::json!({"startDate": null, "releaseDate": null}),
            1,
        )
        .mount(&server)
        .await;
        version_put(
            serde_json::json!({"startDate": "2027-01-01", "releaseDate": null}),
            1,
        )
        .mount(&server)
        .await;
        let client = mock_client(&server.uri());
        for arguments in [
            serde_json::json!({"clear_start_date": true, "clear_release_date": true}),
            serde_json::json!({"start_date": "2027-01-01", "clear_release_date": true}),
        ] {
            // The mock's answer holds neither date.
            let yaml = version_edit_yaml(&client, &version_edit_params(arguments))
                .await
                .unwrap();
            assert_eq!(yaml, "status: ok\n");
        }
    }

    #[tokio::test]
    async fn version_edit_yaml_refuses_a_date_and_its_removal() {
        let client = mock_client("http://127.0.0.1:1");
        for field in ["start_date", "release_date"] {
            let mut arguments = serde_json::json!({});
            arguments[field] = "2027-01-01".into();
            arguments[format!("clear_{field}")] = true.into();
            let err = version_edit_yaml(&client, &version_edit_params(arguments))
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Pass `{field}` or `clear_{field}`, not both.")
            );
        }
    }

    #[tokio::test]
    async fn version_edit_yaml_with_nothing_to_change_refuses() {
        let client = mock_client("http://127.0.0.1:1");
        for arguments in [
            serde_json::json!({}),
            serde_json::json!({"clear_start_date": false, "clear_release_date": false}),
        ] {
            let err = version_edit_yaml(&client, &version_edit_params(arguments))
                .await
                .unwrap_err();
            assert!(err.to_string().starts_with("Nothing to change"), "{err}");
        }
    }

    #[tokio::test]
    async fn version_unrelease_and_unarchive_yaml_clear_the_flag() {
        let server = MockServer::start().await;
        version_put(serde_json::json!({"released": false}), 1)
            .mount(&server)
            .await;
        version_put(serde_json::json!({"archived": false}), 1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        assert_eq!(
            version_unrelease_yaml(&client, "100").await.unwrap(),
            "status: ok\n"
        );
        assert_eq!(
            version_unarchive_yaml(&client, "100").await.unwrap(),
            "status: ok\n"
        );
    }

    #[tokio::test]
    async fn version_archive_yaml_returns_status_ok() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "100"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_archive_yaml(&client, "100").await.unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn version_rename_yaml_returns_status_ok() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "100"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = version_rename_yaml(&client, "100", "2.0", Some("desc"))
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn version_delete_yaml_without_confirm_refuses() {
        let client = mock_client("http://127.0.0.1:1");
        let err = version_delete_yaml(&client, "100", None, None, &BTreeMap::new(), false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete version 100"));
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn version_delete_yaml_with_confirm_deletes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/version/100/removeAndSwap"))
            .and(body_json(serde_json::json!({
                "moveFixIssuesTo": 101,
                "customFieldReplacementList": [{"customFieldId": 10010, "moveTo": 102}]
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let moves = BTreeMap::from([("customfield_10010".to_string(), "102".to_string())]);
        let yaml = version_delete_yaml(&client, "100", Some("101"), None, &moves, true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\n");
    }

    // ── components ─────────────────────────────────────────────────

    #[tokio::test]
    async fn component_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/components"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "1", "name": "Backend"}
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = component_list_yaml(&client, "PROJ").await.unwrap();
        assert!(yaml.contains("Backend"));
    }

    #[tokio::test]
    async fn component_create_yaml_returns_component() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/component"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "1", "name": "Backend"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = component_params(serde_json::json!({"project": "PROJ", "name": "Backend"}));
        let yaml = component_create_yaml(&client, &params).await.unwrap();
        assert!(yaml.contains("Backend"));
    }

    fn component_params<T: serde::de::DeserializeOwned>(arguments: serde_json::Value) -> T {
        serde_json::from_value(arguments).unwrap()
    }

    #[tokio::test]
    async fn component_create_yaml_sends_and_shows_the_lead_and_assignee_type() {
        let server = MockServer::start().await;
        let lead = "123456:00000000-0000-0000-0000-00000000000a";
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"accountId": lead})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/component"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "project": "PROJ", "name": "Backend",
                "leadAccountId": lead, "assigneeType": "COMPONENT_LEAD",
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "1", "name": "Backend",
                "lead": {"accountId": lead, "displayName": "Alice"},
                "assigneeType": "COMPONENT_LEAD", "realAssigneeType": "COMPONENT_LEAD",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let params = component_params(serde_json::json!({
            "project": "PROJ", "name": "Backend",
            "lead": lead, "assignee_type": "COMPONENT_LEAD",
        }));
        let yaml = component_create_yaml(&mock_client(&server.uri()), &params)
            .await
            .unwrap();
        for line in [
            "lead: Alice",
            "lead_account_id: ",
            "assignee_type: COMPONENT_LEAD",
            "real_assignee_type: COMPONENT_LEAD",
        ] {
            assert!(yaml.contains(line), "{line} not in {yaml}");
        }
    }

    #[tokio::test]
    async fn component_update_yaml_removes_the_lead_and_sets_each_assignee_type() {
        for assignee_type in [
            "PROJECT_DEFAULT",
            "COMPONENT_LEAD",
            "PROJECT_LEAD",
            "UNASSIGNED",
        ] {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .and(path("/rest/api/3/component/1"))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "leadAccountId": "", "assigneeType": assignee_type,
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "1", "name": "Backend", "assigneeType": assignee_type,
                })))
                .expect(1)
                .mount(&server)
                .await;
            let params = component_params(serde_json::json!({
                "component_id": "1", "clear_lead": true, "assignee_type": assignee_type,
            }));
            let yaml = component_update_yaml(&mock_client(&server.uri()), &params)
                .await
                .unwrap();
            assert!(yaml.contains("ok"));
        }
    }

    #[tokio::test]
    async fn component_update_yaml_refuses_before_any_request() {
        let client = mock_client("http://127.0.0.1:1");
        for (arguments, refusal) in [
            (
                serde_json::json!({"component_id": "1"}),
                "Nothing to update",
            ),
            (
                serde_json::json!({"component_id": "1", "clear_lead": false}),
                "Nothing to update",
            ),
            (
                serde_json::json!({"component_id": "1", "lead": "me", "clear_lead": true}),
                "Pass `lead` or `clear_lead`, not both.",
            ),
            (
                serde_json::json!({"component_id": "1", "lead": ""}),
                "The component lead is empty",
            ),
        ] {
            let params = component_params(arguments);
            let err = component_update_yaml(&client, &params).await.unwrap_err();
            assert!(err.to_string().starts_with(refusal), "{err}");
        }
        assert!(
            serde_json::from_value::<ComponentUpdateParams>(serde_json::json!({
                "component_id": "1", "assignee_type": "NOBODY",
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn component_delete_yaml_without_confirm_refuses() {
        let client = mock_client("http://127.0.0.1:1");
        let err = component_delete_yaml(&client, "1", None, false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete component 1"));
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn component_delete_yaml_with_confirm_deletes() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/component/1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = component_delete_yaml(&client, "1", None, true, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    // ── watchers ───────────────────────────────────────────────────

    #[tokio::test]
    async fn watcher_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "watchCount": 1,
                "watchers": [{"accountId": "abc", "displayName": "Alice"}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = watcher_list_yaml(&client, "PROJ-1").await.unwrap();
        assert!(yaml.contains("Alice"));
        assert!(yaml.contains("watch_count"));
    }

    #[tokio::test]
    async fn watcher_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE/watchers"))
            .respond_with(ResponseTemplate::new(404).set_body_string("missing"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = watcher_list_yaml(&client, "NOPE").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Answers `GET .../PROJ-1/watchers` with these account IDs.
    async fn mount_watchers(server: &MockServer, ids: &[&str]) {
        let watchers: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"accountId": id, "displayName": id}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "watchCount": ids.len(),
                "watchers": watchers
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn watcher_add_yaml_returns_status_ok() {
        let server = MockServer::start().await;
        mount_watchers(&server, &[]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .and(body_json(serde_json::json!("000000000000000000000abc")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = watcher_add_yaml(&client, "PROJ-1", "000000000000000000000abc")
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: true\n");
    }

    #[tokio::test]
    async fn watcher_add_yaml_already_watching_reports_no_change() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = watcher_add_yaml(&client, "PROJ-1", "000000000000000000000abc")
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: false\n");
    }

    #[tokio::test]
    async fn watcher_add_yaml_names_an_unknown_account() {
        let server = MockServer::start().await;
        mount_watchers(&server, &[]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .and(query_param("accountId", "00000000000000000000dead"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = watcher_add_yaml(&client, "PROJ-1", "00000000000000000000dead")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("jira_user_search"), "{err}");
    }

    #[tokio::test]
    async fn watcher_add_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        mount_watchers(&server, &[]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = watcher_add_yaml(&client, "PROJ-1", "000000000000000000000abc")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn watcher_remove_yaml_requires_confirm_true() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let err = watcher_remove_yaml(&client, "PROJ-1", "abc", false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn watcher_remove_yaml_with_confirm_calls_api() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .and(query_param("accountId", "000000000000000000000abc"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = watcher_remove_yaml(&client, "PROJ-1", "000000000000000000000abc", true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: true\n");
    }

    #[tokio::test]
    async fn watcher_remove_yaml_not_watching_reports_no_change() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["other"]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"accountId": "000000000000000000000abc", "displayName": "A", "active": true}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = watcher_remove_yaml(&client, "PROJ-1", "000000000000000000000abc", true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: false\n");
    }

    #[tokio::test]
    async fn watcher_remove_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = watcher_remove_yaml(&client, "PROJ-1", "000000000000000000000abc", true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn watcher_remove_yaml_dry_run_names_the_watcher_without_confirm() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        let yaml = watcher_remove_yaml(
            &mock_client(&server.uri()),
            "PROJ-1",
            "000000000000000000000abc",
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: Watcher 000000000000000000000abc would be \
             removed from PROJ-1.\nmethod: DELETE\npath: \
             /rest/api/3/issue/PROJ-1/watchers?accountId=000000000000000000000abc\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn watcher_remove_yaml_dry_run_says_when_the_user_is_not_watching() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["other"]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"accountId": "000000000000000000000abc", "displayName": "A", "active": true}),
            ))
            .mount(&server)
            .await;
        let yaml = watcher_remove_yaml(
            &mock_client(&server.uri()),
            "PROJ-1",
            "000000000000000000000abc",
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: 000000000000000000000abc is not watching PROJ-1; nothing \
             would be removed.\nchanged: false\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn watcher_remove_yaml_dry_run_fails_on_a_missing_issue() {
        let server = MockServer::start().await;
        let err = watcher_remove_yaml(
            &mock_client(&server.uri()),
            "PROJ-1",
            "000000000000000000000abc",
            false,
            true,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "Issue PROJ-1 does not exist, or you cannot see it, so nothing was removed"
            ),
            "{err:#}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// `confirm` does not turn a dry run into a removal.
    #[tokio::test]
    async fn remove_yaml_dry_run_sends_no_write_even_with_confirm() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        mount_votes(&server, 1, true).await;
        let client = mock_client(&server.uri());
        watcher_remove_yaml(&client, "PROJ-1", "000000000000000000000abc", true, true)
            .await
            .unwrap();
        vote_remove_yaml(&client, "PROJ-1", true, true)
            .await
            .unwrap();
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_watcher_remove_handler_takes_dry_run() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        let (_g, _home) = handler_env(&server);
        let result = JiraiyaServer::new()
            .jira_watcher_remove(Parameters(WatcherRemoveParams {
                key: "PROJ-1".to_string(),
                account_id: "000000000000000000000abc".to_string(),
                confirm: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── votes ──────────────────────────────────────────────────────

    const VOTES_PATH: &str = "/rest/api/3/issue/PROJ-1/votes";

    /// Answers `GET .../PROJ-1/votes` with `votes` and `hasVoted`.
    async fn mount_votes(server: &MockServer, votes: u32, has_voted: bool) {
        Mock::given(method("GET"))
            .and(path(VOTES_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "votes": votes,
                "hasVoted": has_voted,
                "voters": [{"accountId": "abc", "displayName": "Alice"}]
            })))
            .mount(server)
            .await;
    }

    /// Answers `verb` on the votes endpoint with 204, `expected` times.
    async fn mount_vote_write(server: &MockServer, verb: &str, expected: u64) {
        Mock::given(method(verb))
            .and(path(VOTES_PATH))
            .respond_with(ResponseTemplate::new(204))
            .expect(expected)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn vote_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        mount_votes(&server, 2, true).await;
        let yaml = vote_list_yaml(&mock_client(&server.uri()), "PROJ-1")
            .await
            .unwrap();
        assert!(yaml.contains("votes: 2"), "{yaml}");
        assert!(yaml.contains("has_voted: true"), "{yaml}");
        assert!(yaml.contains("account_id: abc"), "{yaml}");
    }

    #[tokio::test]
    async fn vote_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        let err = vote_list_yaml(&mock_client(&server.uri()), "PROJ-1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("404"));
    }

    #[tokio::test]
    async fn vote_add_yaml_votes_and_reports_a_change() {
        let server = MockServer::start().await;
        mount_votes(&server, 0, false).await;
        mount_vote_write(&server, "POST", 1).await;
        let yaml = vote_add_yaml(&mock_client(&server.uri()), "PROJ-1")
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: true\n");
    }

    #[tokio::test]
    async fn vote_add_yaml_already_voted_reports_no_change() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_vote_write(&server, "POST", 0).await;
        let yaml = vote_add_yaml(&mock_client(&server.uri()), "PROJ-1")
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: false\n");
    }

    #[tokio::test]
    async fn vote_add_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        let err = vote_add_yaml(&mock_client(&server.uri()), "PROJ-1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Jira could not read the votes on PROJ-1"));
    }

    #[tokio::test]
    async fn vote_remove_yaml_requires_confirm_true() {
        let server = MockServer::start().await;
        let err = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn vote_remove_yaml_with_confirm_withdraws() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_vote_write(&server, "DELETE", 1).await;
        let yaml = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: true\n");
    }

    #[tokio::test]
    async fn vote_remove_yaml_without_a_vote_reports_no_change() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, false).await;
        mount_vote_write(&server, "DELETE", 0).await;
        let yaml = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\nchanged: false\n");
    }

    #[tokio::test]
    async fn vote_remove_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, true).await;
        Mock::given(method("DELETE"))
            .and(path(VOTES_PATH))
            .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
            .mount(&server)
            .await;
        let err = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn vote_remove_yaml_dry_run_previews_a_withdrawal_without_confirm() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, true).await;
        let yaml = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", false, true)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: Your vote on PROJ-1 would be withdrawn.\nmethod: DELETE\n\
             path: /rest/api/3/issue/PROJ-1/votes\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn vote_remove_yaml_dry_run_says_when_there_is_no_vote() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let yaml = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", false, true)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: You have not voted for PROJ-1; nothing would be \
             withdrawn.\nchanged: false\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn vote_remove_yaml_dry_run_fails_on_a_missing_issue() {
        let server = MockServer::start().await;
        let err = vote_remove_yaml(&mock_client(&server.uri()), "PROJ-1", false, true)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Jira could not read the votes on PROJ-1"),
            "{err:#}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_vote_remove_handler_takes_dry_run() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, true).await;
        let (_g, _home) = handler_env(&server);
        let result = JiraiyaServer::new()
            .jira_vote_remove(Parameters(VoteRemoveParams {
                key: "PROJ-1".to_string(),
                confirm: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// The three vote tools, driven through `create_client()`.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_vote_handlers_call_the_votes_api() {
        let server = MockServer::start().await;
        mount_votes(&server, 1, false).await;
        mount_vote_write(&server, "POST", 1).await;
        mount_vote_write(&server, "DELETE", 0).await;
        let (_g, _home) = handler_env(&server);
        let srv = JiraiyaServer::new();
        let key = || "PROJ-1".to_string();
        for result in [
            srv.jira_vote_list(Parameters(VoteParams { key: key() }))
                .await,
            srv.jira_vote_add(Parameters(VoteParams { key: key() }))
                .await,
            srv.jira_vote_remove(Parameters(VoteRemoveParams {
                key: key(),
                confirm: true,
                dry_run: false,
            }))
            .await,
        ] {
            assert!(!result.unwrap().is_error.unwrap_or(false));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_vote_handlers_report_errors() {
        let server = MockServer::start().await;
        let (_g, _home) = handler_env(&server);
        let srv = JiraiyaServer::new();
        let key = || "PROJ-1".to_string();
        for err in [
            srv.jira_vote_list(Parameters(VoteParams { key: key() }))
                .await,
            srv.jira_vote_add(Parameters(VoteParams { key: key() }))
                .await,
            srv.jira_vote_remove(Parameters(VoteRemoveParams {
                key: key(),
                confirm: false,
                dry_run: false,
            }))
            .await,
        ]
        .map(Result::unwrap_err)
        {
            assert!(
                err.message.contains("votes on PROJ-1") || err.message.contains("confirm: true"),
                "{}",
                err.message
            );
        }
    }

    // ── notifications ──────────────────────────────────────────────

    const NOTIFY_ACCOUNT: &str = "123456:00000000-0000-0000-0000-000000000001";

    fn notify_params(dry_run: bool) -> NotifyParams {
        NotifyParams {
            key: "PROJ-1".into(),
            subject: "Heads up".into(),
            body: Some("See **this**.".into()),
            to: vec![NotifyRole::Reporter, NotifyRole::Voters],
            users: vec![NOTIFY_ACCOUNT.into()],
            groups: vec!["devs".into()],
            dry_run,
        }
    }

    #[tokio::test]
    async fn notify_yaml_sends_the_request_and_reports_the_recipients() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/notify"))
            .and(body_json(serde_json::json!({
                "subject": "Heads up",
                "textBody": "See this.",
                "htmlBody": "<p>See <strong>this</strong>.</p>",
                "to": {
                    "reporter": true,
                    "voters": true,
                    "users": [{"accountId": NOTIFY_ACCOUNT}],
                    "groups": [{"name": "devs"}],
                },
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = notify_yaml(&mock_client(&server.uri()), &notify_params(false))
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "status: ok\nkey: PROJ-1\nto: the reporter, the voters, 1 user and 1 group\nnote: \
             Jira queues the email and reports no delivery result, and it skips recipients who \
             may not see the issue.\n"
        );
    }

    #[tokio::test]
    async fn notify_yaml_dry_run_returns_the_request_without_sending() {
        let server = MockServer::start().await;
        let yaml = notify_yaml(&mock_client(&server.uri()), &notify_params(true))
            .await
            .unwrap();
        assert!(yaml.starts_with("dry_run: true\nmethod: POST\n"), "{yaml}");
        assert!(
            yaml.contains("path: /rest/api/3/issue/PROJ-1/notify"),
            "{yaml}"
        );
        assert!(yaml.contains("accountId: 123456:"), "{yaml}");
        assert!(
            yaml.contains("htmlBody: <p>See <strong>this</strong>.</p>"),
            "{yaml}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn notify_yaml_names_users_by_user_name_with_a_pat() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/notify"))
            .and(body_json(serde_json::json!({
                "subject": "Heads up",
                "textBody": "See this.",
                "htmlBody": "<p>See <strong>this</strong>.</p>",
                "to": {
                    "reporter": true,
                    "voters": true,
                    "users": [{"name": "jdoe"}],
                    "groups": [{"name": "devs"}],
                },
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        let mut params = notify_params(true);
        params.users = vec!["jdoe".into()];
        let yaml = notify_yaml(&client, &params).await.unwrap();
        assert!(yaml.contains("name: jdoe"), "{yaml}");
        assert!(!yaml.contains("accountId"), "{yaml}");
        assert!(server.received_requests().await.unwrap().is_empty());

        params.dry_run = false;
        let yaml = notify_yaml(&client, &params).await.unwrap();
        assert!(yaml.starts_with("status: ok\n"), "{yaml}");
    }

    #[tokio::test]
    async fn notify_yaml_without_a_body_or_recipients() {
        let server = MockServer::start().await;
        let mut params = notify_params(true);
        params.body = None;
        let yaml = notify_yaml(&mock_client(&server.uri()), &params)
            .await
            .unwrap();
        assert!(!yaml.contains("textBody"), "{yaml}");
        params.to.clear();
        params.users.clear();
        params.groups.clear();
        let err = notify_yaml(&mock_client(&server.uri()), &params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at least one recipient"), "{err}");
    }

    #[test]
    fn notify_params_take_the_roles_in_lower_case() {
        let params: NotifyParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "subject": "s",
            "to": ["reporter", "assignee", "watchers", "voters"],
        }))
        .unwrap();
        assert_eq!(params.to.len(), 4);
        assert!(params.body.is_none() && params.users.is_empty() && !params.dry_run);
        assert!(serde_json::from_value::<NotifyParams>(serde_json::json!({
            "key": "PROJ-1", "subject": "s", "to": ["Reporter"],
        }))
        .is_err());
    }

    /// `jira_notify`, driven through `create_client()`.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_notify_handler_sends_and_reports_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/notify"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let srv = JiraiyaServer::new();
        let result = srv
            .jira_notify(Parameters(notify_params(false)))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));

        let mut params = notify_params(false);
        params.subject = " ".into();
        let err = srv.jira_notify(Parameters(params)).await.unwrap_err();
        assert!(err.message.contains("needs a subject"), "{}", err.message);
    }

    // ── assign ─────────────────────────────────────────────────────

    const ASSIGN_ACCOUNT: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn assign_params(user: &str, dry_run: bool) -> AssignParams {
        AssignParams {
            key: "PROJ-1".into(),
            user: user.into(),
            dry_run,
        }
    }

    #[tokio::test]
    async fn assign_yaml_sends_the_assignee_and_reports_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"accountId": ASSIGN_ACCOUNT, "displayName": "Me"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/assignee"))
            .and(body_json(serde_json::json!({"accountId": ASSIGN_ACCOUNT})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = assign_yaml(&mock_client(&server.uri()), &assign_params("me", false))
            .await
            .unwrap();
        assert_eq!(
            yaml,
            format!(
                "status: ok\nkey: PROJ-1\nassignee: user\naccount_id: {ASSIGN_ACCOUNT}\n\
                 display_name: Me\n"
            )
        );
    }

    #[tokio::test]
    async fn assign_yaml_dry_run_returns_the_request_without_sending() {
        let server = MockServer::start().await;
        let yaml = assign_yaml(&mock_client(&server.uri()), &assign_params("none", true))
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\nmethod: PUT\npath: /rest/api/3/issue/PROJ-1/assignee\nbody:\n  \
             accountId: null\n"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn assign_params_default_to_no_dry_run() {
        let params: AssignParams =
            serde_json::from_value(serde_json::json!({"key": "PROJ-1", "user": "me"})).unwrap();
        assert!(!params.dry_run);
        assert!(
            serde_json::from_value::<AssignParams>(serde_json::json!({"key": "PROJ-1"})).is_err()
        );
    }

    /// `jira_assign`, driven through `create_client()`.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_assign_handler_assigns_and_reports_errors() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/assignee"))
            .and(body_json(serde_json::json!({"accountId": "-1"})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let srv = JiraiyaServer::new();
        let result = srv
            .jira_assign(Parameters(assign_params("default", false)))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));

        let err = srv
            .jira_assign(Parameters(assign_params(" ", false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("Name the assignee"), "{}", err.message);
    }

    // ── links ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn link_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "issuelinks": [
                        {
                            "id": "10001",
                            "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                            "outwardIssue": {"key": "PROJ-2", "fields": {"summary": "downstream"}}
                        },
                        {
                            "id": "10002",
                            "type": {"name": "Relates", "inward": "relates to", "outward": "relates to"},
                            "inwardIssue": {"key": "PROJ-3", "fields": {"summary": "upstream"}}
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_list_yaml(&client, "PROJ-1").await.unwrap();
        assert!(yaml.contains("Blocks"));
        assert!(yaml.contains("PROJ-2"));
        assert!(yaml.contains("PROJ-3"));
        assert!(yaml.contains("inward"));
        assert!(yaml.contains("outward"));
    }

    #[tokio::test]
    async fn link_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("missing"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = link_list_yaml(&client, "NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn link_remote_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 10001,
                    "globalId": "system=https://example.atlassian.net/wiki&id=12345",
                    "relationship": "mentioned in",
                    "object": {
                        "url": "https://example.atlassian.net/wiki/page/1",
                        "title": "Design doc",
                        "icon": {"url16x16": "https://example.atlassian.net/icons/page.png"}
                    }
                }
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_remote_list_yaml(&client, "PROJ-1").await.unwrap();
        assert!(yaml.contains("10001"));
        assert!(yaml.contains("mentioned in"));
        assert!(yaml.contains("Design doc"));
        assert!(yaml.contains("global_id"));
    }

    #[tokio::test]
    async fn link_remote_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1/remotelink"))
            .respond_with(ResponseTemplate::new(404).set_body_string("missing"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = link_remote_list_yaml(&client, "NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn link_remote_create_yaml_returns_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 10010})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_remote_create_yaml(
            &client,
            "PROJ-1",
            "https://x/doc",
            "Doc",
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(yaml, "status: ok\nid: '10010'\nupdated: false\n");
    }

    /// Jira answers `200 OK` when the global ID named an existing link.
    #[tokio::test]
    async fn link_remote_create_yaml_reports_an_update() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
            .and(body_partial_json(serde_json::json!({"globalId": "g"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 10010})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_remote_create_yaml(
            &client,
            "PROJ-1",
            "https://x/doc",
            "Doc",
            None,
            None,
            Some("g"),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(yaml, "status: ok\nid: '10010'\nupdated: true\n");
    }

    #[tokio::test]
    async fn link_remote_create_yaml_dry_run_previews_without_api() {
        // No mock: a real POST would fail the connection.
        let client = mock_client("http://127.0.0.1:1");
        let yaml = link_remote_create_yaml(
            &client,
            "PROJ-1",
            "https://x/doc",
            "Doc",
            Some("s"),
            Some("relates to"),
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert!(yaml.contains("POST"));
        assert!(yaml.contains("/rest/api/3/issue/PROJ-1/remotelink"));
    }

    /// The dry-run preview includes the optional `globalId` / `summary` /
    /// `relationship` fields when supplied.
    #[tokio::test]
    async fn link_remote_create_yaml_dry_run_includes_global_id() {
        let client = mock_client("http://127.0.0.1:1");
        let yaml = link_remote_create_yaml(
            &client,
            "PROJ-1",
            "https://x/doc",
            "Doc",
            Some("summary text"),
            Some("relates to"),
            Some("sys=example/doc"),
            None,
            true,
        )
        .await
        .unwrap();
        assert!(yaml.contains("globalId"));
        assert!(yaml.contains("sys=example/doc"));
        assert!(yaml.contains("relates to"));
    }

    #[tokio::test]
    async fn link_remote_create_yaml_dry_run_includes_application() {
        let client = mock_client("http://127.0.0.1:1");
        let app = JiraRemoteIssueLinkApplication {
            app_type: Some("com.atlassian.confluence".to_string()),
            name: Some("System Confluence".to_string()),
        };
        let yaml = link_remote_create_yaml(
            &client,
            "PROJ-1",
            "https://example.atlassian.net/wiki/spaces/ENG/pages/42/Spec",
            "Spec",
            None,
            Some("Wiki Page"),
            Some("pageId=42"),
            Some(&app),
            true,
        )
        .await
        .unwrap();
        assert!(yaml.contains("com.atlassian.confluence"), "{yaml}");
        assert!(yaml.contains("System Confluence"), "{yaml}");
    }

    #[tokio::test]
    async fn link_confluence_yaml_creates_updates_and_previews() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "42",
                "title": "Design Spec",
                "_links": { "webui": "/spaces/ENG/pages/42/Design+Spec" }
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let dry = link_confluence_yaml(
            &client,
            &LinkConfluenceParams {
                key: "PROJ-1".to_string(),
                page_id: "42".to_string(),
                title: None,
                summary: Some("Note".to_string()),
                relationship: None,
                app_id: Some("app-1".to_string()),
                application_name: None,
                dry_run: true,
            },
        )
        .await
        .unwrap();
        assert!(dry.contains("/rest/api/3/issue/PROJ-1/remotelink"), "{dry}");
        assert!(dry.contains("appId=app-1&pageId=42"), "{dry}");
        assert!(dry.contains("com.atlassian.confluence"), "{dry}");

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 30010})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let created = link_confluence_yaml(
            &client,
            &LinkConfluenceParams {
                key: "PROJ-1".to_string(),
                page_id: "42".to_string(),
                title: Some("Custom Spec".to_string()),
                summary: None,
                relationship: Some("mentioned in".to_string()),
                app_id: None,
                application_name: Some("Engineering Wiki".to_string()),
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert!(created.contains("status: ok"), "{created}");
        assert!(created.contains("id: '30010'"), "{created}");
        assert!(created.contains("updated: false"), "{created}");
        assert!(created.contains("page_id: '42'"), "{created}");
        assert!(created.contains("title: Custom Spec"), "{created}");
        assert!(created.contains("global_id: pageId=42"), "{created}");
    }

    #[tokio::test]
    async fn link_remote_delete_yaml_requires_confirm_true() {
        let client = mock_client("http://127.0.0.1:1");
        let err = link_remote_delete_yaml(&client, "PROJ-1", "10010", false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete remote link 10010 on PROJ-1"));
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn link_remote_delete_yaml_with_confirm_calls_api() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink/10010"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_remote_delete_yaml(&client, "PROJ-1", "10010", true, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn link_remote_delete_yaml_dry_run_names_the_link_without_confirm() {
        let server = MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/issue/PROJ-1/remotelink/10010",
            serde_json::json!({"id": 10010, "object": {"url": "https://example.com", "title": "Design doc"}}),
        )
        .await;
        let client = mock_client(&server.uri());
        let yaml = link_remote_delete_yaml(&client, "PROJ-1", "10010", false, true)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\n\
             outcome: Remote link 10010 on PROJ-1 (Design doc) would be deleted.\n\
             method: DELETE\n\
             path: /rest/api/3/issue/PROJ-1/remotelink/10010\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: the dry runs of both link removals fail on a
    /// link that does not exist, with a refusal that does not ask for
    /// `confirm`, and send nothing but the read.
    #[tokio::test]
    async fn link_dry_runs_refuse_a_missing_link() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let err = link_remote_delete_yaml(&client, "PROJ-1", "99999", false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Remote link 99999 on PROJ-1 does not exist"),
            "{err}"
        );
        let err = link_remove_yaml(&client, "99999", false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Link 99999 does not exist"), "{err}");
        assert!(!err.contains("confirm"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn link_types_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issueLinkType"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issueLinkTypes": [
                    {"id": "1", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                    {"id": "2", "name": "Duplicates", "inward": "is duplicated by", "outward": "duplicates"}
                ]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let yaml = link_types_yaml(&client, &cache).await.unwrap();
        assert!(yaml.contains("Blocks"));
        assert!(yaml.contains("Duplicates"));
    }

    #[tokio::test]
    async fn link_types_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issueLinkType"))
            .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let err = link_types_yaml(&client, &cache).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn link_remove_yaml_requires_confirm_true() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let err = link_remove_yaml(&client, "12345", false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"));
    }

    #[tokio::test]
    async fn link_remove_yaml_with_confirm_calls_api() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issueLink/12345"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_remove_yaml(&client, "12345", true, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn link_remove_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issueLink/99"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = link_remove_yaml(&client, "99", true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn link_create_yaml_calls_api() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_create_yaml(&client, "Blocks", "PROJ-1", "PROJ-2", None, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn link_create_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(400).set_body_string("Bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = link_create_yaml(&client, "Bad", "PROJ-1", "PROJ-2", None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn link_create_yaml_sends_a_comment_and_warns_of_customers() {
        for dry_run in [true, false] {
            let server = MockServer::start().await;
            mount_project_type(&server, "PROJ-1", "service_desk").await;
            mount_project_type(&server, "PROJ-2", "software").await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issueLink"))
                .and(body_partial_json(serde_json::json!({
                    "comment": {"body": {"type": "doc"}},
                    "inwardIssue": {"key": "PROJ-1"},
                })))
                .respond_with(ResponseTemplate::new(201))
                .expect(u64::from(!dry_run))
                .mount(&server)
                .await;
            let client = mock_client(&server.uri());
            let (yaml, warned) = crate::atlassian::warnings::collect(link_create_yaml(
                &client,
                "Blocks",
                "PROJ-1",
                "PROJ-2",
                Some("note"),
                dry_run,
            ))
            .await;
            let yaml = yaml.unwrap();
            if dry_run {
                assert!(
                    yaml.contains(
                        "outcome: The link would be created, and the comment added to PROJ-1."
                    ),
                    "{yaml}"
                );
                assert!(yaml.contains("text: note"), "{yaml}");
            } else {
                assert_eq!(yaml, "status: ok\n");
            }
            let [warning] = warned.as_slice() else {
                panic!("{warned:?}")
            };
            assert!(
                warning.contains("PROJ-1 is in a Jira Service Management"),
                "{warning}"
            );
            assert!(
                warning.ends_with(
                    "create the link without `comment` and add the note with `jira_comment` \
                     (`action: \"add\"`, `internal: true`)"
                ),
                "{warning}"
            );
        }
    }

    /// The tool passes its `comment` on, and a blank one sends nothing.
    #[tokio::test]
    async fn link_create_yaml_refuses_a_blank_comment() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let error = link_create_yaml(&client, "Blocks", "PROJ-1", "PROJ-2", Some(" "), false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("`comment`"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
        let params: LinkCreateParams = serde_json::from_value(serde_json::json!({
            "link_type": "Blocks", "inward": "PROJ-1", "outward": "PROJ-2", "comment": "note"
        }))
        .unwrap();
        assert_eq!(params.comment.as_deref(), Some("note"));
    }

    #[tokio::test]
    async fn link_parent_yaml_calls_api() {
        let server = MockServer::start().await;
        // The child issue (`PROJ-2`) is the one PUT-updated with the parent field.
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-2"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_parent_yaml(&client, Some("EPIC-1"), "PROJ-2", false, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn link_parent_yaml_removes_the_parent() {
        // Issue #215.
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-2"))
            .and(body_json(serde_json::json!({"fields": {"parent": null}})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_parent_yaml(&client, None, "PROJ-2", true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\n");
    }

    #[test]
    fn link_parent_params_take_remove_in_place_of_parent() {
        let params: LinkParentParams =
            serde_json::from_value(serde_json::json!({"child": "PROJ-2", "remove": true})).unwrap();
        assert_eq!(params.parent, None);
        assert!(params.remove);
        let params: LinkParentParams =
            serde_json::from_value(serde_json::json!({"parent": "EPIC-1", "child": "PROJ-2"}))
                .unwrap();
        assert_eq!(params.parent.as_deref(), Some("EPIC-1"));
        assert!(!params.remove);
    }

    #[tokio::test]
    async fn link_parent_yaml_needs_a_parent_or_remove_but_not_both() {
        let client = mock_client("http://127.0.0.1:1");
        for dry_run in [false, true] {
            let both = link_parent_yaml(&client, Some("EPIC-1"), "PROJ-2", true, dry_run)
                .await
                .unwrap_err();
            assert!(both.to_string().contains("not both"), "{both}");
            for parent in [None, Some(""), Some(" ")] {
                let neither = link_parent_yaml(&client, parent, "PROJ-2", false, dry_run)
                    .await
                    .unwrap_err();
                assert_eq!(
                    neither.to_string(),
                    "Give `parent` to set the parent, or `remove: true` to remove it."
                );
            }
        }
        // An empty `parent` beside `remove: true` is no parent.
        let server = MockServer::start().await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Story").await;
        let client = mock_client(&server.uri());
        let yaml = link_parent_yaml(&client, Some(""), "PROJ-2", true, true)
            .await
            .unwrap();
        assert!(yaml.contains("parent: null"), "{yaml}");
    }

    #[tokio::test]
    async fn link_parent_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-2"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = link_parent_yaml(&client, Some("EPIC-1"), "PROJ-2", false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── link dry_run (issue #1048) ──────────────────────────────────
    //
    // The unreachable `http://127.0.0.1:1` client is the short-circuit proof:
    // a dry-run returns the would-be request instead of making a network call.

    #[tokio::test]
    async fn link_remove_yaml_dry_run_previews_without_confirm_or_api() {
        let server = MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/issueLink/12345",
            serde_json::json!({
                "id": "12345",
                "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                "inwardIssue": {"key": "PROJ-1"},
                "outwardIssue": {"key": "PROJ-2"}
            }),
        )
        .await;
        let client = mock_client(&server.uri());
        // `confirm = false`: a dry-run neither requires the destructive guard
        // nor performs the DELETE; it reads the link to name it.
        let yaml = link_remove_yaml(&client, "12345", false, true)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\n\
             outcome: Link 12345 (PROJ-1 blocks PROJ-2) would be removed.\n\
             method: DELETE\n\
             path: /rest/api/3/issueLink/12345\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn link_create_yaml_dry_run_previews_without_api() {
        let client = mock_client("http://127.0.0.1:1");
        let yaml = link_create_yaml(&client, "Blocks", "PROJ-1", "PROJ-2", None, true)
            .await
            .unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("path: /rest/api/3/issueLink"));
        assert!(yaml.contains("Blocks"));
        assert!(yaml.contains("PROJ-1"));
        assert!(yaml.contains("PROJ-2"));
    }

    #[tokio::test]
    async fn link_parent_yaml_dry_run_reads_what_it_checks_and_writes_nothing() {
        let server = MockServer::start().await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Task").await;
        crate::test_support::mount_issue_place(&server, "EPIC-1", "Epic").await;
        // An epic of another project, whose style decides (rust-works/jiraiya#705).
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/EPIC"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "1", "key": "EPIC", "name": "Epics", "style": "classic", "issueTypes": [],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = link_parent_yaml(&client, Some("EPIC-1"), "PROJ-2", false, true)
            .await
            .unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: PUT"));
        // The child issue (`PROJ-2`) is the one PUT-updated with the parent field.
        assert!(yaml.contains("path: /rest/api/3/issue/PROJ-2"));
        assert!(yaml.contains("EPIC-1"));
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        assert_eq!(requests.len(), 3);
    }

    #[tokio::test]
    async fn link_parent_yaml_dry_run_refuses_what_jira_would() {
        // Issue rust-works/jiraiya#674.
        let server = MockServer::start().await;
        crate::test_support::mount_issue_place(&server, "PROJ-1", "Task").await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Sub-task").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-9"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        for (parent, child, remove, wanted) in [
            (
                Some("PROJ-9"),
                "PROJ-1",
                false,
                "the parent PROJ-9 does not exist",
            ),
            (Some("PROJ-2"), "PROJ-1", false, "PROJ-2 is a sub-task"),
            (Some("10001"), "PROJ-1", false, "not an issue ID"),
            (
                None,
                "PROJ-2",
                true,
                "a sub-task's parent cannot be removed",
            ),
        ] {
            let err = link_parent_yaml(&client, parent, child, remove, true)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(wanted), "{parent:?}: {err:#}");
        }
    }

    #[tokio::test]
    async fn link_parent_yaml_dry_run_previews_a_removal() {
        let server = MockServer::start().await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Story").await;
        let client = mock_client(&server.uri());
        let yaml = link_parent_yaml(&client, None, "PROJ-2", true, true)
            .await
            .unwrap();
        let preview: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(
            preview,
            serde_json::json!({
                "dry_run": true,
                "method": "PUT",
                "path": "/rest/api/3/issue/PROJ-2",
                "body": {"fields": {"parent": null}}
            })
        );
    }

    // ── worklogs ───────────────────────────────────────────────────

    #[tokio::test]
    async fn worklog_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "worklogs": [{
                    "id": "w1",
                    "author": {
                        "displayName": "Alice",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                    },
                    "timeSpent": "1h",
                    "timeSpentSeconds": 3600,
                    "started": "2026-04-21T00:00:00.000+0000"
                }]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = worklog_list_yaml(&client, "PROJ-1", 50).await.unwrap();
        // Issue #361: the author comes with their account ID.
        assert!(
            yaml.contains(
                "author: Alice\n  author_account_id: 123456:00000000-0000-0000-0000-00000000000a\n"
            ),
            "{yaml}"
        );
        assert!(yaml.contains("1h"));
    }

    /// A comment that cannot be rendered as JFM is marked, not omitted, so
    /// the worklog does not read as having no comment.
    #[tokio::test]
    async fn worklog_list_yaml_marks_an_unrenderable_comment() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "worklogs": [{
                    "id": "100",
                    "comment": {"version": 1, "type": "doc", "content": [{"content": []}]}
                }]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let (yaml, reported) =
            crate::atlassian::warnings::collect(worklog_list_yaml(&client, "PROJ-1", 50)).await;
        let yaml = yaml.unwrap();
        assert_eq!(
            reported,
            [
                "worklog 100 on PROJ-1 has a comment that could not be rendered as JFM \
                 (missing field `type`); writing a comment to the worklog replaces it"
            ]
        );
        let listed: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        let worklog = &listed["worklogs"][0];
        assert!(worklog.get("comment").is_none(), "{yaml}");
        assert_eq!(
            worklog["comment_unrendered"],
            "the worklog has a comment that could not be rendered as JFM: missing field `type`"
        );
    }

    #[tokio::test]
    async fn worklog_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = worklog_list_yaml(&client, "PROJ-1", 50).await.unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    /// The answer carries the new worklog's ID, time spent and the
    /// restriction Jira applied, next to `status: ok` (#318).
    #[tokio::test]
    async fn worklog_add_yaml_returns_the_new_worklog() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(header("content-type", "application/json"))
            .and(body_json(serde_json::json!({
                "timeSpent": "2h",
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(crate::test_support::worklog_reply(
                201,
                Some(serde_json::json!({
                    "type": "role",
                    "value": "Administrators",
                    "identifier": "Administrators"
                })),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let options = WorklogWriteOptions {
            visibility: Some(JiraVisibilityChange::Restrict(JiraVisibility {
                ty: JiraVisibilityType::Role,
                target: JiraVisibilityTarget::Name("Administrators".to_string()),
            })),
            ..WorklogWriteOptions::default()
        };
        let yaml = worklog_add_yaml(&client, "PROJ-1", "2h", None, None, &options)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "status: ok\n\
             id: '10010'\n\
             author: Alice\n\
             author_account_id: 123456:00000000-0000-0000-0000-00000000000a\n\
             time_spent: 2h\n\
             time_spent_seconds: 7200\n\
             started: 2026-04-16T09:00:00.000+0000\n\
             visibility:\n  \
               type: role\n  \
               value: Administrators\n  \
               identifier: Administrators\n"
        );
    }

    #[tokio::test]
    async fn worklog_add_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = worklog_add_yaml(
            &client,
            "PROJ-1",
            "1h",
            None,
            None,
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    /// Jira wrote the worklog but its answer cannot be read: the error says to
    /// check before trying again, naming the MCP tool (#358).
    #[tokio::test]
    async fn worklog_writes_with_an_unreadable_answer_name_the_mcp_list() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(201).set_body_string("created"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_string("updated"))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let options = WorklogWriteOptions::default();

        let err = worklog_add_yaml(&client, "PROJ-1", "1h", None, None, &options)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("(MCP: `jira_worklog_list` with `limit: 0`)"),
            "{err:#}"
        );
        let err = worklog_update_yaml(&client, "PROJ-1", "10010", Some("1h"), None, None, &options)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("check it with `jira worklog list` (MCP: `jira_worklog_list`)"),
            "{err:#}"
        );
    }

    /// The answer carries the updated worklog as Jira returned it (#318).
    #[tokio::test]
    async fn worklog_update_yaml_returns_the_updated_worklog() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/10010"))
            .and(body_json(serde_json::json!({"timeSpent": "2h"})))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = worklog_update_yaml(
            &client,
            "PROJ-1",
            "10010",
            Some("2h"),
            None,
            None,
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "status: ok\n\
             id: '10010'\n\
             author: Alice\n\
             author_account_id: 123456:00000000-0000-0000-0000-00000000000a\n\
             time_spent: 2h\n\
             time_spent_seconds: 7200\n\
             started: 2026-04-16T09:00:00.000+0000\n"
        );
    }

    /// `started` is sent in Jira's form: RFC 3339 with its offset, and a time
    /// without one in the profile's time zone (#320).
    #[tokio::test]
    async fn worklog_add_and_update_yaml_convert_started() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"timeZone": "Australia/Sydney"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(body_json(serde_json::json!({
                "timeSpent": "1h",
                "started": "2026-11-29T09:00:00.000+0000"
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .and(body_json(
                serde_json::json!({"started": "2026-06-01T09:00:00.000+1000"}),
            ))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let options = WorklogWriteOptions::default();
        worklog_add_yaml(
            &client,
            "PROJ-1",
            "1h",
            Some("2026-11-29T09:00:00Z"),
            None,
            &options,
        )
        .await
        .unwrap();
        worklog_update_yaml(
            &client,
            "PROJ-1",
            "100",
            None,
            Some("2026-06-01T09:00:00"),
            None,
            &options,
        )
        .await
        .unwrap();
    }

    /// A JFM worklog comment and the ADF it is sent as.
    const WORKLOG_JFM: &str = "Fixed `a_b` in *main*";

    fn worklog_adf() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Fixed "},
                    {"type": "text", "text": "a_b", "marks": [{"type": "code"}]},
                    {"type": "text", "text": " in "},
                    {"type": "text", "text": "main", "marks": [{"type": "em"}]}
                ]
            }]
        })
    }

    /// JFM that converts but fails ADF validation.
    const BAD_WORKLOG_JFM: &str = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";

    #[tokio::test]
    async fn worklog_add_yaml_sends_the_comment_as_adf() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(body_json(serde_json::json!({
                "timeSpent": "1h",
                "comment": worklog_adf()
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        worklog_add_yaml(
            &client,
            "PROJ-1",
            "1h",
            None,
            Some(WORKLOG_JFM),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worklog_update_yaml_sends_the_comment_as_adf() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .and(body_json(serde_json::json!({"comment": worklog_adf()})))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        worklog_update_yaml(
            &client,
            "PROJ-1",
            "100",
            None,
            None,
            Some(WORKLOG_JFM),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worklog_add_and_update_yaml_refuse_a_mark_jira_refuses() {
        let client = mock_client("http://127.0.0.1:1");
        let options = WorklogWriteOptions::default();
        let wide = Some("***\n{breakout=wide}\n");
        let errors = [
            worklog_add_yaml(&client, "PROJ-1", "1h", None, wide, &options)
                .await
                .unwrap_err(),
            worklog_update_yaml(&client, "PROJ-1", "100", None, None, wide, &options)
                .await
                .unwrap_err(),
        ];
        for err in errors {
            assert!(err.to_string().contains("`breakout` on a `rule`"), "{err}");
        }
    }

    #[tokio::test]
    async fn worklog_add_and_update_yaml_reject_invalid_comments_before_call() {
        let client = mock_client("http://127.0.0.1:1");
        let err = worklog_add_yaml(
            &client,
            "PROJ-1",
            "1h",
            None,
            Some(BAD_WORKLOG_JFM),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
        let err = worklog_update_yaml(
            &client,
            "PROJ-1",
            "100",
            None,
            None,
            Some(BAD_WORKLOG_JFM),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
    }

    /// The comment `jira_worklog_list` returns, sent back to
    /// `jira_worklog_update`, is stored unchanged.
    #[tokio::test]
    async fn worklog_list_then_update_leaves_the_comment_unchanged() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "worklogs": [{"id": "100", "comment": worklog_adf()}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .and(body_json(serde_json::json!({"comment": worklog_adf()})))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = worklog_list_yaml(&client, "PROJ-1", 50).await.unwrap();
        let listed: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        let comment = listed["worklogs"][0]["comment"].as_str().unwrap();
        assert_eq!(comment, WORKLOG_JFM);
        worklog_update_yaml(
            &client,
            "PROJ-1",
            "100",
            None,
            None,
            Some(comment),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worklog_update_yaml_without_fields_errors_before_call() {
        let client = mock_client("http://127.0.0.1:1");
        let err = worklog_update_yaml(
            &client,
            "PROJ-1",
            "100",
            None,
            None,
            None,
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    #[tokio::test]
    async fn worklog_delete_yaml_without_confirm_refuses() {
        let client = mock_client("http://127.0.0.1:1");
        let err = worklog_delete_yaml(
            &client,
            "PROJ-1",
            "100",
            false,
            &WorklogWriteOptions::default(),
            false,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete worklog 100 on PROJ-1"));
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn worklog_delete_yaml_with_confirm_deletes() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = worklog_delete_yaml(
            &client,
            "PROJ-1",
            "100",
            true,
            &WorklogWriteOptions::default(),
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("ok"));
    }

    // ── worklog estimate, notification and visibility ─────────────

    fn restrict(ty: JiraVisibilityType, target: JiraVisibilityTarget) -> JiraVisibilityChange {
        JiraVisibilityChange::Restrict(JiraVisibility { ty, target })
    }

    #[test]
    fn worklog_params_take_the_new_options_with_jira_defaults() {
        let add: WorklogAddParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1", "time_spent": "1h"
        }))
        .unwrap();
        assert_eq!(add.write_options().unwrap(), WorklogWriteOptions::default());

        let add: WorklogAddParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "time_spent": "1h",
            "adjust_estimate": "manual",
            "reduce_by": "30m",
            "notify_users": false,
            "visibility": {"type": "role", "value": "Developers"}
        }))
        .unwrap();
        assert_eq!(
            add.write_options().unwrap(),
            WorklogWriteOptions {
                estimate: Some(WorklogEstimate::Manual("30m".to_string())),
                notify_users: false,
                visibility: Some(restrict(
                    JiraVisibilityType::Role,
                    JiraVisibilityTarget::Name("Developers".to_string()),
                )),
            }
        );

        let update: WorklogUpdateParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "worklog_id": "1",
            "adjust_estimate": "new",
            "new_estimate": "3h",
            "visibility": {"type": "group", "identifier": "0000-group-id"}
        }))
        .unwrap();
        assert_eq!(
            update.write_options().unwrap(),
            WorklogWriteOptions {
                estimate: Some(WorklogEstimate::New("3h".to_string())),
                notify_users: true,
                visibility: Some(restrict(
                    JiraVisibilityType::Group,
                    JiraVisibilityTarget::Id("0000-group-id".to_string()),
                )),
            }
        );
        // An update has no `manual` mode in its schema.
        assert!(
            serde_json::from_value::<WorklogUpdateParams>(serde_json::json!({
                "key": "PROJ-1", "worklog_id": "1", "adjust_estimate": "manual"
            }))
            .is_err()
        );

        let delete: WorklogDeleteParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "worklog_id": "1",
            "confirm": true,
            "adjust_estimate": "manual",
            "increase_by": "1h",
            "notify_users": false
        }))
        .unwrap();
        assert_eq!(
            delete.write_options().unwrap(),
            WorklogWriteOptions {
                estimate: Some(WorklogEstimate::Manual("1h".to_string())),
                notify_users: false,
                visibility: None,
            }
        );
    }

    #[test]
    fn worklog_params_map_every_mode() {
        use WorklogEstimateMode as M;
        for (param, mode) in [
            (WorklogAdjustEstimate::Auto, M::Auto),
            (WorklogAdjustEstimate::Leave, M::Leave),
            (WorklogAdjustEstimate::New, M::New),
            (WorklogAdjustEstimate::Manual, M::Manual),
        ] {
            assert_eq!(WorklogEstimateMode::from(param), mode);
        }
        for (param, mode) in [
            (WorklogUpdateAdjustEstimate::Auto, M::Auto),
            (WorklogUpdateAdjustEstimate::Leave, M::Leave),
            (WorklogUpdateAdjustEstimate::New, M::New),
        ] {
            assert_eq!(WorklogEstimateMode::from(param), mode);
        }
    }

    #[test]
    fn worklog_params_refuse_bad_combinations() {
        let add: WorklogAddParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1", "time_spent": "1h", "new_estimate": "2h"
        }))
        .unwrap();
        let err = add.write_options().unwrap_err().to_string();
        assert!(err.contains("MCP `adjust_estimate: new`"), "{err}");

        let add: WorklogAddParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "time_spent": "1h",
            "visibility": {"type": "group", "value": " "}
        }))
        .unwrap();
        let err = add.write_options().unwrap_err().to_string();
        assert_eq!(err, "the group to restrict the worklog to is blank");

        let update: WorklogUpdateParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "worklog_id": "1",
            "visibility": {"type": "role", "identifier": "10002"}
        }))
        .unwrap();
        let err = update.write_options().unwrap_err().to_string();
        assert!(err.contains("a project role is given by name"), "{err}");

        let delete: WorklogDeleteParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1", "worklog_id": "1", "adjust_estimate": "new"
        }))
        .unwrap();
        let err = delete.write_options().unwrap_err().to_string();
        assert!(
            err.contains("needs `--new-estimate` (MCP `new_estimate`)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn worklog_update_yaml_takes_a_restriction_alone() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .and(query_param("adjustEstimate", "leave"))
            .and(body_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Developers"}
            })))
            .respond_with(crate::test_support::worklog_reply(
                200,
                Some(serde_json::json!({"type": "role", "value": "Developers"})),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Leave),
            notify_users: true,
            visibility: Some(restrict(
                JiraVisibilityType::Role,
                JiraVisibilityTarget::Name("Developers".to_string()),
            )),
        };
        let yaml = worklog_update_yaml(
            &mock_client(&server.uri()),
            "PROJ-1",
            "100",
            None,
            None,
            None,
            &options,
        )
        .await
        .unwrap();
        assert!(yaml.contains("ok"));
    }

    /// `jira_worklog_add` fails, naming the new worklog, when Jira's answer
    /// does not carry the restriction asked for.
    #[tokio::test]
    async fn worklog_add_yaml_fails_when_jira_ignores_the_restriction() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(body_json(serde_json::json!({
                "timeSpent": "1h",
                "visibility": {"type": "role", "value": "Developers"}
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        let options = WorklogWriteOptions {
            visibility: Some(restrict(
                JiraVisibilityType::Role,
                JiraVisibilityTarget::Name("Developers".to_string()),
            )),
            ..WorklogWriteOptions::default()
        };
        let err = worklog_add_yaml(
            &mock_client(&server.uri()),
            "PROJ-1",
            "1h",
            None,
            None,
            &options,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with(
                "Jira added worklog 10010 to PROJ-1 but did not restrict it to role Developers"
            ),
            "{err}"
        );
        // An MCP caller is pointed at the MCP tools (#335).
        assert!(
            err.ends_with(
                "Restrict it with `jira_worklog_update` (`visibility`) or remove it with \
                 `jira_worklog_delete`"
            ),
            "{err}"
        );
    }

    /// `jira_worklog_update` fails when Jira's answer keeps a restriction
    /// asked to be removed.
    #[tokio::test]
    async fn worklog_update_yaml_fails_when_jira_keeps_a_removed_restriction() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/10010"))
            .and(body_json(serde_json::json!({"visibility": null})))
            .respond_with(crate::test_support::worklog_reply(
                200,
                Some(serde_json::json!({"type": "role", "value": "Developers"})),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let options = WorklogWriteOptions {
            visibility: Some(JiraVisibilityChange::Remove),
            ..WorklogWriteOptions::default()
        };
        let err = worklog_update_yaml(
            &mock_client(&server.uri()),
            "PROJ-1",
            "10010",
            None,
            None,
            None,
            &options,
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Jira updated worklog 10010 on PROJ-1 but kept its restriction to role Developers, \
             so only they can see it. Try clearing it again with `jira_worklog_update` \
             (`clear_visibility: true`) or delete the worklog with `jira_worklog_delete`"
        );
    }

    /// `clear_visibility: true` is something to update on its own, and goes
    /// out as `"visibility": null`; it is refused alongside `visibility`.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_worklog_update_handler_clears_visibility() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .and(body_json(serde_json::json!({"visibility": null})))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let params = |visibility: Option<serde_json::Value>| {
            let mut json = serde_json::json!({
                "key": "PROJ-1", "worklog_id": "100", "clear_visibility": true
            });
            if let Some(visibility) = visibility {
                json["visibility"] = visibility;
            }
            serde_json::from_value::<WorklogUpdateParams>(json).unwrap()
        };
        let both = JiraiyaServer::new()
            .jira_worklog_update(Parameters(params(Some(
                serde_json::json!({"type": "role", "value": "Developers"}),
            ))))
            .await;
        let err = both.unwrap_err();
        assert!(
            err.message.contains("`clear_visibility: true`"),
            "{}",
            err.message
        );
        let r = JiraiyaServer::new()
            .jira_worklog_update(Parameters(params(None)))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test]
    async fn worklog_update_yaml_takes_a_new_estimate_alone() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .and(query_param("adjustEstimate", "new"))
            .and(query_param("newEstimate", "1d"))
            .and(body_json(serde_json::json!({})))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let leave = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Leave),
            ..WorklogWriteOptions::default()
        };
        let err = worklog_update_yaml(&client, "PROJ-1", "100", None, None, None, &leave)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Nothing to update"), "{err}");
        let new = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::New("1d".to_string())),
            ..WorklogWriteOptions::default()
        };
        worklog_update_yaml(&client, "PROJ-1", "100", None, None, None, &new)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_worklog_add_handler_sends_the_options() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(query_param("adjustEstimate", "new"))
            .and(query_param("newEstimate", "2d 4h"))
            .and(query_param("notifyUsers", "false"))
            .and(body_json(serde_json::json!({
                "timeSpent": "1h",
                "visibility": {"type": "group", "value": "team"}
            })))
            .respond_with(crate::test_support::worklog_reply(
                201,
                Some(serde_json::json!({"type": "group", "value": "team"})),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_worklog_add(Parameters(WorklogAddParams {
                key: "PROJ-1".to_string(),
                time_spent: "1h".to_string(),
                started: None,
                comment: None,
                adjust_estimate: Some(WorklogAdjustEstimate::New),
                new_estimate: Some("2d 4h".to_string()),
                reduce_by: None,
                notify_users: false,
                visibility: Some(JiraVisibilityParam {
                    ty: JiraVisibilityKind::Group,
                    value: Some("team".to_string()),
                    identifier: None,
                }),
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_worklog_handlers_refuse_bad_options_without_a_request() {
        let server = MockServer::start().await;
        let (_g, _home) = handler_env(&server);
        let add = JiraiyaServer::new()
            .jira_worklog_add(Parameters(WorklogAddParams {
                key: "PROJ-1".to_string(),
                time_spent: "1h".to_string(),
                started: None,
                comment: None,
                adjust_estimate: Some(WorklogAdjustEstimate::Manual),
                new_estimate: None,
                reduce_by: None,
                notify_users: true,
                visibility: None,
            }))
            .await;
        let update = JiraiyaServer::new()
            .jira_worklog_update(Parameters(WorklogUpdateParams {
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                time_spent: Some("2h".to_string()),
                started: None,
                comment: None,
                adjust_estimate: None,
                new_estimate: Some("3h".to_string()),
                notify_users: true,
                visibility: None,
                clear_visibility: false,
            }))
            .await;
        let delete = JiraiyaServer::new()
            .jira_worklog_delete(Parameters(WorklogDeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                confirm: true,
                adjust_estimate: None,
                new_estimate: None,
                increase_by: Some("1h".to_string()),
                notify_users: true,
            }))
            .await;
        for result in [add, update, delete] {
            assert!(result.is_err() || result.unwrap().is_error == Some(true));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── labels ─────────────────────────────────────────────────────

    /// Mounts issue `PROJ-1` with the labels `old` and `stale`.
    async fn mount_issue_labels(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "labels"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"labels": ["old", "stale"]}})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn label_add_yaml_sends_only_new_labels_and_reports_both() {
        let server = MockServer::start().await;
        mount_issue_labels(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "update": {"labels": [{"add": "backend"}, {"add": "old"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = label_add_yaml(
            &client,
            "PROJ-1",
            &["backend".to_string(), "old".to_string(), String::new()],
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "status: ok\nkey: PROJ-1\nadded:\n- backend\nalready_present:\n- old\n"
        );
    }

    #[tokio::test]
    async fn label_remove_yaml_sends_only_present_labels_and_reports_both() {
        let server = MockServer::start().await;
        mount_issue_labels(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "update": {"labels": [{"remove": "stale"}, {"remove": "not-there"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = label_remove_yaml(
            &client,
            "PROJ-1",
            &["stale".to_string(), "not-there".to_string()],
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "status: ok\nkey: PROJ-1\nremoved:\n- stale\nnot_present:\n- not-there\n"
        );
    }

    #[tokio::test]
    async fn label_remove_yaml_of_absent_labels_sends_no_update() {
        let server = MockServer::start().await;
        mount_issue_labels(&server).await;
        let client = mock_client(&server.uri());
        let yaml = label_remove_yaml(&client, "PROJ-1", &["not-there".to_string()], true, false)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "status: ok\nkey: PROJ-1\nremoved: []\nnot_present:\n- not-there\n"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn label_add_yaml_rejects_a_label_with_spaces() {
        let client = mock_client("http://127.0.0.1:1");
        let err = label_add_yaml(&client, "PROJ-1", &["two words".to_string()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot contain spaces"), "{err}");
    }

    #[tokio::test]
    async fn label_remove_yaml_without_confirm_sends_nothing() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let err = label_remove_yaml(&client, "PROJ-1", &["stale".to_string()], false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn label_add_yaml_empty_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let err = label_add_yaml(&client, "PROJ-1", &[]).await.unwrap_err();
        assert!(err.to_string().contains("No labels"));
    }

    #[tokio::test]
    async fn label_remove_yaml_empty_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let err = label_remove_yaml(&client, "PROJ-1", &[], true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No labels"));
        let err = label_remove_yaml(&client, "PROJ-1", &[" ".to_string()], false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No labels"));
    }

    // ── fields ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn field_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "summary", "name": "Summary", "custom": false},
                {"id": "customfield_1", "name": "Story Points", "custom": true},
                {
                    "id": "customfield_10088",
                    "name": "Acceptance Criteria",
                    "custom": true,
                    "schema": {
                        "type": "string",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                    }
                }
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let yaml = field_list_yaml(&client, &cache, None).await.unwrap();
        assert!(yaml.contains("Summary"));
        assert!(yaml.contains("Story Points"));
        assert!(yaml.contains("Acceptance Criteria"));
        assert!(yaml.contains("schema_type: richtext"));
        assert!(yaml
            .contains("schema_custom: com.atlassian.jira.plugin.system.customfieldtypes:textarea"));
    }

    #[tokio::test]
    async fn field_list_yaml_filter_narrows_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "summary", "name": "Summary", "custom": false},
                {"id": "customfield_1", "name": "Story Points", "custom": true}
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let yaml = field_list_yaml(&client, &cache, Some("story"))
            .await
            .unwrap();
        assert!(yaml.contains("Story Points"));
        assert!(!yaml.contains("Summary"));
    }

    #[tokio::test]
    async fn field_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let err = field_list_yaml(&client, &cache, None).await.unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn field_options_yaml_returns_yaml_with_explicit_context() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/customfield_1/context/ctx-1/option"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": "1", "value": "Low"},
                    {"id": "2", "value": "High"}
                ]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = field_options_yaml(&client, "customfield_1", Some("ctx-1"))
            .await
            .unwrap();
        assert!(yaml.contains("Low"));
        assert!(yaml.contains("High"));
    }

    #[tokio::test]
    async fn field_options_yaml_marks_disabled_and_child_options() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/customfield_1/context/ctx-1/option"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": "1", "value": "Australia", "disabled": false},
                    {"id": "11", "value": "Sydney", "optionId": "1", "disabled": true}
                ]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = field_options_yaml(&client, "customfield_1", Some("ctx-1"))
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "- id: '1'\n  value: Australia\n  disabled: false\n\
             - id: '11'\n  value: Sydney\n  disabled: true\n  parent_id: '1'\n  parent_value: Australia\n"
        );
    }

    #[tokio::test]
    async fn field_options_yaml_auto_discovers_context() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/customfield_2/context"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": "ctx-7"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/customfield_2/context/ctx-7/option"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": "1", "value": "Solo"}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = field_options_yaml(&client, "customfield_2", None)
            .await
            .unwrap();
        assert!(yaml.contains("Solo"));
    }

    #[tokio::test]
    async fn field_options_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/customfield_1/context/ctx-1/option"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = field_options_yaml(&client, "customfield_1", Some("ctx-1"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    // ── projects ───────────────────────────────────────────────────

    #[tokio::test]
    async fn project_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": "10001", "key": "PROJ", "name": "Project"}],
                "total": 1,
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let yaml = project_list_yaml(&client, &cache, None, 50).await.unwrap();
        assert!(yaml.contains("PROJ"));
    }

    #[tokio::test]
    async fn project_list_yaml_limit_zero_returns_all() {
        // limit=0 takes the `usize::MAX` branch in `effective_limit`.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": "10001", "key": "PROJ", "name": "Project"},
                    {"id": "10002", "key": "OTHER", "name": "Other"}
                ],
                "total": 2,
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let yaml = project_list_yaml(&client, &cache, None, 0).await.unwrap();
        assert!(yaml.contains("PROJ"));
        assert!(yaml.contains("OTHER"));
    }

    #[tokio::test]
    async fn project_list_yaml_counts_every_project_when_the_limit_cuts() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [
                    {"id": "10001", "key": "PROJ", "name": "Project"},
                    {"id": "10002", "key": "OTHER", "name": "Other"}
                ],
                "total": 2,
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        let yaml = project_list_yaml(&client, &cache, None, 1).await.unwrap();
        assert!(yaml.contains("PROJ") && !yaml.contains("OTHER"), "{yaml}");
        assert!(yaml.contains("total: 2\nhas_more: true"), "{yaml}");

        let yaml = project_list_yaml(&client, &cache, None, 2).await.unwrap();
        assert!(yaml.contains("total: 2\nhas_more: false"), "{yaml}");
    }

    #[tokio::test]
    async fn project_list_yaml_asks_jira_which_projects_match_a_query() {
        // What matches a query is Jira's to say, so a call with one goes to
        // Jira each time; a blank query is served from the cached catalogue.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .and(wiremock::matchers::query_param("query", "shop"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": "10001", "key": "SHOP", "name": "Web"}],
                "total": 4,
                "isLast": false
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .and(wiremock::matchers::query_param_is_missing("query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": "10002", "key": "EVERY", "name": "Every"}],
                "total": 1,
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        for _ in 0..2 {
            let yaml = project_list_yaml(&client, &cache, Some("shop"), 1)
                .await
                .unwrap();
            assert!(yaml.contains("SHOP"), "{yaml}");
            assert!(yaml.contains("total: 4\nhas_more: true"), "{yaml}");
        }
        for blank in ["", "  "] {
            let yaml = project_list_yaml(&client, &cache, Some(blank), 0)
                .await
                .unwrap();
            assert!(yaml.contains("EVERY"), "{blank:?}: {yaml}");
        }
    }

    #[tokio::test]
    async fn project_list_yaml_propagates_errors_of_a_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let err = project_list_yaml(&client, &cache, Some("shop"), 50)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn project_list_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));
        let err = project_list_yaml(&client, &cache, None, 50)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn project_create_meta_yaml_returns_yaml() {
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_1": {
                    "name": "Work Type",
                    "required": true,
                    "schema": {"type": "option"},
                    "allowedValues": [{"id": "1", "value": "Planned"}]
                }
            }),
        )
        .await;
        let client = mock_client(&server.uri());
        let yaml = project_create_meta_yaml(&client, "PROJ", "Task")
            .await
            .unwrap();
        assert!(yaml.contains("Work Type"));
        assert!(yaml.contains("required: true"));
        assert!(yaml.contains("Planned"));
    }

    #[tokio::test]
    async fn project_create_meta_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = project_create_meta_yaml(&client, "PROJ", "Task")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn project_read_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .and(query_param("expand", "description,lead,issueTypes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10002", "key": "PROJ", "name": "Project",
                "description": "What we build.",
                "lead": {"displayName": "Alice"},
                "issueTypes": [{"id": "1", "name": "Task", "subtask": false}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = project_read_yaml(&client, "PROJ").await.unwrap();
        assert!(yaml.contains("description: What we build."), "{yaml}");
        assert!(yaml.contains("lead: Alice"), "{yaml}");
        assert!(yaml.contains("name: Task"), "{yaml}");
    }

    #[tokio::test]
    async fn project_issue_types_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "issueTypes": [{"id": "1", "name": "Bug", "subtask": false, "hierarchyLevel": 0}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = project_issue_types_yaml(&client, "PROJ").await.unwrap();
        assert!(yaml.contains("name: Bug"), "{yaml}");
        assert!(yaml.contains("hierarchy_level: 0"), "{yaml}");
    }

    #[tokio::test]
    async fn project_statuses_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "id": "1", "name": "Task",
                "statuses": [{"id": "10", "name": "In Progress", "statusCategory": {"key": "indeterminate"}}]
            }])))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = project_statuses_yaml(&client, "PROJ").await.unwrap();
        assert!(yaml.contains("issue_type: Task"), "{yaml}");
        assert!(yaml.contains("name: In Progress"), "{yaml}");
        assert!(yaml.contains("category: indeterminate"), "{yaml}");
    }

    #[tokio::test]
    async fn project_tools_propagate_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string("No project"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        for err in [
            project_read_yaml(&client, "NOPE").await.unwrap_err(),
            project_issue_types_yaml(&client, "NOPE").await.unwrap_err(),
            project_statuses_yaml(&client, "NOPE").await.unwrap_err(),
            priority_list_yaml(&client, Some("NOPE")).await.unwrap_err(),
            resolution_list_yaml(&client).await.unwrap_err(),
        ] {
            assert!(err.to_string().contains("404"), "{err}");
        }
    }

    #[tokio::test]
    async fn priority_list_yaml_filters_by_the_project_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10002", "key": "PROJ", "name": "P"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/priority/search"))
            .and(query_param("projectId", "10002"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{"id": "2", "name": "High", "isDefault": false}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = priority_list_yaml(&client, Some("PROJ")).await.unwrap();
        assert!(yaml.contains("name: High"), "{yaml}");
        assert!(yaml.contains("is_default: false"), "{yaml}");
    }

    #[tokio::test]
    async fn resolution_list_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/resolution/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{"id": "1", "name": "Fixed", "isDefault": true}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = resolution_list_yaml(&client).await.unwrap();
        assert!(yaml.contains("name: Fixed"), "{yaml}");
        assert!(yaml.contains("is_default: true"), "{yaml}");
    }

    #[tokio::test]
    async fn priority_and_resolution_lists_leave_out_the_default_with_a_pat() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "3", "name": "Major"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/resolution"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "1", "name": "Fixed"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        let yaml = priority_list_yaml(&client, None).await.unwrap();
        assert_eq!(yaml, "- id: '3'\n  name: Major\n");
        let yaml = resolution_list_yaml(&client).await.unwrap();
        assert_eq!(yaml, "- id: '1'\n  name: Fixed\n");
    }

    /// One project's priorities come from `priority/page` with a PAT.
    #[tokio::test]
    async fn one_projects_priorities_list_with_a_pat() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "10000", "key": "PROJ", "name": "Project"}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .and(wiremock::matchers::query_param("projectIds", "10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "3", "name": "Major"}])),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        let yaml = priority_list_yaml(&client, Some("PROJ")).await.unwrap();
        assert_eq!(yaml, "- id: '3'\n  name: Major\n");
    }

    /// Drives the five discovery tool handlers end-to-end — `create_client()`
    /// reading credentials from env, then the YAML helper — against a mock.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn discovery_tool_handlers_return_success() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use rmcp::handler::server::wrapper::Parameters;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "1", "key": "PROJ", "name": "P"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"total": 0, "issueTypes": []})),
            )
            .mount(&server)
            .await;
        for route in [
            "/rest/api/3/priority/search",
            "/rest/api/3/resolution/search",
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"isLast": true, "values": []})),
                )
                .mount(&server)
                .await;
        }

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let srv = JiraiyaServer::new();
        let key = || {
            Parameters(ProjectKeyParams {
                project: "PROJ".to_string(),
            })
        };
        let results = [
            srv.jira_project_read(key()).await.unwrap(),
            srv.jira_project_issue_types(key()).await.unwrap(),
            srv.jira_project_statuses(key()).await.unwrap(),
            srv.jira_priority_list(Parameters(PriorityListParams {
                project: Some("PROJ".to_string()),
            }))
            .await
            .unwrap(),
            srv.jira_resolution_list(Parameters(ResolutionListParams::default()))
                .await
                .unwrap(),
        ];
        for result in results {
            assert!(!result.is_error.unwrap_or(false));
        }
    }

    /// Drives the production `jira_project_create_meta` tool handler end-to-end
    /// — `JiraiyaServer::new()` -> `create_client()` (reading credentials from
    /// env) -> `project_create_meta_yaml` — with credentials pointed at a mock
    /// server behind the canonical `EnvGuard`, covering the env-reading handler
    /// wrapper the helper tests above bypass.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn jira_project_create_meta_handler_returns_success() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use rmcp::handler::server::wrapper::Parameters;

        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {
                    "name": "Summary",
                    "required": true,
                    "schema": {"type": "string"}
                }
            }),
        )
        .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let srv = JiraiyaServer::new();
        let result = srv
            .jira_project_create_meta(Parameters(ProjectCreateMetaParams {
                project: "PROJ".to_string(),
                issue_type: "Task".to_string(),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    // ── changelog ──────────────────────────────────────────────────

    #[tokio::test]
    async fn changelog_yaml_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/changelog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{
                    "id": "1",
                    "author": {
                        "displayName": "Alice",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                    },
                    "created": "2026-04-21T00:00:00.000+0000",
                    "items": [{"field": "status", "fromString": "Open", "toString": "In Progress"}]
                }, {
                    "id": "2",
                    "created": "2026-04-22T00:00:00.000+0000",
                    "items": []
                }],
                "isLast": true
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = changelog_yaml(&client, "PROJ-1", 50).await.unwrap();
        assert!(
            yaml.contains(
                "author: Alice\n  author_account_id: 123456:00000000-0000-0000-0000-00000000000a\n"
            ),
            "{yaml}"
        );
        // A change with no author (Jira's own) has neither.
        assert!(
            yaml.contains("author: ''\n  author_account_id: null\n"),
            "{yaml}"
        );
        assert!(yaml.contains("In Progress"));
    }

    #[tokio::test]
    async fn changelog_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/changelog"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = changelog_yaml(&client, "PROJ-1", 50).await.unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn changelog_many_yaml_reads_in_bulk_and_lists_each_key() {
        let server = MockServer::start().await;
        // The missing key, asked for again.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["PROJ-404"],
                "fields": ["summary"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["PROJ-1", "PROJ-404"],
                "fields": ["summary"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "10001", "key": "PROJ-1", "fields": {}}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["10001"],
                "maxResults": 1000
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issueChangeLogs": [{"issueId": "10001", "changeHistories": [{
                    "id": "1",
                    "author": {"displayName": "Alice"},
                    "created": 1_775_037_600_000_i64,
                    "items": [{"field": "status", "fromString": "Open", "toString": "Done"}]
                }]}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let keys = [
            "PROJ-1".to_string(),
            "PROJ-404".to_string(),
            "PROJ-1".to_string(),
        ];
        let yaml = changelog_many_yaml(&client, &keys, 50).await.unwrap();
        assert!(yaml.starts_with("- key: PROJ-1\n  entries:\n"), "{yaml}");
        assert!(yaml.contains("created: 2026-04-01T10:00:00.000Z"), "{yaml}");
        assert!(yaml.contains("- key: PROJ-404\n  error: "), "{yaml}");
    }

    #[tokio::test]
    async fn changelog_many_yaml_fails_when_the_run_stops_or_no_key_is_given() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let keys = ["PROJ-1".to_string(), "PROJ-2".to_string()];
        let err = changelog_many_yaml(&client, &keys, 50).await.unwrap_err();
        assert_eq!(err.to_string(), "Could not read the changelogs of 2 issues");

        let err = changelog_many_yaml(&client, &[], 50).await.unwrap_err();
        assert_eq!(err.to_string(), "Give at least one issue key in `keys`");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_changelog_many_handler_reads_through_the_client() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/changelog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [], "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        // One key reads that issue's changelog directly.
        let result = JiraiyaServer::new()
            .jira_changelog_many(Parameters(ChangelogManyParams {
                keys: vec!["PROJ-1".to_string()],
                limit: 50,
            }))
            .await
            .unwrap();
        assert_eq!(
            result.content[0].as_text().unwrap().text,
            "- key: PROJ-1\n  entries: []\n"
        );
    }

    /// Issue rust-works/jiraiya#1006: a capped changelog keeps the newest
    /// entries, oldest first, one issue or several.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_changelog_keeps_the_newest_entries() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        let values: Vec<_> = (100..130)
            .map(|n| serde_json::json!({"id": n.to_string(), "items": []}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/changelog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": values, "total": 30, "isLast": true
            })))
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());
        let _cap = cap_responses_at(500);
        let tools = JiraiyaServer::new();

        let one = tools
            .jira_changelog(Parameters(ChangelogParams {
                key: "PROJ-1".to_string(),
                limit: 0,
            }))
            .await
            .unwrap();
        let many = tools
            .jira_changelog_many(Parameters(ChangelogManyParams {
                keys: vec!["PROJ-1".to_string()],
                limit: 0,
            }))
            .await
            .unwrap();
        for answer in [cut_answer(&one), cut_answer(&many)] {
            assert!(answer.len() <= 500, "{answer}");
            assert!(answer.starts_with("# [output truncated]"), "{answer}");
            assert!(!answer.contains("id: '100'"), "{answer}");
            let newest = answer.find("id: '129'").unwrap();
            assert!(answer.find("id: '128'").unwrap() < newest, "{answer}");
        }
        assert!(cut_answer(&many).contains("older_left_out: "));
    }

    #[tokio::test]
    async fn changelog_yaml_reads_the_expanded_history_on_server_dc() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(query_param("fields", "summary"))
            .and(query_param("expand", "changelog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {"summary": "A test issue"},
                "changelog": {"startAt": 0, "maxResults": 1, "total": 1, "histories": [{
                    "id": "1",
                    "author": {"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred"},
                    "created": "2026-04-21T00:00:00.000+0000",
                    "items": [{"field": "status", "fromString": "Open", "toString": "In Progress"}]
                }]}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        let yaml = changelog_yaml(&client, "PROJ-1", 50).await.unwrap();
        // Server/Data Center users have no account ID, but a user name.
        assert!(
            yaml.contains("author: Fred\n  author_account_id: null\n  author_name: fred\n"),
            "{yaml}"
        );
        assert!(yaml.contains("In Progress"), "{yaml}");
    }

    #[tokio::test]
    async fn create_screen_tools_read_the_v2_values_on_server_dc() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/createmeta/PROJ/issuetypes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 50, "total": 1, "isLast": true,
                "values": [{"id": "3", "name": "Task", "subtask": false}]
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/createmeta/PROJ/issuetypes/3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 50, "total": 1, "isLast": true,
                "values": [{
                    "fieldId": "summary", "name": "Summary", "required": true,
                    "schema": {"type": "string", "system": "summary"}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        let yaml = project_issue_types_yaml(&client, "PROJ").await.unwrap();
        assert!(yaml.contains("name: Task"), "{yaml}");
        let yaml = project_create_meta_yaml(&client, "PROJ", "Task")
            .await
            .unwrap();
        assert!(yaml.contains("field_id: summary"), "{yaml}");
        assert!(yaml.contains("required: true"), "{yaml}");
    }

    // ── delete ─────────────────────────────────────────────────────

    fn parent_issue() -> serde_json::Value {
        serde_json::json!({
            "key": "PROJ-1",
            "fields": {
                "summary": "Parent",
                "subtasks": [
                    {"key": "PROJ-2", "fields": {"summary": "First"}},
                    {"key": "PROJ-3", "fields": {"summary": "Second"}},
                ],
            },
        })
    }

    /// Mounts the sub-task read the refusal makes, and a DELETE that must
    /// not be called.
    async fn mount_refusal_read(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "summary,subtasks"))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn delete_yaml_requires_confirm_true() {
        // Without `delete_subtasks` the refusal reads nothing.
        let client = mock_client("http://nowhere.invalid");
        let err = delete_yaml(&client, "PROJ-1", false, false, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to delete PROJ-1: pass `confirm: true` to authorise this irreversible \
             operation."
        );
    }

    #[tokio::test]
    async fn delete_refusal_names_the_subtasks_that_would_go_too() {
        let server = MockServer::start().await;
        mount_refusal_read(
            &server,
            ResponseTemplate::new(200).set_body_json(parent_issue()),
        )
        .await;
        let client = mock_client(&server.uri());
        let err = delete_yaml(&client, "PROJ-1", false, true, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to delete PROJ-1: pass `confirm: true` to authorise this irreversible \
             operation. Its 2 sub-tasks would be deleted with it: PROJ-2 (First), PROJ-3 \
             (Second)."
        );
    }

    #[tokio::test]
    async fn delete_refusal_for_an_issue_without_subtasks_is_plain() {
        let server = MockServer::start().await;
        mount_refusal_read(
            &server,
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1", "fields": {"summary": "Alone", "subtasks": []},
            })),
        )
        .await;
        let client = mock_client(&server.uri());
        let err = delete_yaml(&client, "PROJ-1", false, true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().ends_with("irreversible operation."));
    }

    #[tokio::test]
    async fn delete_refusal_falls_back_when_the_read_fails() {
        let server = MockServer::start().await;
        mount_refusal_read(&server, ResponseTemplate::new(404)).await;
        let client = mock_client(&server.uri());
        let err = delete_yaml(&client, "PROJ-1", false, true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().ends_with("irreversible operation."));
    }

    #[tokio::test]
    async fn delete_refusal_without_a_client_reads_nothing() {
        let err = delete_refusal(None, "PROJ-1", true).await;
        assert!(err.to_string().ends_with("irreversible operation."));
    }

    #[tokio::test]
    async fn delete_yaml_with_confirm_calls_api() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = delete_yaml(&client, "PROJ-1", true, false, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].url.query(), None);
    }

    #[tokio::test]
    async fn delete_yaml_with_delete_subtasks_sends_the_parameter() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("deleteSubtasks", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = delete_yaml(&client, "PROJ-1", true, true, false)
            .await
            .unwrap();
        assert!(yaml.contains("ok"));
    }

    #[tokio::test]
    async fn delete_yaml_explains_a_subtask_refusal() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_string("has subtasks"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = delete_yaml(&client, "PROJ-1", true, false, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira refused to delete PROJ-1. If it has sub-tasks, pass `delete_subtasks: true` \
             to delete them with it"
        );
    }

    #[tokio::test]
    async fn delete_yaml_with_delete_subtasks_keeps_errors_plain() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = delete_yaml(&client, "PROJ-1", true, true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 400"));
    }

    #[tokio::test]
    async fn delete_yaml_propagates_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("missing"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = delete_yaml(&client, "PROJ-1", true, false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── dry runs of deletes and removals (rust-works/jiraiya#541) ──

    /// Answers `GET route` with `body`.
    async fn mount_read(server: &MockServer, route: &str, body: serde_json::Value) {
        crate::test_support::mount_delete_target(server, route, body).await;
    }

    /// The `outcome`, `method` and `path` of a one-request dry run.
    fn planned(yaml: &str) -> (String, String, String) {
        let parsed: serde_norway::Value = serde_norway::from_str(yaml).unwrap();
        assert_eq!(parsed["dry_run"].as_bool(), Some(true), "{yaml}");
        let field = |name: &str| parsed[name].as_str().unwrap_or_default().to_string();
        (field("outcome"), field("method"), field("path"))
    }

    fn one_delete(outcome: &str, path: &str) -> (String, String, String) {
        (outcome.to_string(), "DELETE".to_string(), path.to_string())
    }

    #[tokio::test]
    async fn attachment_sprint_and_component_delete_dry_runs_name_their_targets() {
        let server = MockServer::start().await;
        mount_read(
            &server,
            "/rest/api/3/attachment/10042",
            serde_json::json!({"filename": "report.pdf"}),
        )
        .await;
        mount_read(
            &server,
            "/rest/agile/1.0/sprint/42",
            serde_json::json!({"id": 42, "name": "Sprint 5", "state": "closed"}),
        )
        .await;
        mount_read(
            &server,
            "/rest/api/3/component/1",
            serde_json::json!({"name": "Backend", "project": "PROJ"}),
        )
        .await;
        let client = mock_client(&server.uri());

        let yaml = attachment_delete_yaml(&client, "10042", false, true)
            .await
            .unwrap();
        assert_eq!(
            planned(&yaml),
            one_delete(
                "Attachment 10042 (report.pdf) would be deleted.",
                "/rest/api/3/attachment/10042"
            )
        );
        let yaml = sprint_delete_yaml(&client, 42, false, true).await.unwrap();
        assert_eq!(
            planned(&yaml),
            one_delete(
                "Sprint 42 (Sprint 5, closed) would be deleted.",
                "/rest/agile/1.0/sprint/42"
            )
        );
        let yaml = component_delete_yaml(&client, "1", Some("2"), false, true)
            .await
            .unwrap();
        assert_eq!(
            planned(&yaml),
            one_delete(
                "Component 1 (Backend in PROJ) would be deleted.",
                "/rest/api/3/component/1?moveIssuesTo=2"
            )
        );

        for result in [
            attachment_delete_yaml(&client, "404", false, true).await,
            sprint_delete_yaml(&client, 404, false, true).await,
            component_delete_yaml(&client, "404", None, false, true).await,
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("404 does not exist"), "{err}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn version_delete_dry_run_shows_the_request_and_refuses_bad_moves() {
        let server = MockServer::start().await;
        mount_read(
            &server,
            "/rest/api/3/version/100",
            serde_json::json!({"name": "1.0"}),
        )
        .await;
        let client = mock_client(&server.uri());
        let moves = BTreeMap::from([("customfield_10010".to_string(), "101".to_string())]);

        let yaml = version_delete_yaml(&client, "100", Some("101"), None, &moves, false, true)
            .await
            .unwrap();

        assert_eq!(
            planned(&yaml),
            (
                "Version 100 (1.0) would be deleted.".to_string(),
                "POST".to_string(),
                "/rest/api/3/version/100/removeAndSwap".to_string()
            )
        );
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["body"]["moveFixIssuesTo"].as_u64(), Some(101));
        assert_eq!(
            parsed["body"]["customFieldReplacementList"][0]["customFieldId"].as_u64(),
            Some(10010),
            "{yaml}"
        );

        // A bad move is refused before anything is read.
        let before = server.received_requests().await.unwrap().len();
        let none = BTreeMap::new();
        let err = version_delete_yaml(&client, "100", Some("next"), None, &none, false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("next"), "{err}");
        assert_eq!(server.received_requests().await.unwrap().len(), before);

        let err = version_delete_yaml(&client, "404", None, None, &none, false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Version 404 does not exist"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn worklog_delete_dry_run_says_what_the_options_would_do() {
        let server = MockServer::start().await;
        mount_read(
            &server,
            "/rest/api/3/issue/PROJ-1/worklog/100",
            serde_json::json!({"timeSpent": "2h"}),
        )
        .await;
        let client = mock_client(&server.uri());
        let options = WorklogWriteOptions {
            notify_users: false,
            ..WorklogWriteOptions::default()
        };

        let yaml = worklog_delete_yaml(&client, "PROJ-1", "100", false, &options, true)
            .await
            .unwrap();

        assert_eq!(
            planned(&yaml),
            one_delete(
                "Worklog 100 on PROJ-1 (2h; watchers not emailed) would be deleted.",
                "/rest/api/3/issue/PROJ-1/worklog/100?notifyUsers=false"
            )
        );
        let err = worklog_delete_yaml(&client, "PROJ-1", "404", false, &options, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("404 on PROJ-1 does not exist"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn label_remove_dry_run_previews_the_update_or_says_nothing_would_change() {
        let server = MockServer::start().await;
        mount_issue_labels(&server).await;
        let client = mock_client(&server.uri());

        let labels = ["stale".to_string(), "not-there".to_string()];
        let yaml = label_remove_yaml(&client, "PROJ-1", &labels, false, true)
            .await
            .unwrap();
        let (outcome, method, path) = planned(&yaml);
        assert!(outcome.contains("stale"), "{yaml}");
        assert!(outcome.contains("would be removed."), "{yaml}");
        assert!(outcome.contains("not-there"), "{yaml}");
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("PUT", "/rest/api/3/issue/PROJ-1")
        );
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let ops = &parsed["body"]["update"]["labels"];
        assert_eq!(ops[0]["remove"].as_str(), Some("stale"), "{yaml}");
        assert_eq!(ops[1]["remove"].as_str(), Some("not-there"), "{yaml}");

        let absent = ["not-there".to_string()];
        let yaml = label_remove_yaml(&client, "PROJ-1", &absent, false, true)
            .await
            .unwrap();
        assert!(yaml.contains("changed: false"), "{yaml}");
        assert!(yaml.contains("it does not have not-there."), "{yaml}");

        let err = label_remove_yaml(&client, "PROJ-404", &absent, false, true).await;
        assert!(err.is_err());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn issue_delete_dry_run_names_the_subtasks_and_refuses_as_the_delete_does() {
        let server = MockServer::start().await;
        mount_read(
            &server,
            "/rest/api/3/issue/PROJ-1",
            serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Parent",
                    "subtasks": [{"key": "PROJ-2", "fields": {"summary": "First"}}]
                }
            }),
        )
        .await;
        mount_read(
            &server,
            "/rest/api/3/issue/PROJ-3",
            serde_json::json!({"key": "PROJ-3", "fields": {"summary": "Alone"}}),
        )
        .await;
        let client = mock_client(&server.uri());

        let err = delete_yaml(&client, "PROJ-1", false, false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Not deleting PROJ-1 (Parent)"), "{err}");
        assert!(err.contains("`delete_subtasks: true`"), "{err}");

        let yaml = delete_yaml(&client, "PROJ-1", false, true, true)
            .await
            .unwrap();
        let (outcome, method, path) = planned(&yaml);
        assert!(
            outcome.starts_with("PROJ-1 (Parent) would be deleted, and with it its "),
            "{yaml}"
        );
        assert!(outcome.contains("PROJ-2"), "{yaml}");
        assert_eq!(method, "DELETE");
        assert_eq!(path, "/rest/api/3/issue/PROJ-1?deleteSubtasks=true");

        let yaml = delete_yaml(&client, "PROJ-3", false, false, true)
            .await
            .unwrap();
        assert_eq!(
            planned(&yaml),
            one_delete(
                "PROJ-3 (Alone) would be deleted.",
                "/rest/api/3/issue/PROJ-3"
            )
        );
        assert!(delete_yaml(&client, "PROJ-404", false, false, true)
            .await
            .is_err());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── #[tool] handler wrappers (create_client boundary) ──────────
    //
    // The `*_yaml` helpers above are unit-tested directly; these drive the
    // thin `#[tool]` wrappers end-to-end through `create_client()` (env +
    // wiremock), covering the param-unpacking + result-wrapping glue.

    /// Points credentials at `server` and returns both the env guard and the
    /// redirected-`HOME` tempdir; the caller binds both so they stay alive for
    /// the handler call.
    fn handler_env(
        server: &MockServer,
    ) -> (
        crate::atlassian::auth::test_util::EnvGuard,
        tempfile::TempDir,
    ) {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        (guard, home)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_delete_handler_sends_delete_subtasks() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("deleteSubtasks", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_delete(Parameters(DeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                confirm: true,
                delete_subtasks: true,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_delete_handler_refusal_names_the_subtasks() {
        let server = MockServer::start().await;
        mount_refusal_read(
            &server,
            ResponseTemplate::new(200).set_body_json(parent_issue()),
        )
        .await;
        let (_g, _home) = handler_env(&server);
        let err = JiraiyaServer::new()
            .jira_delete(Parameters(DeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                confirm: false,
                delete_subtasks: true,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("PROJ-2 (First), PROJ-3 (Second)"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_delete_handler_refuses_without_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let srv = JiraiyaServer::new();
        let err = srv
            .jira_delete(Parameters(DeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                confirm: false,
                delete_subtasks: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.starts_with("Refusing to delete PROJ-1"));
        let err = srv
            .jira_delete(Parameters(DeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                confirm: true,
                delete_subtasks: false,
            }))
            .await
            .unwrap_err();
        assert!(!err.message.contains("Refusing"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_worklog_update_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "100"})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_worklog_update(Parameters(WorklogUpdateParams {
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                time_spent: Some("2h".to_string()),
                started: None,
                comment: None,
                adjust_estimate: None,
                new_estimate: None,
                notify_users: true,
                visibility: None,
                clear_visibility: false,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_worklog_delete_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog/100"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_worklog_delete(Parameters(WorklogDeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                confirm: true,
                adjust_estimate: None,
                new_estimate: None,
                increase_by: None,
                notify_users: true,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_release_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "10000"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/unresolvedIssueCount"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"issuesCount": 1, "issuesUnresolvedCount": 0}),
                ),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_version_release(Parameters(VersionReleaseParams {
                version_id: "10000".to_string(),
                release_date: Some("2026-06-01".to_string()),
                require_resolved: true,
                move_unfixed_issues_to: None,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_release_move_unfixed_and_dry_run_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "1.0"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10001"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10001", "name": "1.1"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/unresolvedIssueCount"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"issuesCount": 3, "issuesUnresolvedCount": 2}),
                ),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        // Dry run with unresolved issues and no move target prepends `warnings:`.
        let preview_warn = version_release_yaml(&client, "10000", None, false, None, true)
            .await
            .unwrap();
        let (parsed, warnings) = crate::mcp::warnings_yaml::parse_with_warnings(&preview_warn);
        assert_eq!(parsed["dry_run"], true);
        assert_eq!(
            parsed["outcome"].as_str(),
            Some("Version 10000 (1.0) would be released.")
        );
        assert_eq!(warnings, ["Version 10000 still has 2 unresolved issues."]);

        // Dry run with move target shows moveUnfixedIssuesTo and no warnings.
        let preview_move = version_release_yaml(
            &client,
            "10000",
            Some("2027-02-01"),
            false,
            Some("10001"),
            true,
        )
        .await
        .unwrap();
        let (parsed, warnings) = crate::mcp::warnings_yaml::parse_with_warnings(&preview_move);
        assert!(warnings.is_empty());
        assert_eq!(
            parsed["outcome"].as_str(),
            Some("Version 10000 (1.0) would be released, moving 2 unresolved issues to version 10001 (1.1).")
        );
        assert_eq!(
            parsed["body"]["moveUnfixedIssuesTo"].as_str(),
            Some(format!("{}/rest/api/3/version/10001", server.uri()).as_str())
        );

        // Live release with move target returns moved_unresolved_issues and moved_to.
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "10000"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let reply = version_release_yaml(&client, "10000", None, false, Some("10001"), false)
            .await
            .unwrap();
        let yaml: serde_norway::Value = serde_norway::from_str(&reply).unwrap();
        assert_eq!(yaml["status"].as_str(), Some("ok"));
        assert_eq!(yaml["unresolved_issues"].as_u64(), Some(0));
        assert_eq!(yaml["moved_unresolved_issues"].as_u64(), Some(2));
        assert_eq!(yaml["moved_to"].as_str(), Some("10001"));
        assert!(yaml.get("warning").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn jira_version_merge_handler_guards_confirm_and_supports_dry_run() {
        // Without confirm (and not dry_run), refuses before reading credentials.
        {
            let guard = crate::atlassian::auth::test_util::EnvGuard::take();
            let _home = guard.clear_credentials();
            let err = JiraiyaServer::new()
                .jira_version_merge(Parameters(VersionMergeParams {
                    version_id: "10000".to_string(),
                    move_issues_to: "10001".to_string(),
                    confirm: false,
                    dry_run: false,
                }))
                .await
                .unwrap_err();
            assert!(
                err.message
                    .contains("Refusing to merge version 10000: pass `confirm: true`"),
                "{}",
                err.message
            );
        }

        let server = MockServer::start().await;
        for (id, name) in [("10000", "1.0"), ("10001", "1.1")] {
            Mock::given(method("GET"))
                .and(path(format!("/rest/api/3/version/{id}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": id, "name": name})),
                )
                .mount(&server)
                .await;
        }
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/10000/mergeto/10001"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (_g, _home) = handler_env(&server);
        // Dry run needs no confirm and returns outcome + method + path.
        let dry = JiraiyaServer::new()
            .jira_version_merge(Parameters(VersionMergeParams {
                version_id: "10000".to_string(),
                move_issues_to: "10001".to_string(),
                confirm: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        let text = dry.content[0].as_text().unwrap().text.as_str();
        let parsed: serde_norway::Value = serde_norway::from_str(text).unwrap();
        assert_eq!(parsed["dry_run"], true);
        assert_eq!(
            parsed["outcome"].as_str(),
            Some("Version 10000 (1.0) would be merged into version 10001 (1.1), deleting version 10000.")
        );
        assert_eq!(parsed["method"].as_str(), Some("PUT"));
        assert_eq!(
            parsed["path"].as_str(),
            Some("/rest/api/3/version/10000/mergeto/10001")
        );
        assert!(parsed.get("body").is_none());

        // Confirmed merge executes PUT.
        let ok = JiraiyaServer::new()
            .jira_version_merge(Parameters(VersionMergeParams {
                version_id: "10000".to_string(),
                move_issues_to: "10001".to_string(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!ok.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_archive_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "10000"})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_version_archive(Parameters(VersionArchiveParams {
                version_id: "10000".to_string(),
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_rename_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "10000"})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_version_rename(Parameters(VersionRenameParams {
                version_id: "10000".to_string(),
                name: "2.0".to_string(),
                description: None,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_delete_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/version/10000/removeAndSwap"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_version_delete(Parameters(VersionDeleteParams {
                dry_run: false,
                version_id: "10000".to_string(),
                move_fix_issues_to: None,
                move_affected_issues_to: None,
                move_custom_fields: BTreeMap::new(),
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_get_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "1.0"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/relatedIssueCounts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/unresolvedIssueCount"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_version_get(Parameters(VersionGetParams {
                version_id: "10000".to_string(),
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_related_work_and_release_notes_handlers_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "name": "1.0.0",
                "released": true,
                "archived": false
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/relatedwork"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "relatedWorkId": "rw-1",
                    "category": "Documentation",
                    "title": "Release Guide",
                    "url": "https://example.atlassian.net/wiki/spaces/DOCS/pages/1"
                }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Initial release",
                            "status": {"name": "Done"},
                            "issuetype": {"name": "Story"}
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let (guard, _home) = handler_env(&server);
        let handle = JiraiyaServer::new();

        let rw = handle
            .jira_version_related_work(Parameters(VersionRelatedWorkParams {
                version_id: "10000".to_string(),
            }))
            .await
            .unwrap();
        assert!(!rw.is_error.unwrap_or(false));
        let rw_text = rw.content[0].as_text().unwrap().text.as_str();
        assert!(rw_text.contains("related_work_id: rw-1"), "{rw_text}");

        // Default JFM output.
        let jfm = handle
            .jira_version_release_notes(Parameters(VersionReleaseNotesParams {
                version_id: "10000".to_string(),
                group_by: None,
                resolved_only: false,
                include_related_work: None,
                limit: None,
                format: None,
            }))
            .await
            .unwrap();
        assert!(!jfm.is_error.unwrap_or(false));
        let jfm_text = jfm.content[0].as_text().unwrap().text.as_str();
        assert!(jfm_text.contains("# Release notes: 1.0.0"), "{jfm_text}");
        assert!(jfm_text.contains("Release Guide"), "{jfm_text}");

        // Structured YAML output with explicit options.
        let yaml = handle
            .jira_version_release_notes(Parameters(VersionReleaseNotesParams {
                version_id: "10000".to_string(),
                group_by: Some("status".to_string()),
                resolved_only: true,
                include_related_work: Some(false),
                limit: Some(10),
                format: Some("yaml".to_string()),
            }))
            .await
            .unwrap();
        assert!(!yaml.is_error.unwrap_or(false));
        let yaml_text = yaml.content[0].as_text().unwrap().text.as_str();
        assert!(yaml_text.contains("group_by: status"), "{yaml_text}");
        assert!(yaml_text.contains("markdown:"), "{yaml_text}");

        // Explicit `format: "jfm"` and blank format both succeed.
        let explicit_jfm = handle
            .jira_version_release_notes(Parameters(VersionReleaseNotesParams {
                version_id: "10000".to_string(),
                group_by: Some("none".to_string()),
                resolved_only: false,
                include_related_work: Some(false),
                limit: Some(0),
                format: Some("jfm".to_string()),
            }))
            .await
            .unwrap();
        assert!(explicit_jfm.content[0]
            .as_text()
            .unwrap()
            .text
            .contains("## Issues"));

        // Invalid group_by and invalid format return errors.
        let bad_group = handle
            .jira_version_release_notes(Parameters(VersionReleaseNotesParams {
                version_id: "10000".to_string(),
                group_by: Some("unknown".to_string()),
                resolved_only: false,
                include_related_work: None,
                limit: None,
                format: None,
            }))
            .await
            .unwrap_err();
        assert!(
            bad_group.message.contains("Invalid group_by"),
            "{bad_group:?}"
        );

        let bad_format = handle
            .jira_version_release_notes(Parameters(VersionReleaseNotesParams {
                version_id: "10000".to_string(),
                group_by: None,
                resolved_only: false,
                include_related_work: None,
                limit: None,
                format: Some("html".to_string()),
            }))
            .await
            .unwrap_err();
        assert!(
            bad_format.message.contains("Invalid format"),
            "{bad_format:?}"
        );

        // Invalid parameters fail before reading credentials.
        let _empty = guard.clear_credentials();
        let bad_without_creds = handle
            .jira_version_release_notes(Parameters(VersionReleaseNotesParams {
                version_id: "10000".to_string(),
                group_by: Some("bad".to_string()),
                resolved_only: false,
                include_related_work: None,
                limit: None,
                format: None,
            }))
            .await
            .unwrap_err();
        assert!(
            bad_without_creds.message.contains("Invalid group_by"),
            "{bad_without_creds:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_version_edit_unrelease_and_unarchive_handlers_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "10000"})),
            )
            .expect(3)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let server_handle = JiraiyaServer::new();
        let results = [
            server_handle
                .jira_version_edit(Parameters(VersionEditParams {
                    version_id: "10000".to_string(),
                    name: Some("1.1".to_string()),
                    description: None,
                    start_date: None,
                    release_date: None,
                    clear_start_date: false,
                    clear_release_date: false,
                }))
                .await
                .unwrap(),
            server_handle
                .jira_version_unrelease(Parameters(VersionUnreleaseParams {
                    version_id: "10000".to_string(),
                }))
                .await
                .unwrap(),
            server_handle
                .jira_version_unarchive(Parameters(VersionUnarchiveParams {
                    version_id: "10000".to_string(),
                }))
                .await
                .unwrap(),
        ];
        for r in results {
            assert!(!r.is_error.unwrap_or(false));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_link_remote_create_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 10010})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_link_remote_create(Parameters(LinkRemoteCreateParams {
                key: "PROJ-1".to_string(),
                url: "https://x/doc".to_string(),
                title: "Doc".to_string(),
                summary: None,
                relationship: None,
                global_id: None,
                application_type: Some("com.atlassian.confluence".to_string()),
                application_name: Some("System Confluence".to_string()),
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_link_confluence_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "42",
                "title": "Design Spec",
                "_links": { "webui": "/spaces/ENG/pages/42/Design+Spec" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 30010})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_link_confluence(Parameters(LinkConfluenceParams {
                key: "PROJ-1".to_string(),
                page_id: "42".to_string(),
                title: None,
                summary: None,
                relationship: None,
                app_id: None,
                application_name: None,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_link_remote_delete_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/remotelink/10010"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_link_remote_delete(Parameters(LinkRemoteDeleteParams {
                key: "PROJ-1".to_string(),
                link_id: "10010".to_string(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_sprint_delete_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/agile/1.0/sprint/42"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_sprint_delete(Parameters(SprintDeleteParams {
                dry_run: false,
                sprint_id: 42,
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_label_add_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        mount_issue_labels(&server).await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_label_add(Parameters(LabelMutateParams {
                key: "PROJ-1".to_string(),
                labels: vec!["backend".to_string()],
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_label_remove_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        mount_issue_labels(&server).await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_label_remove(Parameters(LabelRemoveParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                labels: vec!["stale".to_string()],
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_label_list_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 2,
                "isLast": true,
                "values": ["backend", "frontend"]
            })))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_label_list(Parameters(LabelListParams {
                search: None,
                limit: 50,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_pick_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/picker"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sections": [{
                    "id": "hs",
                    "label": "History Search",
                    "issues": [{ "id": "10001", "key": "PROJ-1", "summaryText": "Fix login" }]
                }]
            })))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_pick(Parameters(PickParams {
                query: Some("login".to_string()),
                current_jql: None,
                current_issue_key: None,
                project: None,
                show_sub_tasks: None,
                show_sub_task_parent: None,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_component_list_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/components"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10000", "name": "Backend"}
            ])))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_component_list(Parameters(ComponentListParams {
                project: "PROJ".to_string(),
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_component_create_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/component"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "Backend"})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_component_create(Parameters(ComponentCreateParams {
                project: "PROJ".to_string(),
                name: "Backend".to_string(),
                description: None,
                lead: None,
                assignee_type: None,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_component_update_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/component/10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "Renamed"})),
            )
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_component_update(Parameters(ComponentUpdateParams {
                component_id: "10000".to_string(),
                name: Some("Renamed".to_string()),
                description: None,
                lead: None,
                clear_lead: false,
                assignee_type: None,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_component_delete_handler_success() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/component/10000"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let r = JiraiyaServer::new()
            .jira_component_delete(Parameters(ComponentDeleteParams {
                dry_run: false,
                component_id: "10000".to_string(),
                move_issues_to: None,
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!r.is_error.unwrap_or(false));
    }

    // ── small util ─────────────────────────────────────────────────

    #[test]
    fn default_limit_is_50() {
        assert_eq!(default_limit_50(), 50);
    }

    /// Issue rust-works/jiraiya#636: a write keeps what it did under the cap,
    /// whole where it only confirms, and up to the new ID where it goes on to
    /// echo what the call gave. A dry run is capped as any answer is.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_jira_write_keeps_its_record() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        for (route, answer) in [
            (
                "/rest/agile/1.0/sprint",
                serde_json::json!({"id": 99, "name": "S", "state": "future", "goal": "Win"}),
            ),
            (
                "/rest/api/3/version",
                serde_json::json!({"id": "98", "name": "1.0", "description": "Long"}),
            ),
            (
                "/rest/api/3/component",
                serde_json::json!({"id": "97", "name": "C", "description": "Long"}),
            ),
            (
                "/rest/api/3/issue/PROJ-1/worklog",
                serde_json::json!({"id": "96", "timeSpent": "1h", "timeSpentSeconds": 3600}),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(201).set_body_json(answer))
                .mount(&server)
                .await;
        }
        let _home = guard.set_credentials(&server.uri());
        let _cap = cap_responses_at(1);
        let tools = JiraiyaServer::new();
        fn given<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Parameters<T> {
            Parameters(serde_json::from_value(value).unwrap())
        }

        let sprint = tools
            .jira_sprint_create(given(serde_json::json!({"board_id": 1, "name": "S"})))
            .await
            .unwrap();
        let version = tools
            .jira_version_create(given(serde_json::json!({"project": "PROJ", "name": "1.0"})))
            .await
            .unwrap();
        let component = tools
            .jira_component_create(given(serde_json::json!({"project": "PROJ", "name": "C"})))
            .await
            .unwrap();
        for (result, record) in [
            (sprint, "id: 99\n"),
            (version, "id: '98'\n"),
            (component, "id: '97'\n"),
        ] {
            assert_eq!(
                cut_answer(&result),
                format!("{record}\n\n[output truncated]")
            );
        }

        let worklog = tools
            .jira_worklog_add(given(
                serde_json::json!({"key": "PROJ-1", "time_spent": "1h"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&worklog),
            "status: ok\nid: '96'\n\n\n[output truncated]"
        );

        let preview = tools
            .jira_link_create(given(serde_json::json!({
                "link_type": "Blocks", "inward": "PROJ-1", "outward": "PROJ-2", "dry_run": true
            })))
            .await
            .unwrap();
        assert!(cut_answer(&preview).ends_with("[output truncated]"));

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        let link = tools
            .jira_link_create(given(serde_json::json!({
                "link_type": "Blocks", "inward": "PROJ-1", "outward": "PROJ-2"
            })))
            .await
            .unwrap();
        assert_eq!(texts(&link), ["status: ok\n"]);

        // The read of the sprint that comes before its update.
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/sprint/99"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 99, "name": "S", "state": "active"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/99"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let update = tools
            .jira_sprint_update(given(serde_json::json!({"sprint_id": 99, "name": "T"})))
            .await
            .unwrap();
        assert_eq!(texts(&update), ["status: ok\n"]);
    }
}
