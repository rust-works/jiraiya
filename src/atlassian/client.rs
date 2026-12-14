//! Atlassian REST API client with Basic and Bearer authentication.
//!
//! Provides HTTP access to the JIRA REST API for reading and writing issues:
//! v3 on Cloud, and v2 on Server and Data Center where the two match (see
//! [`crate::atlassian::jira_deployment`]).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine;
use bytes::Bytes;
use reqwest::{header::HeaderValue, Client, Method, RequestBuilder};

use tokio_util::io::ReaderStream;

use crate::atlassian::account_id::NOT_AN_ACCOUNT_ID;
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::auth::{AtlassianAuth, AuthMode};
use crate::atlassian::confluence_deployment::ConfluenceServerDcGap;
use crate::atlassian::confluence_types::{
    ConfluenceCqlSearchEntry, ConfluenceCqlSearchResponse, ConfluenceSearchResult,
    ConfluenceSearchResults, ConfluenceUserGetEntry, ConfluenceUserGetResults,
    ConfluenceUserRecord, ConfluenceUserSearchResponse, ConfluenceUserSearchResult,
    ConfluenceUserSearchResults, SearchExcerpt,
};
use crate::atlassian::convert::adf_to_markdown;
use crate::atlassian::error::{is_site_unavailable_page, summarize_body, AtlassianError};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
use crate::atlassian::jira_deployment::{
    contains_adf, names_account_id, JiraUserId, ServerDcGap, TRANSITION_USER_FIELD,
};
use crate::atlassian::jira_hierarchy::find_issue_type;
use crate::atlassian::jira_marks::{check_field_marks, check_marks};
use crate::atlassian::jira_types::{
    AgileBoard, AgileBoardColumn, AgileBoardColumnStatus, AgileBoardConfig,
    AgileBoardConfigResponse, AgileBoardEstimation, AgileBoardList, AgileBoardListResponse,
    AgileEpic, AgileEpicList, AgileEpicListResponse, AgileIssueListResponse, AgileIssueResult,
    AgileIssueResults, AgileIssueStatusEntry, AgileIssueStatusResponse, AgileSprint,
    AgileSprintEntry, AgileSprintList, AgileSprintListResponse, AssignableScope,
    ConfluenceRemoteLinkTarget, CreateMeta, CreateMetaField, CreateScreen, DevStatusCommit,
    DevStatusResponse, DevStatusSummaryCategory, DevStatusSummaryResponse, EditMeta, EditMetaField,
    EditMetaSchema, FieldSelection, IssueEditMeta, IssueEditMetaField, JiraAllowedValueRaw,
    JiraAttachment, JiraAttachmentEntry, JiraAttachmentIssueResponse, JiraAuthoredComment,
    JiraChangelogEntry, JiraChangelogEntryResponse, JiraChangelogItem, JiraChangelogResponse,
    JiraComment, JiraCommentAuthor, JiraCommentEntry, JiraCommentsResponse, JiraComponent,
    JiraComponentEntry, JiraCreateMetaFieldRaw, JiraCreateMetaFieldsPage,
    JiraCreateMetaIssueTypesPage, JiraCreateMetaSchemaRaw, JiraCreateResponse, JiraCreatedIssue,
    JiraCustomField, JiraDevBranch, JiraDevCommit, JiraDevProvider, JiraDevPullRequest,
    JiraDevRepository, JiraDevStatus, JiraDevStatusCount, JiraDevStatusSummary, JiraEditMetaField,
    JiraEditMetaResponse, JiraExpandedChangelogIssue, JiraField, JiraFieldContextEntry,
    JiraFieldEntry, JiraFieldOption, JiraFieldOptionEntry, JiraIssue, JiraIssueCount,
    JiraIssueEnvelope, JiraIssueIdResponse, JiraIssueLink, JiraIssueLinksResponse, JiraIssuePlace,
    JiraIssuePlaceResponse, JiraIssueSubtasks, JiraIssueSubtasksResponse, JiraIssueType,
    JiraIssueTypeEntry, JiraIssueTypeStatuses, JiraLinkType, JiraLinkTypesResponse, JiraListPage,
    JiraListValueEntry, JiraListValuesPage, JiraOffsetPage, JiraOffsetSearchResponse, JiraPriority,
    JiraProject, JiraProjectDetails, JiraProjectDetailsEntry, JiraProjectEntry, JiraProjectList,
    JiraProjectSearchResponse, JiraProjectStatusesEntry, JiraProjectVersion,
    JiraProjectVersionEntry, JiraProjectVersionList, JiraRemoteIssueLink,
    JiraRemoteIssueLinkApplication, JiraRemoteIssueLinkEntry, JiraRemoteIssueLinkIcon,
    JiraRemoteIssueLinkObject, JiraRemoteLinkCreateResponse, JiraRemoteLinkWrite, JiraResolution,
    JiraSearchResponse, JiraSearchResult, JiraStatus, JiraStatusEntry, JiraTransition,
    JiraTransitionEntry, JiraTransitionToStatus, JiraTransitionsResponse, JiraUser,
    JiraUserGetResults, JiraUserRecord, JiraUserSearchEntry, JiraUserSearchResult,
    JiraUserSearchResults, JiraVersionCustomFieldCount, JiraVersionDateChange, JiraVersionDetails,
    JiraVersionEdit, JiraVersionIssueCounts, JiraVersionRelatedCountsResponse, JiraVersionRelease,
    JiraVersionReleasePreview, JiraVersionUnresolvedCount, JiraVisibility, JiraVisibilityChange,
    JiraVotes, JiraWatcherList, JiraWorklog, JiraWorklogEntry, JiraWorklogList,
    JiraWorklogResponse, RankPosition, SoftwareIssuePage, CONFLUENCE_APPLICATION_TYPE,
    CONFLUENCE_DEFAULT_APPLICATION_NAME, CONFLUENCE_DEFAULT_RELATIONSHIP, TEXTAREA_CUSTOM_TYPE,
};
use crate::atlassian::jira_types::{JiraProfileTimeZone, WorklogWrite, WorklogWriteOptions};
use crate::atlassian::media_embed::{parse_media_location, MediaRef};
use crate::atlassian::oauth::transport::{OAuthResponse, OAuthTransport, Redirects};
use crate::atlassian::query_literal::cql_literal;
use crate::atlassian::request_url::{
    confluence_next_url, list_items, path_segment, query_list, query_value,
};
use crate::atlassian::unconfirmed_create::{Create, UnreadBody};
use crate::atlassian::warnings;
use crate::atlassian::worklog_started::WorklogStarted;
use crate::request_log;
use crate::utils::checked_file::CheckedFile;
use crate::utils::http::{
    connect_timeout, read_timeout, send_with_retry_rebuilt, Attempt, Capture, RetryError, SentBody,
};
use crate::utils::path::display_path;

/// Service used for an authentication probe.
#[derive(Debug, Clone, Copy, clap::ValueEnum, Default)]
pub enum AuthService {
    /// Jira current user.
    #[default]
    Jira,
    /// Confluence current user.
    Confluence,
}

impl AuthService {
    /// The product's name, for messages.
    const fn product_name(self) -> &'static str {
        match self {
            Self::Jira => "Jira",
            Self::Confluence => "Confluence",
        }
    }
}

/// Says why a current-user request failed, without quoting the response:
/// credentials the product refused, a site or product that is not there, or a
/// product that is down for now. `body` is only inspected, never quoted.
fn auth_check_failure(service: AuthService, status: u16, body: &str) -> String {
    let product = service.product_name();
    match status {
        401 | 403 => format!(
            "Atlassian authentication failed: HTTP {status}: the credentials were rejected, or \
             the account cannot access {product} on this site"
        ),
        404 => format!(
            "Could not check authentication: HTTP 404: the {product} site was not found or is \
             not accessible. Check the instance URL, and that the site has {product}"
        ),
        503 if is_site_unavailable_page(body) => format!(
            "Could not check authentication: HTTP 503: the {product} site was not found or is \
             not available. Check the instance URL, or try again later"
        ),
        502..=504 => format!(
            "Could not check authentication: HTTP {status}: {product} is temporarily \
             unavailable. Try again later"
        ),
        500..=599 => format!(
            "Could not check authentication: HTTP {status}: {product} returned a server error. \
             Try again later"
        ),
        _ => format!("Atlassian authentication failed: HTTP {status}"),
    }
}

/// The board types Jira's board list accepts; it rejects any other value
/// with "Illegal value … for param type".
const BOARD_TYPES: [&str; 3] = ["scrum", "kanban", "simple"];

/// Splits a board type filter on commas, for `jira board list --type` and the
/// MCP `jira_board_list`: each item trimmed, empty ones dropped and the rest
/// lowercased (Jira matches types case-insensitively). A type Jira would
/// reject is an error here too, so a call the MCP server answers from its
/// cached catalogue treats it as Jira does.
pub(crate) fn board_types(board_type: Option<&str>) -> Result<Vec<String>> {
    let types: Vec<String> = list_items(board_type.into_iter().flat_map(|t| t.split(',')))
        .into_iter()
        .map(str::to_ascii_lowercase)
        .collect();
    if let Some(bad) = types.iter().find(|t| !BOARD_TYPES.contains(&t.as_str())) {
        anyhow::bail!(
            "Unknown board type `{bad}`: expected {} (or a comma-separated list)",
            BOARD_TYPES.map(|t| format!("`{t}`")).join(", ")
        );
    }
    Ok(types)
}

/// A free-text list filter as it is sent: as typed, or `None` when it is
/// blank and so filters nothing.
pub(crate) fn text_filter(text: Option<&str>) -> Option<&str> {
    text.filter(|t| !t.trim().is_empty())
}

/// `text` without case, so that one text can be looked for in another.
/// Character by character, with the final sigma as any other: lowercasing a
/// whole string picks the sigma by its place in the word, and a text and the
/// part of another that it matches can end their words in different places.
fn fold_case(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
        .collect()
}

/// The login failure Jira reports in `X-Seraph-LoginReason` when it did not
/// accept the credentials. The response then describes what an anonymous user
/// would see.
fn rejected_login(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get_all("x-seraph-loginreason")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find(|reason| matches!(*reason, "AUTHENTICATED_FAILED" | "AUTHENTICATION_DENIED"))
        .map(str::to_string)
}

/// The error for a request the retry loop could not complete. `what` names
/// the request in a send failure ("GET", "multipart POST").
fn transport_error(error: RetryError, what: &str) -> anyhow::Error {
    match error {
        RetryError::Build(error) => error,
        RetryError::Send(error) => anyhow::Error::new(error)
            .context(format!("Failed to send {what} request to Atlassian API")),
        RetryError::Read { status, error } => anyhow::Error::new(error).context(UnreadBody {
            status,
            request: what.to_string(),
        }),
        RetryError::WaitTooLong(wait) => anyhow::Error::new(wait),
        RetryError::NotResent(not_resent) => anyhow::Error::new(not_resent),
    }
}

/// Authenticated identity, allowing Cloud and self-hosted user identifiers.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthIdentity {
    /// User display name.
    pub display_name: String,
    /// Email, when disclosed by the service.
    pub email_address: Option<String>,
    /// Cloud account ID, when present.
    pub account_id: Option<String>,
    /// Self-hosted username.
    #[serde(alias = "name")]
    pub username: Option<String>,
    /// Self-hosted user key.
    #[serde(alias = "userKey")]
    pub key: Option<String>,
    #[serde(rename = "type")]
    user_type: Option<String>,
}

/// Internal page size for auto-pagination. Individual API calls request
/// this many items per page; the `limit` parameter controls the total.
pub(crate) const PAGE_SIZE: u32 = 100;

/// The most pages an offset-paged listing follows, so that a server that
/// ignores `startAt` cannot keep one going for ever.
const MAX_OFFSET_PAGES: usize = 1000;

/// How far into the users an assignable-user search can page: Jira takes its
/// ranges from the first thousand users only.
const ASSIGNABLE_RANGE: u32 = 1000;

/// Fields requested for each issue of a search, board or sprint listing.
const LISTED_ISSUE_FIELDS: [&str; 6] = [
    "summary",
    "status",
    "issuetype",
    "assignee",
    "priority",
    "labels",
];

/// The `fields` a listing requests: [`LISTED_ISSUE_FIELDS`] followed by
/// `extra` (field IDs, as [`AtlassianClient::resolve_field_ids`] returns
/// them), each once. A standard field excluded with `-<id>` is not requested.
fn listing_fields(extra: &[String]) -> Vec<String> {
    let mut fields: Vec<String> = LISTED_ISSUE_FIELDS
        .iter()
        .filter(|f| !extra.iter().any(|e| e.strip_prefix('-') == Some(**f)))
        .map(ToString::to_string)
        .collect();
    for id in extra {
        if !fields.contains(id) {
            fields.push(id.clone());
        }
    }
    fields
}

/// Converts one issue of a listing.
///
/// Anything that is not an ADF document is kept out of `description_adf`;
/// when `description` was asked for and is not ADF (the agile listings send
/// wiki markup), it goes into `custom_fields` instead. When `extra` fields
/// were requested, every other field with a value goes into `custom_fields`,
/// named from the response's `names` and in the order `extra` gives.
fn listed_issue(
    issue: JiraIssueEnvelope,
    names: &std::collections::BTreeMap<String, String>,
    extra: &[String],
) -> JiraIssue {
    let selection = if extra.is_empty() {
        FieldSelection::Standard
    } else {
        FieldSelection::All
    };
    let mut listed = issue.into_issue_named(&selection, names);
    if let Some(description) = listed
        .description_adf
        .take_if(|d| !d.is_object())
        .filter(|_| extra.iter().any(|id| id == "description"))
    {
        listed.custom_fields.push(JiraCustomField {
            id: "description".to_string(),
            name: names
                .get("description")
                .cloned()
                .unwrap_or_else(|| "Description".to_string()),
            value: description,
        });
    }
    listed.custom_fields.sort_by_key(|field| {
        extra
            .iter()
            .position(|id| *id == field.id)
            .unwrap_or(usize::MAX)
    });
    listed
}

/// Converts one project of a project listing.
fn listed_project(p: JiraProjectEntry) -> JiraProject {
    JiraProject {
        id: p.id,
        key: p.key,
        name: p.name,
        project_type: p.project_type_key,
        lead: p.lead.and_then(|l| l.display_name),
    }
}

/// `(total, has_more)` for a `startAt`-paged listing that stopped with
/// `returned` items. `reached_limit` is whether the caller's limit stopped
/// it, and `reported` the `total` Jira last sent, if any.
///
/// The listing has more when the limit stopped it, unless Jira's total shows
/// nothing was left. Then `total` is Jira's count (never below `returned`),
/// or `returned` when Jira sent none. A listing read to its last page
/// returned everything there is, so its `total` is `returned` even if Jira
/// counted more (items it then left out of the pages).
pub(crate) fn listing_count(
    returned: usize,
    reached_limit: bool,
    reported: Option<u32>,
) -> (u32, bool) {
    let returned = u32::try_from(returned).unwrap_or(u32::MAX);
    if !reached_limit {
        return (returned, false);
    }
    let has_more = reported.is_none_or(|total| returned < total);
    let total = reported.map_or(returned, |total| total.max(returned));
    (total, has_more)
}

/// Converts the options of a custom field context, giving each
/// cascading-select child option the value of its parent.
fn field_options(entries: Vec<JiraFieldOptionEntry>) -> Vec<JiraFieldOption> {
    let values: std::collections::HashMap<String, String> = entries
        .iter()
        .map(|o| (o.id.clone(), o.value.clone()))
        .collect();
    entries
        .into_iter()
        .map(|o| JiraFieldOption {
            parent_value: o.option_id.as_ref().and_then(|p| values.get(p).cloned()),
            parent_id: o.option_id,
            id: o.id,
            value: o.value,
            disabled: o.disabled,
        })
        .collect()
}

/// Most issues one agile move or rank request may carry.
const AGILE_ISSUE_BATCH: usize = 50;

/// An agile API ID, which Jira sends as a string or a number, as a string.
fn json_id(id: &serde_json::Value) -> String {
    match id {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Converts one entry of a 207 answer to a move or rank request. An entry
/// with no status succeeded unless it carries errors.
fn agile_issue_result(entry: AgileIssueStatusEntry) -> AgileIssueResult {
    let ok = match entry.status {
        Some(status) => (200..300).contains(&status),
        None => entry.errors.is_empty(),
    };
    let mut errors = entry.errors;
    if let (false, true, Some(status)) = (ok, errors.is_empty(), entry.status) {
        errors.push(format!("HTTP {status}"));
    }
    AgileIssueResult {
        issue: entry
            .issue_key
            .or_else(|| entry.issue_id.as_ref().map(json_id))
            .unwrap_or_default(),
        ok,
        errors,
    }
}

/// The account of a move or rank that ended after some of its requests: how
/// many issues those already `done` before `ended`, which issues they carried
/// (`sent`, the start of the `total` given), and which of those they did not do.
fn partial_batch_summary(
    results: &[AgileIssueResult],
    sent: &[&str],
    total: usize,
    done: &str,
    ended: &str,
) -> String {
    let succeeded = results.iter().filter(|r| r.ok).count();
    let mut summary = format!("{succeeded} of {total} issues were already {done} before {ended}");
    let failed: Vec<&str> = results
        .iter()
        .filter(|r| !r.ok)
        .map(|r| r.issue.as_str())
        .collect();
    match (sent.first(), sent.last()) {
        (Some(first), Some(last)) if succeeded > 0 => {
            summary.push_str(&format!(
                ": the first {} given, {first} to {last}",
                sent.len()
            ));
            if !failed.is_empty() {
                summary.push_str(&format!(", except {}", failed.join(", ")));
            }
        }
        _ if !failed.is_empty() => {
            summary.push_str(&format!(", and these were not: {}", failed.join(", ")));
        }
        _ => {}
    }
    summary
}

/// JIRA's standard error envelope returned by REST API v3 on validation
/// failures: `{ "errorMessages": [...], "errors": { "<field_id>": "<msg>" } }`.
#[derive(serde::Deserialize)]
struct JiraErrorEnvelope {
    #[serde(default, rename = "errorMessages")]
    _error_messages: Vec<String>,
    #[serde(default)]
    errors: std::collections::BTreeMap<String, String>,
}

/// Finds the one field `entry` names: an exact ID, else a display name,
/// matched exactly before ignoring case.
fn match_field_id(fields: &[JiraField], entry: &str) -> Result<String> {
    if let Some(field) = fields.iter().find(|f| f.id == entry) {
        return Ok(field.id.clone());
    }
    let lowercase = entry.to_lowercase();
    let mut matches: Vec<&JiraField> = fields.iter().filter(|f| f.name == entry).collect();
    if matches.is_empty() {
        matches = fields
            .iter()
            .filter(|f| f.name.to_lowercase() == lowercase)
            .collect();
    }
    match matches.as_slice() {
        [field] => Ok(field.id.clone()),
        [] => Err(anyhow::anyhow!(
            "Unknown field `{entry}`: it is neither a field ID nor a field name on this site \
             (see `jiraiya jira field list`, MCP: `jira_field_list`)"
        )),
        several => {
            let ids: Vec<_> = several.iter().map(|f| f.id.as_str()).collect();
            Err(anyhow::anyhow!(
                "Ambiguous field name `{entry}` matches {}; pass the field ID instead",
                ids.join(", ")
            ))
        }
    }
}

/// Builds an `anyhow::Error` for a non-success JIRA write response.
///
/// On HTTP 400, parses `body` as JIRA's standard
/// `{ "errorMessages": [...], "errors": {...} }` envelope and looks for
/// per-field errors whose message indicates the field requires an ADF
/// document (substring `"atlassian document"`, case-insensitive), among the
/// fields whose value in `sent`, the request's `fields`, was not already one:
/// Jira words its refusal of a document it does not accept the same way
/// (rust-works/jiraiya#508). When at least one such field is found, returns
/// [`AtlassianError::JiraAdfFieldRequired`] naming the offending field
/// IDs. A `reporter` error saying the field cannot be set, which is how Jira
/// refuses a reporter change without the Modify Reporter permission, returns
/// [`AtlassianError::JiraReporterRefused`] when it is the only field error, so
/// that no other field's error is hidden. All other status codes (and 400
/// responses with neither) fall back to [`AtlassianError::ApiRequestFailed`].
fn jira_write_error(
    status: u16,
    body: String,
    sent: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Error {
    if status == 400 {
        if let Ok(parsed) = serde_json::from_str::<JiraErrorEnvelope>(&body) {
            if let Some(message) = parsed
                .errors
                .get("reporter")
                .filter(|message| message.to_ascii_lowercase().contains("cannot be set"))
                .filter(|_| parsed.errors.len() == 1)
            {
                return AtlassianError::JiraReporterRefused {
                    original_message: message.clone(),
                    body,
                }
                .into();
            }
            let needle = "atlassian document";
            let matching: Vec<(&String, &String)> = parsed
                .errors
                .iter()
                .filter(|(_, msg)| msg.to_ascii_lowercase().contains(needle))
                .filter(|(field, _)| !sent.get(*field).is_some_and(is_adf_document_value))
                .collect();
            if !matching.is_empty() {
                let fields: Vec<String> = matching.iter().map(|(k, _)| (*k).clone()).collect();
                let original_message = matching[0].1.clone();
                return AtlassianError::JiraAdfFieldRequired {
                    fields,
                    original_message,
                    body,
                }
                .into();
            }
        }
    }
    AtlassianError::ApiRequestFailed { status, body }.into()
}

/// Whether a field value is an ADF document, as far as its `type` says.
fn is_adf_document_value(value: &serde_json::Value) -> bool {
    value.get("type").and_then(serde_json::Value::as_str) == Some("doc")
}

/// Shared HTTP client with Basic and Bearer authentication.
///
/// Backs every JIRA, Confluence, and Agile helper exposed by this crate.
/// Construct directly via [`AtlassianClient::new`] (instance URL + email + API
/// token) or, more commonly, via [`AtlassianClient::from_credentials`] which
/// accepts an [`AtlassianCredentials`](crate::atlassian::auth::AtlassianCredentials)
/// resolved from the `ATLASSIAN_INSTANCE_URL`, `ATLASSIAN_EMAIL`, and
/// `ATLASSIAN_API_TOKEN` (or `ATLASSIAN_PAT`) environment variables (falling back to
/// `~/.jiraiya/settings.json`) by
/// [`load_credentials`](crate::atlassian::auth::load_credentials).
///
/// Authenticates every request with the selected Basic or Bearer header.
/// The precomputed, sensitive Authorization header is attached to all
/// outbound calls. Every attempt is written to the request log, a connection or
/// a stalled read times out, and an HTTP 429 (or a 503 carrying `Retry-After`
/// for an idempotent method, or a 502 or 504 carrying it for a read) is
/// retried up to three times, honoring `Retry-After` and `X-RateLimit-Reset`
/// up to a limit.
///
/// Requests go out only through the transport methods (`get_json`, `post_json`,
/// `put_json`, `delete`, `post_multipart` and `get_bytes`, and the checked
/// forms of `post_json` and `delete`), which do all of this; a test fails if
/// one is sent any other way.
pub struct AtlassianClient {
    client: Client,
    /// The same, but one that never follows a redirect, for a request that
    /// only reads where a redirect points ([`Redirects::Keep`]).
    unfollowed: Client,
    instance_url: String,
    /// The `Authorization` header of an API token or a personal access token.
    /// Not sent under OAuth, whose token is attached per request by `oauth`.
    auth_header: HeaderValue,
    /// How the requests are signed when the credentials are an OAuth login.
    oauth: Option<Box<OAuthTransport>>,
    /// The deployment the credentials are for: Basic is Cloud and Bearer is
    /// Server or Data Center, and an OAuth login is Cloud, so Basic.
    auth_mode: AuthMode,
    /// Whether issue and comment edits ask Jira not to email watchers
    /// ([`Self::with_edit_notifications`]).
    suppress_edit_notifications: bool,
    /// Who the credentials are, never the secret: the email for Basic auth,
    /// `pat` for a bearer token. Recorded as the request log's
    /// `auth_principal`.
    principal: String,
    /// The site's cloud ID, once [`Self::site_cloud_id`] has asked for it.
    cloud_id: tokio::sync::OnceCell<String>,
}

/// The file one part of an upload sends.
#[derive(Clone, Copy)]
pub(crate) struct UploadSource<'a> {
    /// Names the file, and gives its type.
    pub path: &'a Path,
    /// What to send, when it has been read already; else the file at `path`
    /// is streamed.
    content: Option<&'a Bytes>,
}

impl<'a> UploadSource<'a> {
    /// The file at `path`, as it is when the request is sent: for a file the
    /// user names.
    pub fn on_disk(path: &'a Path) -> Self {
        Self {
            path,
            content: None,
        }
    }

    /// The content read from a file that was checked: for a file a document
    /// names.
    pub fn checked(file: &'a CheckedFile) -> Self {
        Self {
            path: file.path(),
            content: Some(file.content()),
        }
    }

    /// The length of the part, and its body.
    pub async fn body(self) -> Result<(u64, reqwest::Body)> {
        let path = self.path;
        if let Some(content) = self.content {
            return Ok((content.len() as u64, content.clone().into()));
        }
        let metadata = tokio::fs::metadata(path)
            .await
            .with_context(|| format!("Failed to read file metadata for {}", display_path(path)))?;
        // Before the open: Windows refuses to open a directory, which would
        // hide the reason behind "Failed to open".
        if metadata.is_dir() {
            anyhow::bail!("Cannot upload {}: it is a directory", display_path(path));
        }
        let handle = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("Failed to open {}", display_path(path)))?;
        let body = reqwest::Body::wrap_stream(ReaderStream::new(handle));
        Ok((metadata.len(), body))
    }
}

/// The multipart form uploading `files` as JIRA attachments.
/// A file given a name is attached under it, and any other under its own.
async fn attachments_form(
    files: &[(UploadSource<'_>, Option<String>)],
) -> Result<reqwest::multipart::Form> {
    let mut form = reqwest::multipart::Form::new();
    for (source, name) in files {
        let file = source.path;
        let filename = name
            .clone()
            .or_else(|| file.file_name().map(|s| s.to_string_lossy().into_owned()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "File path has no filename component: {}",
                    display_path(file)
                )
            })?;
        let (size, body) = source.body().await?;
        let mime = mime_guess::from_path(&filename).first_or_octet_stream();
        let part = reqwest::multipart::Part::stream_with_length(body, size)
            .file_name(filename)
            .mime_str(mime.essence_str())
            .with_context(|| format!("Invalid MIME type for {}", display_path(file)))?;
        form = form.part("file", part);
    }
    Ok(form)
}

/// Maps a raw `(schema.type, schema.custom)` pair from the JIRA field API into
/// the value jiraiya surfaces as `schema_type`. Rich-text custom fields are
/// reported as `"richtext"` so callers can detect ADF-required fields without
/// inspecting the plugin URI; all other fields pass through unchanged.
fn map_schema_type(raw_type: Option<String>, raw_custom: Option<&str>) -> Option<String> {
    if raw_custom == Some(TEXTAREA_CUSTOM_TYPE) {
        return Some("richtext".to_string());
    }
    raw_type
}

/// Whether a page of an endpoint paged by `startAt` and `total`, with no
/// `isLast`, is the last one: it is empty, the total is reached, or, when no
/// total is reported, it is shorter than the page size the server reports
/// (`max_results`), or than the one asked for when it reports none.
fn is_last_counted_page(
    page_count: usize,
    fetched: usize,
    total: Option<u32>,
    max_results: Option<u32>,
) -> bool {
    page_count == 0
        || match total {
            Some(total) => fetched >= total as usize,
            None => page_count < max_results.unwrap_or(PAGE_SIZE) as usize,
        }
}

/// Builds an [`EditMeta`] from a raw JIRA field-metadata map.
///
/// The editmeta, createmeta, and `expand=transitions.fields` transitions
/// responses all carry fields in the same [`JiraEditMetaField`] shape, so this
/// is the single normalization point for all three.
fn edit_meta_from_raw_fields(
    raw: std::collections::BTreeMap<String, JiraEditMetaField>,
) -> EditMeta {
    let fields = raw
        .into_iter()
        .map(|(id, field)| {
            let allowed_values = field.allowed_value_strings();
            let allowed_options = field.allowed_options();
            let cascading_options = if field.schema.as_ref().and_then(|s| s.kind.as_deref())
                == Some("option-with-child")
            {
                field.cascading_options()
            } else {
                Vec::new()
            };
            let schema: EditMetaSchema = field.schema.into();
            let has_default = field.has_default_value || field.default_value.is_some();
            (
                id,
                EditMetaField {
                    name: field.name.unwrap_or_default(),
                    schema,
                    allowed_values,
                    allowed_options,
                    cascading_options,
                    required: field.required,
                    has_default,
                },
            )
        })
        .collect();
    EditMeta { fields }
}

/// Normalizes raw edit/transition-screen fields into sorted display metadata:
/// required fields first, then alphabetically by name, then by field ID.
fn issue_edit_meta_fields_from_raw(
    raw: std::collections::BTreeMap<String, JiraEditMetaField>,
) -> Vec<IssueEditMetaField> {
    let mut fields: Vec<IssueEditMetaField> = raw
        .into_iter()
        .map(|(field_id, field)| {
            let schema = EditMetaSchema::from(field.schema);
            IssueEditMetaField {
                field_id,
                name: field.name.unwrap_or_default(),
                required: field.required,
                schema_type: schema.kind,
                items: schema.items,
                custom: schema.custom,
                operations: field.operations,
                allowed_values: field
                    .allowed_values
                    .into_iter()
                    .map(JiraAllowedValueRaw::into_allowed_value)
                    .collect(),
                default_value: field.default_value,
            }
        })
        .collect();

    fields.sort_by(|a, b| {
        b.required
            .cmp(&a.required)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.field_id.cmp(&b.field_id))
    });

    fields
}

/// Maps a raw transitions-response entry to the public [`JiraTransition`],
/// converting any expanded screen fields into [`IssueEditMetaField`] entries.
fn transition_from_entry(t: JiraTransitionEntry) -> JiraTransition {
    JiraTransition {
        id: t.id,
        name: t.name,
        to_status: t.to.map(|to| JiraTransitionToStatus {
            id: to.id,
            name: to.name,
            category: to.status_category.and_then(|sc| sc.key),
        }),
        has_screen: t.has_screen,
        fields: issue_edit_meta_fields_from_raw(t.fields),
    }
}

/// Validates that a date string is `YYYY-MM-DD`.
///
/// Surfaces a clear error before the request is sent, so callers don't
/// have to interpret JIRA's opaque 400s on malformed dates.
fn validate_iso_date(date: Option<&str>, field: &str) -> Result<()> {
    let Some(d) = date else { return Ok(()) };
    jiff::civil::Date::strptime("%Y-%m-%d", d)
        .with_context(|| format!("{field} must be YYYY-MM-DD, got {d:?}"))?;
    Ok(())
}

/// The value a version edit sends for one of its dates: `None` to leave it
/// out, `null` to remove it, or the new date, validated.
fn version_date_value(
    change: JiraVersionDateChange<'_>,
    field: &str,
) -> Result<Option<serde_json::Value>> {
    Ok(match change {
        JiraVersionDateChange::Keep => None,
        JiraVersionDateChange::Clear => Some(serde_json::Value::Null),
        // An empty date is refused rather than taken as a removal, so that an
        // unset variable cannot erase one.
        JiraVersionDateChange::Set("") => anyhow::bail!(
            "{field} must be YYYY-MM-DD, got \"\". To remove the date, pass \
             `--clear-{flag}` (MCP: `clear_{field}: true`).",
            flag = field.replace('_', "-")
        ),
        JiraVersionDateChange::Set(date) => {
            validate_iso_date(Some(date), field)?;
            Some(date.into())
        }
    })
}

/// Builds the JSON object body for [`AtlassianClient::edit_project_version`],
/// validating dates and rejecting an empty version name.
fn version_edit_body(
    edit: &JiraVersionEdit<'_>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let release_date = version_date_value(edit.release_date, "release_date")?;
    let start_date = version_date_value(edit.start_date, "start_date")?;
    if edit.name.is_some_and(|n| n.trim().is_empty()) {
        anyhow::bail!("A version name cannot be empty");
    }

    let mut body = serde_json::Map::new();
    if let Some(n) = edit.name {
        body.insert("name".to_string(), n.into());
    }
    if let Some(d) = edit.description {
        body.insert("description".to_string(), d.into());
    }
    if let Some(r) = edit.released {
        body.insert("released".to_string(), r.into());
    }
    if let Some(rd) = release_date {
        body.insert("releaseDate".to_string(), rd);
    }
    if let Some(a) = edit.archived {
        body.insert("archived".to_string(), a.into());
    }
    if let Some(sd) = start_date {
        body.insert("startDate".to_string(), sd);
    }
    if let Some(uri) = edit.move_unfixed_issues_to {
        body.insert("moveUnfixedIssuesTo".to_string(), uri.into());
    }
    Ok(body)
}

/// Checks that the version Jira answered an edit with no longer has the dates
/// the edit removed. Without a date to remove, the answer is not read.
async fn check_version_dates_cleared(
    version_id: &str,
    edit: &JiraVersionEdit<'_>,
    response: reqwest::Response,
) -> Result<()> {
    let clear_start = edit.start_date == JiraVersionDateChange::Clear;
    let clear_release = edit.release_date == JiraVersionDateChange::Clear;
    if !clear_start && !clear_release {
        return Ok(());
    }
    let version: JiraProjectVersionEntry = response.json().await.with_context(|| {
        format!(
            "Jira accepted the edit of version {version_id}, but its answer could not be read, \
             so check with `jira version show {version_id}` (MCP: `jira_version_get`) that the \
             date was removed"
        )
    })?;
    let kept: Vec<String> = [
        ("start date", clear_start, version.start_date),
        ("release date", clear_release, version.release_date),
    ]
    .into_iter()
    .filter_map(|(name, cleared, date)| {
        date.filter(|_| cleared)
            .map(|date| format!("the {name} {date}"))
    })
    .collect();
    if !kept.is_empty() {
        anyhow::bail!(
            "Jira accepted the edit of version {version_id} but did not remove {}",
            kept.join(" or ")
        );
    }
    Ok(())
}

/// A request a removal would send, built by the function that sends it, so
/// that a dry run shows what the call would do (rust-works/jiraiya#541).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedRequest {
    /// `DELETE`, `POST` or `PUT`.
    pub method: &'static str,
    /// The absolute URL.
    pub url: String,
    /// The request body, when it has one.
    pub body: Option<serde_json::Value>,
}

/// The checked moves of a version delete (see
/// [`AtlassianClient::delete_project_version`]).
struct VersionDeleteMoves {
    fix: Option<u64>,
    affected: Option<u64>,
    /// `(custom field number, target version)` pairs, each field once.
    custom_fields: Vec<(u64, u64)>,
}

/// Reads a target version ID that Jira takes as a number (the
/// `removeAndSwap` body), naming `what` it is the target for when it is not
/// one.
fn numeric_version_id(value: &str, what: &str) -> Result<u64> {
    value.trim().parse::<u64>().map_err(|_| {
        anyhow::anyhow!(
            "The version to move {what} to must be a numeric version ID, such as 10001; got \
             {value:?}"
        )
    })
}

/// Reads a custom field as the number `removeAndSwap` takes, from
/// `customfield_<n>` or `<n>`.
fn custom_field_number(field: &str) -> Result<u64> {
    let trimmed = field.trim();
    trimmed
        .strip_prefix("customfield_")
        .unwrap_or(trimmed)
        .parse::<u64>()
        .map_err(|_| {
            anyhow::anyhow!(
                "A custom field to move must be a custom field ID, such as customfield_10010 or \
                 10010; got {field:?}"
            )
        })
}

/// Whether a watcher list shows every watcher. Jira lists only the watchers
/// the caller may see, while `watchCount` counts them all.
fn watcher_list_complete(list: &JiraWatcherList) -> bool {
    list.watchers.len() >= list.watch_count as usize
}

/// The error for a watcher change naming a user Jira does not know: an
/// account ID on Jira Cloud, a user name on Server and Data Center.
///
/// Jira gives the same answer for a user the caller may not see, so the
/// message says so rather than claiming the user does not exist.
fn unknown_watcher_account(key: &str, user: &str, kind: JiraUserId) -> anyhow::Error {
    let instead = match kind {
        JiraUserId::AccountId => "An account ID is not a name or an email address",
        JiraUserId::UserName => "A user name is not a display name or an email address",
    };
    anyhow::anyhow!(
        "Jira found no user with the {} `{user}` (or none you may see), so the watchers of \
         {key} were not changed. {instead}: `jira user search` (MCP: `jira_user_search`) finds \
         one",
        kind.noun()
    )
}

/// The Jira site option that turns issue voting on.
const VOTING_OPTION: &str = "the \"Allow users to vote on issues\" option";

/// The explanation of a vote change Jira refused with a 404, which it
/// answers for a resolved issue and when voting is turned off. `verb` is
/// `add` or `withdraw`.
fn vote_refused(key: &str, verb: &str) -> String {
    format!(
        "Jira refused to {verb} your vote on {key}. It refuses to change a vote on a resolved \
         issue, and every vote when voting is turned off for the site ({VOTING_OPTION})"
    )
}

/// Adds `explanation` to a 404 from Jira's votes API, whose own message does
/// not always say why; other errors are returned unchanged.
fn with_vote_hint(err: anyhow::Error, explanation: String) -> anyhow::Error {
    let not_found = matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 404, .. })
    );
    if not_found {
        err.context(explanation)
    } else {
        err
    }
}

/// A comment as the CLI and MCP report it, from Jira's comment object.
fn comment_from_entry(entry: JiraCommentEntry) -> JiraComment {
    let (author, author_account_id) = author_names(entry.author);
    JiraComment {
        id: entry.id,
        author,
        author_account_id,
        body_adf: entry.body,
        created: entry.created.unwrap_or_default(),
        updated: entry.updated,
        visibility: entry.visibility,
        jsd_public: entry.jsd_public,
    }
}

/// A changelog entry as the CLI and MCP report it, from Jira's history entry.
pub(crate) fn changelog_entry(entry: JiraChangelogEntryResponse) -> JiraChangelogEntry {
    // Only where there is no account ID, which is Server and Data Center.
    let author_name = entry
        .author
        .as_ref()
        .filter(|author| author.account_id.is_none())
        .and_then(|author| author.name.clone())
        .filter(|name| !name.is_empty());
    let (author, author_account_id) = author_names(entry.author);
    JiraChangelogEntry {
        id: entry.id,
        author,
        author_account_id,
        author_name,
        created: entry.created.unwrap_or_default(),
        items: entry
            .items
            .into_iter()
            .map(|i| JiraChangelogItem {
                field: i.field,
                from_string: i.from_string,
                to_string: i.to_string,
            })
            .collect(),
    }
}

/// An author's display name (empty when Jira gives none) and account ID.
fn author_names(author: Option<JiraCommentAuthor>) -> (String, Option<String>) {
    author.map_or_else(Default::default, |a| {
        (a.display_name.unwrap_or_default(), a.account_id)
    })
}

/// The request body for adding or editing a comment: the ADF `body`, and a
/// `visibility` key when the restriction is set (an object) or removed
/// (`null`). Without the key, Jira keeps an edited comment's restriction. A
/// body with a mark Jira refuses is an error (see [`check_marks`]).
pub(crate) fn comment_body(
    body_adf: &ValidatedAdfDocument,
    visibility: Option<&impl serde::Serialize>,
) -> Result<serde_json::Value> {
    check_marks(body_adf)?;
    let mut body = serde_json::json!({ "body": body_adf });
    if let Some(v) = visibility {
        body["visibility"] =
            serde_json::to_value(v).context("Failed to serialize comment visibility")?;
    }
    Ok(body)
}

/// What a comment sent with a new issue link is called when it is refused.
pub(crate) const ISSUE_LINK_COMMENT: &str = "Adding a comment with a Jira issue link";

/// The request body of a new issue link, with its `comment` when it has one. A
/// comment with a mark Jira refuses is an error (see [`check_marks`]).
pub(crate) fn issue_link_body(
    type_name: &str,
    inward_key: &str,
    outward_key: &str,
    comment: Option<&ValidatedAdfDocument>,
) -> Result<serde_json::Value> {
    let mut body = serde_json::json!({
        "type": {"name": type_name},
        "inwardIssue": {"key": inward_key},
        "outwardIssue": {"key": outward_key},
    });
    if let Some(adf) = comment {
        body["comment"] = comment_body(adf, None::<&JiraVisibility>)?;
    }
    Ok(body)
}

/// Builds the JSON request body for `POST /rest/api/3/issue/{key}/remotelink`.
pub(crate) fn remote_issue_link_body(
    url: &str,
    title: &str,
    summary: Option<&str>,
    relationship: Option<&str>,
    global_id: Option<&str>,
    application: Option<&JiraRemoteIssueLinkApplication>,
) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "url".to_string(),
        serde_json::Value::String(url.to_string()),
    );
    object.insert(
        "title".to_string(),
        serde_json::Value::String(title.to_string()),
    );
    if let Some(s) = summary {
        object.insert(
            "summary".to_string(),
            serde_json::Value::String(s.to_string()),
        );
    }

    let mut body = serde_json::Map::new();
    body.insert("object".to_string(), serde_json::Value::Object(object));
    if let Some(r) = relationship {
        body.insert(
            "relationship".to_string(),
            serde_json::Value::String(r.to_string()),
        );
    }
    if let Some(g) = global_id {
        body.insert(
            "globalId".to_string(),
            serde_json::Value::String(g.to_string()),
        );
    }
    if let Some(app) = application {
        let mut app_map = serde_json::Map::new();
        if let Some(t) = &app.app_type {
            app_map.insert("type".to_string(), serde_json::Value::String(t.clone()));
        }
        if let Some(n) = &app.name {
            app_map.insert("name".to_string(), serde_json::Value::String(n.clone()));
        }
        if !app_map.is_empty() {
            body.insert(
                "application".to_string(),
                serde_json::Value::Object(app_map),
            );
        }
    }
    serde_json::Value::Object(body)
}

/// Builds the `application` metadata for a Confluence remote link.
pub(crate) fn confluence_remote_link_application(
    application_name: Option<&str>,
) -> JiraRemoteIssueLinkApplication {
    JiraRemoteIssueLinkApplication {
        app_type: Some(CONFLUENCE_APPLICATION_TYPE.to_string()),
        name: Some(
            application_name
                .unwrap_or(CONFLUENCE_DEFAULT_APPLICATION_NAME)
                .to_string(),
        ),
    }
}

/// Formats the `globalId` for a Confluence remote link:
/// `appId=<app_id>&pageId=<page_id>` when `app_id` is given and non-empty
/// (after trimming), otherwise `pageId=<page_id>`.
pub fn confluence_remote_link_global_id(page_id: &str, app_id: Option<&str>) -> String {
    let page_id = page_id.trim();
    match app_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("appId={id}&pageId={page_id}"),
        None => format!("pageId={page_id}"),
    }
}

/// `err`, from a link of `inward_key` sent with a comment, saying of a `400`,
/// whether or not its body arrived, that the link may exist without the
/// comment: Jira was seen to create it when it refused the comment.
fn commented_link_refused(inward_key: &str, err: anyhow::Error) -> anyhow::Error {
    let bad_request = matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400, .. })
    ) || err
        .downcast_ref::<UnreadBody>()
        .is_some_and(|unread| unread.status == 400);
    if bad_request {
        err.context(format!(
            "the comment was not added, but Jira may have created the link all the same: check \
             with `jira link list {inward_key}` (MCP: `jira_link_list`). Asking again for a \
             link that exists adds the comment without making a second one"
        ))
    } else {
        err
    }
}

/// Builds the `error` string stored on a stub user record when a single
/// account-ID lookup fails. Includes a short body snippet when the API
/// returned one so callers can distinguish "not found" from "no permission".
fn user_lookup_error(status: u16, body: &str) -> String {
    if body.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        let snippet: String = summarize_body(body).chars().take(200).collect();
        format!("HTTP {status}: {snippet}")
    }
}

/// The service a request URL belongs to, for the request log: `confluence`
/// for a `/wiki/` path (Cloud) and for an unversioned `/rest/api/` path
/// (Confluence Server and Data Center, such as `/rest/api/content/…` or
/// `/rest/api/user/current`), else `jira`, whose REST API paths carry a
/// version (`/rest/api/2/…`, `/rest/api/3/…`).
fn request_service(url: &str) -> &'static str {
    let unversioned = url
        .split_once("/rest/api/")
        .is_some_and(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit()));
    if url.contains("/wiki/") || unversioned {
        "confluence"
    } else {
        "jira"
    }
}

/// Maps one `GET /wiki/rest/api/search` result to a search hit. `web_base` is
/// the response's `_links.base`, which the result's relative `url` hangs off.
fn confluence_search_hit(
    entry: ConfluenceCqlSearchEntry,
    web_base: &str,
) -> ConfluenceSearchResult {
    let ConfluenceCqlSearchEntry {
        content,
        space,
        user,
        title,
        excerpt,
        url,
        entity_type,
        last_modified,
        result_global_container,
    } = entry;
    let entity_type = entity_type.unwrap_or_default();
    let title = title.map(|t| strip_search_highlights(&t));
    // The `/spaces/KEY` path of the space the hit is in.
    let container_key = result_global_container
        .and_then(|c| c.display_url)
        .and_then(|path| path.strip_prefix("/spaces/").map(String::from))
        .filter(|key| !key.is_empty() && !key.contains('/'));

    let mut hit = if let Some(content) = content {
        let space_key = content
            .space
            .and_then(|space| space.key)
            .or_else(|| {
                content
                    .expandable
                    .and_then(|e| e.space)
                    .and_then(|s| s.rsplit('/').next().map(String::from))
            })
            .or(container_key)
            .unwrap_or_default();
        // A comment or attachment sits in its container, the page holding
        // it; anything else under its direct parent, the last ancestor. A
        // page's container is its space, which has a name but no title.
        let container = content.container.filter(|c| c.title.is_some());
        let ancestor = content.ancestors.into_iter().last();
        let parent = match content.content_type.as_deref() {
            Some("comment" | "attachment") => container.or(ancestor),
            _ => ancestor.or(container),
        };
        let (parent_id, parent_title) = parent.map_or((None, None), |p| (p.id, p.title));
        ConfluenceSearchResult {
            id: content.id,
            title: content.title.or(title).unwrap_or_default(),
            space_key,
            content_type: content.content_type.unwrap_or(entity_type),
            parent_id,
            parent_title,
            ..ConfluenceSearchResult::default()
        }
    } else if let Some(space) = space {
        let key = space.key.or(container_key).unwrap_or_default();
        ConfluenceSearchResult {
            id: key.clone(),
            title: space.name.or(title).unwrap_or_default(),
            space_key: key,
            content_type: "space".to_string(),
            ..ConfluenceSearchResult::default()
        }
    } else {
        let (id, name) = user.map_or((None, None), |u| (u.account_id, u.display_name));
        ConfluenceSearchResult {
            id: id.unwrap_or_default(),
            title: name.or(title).unwrap_or_default(),
            space_key: container_key.unwrap_or_default(),
            content_type: entity_type,
            ..ConfluenceSearchResult::default()
        }
    };
    hit.url = url.filter(|u| !u.is_empty()).map(|u| {
        format!(
            "{}/{}",
            web_base.trim_end_matches('/'),
            u.trim_start_matches('/')
        )
    });
    hit.excerpt = excerpt
        .map(|e| strip_search_highlights(&e))
        .filter(|e| !e.trim().is_empty());
    hit.last_modified = last_modified.filter(|m| !m.is_empty());
    hit
}

/// What tells a search hit apart from the others: its type and ID, or its
/// URL when it has no ID. `None` when it has neither, so it is never taken
/// for a hit already listed.
fn search_hit_key(hit: &ConfluenceSearchResult) -> Option<(String, String)> {
    let id = if hit.id.is_empty() {
        hit.url.clone()?
    } else {
        hit.id.clone()
    };
    Some((hit.content_type.clone(), id))
}

/// Removes the `@@@hl@@@` / `@@@endhl@@@` markers Confluence puts around
/// matched words in search titles and excerpts.
fn strip_search_highlights(text: &str) -> String {
    text.replace("@@@hl@@@", "").replace("@@@endhl@@@", "")
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::items_after_test_module
)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{
        DevStatusAuthor, JiraReportedVisibility, JiraVisibilityTarget, JiraVisibilityType,
    };

    #[test]
    fn new_client_strips_trailing_slash() {
        let client =
            AtlassianClient::new("https://org.atlassian.net/", "user@test.com", "token").unwrap();
        assert_eq!(client.instance_url(), "https://org.atlassian.net");
    }

    #[test]
    fn new_client_preserves_clean_url() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        assert_eq!(client.instance_url(), "https://org.atlassian.net");
    }

    #[test]
    fn new_client_sets_basic_auth() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let expected_credentials = "user@test.com:token";
        let expected_encoded =
            base64::engine::general_purpose::STANDARD.encode(expected_credentials);
        assert_eq!(
            client.auth_header.to_str().unwrap(),
            format!("Basic {expected_encoded}")
        );
    }

    #[test]
    fn from_credentials() {
        let creds = crate::atlassian::auth::AtlassianCredentials {
            instance_url: "https://org.atlassian.net".to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "user@test.com".to_string(),
                api_token: "token123".into(),
            },
        };
        let client = AtlassianClient::from_credentials(&creds).unwrap();
        assert_eq!(client.instance_url(), "https://org.atlassian.net");
    }

    #[test]
    fn jira_issue_struct_fields() {
        let issue = JiraIssue {
            parent: None,
            key: "TEST-1".to_string(),
            summary: "Test issue".to_string(),
            description_adf: None,
            status: Some("Open".to_string()),
            issue_type: Some("Bug".to_string()),
            assignee: Some("Alice".to_string()),
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: Some("High".to_string()),
            labels: vec!["backend".to_string()],
            custom_fields: Vec::new(),
        };
        assert_eq!(issue.key, "TEST-1");
        assert_eq!(issue.labels.len(), 1);
    }

    #[test]
    fn jira_user_deserialization() {
        let json = r#"{
            "displayName": "Alice Smith",
            "emailAddress": "alice@example.com",
            "accountId": "abc123"
        }"#;
        let user: JiraUser = serde_json::from_str(json).unwrap();
        assert_eq!(user.display_name, "Alice Smith");
        assert_eq!(user.email_address.as_deref(), Some("alice@example.com"));
        assert_eq!(user.account_id, "abc123");
    }

    #[test]
    fn jira_user_optional_email() {
        let json = r#"{
            "displayName": "Bot",
            "accountId": "bot123"
        }"#;
        let user: JiraUser = serde_json::from_str(json).unwrap();
        assert!(user.email_address.is_none());
    }

    #[test]
    fn listed_issue_reads_the_standard_fields() {
        let json = r#"{
            "key": "PROJ-42",
            "fields": {
                "summary": "Test",
                "description": null,
                "status": {"name": "Open"},
                "issuetype": {"name": "Bug"},
                "assignee": {"displayName": "Bob"},
                "priority": {"name": "Medium"},
                "labels": ["frontend"]
            }
        }"#;
        let envelope: JiraIssueEnvelope = serde_json::from_str(json).unwrap();
        let issue = listed_issue(envelope, &std::collections::BTreeMap::new(), &[]);
        assert_eq!(issue.key, "PROJ-42");
        assert_eq!(issue.summary, "Test");
        assert_eq!(issue.status.as_deref(), Some("Open"));
        assert_eq!(issue.issue_type.as_deref(), Some("Bug"));
        assert_eq!(issue.assignee.as_deref(), Some("Bob"));
        assert_eq!(issue.priority.as_deref(), Some("Medium"));
        assert_eq!(issue.labels, vec!["frontend"]);
        assert!(issue.custom_fields.is_empty());
    }

    #[test]
    fn listed_issue_minimal_fields() {
        let json = r#"{
            "key": "PROJ-1",
            "fields": {
                "summary": null,
                "description": null,
                "status": null,
                "issuetype": null,
                "assignee": null,
                "priority": null,
                "labels": []
            }
        }"#;
        let envelope: JiraIssueEnvelope = serde_json::from_str(json).unwrap();
        let issue = listed_issue(envelope, &std::collections::BTreeMap::new(), &[]);
        assert_eq!(issue.key, "PROJ-1");
        assert!(issue.summary.is_empty());
        assert!(issue.status.is_none());
    }

    #[test]
    fn listed_issue_orders_selected_fields_as_requested() {
        let json = r#"{
            "key": "PROJ-7",
            "fields": {
                "summary": "S",
                "duedate": "2027-01-31",
                "customfield_10016": 5.0,
                "parent": {"key": "PROJ-1"},
                "resolution": null,
                "updated": "2027-01-02T03:04:05.000+0000"
            }
        }"#;
        let names: std::collections::BTreeMap<String, String> = [
            ("duedate", "Due date"),
            ("customfield_10016", "Story Points"),
            ("parent", "Parent"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let extra = ["parent", "customfield_10016", "duedate", "resolution"].map(String::from);
        let envelope: JiraIssueEnvelope = serde_json::from_str(json).unwrap();
        let issue = listed_issue(envelope, &names, &extra);
        let fields: Vec<(&str, &str)> = issue
            .custom_fields
            .iter()
            .map(|f| (f.id.as_str(), f.name.as_str()))
            .collect();
        // Requested order first, a null value dropped, and a field nobody
        // asked for by ID (from a wildcard) last, named by its ID.
        assert_eq!(
            fields,
            [
                ("parent", "Parent"),
                ("customfield_10016", "Story Points"),
                ("duedate", "Due date"),
                ("updated", "updated"),
            ]
        );
        assert_eq!(issue.custom_fields[1].value, serde_json::json!(5.0));
    }

    #[test]
    fn listed_issue_keeps_a_requested_wiki_description_as_a_field() {
        let json = r#"{"key": "P-1", "fields": {"summary": "S", "description": "h1. Wiki"}}"#;
        let names = std::collections::BTreeMap::new();
        let envelope: JiraIssueEnvelope = serde_json::from_str(json).unwrap();
        let issue = listed_issue(envelope, &names, &["description".to_string()]);
        assert!(issue.description_adf.is_none());
        assert_eq!(issue.custom_fields[0].id, "description");
        assert_eq!(issue.custom_fields[0].name, "Description");
        assert_eq!(issue.custom_fields[0].value, "h1. Wiki");

        // Not asked for: dropped, as before.
        let envelope: JiraIssueEnvelope = serde_json::from_str(json).unwrap();
        let issue = listed_issue(envelope, &names, &[]);
        assert!(issue.description_adf.is_none());
        assert!(issue.custom_fields.is_empty());
    }

    #[test]
    fn listing_fields_drops_an_excluded_standard_field() {
        assert_eq!(
            listing_fields(&["-labels".to_string()]),
            [
                "summary",
                "status",
                "issuetype",
                "assignee",
                "priority",
                "-labels"
            ]
        );
    }

    #[test]
    fn listing_fields_appends_extra_fields_once() {
        assert_eq!(
            listing_fields(&[
                "duedate".to_string(),
                "status".to_string(),
                "duedate".to_string()
            ]),
            [
                "summary",
                "status",
                "issuetype",
                "assignee",
                "priority",
                "labels",
                "duedate"
            ]
        );
    }

    #[tokio::test]
    async fn get_json_retries_on_429() {
        let server = wiremock::MockServer::start().await;

        // First request returns 429 with Retry-After: 0
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(wiremock::ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // Second request succeeds
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .get_json(&format!("{}/test", server.uri()))
            .await
            .unwrap();
        assert!(resp.status().is_success());
    }

    #[tokio::test]
    async fn get_json_returns_429_after_max_retries() {
        let server = wiremock::MockServer::start().await;

        // All requests return 429
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(wiremock::ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .get_json(&format!("{}/test", server.uri()))
            .await
            .unwrap();
        // After max retries, returns the 429 response to the caller
        assert_eq!(resp.status().as_u16(), 429);
    }

    // ── user-get (account ID → record) ────────────────────────────

    #[test]
    fn user_lookup_error_formats() {
        assert_eq!(user_lookup_error(404, ""), "HTTP 404");
        assert_eq!(user_lookup_error(404, "   "), "HTTP 404");
        assert_eq!(
            user_lookup_error(403, "no permission"),
            "HTTP 403: no permission"
        );
    }

    #[tokio::test]
    async fn get_jira_user_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .and(wiremock::matchers::query_param("accountId", "abc123"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "abc123",
                    "displayName": "Alice Smith",
                    "emailAddress": "alice@example.com",
                    "active": true,
                    "accountType": "atlassian"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let record = client.get_jira_user("abc123").await.unwrap();
        assert_eq!(record.account_id, "abc123");
        assert_eq!(record.display_name.as_deref(), Some("Alice Smith"));
        assert_eq!(record.email_address.as_deref(), Some("alice@example.com"));
        assert_eq!(record.active, Some(true));
        assert_eq!(record.account_type.as_deref(), Some("atlassian"));
        assert!(record.error.is_none());
    }

    #[tokio::test]
    async fn get_jira_user_deactivated_is_a_record_not_an_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "gone1",
                    "active": false,
                    "accountType": "atlassian"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let record = client.get_jira_user("gone1").await.unwrap();
        assert_eq!(record.account_id, "gone1");
        assert_eq!(record.active, Some(false));
        assert!(record.display_name.is_none());
        assert!(record.error.is_none());
    }

    #[tokio::test]
    async fn get_jira_user_not_found_yields_stub() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let record = client.get_jira_user("missing").await.unwrap();
        assert_eq!(record.account_id, "missing");
        assert!(record.display_name.is_none());
        assert!(record.error.as_deref().unwrap().starts_with("HTTP 404"));
    }

    #[tokio::test]
    async fn get_jira_user_unauthorized_is_hard_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.get_jira_user("whoever").await.is_err());
    }

    #[tokio::test]
    async fn get_jira_users_unauthorized_fails_the_batch() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let ids = ["0123456789abcdef01234567".to_string(), "carol2".to_string()];
        assert!(client.get_jira_users(&ids).await.is_err());
    }

    #[tokio::test]
    async fn get_jira_users_batch_survives_one_bad_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "00000000000000000000600d",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "00000000000000000000600d",
                    "displayName": "Good User",
                    "active": true
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "00000000000000000000bad0",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let ids = vec![
            "00000000000000000000600d".to_string(),
            "00000000000000000000bad0".to_string(),
        ];
        let results = client.get_jira_users(&ids).await.unwrap();
        assert_eq!(results.users.len(), 2);
        assert_eq!(results.users[0].account_id, "00000000000000000000600d");
        assert_eq!(results.users[0].display_name.as_deref(), Some("Good User"));
        assert!(results.users[0].error.is_none());
        assert_eq!(results.users[1].account_id, "00000000000000000000bad0");
        assert!(results.users[1].error.is_some());
    }

    #[tokio::test]
    async fn get_jira_users_empty_input_makes_no_requests() {
        let client = AtlassianClient::new("https://org.atlassian.net", "u@t.com", "tok").unwrap();
        let results = client.get_jira_users(&[]).await.unwrap();
        assert!(results.users.is_empty());
    }

    #[tokio::test]
    async fn get_confluence_user_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .and(wiremock::matchers::query_param("accountId", "abc123"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "abc123",
                    "accountType": "atlassian",
                    "displayName": "Alice Smith",
                    "email": "alice@example.com"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let record = client.get_confluence_user("abc123").await.unwrap();
        assert_eq!(record.account_id, "abc123");
        assert_eq!(record.display_name.as_deref(), Some("Alice Smith"));
        assert_eq!(record.email.as_deref(), Some("alice@example.com"));
        assert_eq!(record.account_type.as_deref(), Some("atlassian"));
        assert!(record.active.is_none());
        assert!(record.error.is_none());
    }

    #[tokio::test]
    async fn get_confluence_user_falls_back_to_public_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "app1",
                    "accountType": "app",
                    "publicName": "Automation App"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let record = client.get_confluence_user("app1").await.unwrap();
        assert_eq!(record.display_name.as_deref(), Some("Automation App"));
    }

    #[tokio::test]
    async fn get_confluence_user_not_found_yields_stub() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let record = client.get_confluence_user("missing").await.unwrap();
        assert_eq!(record.account_id, "missing");
        assert!(record.error.as_deref().unwrap().starts_with("HTTP 404"));
    }

    #[tokio::test]
    async fn get_confluence_user_unauthorized_is_hard_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.get_confluence_user("whoever").await.is_err());
    }

    #[tokio::test]
    async fn get_confluence_users_batch_survives_one_bad_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "00000000000000000000600d",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "00000000000000000000600d",
                    "displayName": "Good User"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "00000000000000000000bad0",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let ids = vec![
            "00000000000000000000600d".to_string(),
            "00000000000000000000bad0".to_string(),
        ];
        let results = client.get_confluence_users(&ids).await.unwrap();
        assert_eq!(results.users.len(), 2);
        assert_eq!(results.users[0].display_name.as_deref(), Some("Good User"));
        assert!(results.users[0].error.is_none());
        assert!(results.users[1].error.is_some());
    }

    #[tokio::test]
    async fn post_json_retries_on_429() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(wiremock::ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let body = serde_json::json!({"key": "value"});
        let resp = client
            .post_json(&format!("{}/test", server.uri()), &body)
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 201);
    }

    #[tokio::test]
    async fn delete_retries_on_429() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(wiremock::ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/test"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .delete(&format!("{}/test", server.uri()))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 204);
    }

    #[tokio::test]
    async fn get_json_sends_auth_header() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Basic dXNlckB0ZXN0LmNvbTp0b2tlbg==",
            ))
            .and(wiremock::matchers::header("Accept", "application/json"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .get_json(&format!("{}/test", server.uri()))
            .await
            .unwrap();
        assert!(resp.status().is_success());
    }

    /// A redirect to another site does not carry the credentials there: an
    /// MCP tool call can choose the site (issue rust-works/jiraiya#176), and the site can
    /// choose where it redirects.
    #[tokio::test]
    async fn a_redirect_to_another_site_does_not_carry_the_credentials() {
        let site = wiremock::MockServer::start().await;
        let elsewhere = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/landed", elsewhere.uri())),
            )
            .mount(&site)
            .await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})),
            )
            .expect(1)
            .mount(&elsewhere)
            .await;

        let client = AtlassianClient::new(&site.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .get_json(&format!("{}/test", site.uri()))
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let site_requests = site.received_requests().await.unwrap();
        assert!(site_requests[0].headers.contains_key("authorization"));
        let landed = elsewhere.received_requests().await.unwrap();
        assert_eq!(landed[0].url.path(), "/landed");
        assert!(
            !landed[0].headers.contains_key("authorization"),
            "{:?}",
            landed[0].headers
        );
    }

    #[tokio::test]
    async fn put_json_sends_body_and_auth() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Basic dXNlckB0ZXN0LmNvbTp0b2tlbg==",
            ))
            .and(wiremock::matchers::header(
                "Content-Type",
                "application/json",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let body = serde_json::json!({"key": "value"});
        let resp = client
            .put_json(&format!("{}/test", server.uri()), &body)
            .await
            .unwrap();
        assert!(resp.status().is_success());
    }

    #[tokio::test]
    async fn post_json_sends_body_and_auth() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Basic dXNlckB0ZXN0LmNvbTp0b2tlbg==",
            ))
            .and(wiremock::matchers::header(
                "Content-Type",
                "application/json",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let body = serde_json::json!({"name": "test"});
        let resp = client
            .post_json(&format!("{}/test", server.uri()), &body)
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 201);
    }

    #[tokio::test]
    async fn post_json_error_response() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let body = serde_json::json!({});
        let resp = client
            .post_json(&format!("{}/test", server.uri()), &body)
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);
    }

    #[tokio::test]
    async fn delete_sends_auth_header() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Basic dXNlckB0ZXN0LmNvbTp0b2tlbg==",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .delete(&format!("{}/test", server.uri()))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 204);
    }

    #[tokio::test]
    async fn delete_error_response() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resp = client
            .delete(&format!("{}/test", server.uri()))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404);
    }

    #[tokio::test]
    async fn get_issue_success() {
        let server = wiremock::MockServer::start().await;

        let issue_json = serde_json::json!({
            "key": "PROJ-42",
            "fields": {
                "summary": "Fix the bug",
                "description": {
                    "version": 1,
                    "type": "doc",
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Details"}]}]
                },
                "status": {"name": "Open"},
                "issuetype": {"name": "Bug"},
                "assignee": {
                    "displayName": "Alice",
                    "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                },
                "reporter": {
                    "displayName": "Bob",
                    "accountId": "123456:00000000-0000-0000-0000-00000000000b"
                },
                "priority": {"name": "High"},
                "labels": ["backend", "urgent"],
                "parent": {
                    "id": "10040",
                    "key": "PROJ-40",
                    "self": "https://example.atlassian.net/rest/api/3/issue/10040",
                    "fields": {"summary": "The epic"}
                }
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .and(wiremock::matchers::query_param(
                "fields",
                "summary,description,status,issuetype,assignee,reporter,priority,labels,parent",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&issue_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client.get_issue("PROJ-42").await.unwrap();

        assert_eq!(issue.key, "PROJ-42");
        assert_eq!(issue.summary, "Fix the bug");
        assert_eq!(issue.status.as_deref(), Some("Open"));
        assert_eq!(issue.issue_type.as_deref(), Some("Bug"));
        assert_eq!(issue.assignee.as_deref(), Some("Alice"));
        assert_eq!(
            issue.assignee_account_id.as_deref(),
            Some("123456:00000000-0000-0000-0000-00000000000a")
        );
        assert_eq!(issue.reporter.as_deref(), Some("Bob"));
        assert_eq!(
            issue.reporter_account_id.as_deref(),
            Some("123456:00000000-0000-0000-0000-00000000000b")
        );
        assert_eq!(issue.priority.as_deref(), Some("High"));
        assert_eq!(issue.labels, vec!["backend", "urgent"]);
        assert_eq!(issue.parent.as_deref(), Some("PROJ-40"));
        assert!(issue.description_adf.is_some());
    }

    #[tokio::test]
    async fn get_issue_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_issue("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_issue_with_fields_named_populates_custom_fields() {
        let server = wiremock::MockServer::start().await;

        let issue_json = serde_json::json!({
            "key": "ACME-1",
            "fields": {
                "summary": "S",
                "description": null,
                "status": {"name": "Open"},
                "issuetype": {"name": "Bug"},
                "assignee": null,
                "priority": null,
                "labels": [],
                "customfield_10088": {
                    "type": "doc",
                    "version": 1,
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": "AC"}]}]
                }
            },
            "names": {
                "customfield_10088": "Acceptance Criteria"
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::query_param("expand", "names,schema"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&issue_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client
            .get_issue_with_fields(
                "ACME-1",
                FieldSelection::Named(vec!["customfield_10088".to_string()]),
            )
            .await
            .unwrap();

        assert_eq!(issue.key, "ACME-1");
        assert_eq!(issue.custom_fields.len(), 1);
        let cf = &issue.custom_fields[0];
        assert_eq!(cf.id, "customfield_10088");
        assert_eq!(cf.name, "Acceptance Criteria");
        assert_eq!(cf.value["type"], "doc");
    }

    /// Mounts a field list holding two fields that share a name.
    async fn mount_field_list(server: &wiremock::MockServer, times: u64) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "duedate", "name": "Due date", "custom": false},
                    {"id": "reporter", "name": "Reporter", "custom": false},
                    {"id": "customfield_1", "name": "Points", "custom": true},
                    {"id": "customfield_2", "name": "Team", "custom": true},
                    {"id": "customfield_3", "name": "Team", "custom": true}
                ])),
            )
            .expect(times)
            .mount(server)
            .await;
    }

    async fn read_named(server: &wiremock::MockServer, names: &[&str]) -> Result<JiraIssue> {
        let names = names.iter().map(ToString::to_string).collect();
        AtlassianClient::new(&server.uri(), "user@test.com", "token")
            .unwrap()
            .get_issue_with_fields("ACME-1", FieldSelection::Named(names))
            .await
    }

    #[tokio::test]
    async fn named_field_selection_requests_field_ids() {
        let server = wiremock::MockServer::start().await;
        mount_field_list(&server, 1).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::query_param(
                "fields",
                "summary,description,status,issuetype,assignee,reporter,priority,labels,parent,\
                 duedate,customfield_1,duedate,customfield_3,*navigable,-comment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "ACME-1",
                    "fields": {"summary": "S", "duedate": "2026-01-01"},
                    "names": {"duedate": "Due date"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let issue = read_named(
            &server,
            &[
                "Due date",
                " points ",
                "duedate",
                "customfield_3",
                "*navigable",
                "-comment",
            ],
        )
        .await
        .unwrap();
        assert_eq!(issue.custom_fields[0].name, "Due date");
    }

    #[tokio::test]
    async fn a_named_read_keeps_the_reporter_among_its_fields_only_when_named() {
        // Issue #321: every read asks for the reporter, which `--format adf
        // --fields duedate` must not then show as a field.
        for (names, ids) in [
            (&["Due date"][..], &["duedate"][..]),
            (&["Due date", "Reporter"][..], &["duedate", "reporter"][..]),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_field_list(&server, 1).await;
            wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "key": "ACME-1",
                        "fields": {
                            "summary": "S",
                            "duedate": "2026-01-01",
                            "reporter": {"displayName": "Bob", "accountId": "123456:0b"}
                        }
                    }),
                ))
                .mount(&server)
                .await;
            let issue = read_named(&server, names).await.unwrap();
            assert_eq!(issue.reporter.as_deref(), Some("Bob"));
            let found: Vec<&str> = issue.custom_fields.iter().map(|f| f.id.as_str()).collect();
            assert_eq!(found, ids, "{names:?}");
        }
    }

    #[tokio::test]
    async fn named_field_selection_reports_ambiguous_and_unknown_names() {
        for (name, expected) in [
            ("Team", "matches customfield_2, customfield_3"),
            (
                "Nonsense",
                "Unknown field `Nonsense`: it is neither a field ID nor a field name on this \
                 site (see `jiraiya jira field list`, MCP: `jira_field_list`)",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_field_list(&server, 1).await;
            // No issue mock: the selection fails before the issue is read.
            let err = read_named(&server, &[name]).await.unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn custom_field_ids_need_no_field_list() {
        let server = wiremock::MockServer::start().await;
        mount_field_list(&server, 0).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"key": "ACME-1", "fields": {"summary": "S"}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        read_named(&server, &["customfield_10088"]).await.unwrap();
    }

    #[tokio::test]
    async fn get_issue_with_fields_standard_omits_custom_fields() {
        let server = wiremock::MockServer::start().await;

        let issue_json = serde_json::json!({
            "key": "ACME-1",
            "fields": {
                "summary": "S",
                "description": null,
                "status": null,
                "issuetype": null,
                "assignee": null,
                "priority": null,
                "labels": [],
                "customfield_10088": {"value": "Unplanned"}
            },
            "names": {
                "customfield_10088": "Planned / Unplanned Work"
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&issue_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client
            .get_issue_with_fields("ACME-1", FieldSelection::Standard)
            .await
            .unwrap();

        assert!(issue.custom_fields.is_empty());
    }

    #[tokio::test]
    async fn get_issue_with_fields_all_uses_star_param() {
        let server = wiremock::MockServer::start().await;

        let issue_json = serde_json::json!({
            "key": "ACME-1",
            "fields": {
                "summary": "S",
                "description": null,
                "status": null,
                "issuetype": null,
                "assignee": null,
                "priority": null,
                "labels": [],
                "parent": {"id": "10040", "key": "ACME-0", "fields": {"summary": "Epic"}},
                "customfield_10001": {"value": "Unplanned"},
                "customfield_10002": 42
            },
            "names": {
                "parent": "Parent",
                "customfield_10001": "Planned / Unplanned Work",
                "customfield_10002": "Story points"
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::query_param("fields", "*all"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&issue_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client
            .get_issue_with_fields("ACME-1", FieldSelection::All)
            .await
            .unwrap();

        // Issue #182: the parent is a standard field. It stays among the
        // custom fields too, under its site's name, for comparisons.
        assert_eq!(issue.parent.as_deref(), Some("ACME-0"));
        assert_eq!(issue.custom_fields.len(), 3);
        let names: Vec<&str> = issue
            .custom_fields
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(names.contains(&"Planned / Unplanned Work"));
        assert!(names.contains(&"Story points"));
    }

    #[tokio::test]
    async fn get_editmeta_parses_field_schema() {
        let server = wiremock::MockServer::start().await;

        let editmeta_json = serde_json::json!({
            "fields": {
                "customfield_10088": {
                    "name": "Acceptance Criteria",
                    "schema": {
                        "type": "string",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea",
                        "customId": 19300
                    }
                },
                "customfield_10001": {
                    "name": "Planned / Unplanned Work",
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select",
                        "customId": 10001
                    }
                },
                "labels": {
                    "name": "Labels",
                    "schema": {
                        "type": "array",
                        "items": "string",
                        "system": "labels"
                    }
                },
                "description": {
                    "name": "Description",
                    "schema": {
                        "type": "string",
                        "system": "description"
                    }
                },
                "parent": {
                    "name": "Parent",
                    "required": true,
                    "schema": {"type": "issuelink", "system": "parent"}
                }
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/ACME-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&editmeta_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client.get_editmeta("ACME-1").await.unwrap();

        assert_eq!(meta.fields.len(), 5);
        let ac = meta.fields.get("customfield_10088").unwrap();
        assert_eq!(ac.name, "Acceptance Criteria");
        assert!(ac.is_adf_rich_text());
        let opt = meta.fields.get("customfield_10001").unwrap();
        assert_eq!(opt.schema.kind, "option");
        assert!(!opt.is_adf_rich_text());
        let labels = meta.fields.get("labels").unwrap();
        assert_eq!(labels.schema.kind, "array");
        assert_eq!(labels.schema.items.as_deref(), Some("string"));
        assert_eq!(labels.schema.system.as_deref(), Some("labels"));
        assert!(!labels.is_adf_rich_text());
        let description = meta.fields.get("description").unwrap();
        assert_eq!(description.schema.system.as_deref(), Some("description"));
        assert!(description.is_adf_rich_text());
        // `required` is read where the meta gives it, and is `false` otherwise.
        assert!(meta.fields["parent"].required);
        assert!(!description.required);
    }

    #[tokio::test]
    async fn get_editmeta_keeps_the_ids_of_the_allowed_values() {
        // Issue #404: a version picker's versions, by ID and name.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "customfield_30": {
                            "name": "Target version",
                            "schema": {
                                "type": "version",
                                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:version"
                            },
                            "allowedValues": [
                                {"id": "10200", "name": "1.0", "archived": false},
                                {"id": "10201", "value": "2.0"},
                                {"id": "10202"},
                                {"name": "no ID"}
                            ]
                        }
                    }
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client.get_editmeta("PROJ-1").await.unwrap();
        let field = &meta.fields["customfield_30"];
        assert_eq!(field.allowed_values, vec!["1.0", "2.0", "no ID"]);
        let options: Vec<_> = field
            .allowed_options
            .iter()
            .map(|o| (o.id.as_str(), o.name.as_str()))
            .collect();
        assert_eq!(
            options,
            [("10200", "1.0"), ("10201", "2.0"), ("10202", "10202")]
        );
    }

    #[tokio::test]
    async fn get_editmeta_api_error_surfaces_status() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_editmeta("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn update_issue_with_custom_fields_merges_into_payload() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "description": {"version": 1, "type": "doc", "content": []},
                    "summary": "New title",
                    "customfield_10001": {"value": "Unplanned"},
                    "customfield_10088": {
                        "type": "doc",
                        "version": 1,
                        "content": [{"type": "paragraph"}]
                    }
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let mut custom = std::collections::BTreeMap::new();
        custom.insert(
            "customfield_10001".to_string(),
            serde_json::json!({"value": "Unplanned"}),
        );
        custom.insert(
            "customfield_10088".to_string(),
            serde_json::json!({"type": "doc", "version": 1, "content": [{"type": "paragraph"}]}),
        );
        let result = client
            .update_issue_with_custom_fields("ACME-1", Some(&adf), Some("New title"), &custom)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn no_jira_send_carries_a_mark_jira_refuses() {
        // Issue rust-works/jiraiya#529: the shared validator takes these, and
        // Jira answers them with a 400 that names nothing.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = crate::atlassian::adf_validated::body_to_validated_adf("***\n{breakout=wide}\n")
            .unwrap();
        let none = std::collections::BTreeMap::new();
        let fields = std::collections::BTreeMap::from([(
            "customfield_10088".to_string(),
            serde_json::to_value(&adf).unwrap(),
        )]);
        let options = WorklogWriteOptions::default();

        let errors = [
            client.update_issue("ACME-1", &adf, None).await.unwrap_err(),
            client
                .update_issue_with_custom_fields("ACME-1", None, None, &fields)
                .await
                .unwrap_err(),
            client
                .create_issue("ACME", "Task", "S", Some(&adf), &[])
                .await
                .unwrap_err(),
            client
                .create_issue_with_custom_fields("ACME", "Task", Some("S"), None, &[], &fields)
                .await
                .unwrap_err(),
            client.add_comment("ACME-1", &adf, None).await.unwrap_err(),
            client
                .update_comment("ACME-1", "1", &adf, None)
                .await
                .unwrap_err(),
            client
                .add_worklog("ACME-1", "1h", None, Some(&adf), &options)
                .await
                .unwrap_err(),
            client
                .update_worklog("ACME-1", "1", None, None, Some(&adf), &options)
                .await
                .unwrap_err(),
            client
                .do_transition_with_fields("ACME-1", "1", &none, Some(&adf), None)
                .await
                .unwrap_err(),
            client
                .do_transition_with_fields("ACME-1", "1", &fields, None, None)
                .await
                .unwrap_err(),
        ];
        for err in errors {
            let message = format!("{err:#}");
            assert!(message.contains("`breakout` on a `rule`"), "{message}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn update_issue_rejects_a_description_given_twice() {
        // Issue #187: a `description` field would silently replace the body.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let custom = std::collections::BTreeMap::from([(
            "description".to_string(),
            serde_json::json!({"version": 1, "type": "doc", "content": []}),
        )]);
        let err = client
            .update_issue_with_custom_fields("ACME-1", Some(&adf), None, &custom)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("supply it once"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());

        // Without a body, the field alone sets the description.
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client
            .update_issue_with_custom_fields("ACME-1", None, None, &custom)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_issue_with_no_fields_errors() {
        let client =
            AtlassianClient::new("https://example.atlassian.net", "user@test.com", "token")
                .unwrap();
        let err = client
            .update_issue_with_custom_fields(
                "ACME-1",
                None,
                None,
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no fields to update"));
    }

    #[tokio::test]
    async fn update_issue_shim_sends_no_custom_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "description": {"version": 1, "type": "doc", "content": []}
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        client.update_issue("ACME-1", &adf, None).await.unwrap();
    }

    #[tokio::test]
    async fn get_issue_with_fields_falls_back_to_id_when_names_missing() {
        let server = wiremock::MockServer::start().await;

        let issue_json = serde_json::json!({
            "key": "ACME-1",
            "fields": {
                "summary": "S",
                "description": null,
                "status": null,
                "issuetype": null,
                "assignee": null,
                "priority": null,
                "labels": [],
                "customfield_99999": "raw"
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&issue_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client
            .get_issue_with_fields("ACME-1", FieldSelection::All)
            .await
            .unwrap();

        assert_eq!(issue.custom_fields.len(), 1);
        assert_eq!(issue.custom_fields[0].name, "customfield_99999");
    }

    #[tokio::test]
    async fn update_issue_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let result = client
            .update_issue("PROJ-42", &adf, Some("New title"))
            .await;
        assert!(result.is_ok());
    }

    /// Every PUT `client` sends for an issue edit and a comment edit, as
    /// `path?query`, against a server that accepts both.
    async fn edit_requests(notify_users: Option<bool>) -> Vec<String> {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/issue/PROJ-1/comment/100",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "author": {"displayName": "Me"},
                "created": "2026-04-01T10:00:00.000+0000"
            })),
        )
        .mount(&server)
        .await;
        let mut client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        if let Some(notify_users) = notify_users {
            client = client.with_edit_notifications(notify_users);
        }
        let adf = ValidatedAdfDocument::empty();
        client.update_issue("PROJ-1", &adf, None).await.unwrap();
        client
            .update_comment("PROJ-1", "100", &adf, None)
            .await
            .unwrap();
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| match r.url.query() {
                Some(query) => format!("{}?{query}", r.url.path()),
                None => r.url.path().to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn issue_and_comment_edits_say_nothing_of_notifications_unless_asked() {
        for notify_users in [None, Some(true)] {
            assert_eq!(
                edit_requests(notify_users).await,
                [
                    "/rest/api/3/issue/PROJ-1",
                    "/rest/api/3/issue/PROJ-1/comment/100"
                ]
            );
        }
    }

    #[tokio::test]
    async fn issue_and_comment_edits_ask_for_no_notification() {
        assert_eq!(
            edit_requests(Some(false)).await,
            [
                "/rest/api/3/issue/PROJ-1?notifyUsers=false",
                "/rest/api/3/issue/PROJ-1/comment/100?notifyUsers=false"
            ]
        );
    }

    /// What users report Jira answering someone who is not an administrator:
    /// its own words reach the caller, and nothing is sent again without the
    /// flag.
    #[tokio::test]
    async fn a_refusal_to_withhold_notifications_is_shown_and_not_retried() {
        const REFUSAL: &str = "To discard the user notification either admin or project admin \
                               permissions are required.";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(
                wiremock::ResponseTemplate::new(403)
                    .set_body_json(serde_json::json!({"errorMessages": [REFUSAL], "errors": {}})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")
            .unwrap()
            .with_edit_notifications(false);
        let adf = ValidatedAdfDocument::empty();
        let issue = client.update_issue("PROJ-1", &adf, None).await.unwrap_err();
        let comment = client
            .update_comment("PROJ-1", "100", &adf, None)
            .await
            .unwrap_err();
        for err in [issue, comment] {
            let message = err.to_string();
            assert!(message.contains("HTTP 403"), "{message}");
            assert!(message.contains(REFUSAL), "{message}");
        }
    }

    #[tokio::test]
    async fn update_issue_without_summary() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let result = client.update_issue("PROJ-42", &adf, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn update_issue_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let err = client
            .update_issue("PROJ-42", &adf, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn search_issues_success() {
        let server = wiremock::MockServer::start().await;

        let search_json = serde_json::json!({
            "issues": [
                {
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "First issue",
                        "description": null,
                        "status": {"name": "Open"},
                        "issuetype": {"name": "Bug"},
                        "assignee": {"displayName": "Alice"},
                        "priority": {"name": "High"},
                        "labels": []
                    }
                },
                {
                    "key": "PROJ-2",
                    "fields": {
                        "summary": "Second issue",
                        "description": null,
                        "status": {"name": "Done"},
                        "issuetype": {"name": "Task"},
                        "assignee": null,
                        "priority": null,
                        "labels": ["backend"]
                    }
                }
            ],
            "total": 2
        });

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&search_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = PROJ", 50, &[])
            .await
            .unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.issues.len(), 2);
        assert_eq!(result.issues[0].key, "PROJ-1");
        assert_eq!(result.issues[0].summary, "First issue");
        assert_eq!(result.issues[0].status.as_deref(), Some("Open"));
        assert_eq!(result.issues[1].key, "PROJ-2");
        assert!(result.issues[1].assignee.is_none());
    }

    #[tokio::test]
    async fn search_issues_without_total() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Test",
                            "description": null,
                            "status": null,
                            "issuetype": null,
                            "assignee": null,
                            "priority": null,
                            "labels": []
                        }
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = PROJ", 50, &[])
            .await
            .unwrap();

        assert_eq!(result.issues.len(), 1);
        // total falls back to issues count when not in response
        assert_eq!(result.total, 1);
    }

    #[tokio::test]
    async fn search_issues_empty_results() {
        let server = wiremock::MockServer::start().await;
        // A valid query that matches nothing: the check passes.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/jql/parse"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"queries": [{"query": "labels = none", "structure": {}}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": [], "total": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("labels = none", 50, &[])
            .await
            .unwrap();

        assert_eq!(result.total, 0);
        assert!(result.issues.is_empty());
    }

    #[tokio::test]
    async fn search_issues_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Invalid JQL query"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .search_issues("invalid jql !!!", 50, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn create_issue_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"key": "PROJ-124", "id": "10042", "self": "https://org.atlassian.net/rest/api/3/issue/10042"}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .create_issue("PROJ", "Bug", "Fix login", None, &[])
            .await
            .unwrap();

        assert_eq!(result.key, "PROJ-124");
        assert_eq!(result.id, "10042");
        assert!(result.self_url.contains("10042"));
    }

    #[tokio::test]
    async fn create_issue_with_description_and_labels() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"key": "PROJ-125", "id": "10043", "self": "https://org.atlassian.net/rest/api/3/issue/10043"}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let labels = vec!["backend".to_string(), "urgent".to_string()];
        let result = client
            .create_issue("PROJ", "Task", "Add feature", Some(&adf), &labels)
            .await
            .unwrap();

        assert_eq!(result.key, "PROJ-125");
    }

    #[tokio::test]
    async fn create_issue_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Project not found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_issue("NOPE", "Bug", "Test", None, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn create_issue_rejects_a_description_given_twice() {
        // Issue #200: a `description` field would silently replace the body.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let custom = std::collections::BTreeMap::from([(
            "description".to_string(),
            serde_json::json!({"version": 1, "type": "doc", "content": []}),
        )]);
        let err = client
            .create_issue_with_custom_fields("PROJ", "Task", Some("S"), Some(&adf), &[], &custom)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("supply it once"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());

        // Without a body, the field alone sets the description.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "1", "key": "PROJ-1", "self": "x"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        client
            .create_issue_with_custom_fields("PROJ", "Task", Some("S"), None, &[], &custom)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_issue_rejects_a_summary_given_twice_or_not_at_all() {
        // Issue #219: a `summary` field would silently replace the summary.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let custom = std::collections::BTreeMap::from([(
            "summary".to_string(),
            serde_json::json!("From the field"),
        )]);
        let err = client
            .create_issue_with_custom_fields("PROJ", "Task", Some("S"), None, &[], &custom)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("supply it once"), "{err}");
        let err = client
            .create_issue_with_custom_fields(
                "PROJ",
                "Task",
                None,
                None,
                &[],
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no summary"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());

        // Without a summary argument, the field alone is the summary.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "From the field"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "1", "key": "PROJ-1", "self": "x"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        client
            .create_issue_with_custom_fields("PROJ", "Task", None, None, &[], &custom)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_issue_with_custom_fields_merges_into_payload() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "Test",
                    "customfield_10001": {"value": "Unplanned"}
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "key": "PROJ-100",
                    "self": "https://org.atlassian.net/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut custom = std::collections::BTreeMap::new();
        custom.insert(
            "customfield_10001".to_string(),
            serde_json::json!({"value": "Unplanned"}),
        );
        let result = client
            .create_issue_with_custom_fields("PROJ", "Task", Some("Test"), None, &[], &custom)
            .await
            .unwrap();
        assert_eq!(result.key, "PROJ-100");
    }

    #[tokio::test]
    async fn create_issue_surfaces_adf_field_required_on_400() {
        // Issue #1047: a 400 whose error envelope reports a field needs an
        // "Atlassian document" must surface as the actionable
        // JiraAdfFieldRequired, matching the update path's behaviour.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "errorMessages": [],
                    "errors": {
                        "description": "Operation value must be an Atlassian document."
                    }
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_issue_with_custom_fields(
                "PROJ",
                "Task",
                Some("Test"),
                None,
                &[],
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("description"), "got: {msg}");
        assert!(msg.contains("ADF"), "got: {msg}");
    }

    /// The 400 Jira answers a reporter change with when the caller lacks the
    /// Modify Reporter permission (or the screen lacks the field).
    fn reporter_refusal() -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "errorMessages": [],
            "errors": {
                "reporter": "Field 'reporter' cannot be set. It is not on the appropriate \
                             screen, or unknown."
            }
        }))
    }

    #[tokio::test]
    async fn a_refused_reporter_names_the_permission_on_update_and_create() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(reporter_refusal())
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(reporter_refusal())
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let fields = std::collections::BTreeMap::from([(
            "reporter".to_string(),
            serde_json::json!({"accountId": "123456:abc"}),
        )]);
        let update = client
            .update_issue_with_custom_fields("PROJ-42", None, None, &fields)
            .await
            .unwrap_err();
        let create = client
            .create_issue_with_custom_fields("PROJ", "Task", Some("T"), None, &[], &fields)
            .await
            .unwrap_err();
        for err in [update, create] {
            assert!(
                matches!(
                    err.downcast_ref::<AtlassianError>(),
                    Some(AtlassianError::JiraReporterRefused { .. })
                ),
                "{err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.starts_with(
                    "Jira refused to set the reporter: changing it needs the Modify \
                                 Reporter project permission"
                ),
                "{msg}"
            );
            assert!(
                msg.ends_with(
                    "Original API error: \"Field 'reporter' cannot be set. It is not on the \
                     appropriate screen, or unknown.\""
                ),
                "{msg}"
            );
        }
    }

    /// Jira refuses a document it does not accept in the words it uses for a
    /// value that is no document at all.
    #[test]
    fn a_refused_document_is_not_said_to_need_adf() {
        let body = r#"{"errorMessages":[],"errors":{
            "description":"Operation value must be an Atlassian Document (see the Atlassian Document Format)"}}"#;
        let sent = |value: serde_json::Value| {
            serde_json::Map::from_iter([("description".to_string(), value)])
        };
        let needs_adf = |sent: &serde_json::Map<String, serde_json::Value>| {
            matches!(
                jira_write_error(400, body.to_string(), sent).downcast_ref::<AtlassianError>(),
                Some(AtlassianError::JiraAdfFieldRequired { .. })
            )
        };
        assert!(!needs_adf(&sent(serde_json::json!({
            "version": 1, "type": "doc", "content": []
        }))));
        assert!(needs_adf(&sent(serde_json::json!("plain"))));
        assert!(needs_adf(&serde_json::Map::new()));
    }

    #[test]
    fn other_reporter_errors_are_not_called_a_permission_refusal() {
        // Another reporter error, and a refusal beside another field's error,
        // which the whole body then shows.
        for body in [
            r#"{"errorMessages":[],"errors":{"reporter":"Specify a valid value"}}"#,
            r#"{"errorMessages":[],"errors":{"reporter":"Field 'reporter' cannot be set.",
                "duedate":"Error parsing date string"}}"#,
        ] {
            let err = jira_write_error(400, body.to_string(), &serde_json::Map::new());
            assert!(
                matches!(
                    err.downcast_ref::<AtlassianError>(),
                    Some(AtlassianError::ApiRequestFailed { status: 400, .. })
                ),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_issue_shim_sends_no_custom_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "Test"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "key": "PROJ-100",
                    "self": "https://org.atlassian.net/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .create_issue("PROJ", "Task", "Test", None, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_createmeta_reads_the_issue_types_then_the_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "total": 2,
                    "issueTypes": [
                        {"id": "10000", "name": "Bug"},
                        {"id": "10004", "name": "Task"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes/10004",
            ))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "total": 1,
                    "fields": [{
                        "fieldId": "customfield_10001",
                        "key": "customfield_10001",
                        "name": "Planned / Unplanned Work",
                        "required": false,
                        "schema": {
                            "type": "option",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select",
                            "customId": 10001
                        },
                        "allowedValues": [
                            {"value": "Planned", "id": "10100"},
                            {"value": "Unplanned", "id": "10101"}
                        ]
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client.get_createmeta("PROJ", "Task").await.unwrap();
        assert_eq!(meta.fields.len(), 1);
        let field = meta.fields.get("customfield_10001").unwrap();
        assert_eq!(field.name, "Planned / Unplanned Work");
        assert_eq!(field.schema.kind, "option");
        // allowedValues flow into EditMetaField for --set-field validation.
        assert_eq!(field.allowed_values, vec!["Planned", "Unplanned"]);
    }

    #[tokio::test]
    async fn get_createmeta_pages_the_fields_to_the_total() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", serde_json::json!({}))
            .await;
        let field =
            |id: &str| serde_json::json!({"fieldId": id, "name": id, "schema": {"type": "string"}});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes/10001",
            ))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"startAt": 0, "total": 3, "fields": [field("a"), field("b")]}),
            ))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes/10001",
            ))
            .and(wiremock::matchers::query_param("startAt", "2"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"startAt": 2, "total": 3, "fields": [field("c")]}),
            ))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client.get_createmeta("PROJ", "Task").await.unwrap();
        let ids: Vec<&str> = meta.fields.keys().map(String::as_str).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn get_create_screen_matches_the_issue_type_name_in_any_case() {
        // Issue rust-works/jiraiya#675: Jira's create takes the name in any
        // case, so the screen read must too.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Sub-task",
            serde_json::json!({
                "priority": {"name": "Priority", "required": true, "hasDefaultValue": true},
                "labels": {"name": "Labels", "required": true, "defaultValue": ["a"]},
                "summary": {"name": "Summary", "required": true}
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let screen = client.get_create_screen("PROJ", "sub-TASK").await.unwrap();
        assert_eq!(screen.issue_type, "Sub-task");
        assert!(screen.meta.fields["priority"].has_default);
        assert!(screen.meta.fields["labels"].has_default);
        assert!(!screen.meta.fields["summary"].has_default);
        let meta = client
            .get_project_create_meta("PROJ", "SUB-task")
            .await
            .unwrap();
        assert_eq!(meta.issue_type, "Sub-task");
    }

    #[tokio::test]
    async fn get_createmeta_unknown_issue_type_names_the_project_types() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", serde_json::json!({}))
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_createmeta("PROJ", "Story").await.unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("\"Story\" not found in project PROJ"),
            "{message}"
        );
        assert!(message.contains("Task"), "{message}");
    }

    #[tokio::test]
    async fn get_createmeta_project_without_creatable_types_says_so() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"total": 0, "issueTypes": []})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_createmeta("PROJ", "Task").await.unwrap_err();
        assert!(err.to_string().contains("no issue types you may create"));
    }

    #[tokio::test]
    async fn get_createmeta_api_error_surfaces_status() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/NOPE/issuetypes",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_createmeta("NOPE", "Task").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_createmeta_rejects_a_project_key_with_a_slash() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap();
        let err = client.get_createmeta("A/B", "Task").await.unwrap_err();
        assert!(err.to_string().contains("Invalid project key"));
    }

    #[tokio::test]
    async fn get_project_create_meta_parses_required_allowed_and_default() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {
                    "name": "Summary",
                    "required": true,
                    "schema": { "type": "string" }
                },
                "customfield_10001": {
                    "name": "Work Type",
                    "required": true,
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                    },
                    "defaultValue": { "id": "10100", "value": "Planned" },
                    "allowedValues": [
                        { "id": "10100", "value": "Planned" },
                        { "id": "10101", "value": "Unplanned" }
                    ]
                },
                "customfield_10002": {
                    "name": "Region",
                    "required": false,
                    "schema": {
                        "type": "option-with-child",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                    },
                    "allowedValues": [
                        {
                            "id": "20000",
                            "value": "APAC",
                            "children": [
                                { "id": "20001", "value": "AU" },
                                { "id": "20002", "value": "NZ" }
                            ]
                        }
                    ]
                },
                "labels": {
                    "name": "Labels",
                    "required": false,
                    "schema": { "type": "array", "items": "string" }
                }
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client
            .get_project_create_meta("PROJ", "Task")
            .await
            .unwrap();

        assert_eq!(meta.project, "PROJ");
        assert_eq!(meta.issue_type, "Task");
        assert_eq!(meta.fields.len(), 4);

        // Required fields sort first (Summary before Work Type by name).
        assert_eq!(meta.fields[0].field_id, "summary");
        assert!(meta.fields[0].required);
        assert_eq!(meta.fields[1].field_id, "customfield_10001");
        assert!(meta.fields[1].required);
        // Optional fields follow, alphabetically by name (Labels, Region).
        assert!(!meta.fields[2].required);
        assert_eq!(meta.fields[2].name, "Labels");
        assert!(!meta.fields[3].required);
        assert_eq!(meta.fields[3].name, "Region");

        let work_type = &meta.fields[1];
        assert_eq!(work_type.schema_type, "option");
        assert_eq!(
            work_type.custom.as_deref(),
            Some("com.atlassian.jira.plugin.system.customfieldtypes:select")
        );
        assert_eq!(work_type.allowed_values.len(), 2);
        assert_eq!(
            work_type.allowed_values[0].value.as_deref(),
            Some("Planned")
        );
        assert!(work_type.default_value.is_some());

        // labels (array) carries its element type.
        let labels = &meta.fields[2];
        assert_eq!(labels.schema_type, "array");
        assert_eq!(labels.items.as_deref(), Some("string"));

        // Cascading select resolves nested children.
        let region = &meta.fields[3];
        assert_eq!(region.allowed_values.len(), 1);
        assert_eq!(region.allowed_values[0].value.as_deref(), Some("APAC"));
        assert_eq!(region.allowed_values[0].children.len(), 2);
        assert_eq!(
            region.allowed_values[0].children[0].value.as_deref(),
            Some("AU")
        );
    }

    #[tokio::test]
    async fn get_project_create_meta_no_fields_returns_empty_fields() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", serde_json::json!({}))
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client
            .get_project_create_meta("PROJ", "Task")
            .await
            .unwrap();
        assert!(meta.fields.is_empty());
        assert_eq!(meta.project, "PROJ");
    }

    #[tokio::test]
    async fn get_project_create_meta_api_error_surfaces_status() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "NOPE", "Task", serde_json::json!({}))
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/NOPE/issuetypes/10001",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .with_priority(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_project_create_meta("NOPE", "Task")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn get_issue_edit_meta_parses_required_operations_allowed_and_default() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42/editmeta"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "summary": {
                        "name": "Summary",
                        "required": true,
                        "schema": { "type": "string", "system": "summary" },
                        "operations": ["set"]
                    },
                    "priority": {
                        "name": "Priority",
                        "required": true,
                        "schema": { "type": "priority", "system": "priority" },
                        "operations": ["set"],
                        "defaultValue": { "id": "3", "name": "Medium" },
                        "allowedValues": [
                            { "id": "1", "name": "High" },
                            { "id": "3", "name": "Medium" }
                        ]
                    },
                    "labels": {
                        "name": "Labels",
                        "required": false,
                        "schema": { "type": "array", "items": "string", "system": "labels" },
                        "operations": ["add", "set", "remove"]
                    },
                    "customfield_10002": {
                        "name": "Region",
                        "required": false,
                        "schema": {
                            "type": "option-with-child",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                        },
                        "operations": ["set"],
                        "allowedValues": [
                            {
                                "id": "20000",
                                "value": "APAC",
                                "children": [
                                    { "id": "20001", "value": "AU" },
                                    { "id": "20002", "value": "NZ" }
                                ]
                            }
                        ]
                    },
                    "customfield_10001": {
                        "name": "Region",
                        "required": false
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client.get_issue_edit_meta("PROJ-42").await.unwrap();

        assert_eq!(meta.key, "PROJ-42");
        assert_eq!(meta.fields.len(), 5);

        // Required fields first (Priority before Summary by name).
        assert_eq!(meta.fields[0].field_id, "priority");
        assert!(meta.fields[0].required);
        assert_eq!(meta.fields[0].operations, ["set"]);
        assert_eq!(meta.fields[0].allowed_values.len(), 2);
        assert_eq!(meta.fields[0].allowed_values[0].id.as_deref(), Some("1"));
        assert_eq!(
            meta.fields[0].allowed_values[0].value.as_deref(),
            Some("High")
        );
        assert!(meta.fields[0].default_value.is_some());

        assert_eq!(meta.fields[1].field_id, "summary");
        assert!(meta.fields[1].required);

        // Optional fields follow by name, then by field_id for ties.
        assert_eq!(meta.fields[2].field_id, "labels");
        assert_eq!(meta.fields[2].schema_type, "array");
        assert_eq!(meta.fields[2].items.as_deref(), Some("string"));
        assert_eq!(meta.fields[2].operations, ["add", "set", "remove"]);

        // Same display name ("Region"): customfield_10001 sorts before customfield_10002.
        assert_eq!(meta.fields[3].field_id, "customfield_10001");
        assert_eq!(meta.fields[3].schema_type, "");
        assert!(meta.fields[3].operations.is_empty());

        let region = &meta.fields[4];
        assert_eq!(region.field_id, "customfield_10002");
        assert_eq!(
            region.custom.as_deref(),
            Some("com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect")
        );
        assert_eq!(region.allowed_values.len(), 1);
        assert_eq!(region.allowed_values[0].value.as_deref(), Some("APAC"));
        assert_eq!(region.allowed_values[0].children.len(), 2);
        assert_eq!(
            region.allowed_values[0].children[0].value.as_deref(),
            Some("AU")
        );
    }

    #[tokio::test]
    async fn get_issue_edit_meta_no_fields_returns_empty_fields() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-42/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "fields": {} })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let meta = client.get_issue_edit_meta("PROJ-42").await.unwrap();
        assert_eq!(meta.key, "PROJ-42");
        assert!(meta.fields.is_empty());
    }

    #[tokio::test]
    async fn get_issue_edit_meta_api_error_surfaces_status() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-999/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_issue_edit_meta("PROJ-999").await.unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[tokio::test]
    async fn get_issue_edit_meta_rejects_an_issue_key_with_a_slash() {
        let client = AtlassianClient::new("https://example.atlassian.net", "u", "t").unwrap();
        let err = client
            .get_issue_edit_meta("PROJ-1/extra")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("issue key"), "{err}");
    }

    #[tokio::test]
    async fn get_project_issue_types_pages_to_the_total() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .and(wiremock::matchers::query_param("maxResults", "100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "total": 2,
                    "issueTypes": [{
                        "id": "10000",
                        "name": "Epic",
                        "subtask": false,
                        "hierarchyLevel": 1,
                        "description": "A big piece of work."
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .and(wiremock::matchers::query_param("startAt", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 1,
                    "total": 2,
                    "issueTypes": [{
                        "id": "10001",
                        "name": "Subtask",
                        "subtask": true,
                        "hierarchyLevel": -1,
                        "description": ""
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let types = client.get_project_issue_types("PROJ").await.unwrap();
        assert_eq!(types.len(), 2);
        assert_eq!(types[0].name, "Epic");
        assert_eq!(types[0].hierarchy_level, Some(1));
        assert_eq!(
            types[0].description.as_deref(),
            Some("A big piece of work.")
        );
        assert!(types[1].subtask);
        // An empty description is dropped.
        assert!(types[1].description.is_none());
    }

    #[tokio::test]
    async fn get_project_issue_types_without_a_total_stops_on_a_short_page() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"issueTypes": [{"id": "1", "name": "Task"}]}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let types = client.get_project_issue_types("PROJ").await.unwrap();
        assert_eq!(types.len(), 1);
    }

    #[tokio::test]
    async fn get_project_issue_types_encodes_the_project_key() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/A%20B/issuetypes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"total": 0, "issueTypes": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .get_project_issue_types("A B")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn get_project_reads_details_and_issue_types() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ"))
            .and(wiremock::matchers::query_param(
                "expand",
                "description,lead,issueTypes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10002",
                    "key": "PROJ",
                    "name": "Project",
                    "description": "What we build.",
                    "projectTypeKey": "software",
                    "style": "next-gen",
                    "lead": {"displayName": "Alice", "accountId": "a-1"},
                    "issueTypes": [
                        {"id": "10112", "name": "Epic", "subtask": false, "hierarchyLevel": 1},
                        {"id": "10113", "name": "Subtask", "subtask": true, "hierarchyLevel": -1}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let project = client.get_project("PROJ").await.unwrap();
        assert_eq!(project.id, "10002");
        assert_eq!(project.description.as_deref(), Some("What we build."));
        assert_eq!(project.project_type.as_deref(), Some("software"));
        assert_eq!(project.style.as_deref(), Some("next-gen"));
        assert_eq!(project.lead.as_deref(), Some("Alice"));
        let names: Vec<&str> = project
            .issue_types
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(names, ["Epic", "Subtask"]);
    }

    #[tokio::test]
    async fn get_project_minimal_and_blank_description() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "1", "key": "PROJ", "name": "P", "description": "  "
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let project = client.get_project("PROJ").await.unwrap();
        assert!(project.description.is_none());
        assert!(project.lead.is_none());
        assert!(project.issue_types.is_empty());
    }

    #[tokio::test]
    async fn get_project_not_found_surfaces_status() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/NOPE"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("No project"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_project("NOPE").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_project_statuses_groups_by_issue_type() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/statuses",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "id": "10114",
                        "name": "Task",
                        "subtask": false,
                        "statuses": [
                            {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}},
                            {"id": "3", "name": "Done", "statusCategory": {"key": "done"}}
                        ]
                    },
                    {"id": "10113", "name": "Subtask", "subtask": true, "statuses": [
                        {"id": "2", "name": "Blocked"}
                    ]}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let by_type = client.get_project_statuses("PROJ").await.unwrap();
        assert_eq!(by_type.len(), 2);
        assert_eq!(by_type[0].issue_type, "Task");
        assert_eq!(by_type[0].issue_type_id, "10114");
        assert_eq!(by_type[0].statuses[1].name, "Done");
        assert_eq!(by_type[0].statuses[1].category.as_deref(), Some("done"));
        assert!(by_type[1].subtask);
        assert!(by_type[1].statuses[0].category.is_none());
    }

    #[tokio::test]
    async fn get_project_statuses_error_surfaces_status() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/statuses",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_project_statuses("PROJ").await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn get_priorities_pages_until_is_last() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/priority/search"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .and(wiremock::matchers::query_param("maxResults", "100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": false,
                    "values": [{
                        "id": "1",
                        "name": "Highest",
                        "description": "Drop everything.",
                        "isDefault": false
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/priority/search"))
            .and(wiremock::matchers::query_param("startAt", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": "3", "name": "Medium", "description": "", "isDefault": true}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let priorities = client.get_priorities(None).await.unwrap();
        assert_eq!(priorities.len(), 2);
        assert_eq!(priorities[0].name, "Highest");
        assert_eq!(
            priorities[0].description.as_deref(),
            Some("Drop everything.")
        );
        assert_eq!(priorities[0].is_default, Some(false));
        assert_eq!(priorities[1].is_default, Some(true));
        assert!(priorities[1].description.is_none());
        // No project was named, so no project was read and no filter sent.
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.url.query_pairs().all(|(k, _)| k != "projectId")));
    }

    #[tokio::test]
    async fn get_priorities_of_a_project_filters_by_its_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10002", "key": "PROJ", "name": "P"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/priority/search"))
            .and(wiremock::matchers::query_param("projectId", "10002"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": "2", "name": "High"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let priorities = client.get_priorities(Some("PROJ")).await.unwrap();
        assert_eq!(priorities.len(), 1);
        assert_eq!(priorities[0].name, "High");
    }

    #[tokio::test]
    async fn get_priorities_of_an_unknown_project_fails_before_the_search() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/NOPE"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("No project"))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/priority/search"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_priorities(Some("NOPE")).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_resolutions_reads_the_search() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/resolution/search"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [
                        {"id": "1", "name": "Fixed", "description": "Fixed in a build.", "isDefault": true},
                        {"id": "2", "name": "Won't Fix"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let resolutions = client.get_resolutions().await.unwrap();
        assert_eq!(resolutions.len(), 2);
        assert_eq!(resolutions[0].is_default, Some(true));
        assert_eq!(resolutions[1].name, "Won't Fix");
        assert_eq!(resolutions[1].is_default, Some(false));
    }

    #[tokio::test]
    async fn get_resolutions_without_is_last_pages_to_the_total() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/resolution/search"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"total": 2, "values": [{"id": "1", "name": "Fixed"}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/resolution/search"))
            .and(wiremock::matchers::query_param("startAt", "1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"total": 2, "values": [{"id": "2", "name": "Done"}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert_eq!(client.get_resolutions().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn get_resolutions_error_surfaces_status() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/resolution/search"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_resolutions().await.unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[test]
    fn is_last_counted_page_cases() {
        assert!(is_last_counted_page(0, 10, Some(20), None));
        assert!(is_last_counted_page(5, 20, Some(20), None));
        assert!(!is_last_counted_page(5, 10, Some(20), None));
        assert!(is_last_counted_page(5, 5, None, None));
        assert!(!is_last_counted_page(PAGE_SIZE as usize, 100, None, None));
        // A server that pages by fewer than asked for, with no total, is
        // paged on until a page falls short of its own page size.
        assert!(!is_last_counted_page(50, 50, None, Some(50)));
        assert!(is_last_counted_page(49, 99, None, Some(50)));
    }

    #[tokio::test]
    async fn get_comments_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "maxResults": 100,
                    "total": 2,
                    "comments": [
                        {
                            "id": "100",
                            "author": {"displayName": "Alice"},
                            "body": {"version": 1, "type": "doc", "content": []},
                            "created": "2026-04-01T10:00:00.000+0000",
                            "visibility": {
                                "type": "role",
                                "value": "Administrators",
                                "identifier": "Administrators"
                            }
                        },
                        {
                            "id": "101",
                            "author": {"displayName": "Bob"},
                            "body": null,
                            "created": "2026-04-02T14:00:00.000+0000"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let comments = client.get_comments("PROJ-1", 0).await.unwrap();

        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].id, "100");
        assert_eq!(comments[0].author, "Alice");
        assert!(comments[0].body_adf.is_some());
        assert!(comments[0].created.contains("2026-04-01"));
        assert_eq!(comments[1].id, "101");
        assert_eq!(comments[1].author, "Bob");
        assert!(comments[1].body_adf.is_none());
        assert_eq!(
            comments[0].visibility.as_ref().map(ToString::to_string),
            Some("role Administrators".to_string())
        );
        assert!(comments[1].visibility.is_none());
    }

    /// Jira's `jsdPublic` is read as given, and left out where it is not
    /// (rust-works/jiraiya#780).
    #[tokio::test]
    async fn get_comments_reads_jsd_public() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "comments": [
                        {"id": "1", "jsdPublic": true},
                        {"id": "2", "jsdPublic": false},
                        {"id": "3"}
                    ],
                    "total": 3
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let comments = client.get_comments("PROJ-1", 0).await.unwrap();
        let read: Vec<_> = comments.iter().map(|c| c.jsd_public).collect();
        assert_eq!(read, [Some(true), Some(false), None]);
        let yaml = serde_norway::to_string(&comments[2]).unwrap();
        assert!(!yaml.contains("jsd_public"), "{yaml}");
    }

    #[tokio::test]
    async fn get_comments_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"startAt": 0, "maxResults": 100, "total": 0, "comments": []}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let comments = client.get_comments("PROJ-1", 0).await.unwrap();
        assert!(comments.is_empty());
    }

    #[tokio::test]
    async fn get_comments_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_comments("NOPE-1", 0).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_comments_paginates_with_offset() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "maxResults": 2,
                    "total": 3,
                    "comments": [
                        {"id": "1", "author": {"displayName": "A"}, "body": null, "created": "2026-04-01T10:00:00.000+0000"},
                        {"id": "2", "author": {"displayName": "B"}, "body": null, "created": "2026-04-02T10:00:00.000+0000"}
                    ]
                })),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::query_param("startAt", "2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 2,
                    "maxResults": 2,
                    "total": 3,
                    "comments": [
                        {"id": "3", "author": {"displayName": "C"}, "body": null, "created": "2026-04-03T10:00:00.000+0000"}
                    ]
                })),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let comments = client.get_comments("PROJ-1", 0).await.unwrap();

        assert_eq!(comments.len(), 3);
        assert_eq!(comments[0].id, "1");
        assert_eq!(comments[1].id, "2");
        assert_eq!(comments[2].id, "3");
    }

    #[tokio::test]
    async fn get_comments_respects_limit_single_page() {
        let server = wiremock::MockServer::start().await;

        // Only one page should be fetched because limit (2) < total (5)
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::query_param("maxResults", "2"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "maxResults": 2,
                    "total": 5,
                    "comments": [
                        {"id": "1", "author": {"displayName": "A"}, "body": null, "created": "2026-04-01T10:00:00.000+0000"},
                        {"id": "2", "author": {"displayName": "B"}, "body": null, "created": "2026-04-02T10:00:00.000+0000"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let comments = client.get_comments("PROJ-1", 2).await.unwrap();

        assert_eq!(comments.len(), 2);
    }

    #[tokio::test]
    async fn add_comment_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(
                    serde_json::json!({"id": "200", "author": {"displayName": "Me"}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let result = client.add_comment("PROJ-1", &adf, None).await;
        assert!(result.is_ok());
    }

    /// The created comment comes back with the restriction Jira applied.
    #[tokio::test]
    async fn add_comment_returns_the_created_comment() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "200",
                    "author": {"displayName": "Me"},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "visibility": {"type": "role", "value": "Administrators"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let created = client
            .add_comment("PROJ-1", &ValidatedAdfDocument::empty(), None)
            .await
            .unwrap();
        assert_eq!(created.id, "200");
        assert_eq!(created.author, "Me");
        assert_eq!(
            created.visibility.map(|v| v.to_string()).as_deref(),
            Some("role Administrators")
        );
    }

    /// A 201 whose body is not a comment is an error that says the comment
    /// was added, so the caller does not add it again blindly.
    #[tokio::test]
    async fn add_comment_unreadable_response_says_it_was_added() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_string("created"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .add_comment("PROJ-1", &ValidatedAdfDocument::empty(), None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "The comment may have been added to PROJ-1: Atlassian answered with success, but \
             the response could not be read. Before trying again, check with \
             `jira comment list PROJ-1` (MCP: `jira_comment` with `action: list`)"
        );
    }

    /// An unrestricted comment's body has no `visibility` key at all.
    #[tokio::test]
    async fn add_comment_without_visibility_sends_only_body() {
        let server = wiremock::MockServer::start().await;
        let adf = ValidatedAdfDocument::empty();

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({ "body": serde_json::to_value(&adf).unwrap() }),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(
                    serde_json::json!({"id": "200", "author": {"displayName": "Me"}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client.add_comment("PROJ-1", &adf, None).await.unwrap();
    }

    /// A role named by its name goes out as `value`.
    #[tokio::test]
    async fn add_comment_sends_role_name_as_value() {
        let server = wiremock::MockServer::start().await;
        let adf = ValidatedAdfDocument::empty();

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "body": serde_json::to_value(&adf).unwrap(),
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(
                    serde_json::json!({"id": "200", "author": {"displayName": "Me"}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let visibility = JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name("Administrators".to_string()),
        };
        client
            .add_comment("PROJ-1", &adf, Some(&visibility))
            .await
            .unwrap();
    }

    /// A group named by its ID goes out as `identifier`, and not as `value`.
    #[tokio::test]
    async fn add_comment_sends_group_id_as_identifier() {
        let server = wiremock::MockServer::start().await;
        let adf = ValidatedAdfDocument::empty();

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "body": serde_json::to_value(&adf).unwrap(),
                "visibility": {"type": "group", "identifier": "0000-group-id"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(
                    serde_json::json!({"id": "200", "author": {"displayName": "Me"}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let visibility = JiraVisibility {
            ty: JiraVisibilityType::Group,
            target: JiraVisibilityTarget::Id("0000-group-id".to_string()),
        };
        client
            .add_comment("PROJ-1", &adf, Some(&visibility))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_comment_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let err = client.add_comment("PROJ-1", &adf, None).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn update_comment_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "author": {"displayName": "Me"},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "updated": "2026-05-10T12:00:00.000+0000",
                    "body": {"type": "doc", "version": 1, "content": []}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let comment = client
            .update_comment("PROJ-1", "100", &adf, None)
            .await
            .unwrap();
        assert_eq!(comment.id, "100");
        assert_eq!(comment.author, "Me");
        assert_eq!(
            comment.updated.as_deref(),
            Some("2026-05-10T12:00:00.000+0000")
        );
    }

    /// Issue rust-works/jiraiya#779: an edit must not change who sees a
    /// comment in a Service Management project. Jira keeps an internal comment
    /// internal when it is edited with a `body` and `visibility`, but a
    /// `properties` list in the same request can make it public, so the
    /// request holds nothing else.
    #[tokio::test]
    async fn update_comment_sends_nothing_that_could_change_who_sees_it() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/SD-1/comment/100",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "body": {"type": "doc", "version": 1, "content": []}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "author": {"displayName": "Me"},
                    "created": "2026-04-01T10:00:00.000+0000"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .update_comment("SD-1", "100", &ValidatedAdfDocument::empty(), None)
            .await
            .unwrap();
    }

    /// A group named by its name goes out as `value`: Jira reads an
    /// `identifier` as a group ID, so a name sent there is an unknown group.
    #[tokio::test]
    async fn update_comment_sends_group_name_as_value() {
        let server = wiremock::MockServer::start().await;
        let adf = ValidatedAdfDocument::empty();

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "body": serde_json::to_value(&adf).unwrap(),
                "visibility": {"type": "group", "value": "jira-developers"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "author": {"displayName": "Me"},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "updated": "2026-05-10T12:00:00.000+0000",
                    "body": null,
                    "visibility": {
                        "type": "group",
                        "value": "jira-developers",
                        "identifier": "0000-group-id"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let visibility = JiraVisibility {
            ty: JiraVisibilityType::Group,
            target: JiraVisibilityTarget::Name("jira-developers".to_string()),
        };
        let updated = client
            .update_comment(
                "PROJ-1",
                "100",
                &adf,
                Some(&JiraVisibilityChange::Restrict(visibility)),
            )
            .await
            .unwrap();
        assert_eq!(
            updated.visibility,
            Some(JiraReportedVisibility {
                ty: "group".to_string(),
                value: Some("jira-developers".to_string()),
                identifier: Some("0000-group-id".to_string()),
            })
        );
    }

    /// Removing a comment's restriction sends `"visibility": null`, which
    /// Jira reads as "no restriction" (leaving the key out keeps the current
    /// one).
    #[tokio::test]
    async fn update_comment_sends_null_to_remove_the_restriction() {
        let server = wiremock::MockServer::start().await;
        let adf = ValidatedAdfDocument::empty();

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "body": serde_json::to_value(&adf).unwrap(),
                "visibility": null
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "created": "2026-04-01T10:00:00.000+0000",
                    "body": null
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let updated = client
            .update_comment("PROJ-1", "100", &adf, Some(&JiraVisibilityChange::Remove))
            .await
            .unwrap();
        assert_eq!(updated.visibility, None);
    }

    #[tokio::test]
    async fn update_comment_forbidden_surfaces_jira_message() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "errorMessages": ["You do not have permission to edit this comment"],
                    "errors": {}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let err = client
            .update_comment("PROJ-1", "100", &adf, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("403"));
        assert!(msg.contains("permission to edit"));
    }

    #[tokio::test]
    async fn update_comment_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/9999",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errorMessages": ["Comment not found"]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let err = client
            .update_comment("PROJ-1", "9999", &adf, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("404"));
        assert!(msg.contains("Comment not found"));
    }

    #[tokio::test]
    async fn delete_comment_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.delete_comment("PROJ-1", "10010").await.is_ok());
    }

    #[tokio::test]
    async fn delete_comment_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/9999",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errorMessages": ["Comment not found"]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.delete_comment("PROJ-1", "9999").await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("404"));
        assert!(msg.contains("Comment not found"));
    }

    #[tokio::test]
    async fn get_transitions_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {"id": "11", "name": "In Progress"},
                        {"id": "21", "name": "Done"},
                        {"id": "31", "name": "Won't Do"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let transitions = client.get_transitions("PROJ-1").await.unwrap();

        assert_eq!(transitions.len(), 3);
        assert_eq!(transitions[0].id, "11");
        assert_eq!(transitions[0].name, "In Progress");
        assert_eq!(transitions[1].id, "21");
        assert_eq!(transitions[2].name, "Won't Do");
    }

    #[tokio::test]
    async fn get_transitions_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"transitions": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let transitions = client.get_transitions("PROJ-1").await.unwrap();
        assert!(transitions.is_empty());
    }

    #[tokio::test]
    async fn get_transitions_rich_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {
                            "id": "21",
                            "name": "In Progress",
                            "hasScreen": false,
                            "to": {
                                "id": "3",
                                "name": "In Progress",
                                "statusCategory": {"key": "indeterminate"}
                            }
                        },
                        {
                            "id": "31",
                            "name": "Done",
                            "hasScreen": true,
                            "to": {
                                "id": "10000",
                                "name": "Done",
                                "statusCategory": {"key": "done"}
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let transitions = client.get_transitions("PROJ-1").await.unwrap();

        assert_eq!(transitions.len(), 2);
        assert_eq!(transitions[0].id, "21");
        assert_eq!(transitions[0].has_screen, Some(false));
        let to0 = transitions[0].to_status.as_ref().unwrap();
        assert_eq!(to0.id, "3");
        assert_eq!(to0.name, "In Progress");
        assert_eq!(to0.category.as_deref(), Some("indeterminate"));
        assert_eq!(transitions[1].has_screen, Some(true));
        let to1 = transitions[1].to_status.as_ref().unwrap();
        assert_eq!(to1.category.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn get_transitions_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/transitions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_transitions("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn do_transition_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.do_transition("PROJ-1", "21").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn do_transition_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(400).set_body_string("Invalid transition"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.do_transition("PROJ-1", "999").await.unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn get_transitions_with_fields_parses_screen_metadata() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {"id": "11", "name": "In Progress"},
                        {
                            "id": "21",
                            "name": "Resolve",
                            "hasScreen": true,
                            "fields": {
                                "resolution": {
                                    "name": "Resolution",
                                    "schema": {"type": "resolution"}
                                },
                                "comment": {
                                    "name": "Comment",
                                    "schema": {"type": "comment"}
                                }
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let (transitions, metas) = client.get_transitions_with_fields("PROJ-1").await.unwrap();

        assert_eq!(transitions.len(), 2);
        // Screenless transition has no metadata entry.
        assert!(!metas.contains_key("11"));
        // The "Resolve" transition's screen fields are captured.
        let resolve_meta = metas.get("21").unwrap();
        assert!(resolve_meta.fields.contains_key("resolution"));
        assert_eq!(
            resolve_meta.fields.get("comment").map(|f| f.name.as_str()),
            Some("Comment")
        );
    }

    #[tokio::test]
    async fn get_transitions_with_screen_fields_parses_and_sorts_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {
                            "id": "11",
                            "name": "In Progress",
                            "hasScreen": false
                        },
                        {
                            "id": "21",
                            "name": "Resolve",
                            "hasScreen": true,
                            "fields": {
                                "customfield_10010": {
                                    "name": "Category",
                                    "required": false,
                                    "schema": {
                                        "type": "option-with-child",
                                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                                    },
                                    "operations": ["set"],
                                    "allowedValues": [
                                        {
                                            "id": "100",
                                            "value": "Backend",
                                            "children": [
                                                {"id": "101", "value": "API"}
                                            ]
                                        }
                                    ]
                                },
                                "resolution": {
                                    "name": "Resolution",
                                    "required": true,
                                    "schema": {"type": "resolution"},
                                    "operations": ["set"],
                                    "allowedValues": [
                                        {"id": "10000", "name": "Done"},
                                        {"id": "10001", "name": "Won't Do"}
                                    ],
                                    "defaultValue": {"id": "10000", "name": "Done"}
                                },
                                "labels": {
                                    "name": "Labels",
                                    "required": false,
                                    "schema": {"type": "array", "items": "string"},
                                    "operations": ["add", "set", "remove"]
                                }
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let transitions = client
            .get_transitions_with_screen_fields("PROJ-1")
            .await
            .unwrap();

        assert_eq!(transitions.len(), 2);
        assert!(transitions[0].fields.is_empty());

        let resolve = &transitions[1];
        assert_eq!(resolve.fields.len(), 3);
        // Required field first, then alphabetically by name (Category, Labels).
        assert_eq!(resolve.fields[0].field_id, "resolution");
        assert!(resolve.fields[0].required);
        assert_eq!(resolve.fields[0].schema_type, "resolution");
        assert_eq!(resolve.fields[0].operations, vec!["set"]);
        assert_eq!(resolve.fields[0].allowed_values.len(), 2);
        assert_eq!(
            resolve.fields[0].allowed_values[0].value.as_deref(),
            Some("Done")
        );
        assert_eq!(
            resolve.fields[0].default_value,
            Some(serde_json::json!({"id": "10000", "name": "Done"}))
        );

        assert_eq!(resolve.fields[1].field_id, "customfield_10010");
        assert!(!resolve.fields[1].required);
        assert_eq!(resolve.fields[1].allowed_values[0].children.len(), 1);
        assert_eq!(
            resolve.fields[1].allowed_values[0].children[0]
                .value
                .as_deref(),
            Some("API")
        );

        assert_eq!(resolve.fields[2].field_id, "labels");
        assert_eq!(resolve.fields[2].items.as_deref(), Some("string"));
        assert_eq!(resolve.fields[2].operations, vec!["add", "set", "remove"]);

        // Serialized JSON omits `fields` for screenless transitions.
        let json = serde_json::to_value(&transitions).unwrap();
        assert!(json[0].get("fields").is_none());
        assert_eq!(json[1]["fields"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn get_transitions_with_screen_fields_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_transitions_with_screen_fields("NOPE-1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[tokio::test]
    async fn do_transition_with_fields_posts_fields_and_comment() {
        let server = wiremock::MockServer::start().await;

        // Serialize the comment ADF the same way the client will, so the
        // expected body matches exactly without hardcoding the ADF shape.
        let comment = crate::atlassian::adf_validated::markdown_to_validated_adf("done").unwrap();
        let comment_json = serde_json::to_value(&comment).unwrap();
        let expected = serde_json::json!({
            "transition": {"id": "21"},
            "fields": {"resolution": {"name": "Fixed"}},
            "update": { "comment": [ { "add": { "body": comment_json } } ] }
        });

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(expected))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut fields = std::collections::BTreeMap::new();
        fields.insert(
            "resolution".to_string(),
            serde_json::json!({ "name": "Fixed" }),
        );
        let result = client
            .do_transition_with_fields("PROJ-1", "21", &fields, Some(&comment), None)
            .await;
        assert!(result.is_ok(), "{result:?}");
    }

    /// A restriction rides with the transition's comment in the shape
    /// `add_comment` sends it.
    #[tokio::test]
    async fn do_transition_with_fields_restricts_the_comment() {
        let server = wiremock::MockServer::start().await;
        let comment = crate::atlassian::adf_validated::markdown_to_validated_adf("done").unwrap();
        let comment_json = serde_json::to_value(&comment).unwrap();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"},
                "update": { "comment": [ { "add": {
                    "body": comment_json,
                    "visibility": {"type": "role", "value": "Administrators"}
                } } ] }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let visibility = JiraVisibility {
            ty: crate::atlassian::jira_types::JiraVisibilityType::Role,
            target: crate::atlassian::jira_types::JiraVisibilityTarget::Name(
                "Administrators".to_string(),
            ),
        };
        let result = client
            .do_transition_with_fields(
                "PROJ-1",
                "21",
                &std::collections::BTreeMap::new(),
                Some(&comment),
                Some(&visibility),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
    }

    /// The newest comments come newest first, each with its author's
    /// account ID.
    #[tokio::test]
    async fn get_newest_comments_reads_one_page_newest_first() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::query_param("orderBy", "-created"))
            .and(wiremock::matchers::query_param("maxResults", "5"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "comments": [
                        {
                            "id": "2",
                            "author": {"displayName": "A", "accountId": "acc-1"},
                            "created": "2026-01-02",
                            "visibility": {"type": "role", "value": "Administrators"}
                        },
                        {"id": "1", "author": {"displayName": "B"}}
                    ],
                    "total": 2
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let newest = client.get_newest_comments("PROJ-1", 5).await.unwrap();
        assert_eq!(newest.len(), 2);
        assert_eq!(newest[0].comment.id, "2");
        assert_eq!(newest[0].author_account_id.as_deref(), Some("acc-1"));
        assert_eq!(
            newest[0]
                .comment
                .visibility
                .as_ref()
                .map(ToString::to_string),
            Some("role Administrators".to_string())
        );
        assert_eq!(newest[1].author_account_id, None);
    }

    #[tokio::test]
    async fn get_newest_comments_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("gone"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.get_newest_comments("PROJ-1", 1).await.is_err());
    }

    #[tokio::test]
    async fn do_transition_with_fields_bare_body_when_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .do_transition_with_fields(
                "PROJ-1",
                "21",
                &std::collections::BTreeMap::new(),
                None,
                None,
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
    }

    /// The query and the options every search sends.
    const SEARCH_EXPAND: &str = "content.space,content.ancestors,content.container";

    #[tokio::test]
    async fn search_confluence_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .and(wiremock::matchers::query_param("cql", "type = page"))
            .and(wiremock::matchers::query_param("limit", "25"))
            .and(wiremock::matchers::query_param(
                "excerpt",
                "highlight_unescaped",
            ))
            .and(wiremock::matchers::query_param("expand", SEARCH_EXPAND))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "content": {
                                "id": "12345",
                                "type": "page",
                                "title": "Architecture Overview",
                                "space": {"key": "ENG", "name": "Engineering"},
                                "ancestors": [
                                    {"id": "1", "title": "Home"},
                                    {"id": "2", "title": "Design"}
                                ],
                                "container": {"id": 98, "key": "ENG", "name": "Engineering"}
                            },
                            "title": "@@@hl@@@Architecture@@@endhl@@@ Overview",
                            "excerpt": "The @@@hl@@@architecture@@@endhl@@@ in brief",
                            "url": "/spaces/ENG/pages/12345/Architecture+Overview",
                            "entityType": "content",
                            "lastModified": "2026-11-30T03:07:42.000Z"
                        },
                        {
                            "content": {
                                "id": "67890",
                                "type": "blogpost",
                                "title": "Release notes",
                                "_expandable": {"space": "/rest/api/space/DOC"}
                            },
                            "title": "Release notes",
                            "excerpt": "",
                            "url": "/spaces/DOC/blog/2026/11/30/67890/Release+notes",
                            "entityType": "content"
                        }
                    ],
                    "totalSize": 42,
                    "_links": {"base": "https://example.atlassian.net/wiki"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_confluence("type = page", 25, SearchExcerpt::Highlight)
            .await
            .unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.total_size, Some(42));
        assert!(!result.has_more);
        let page = &result.results[0];
        assert_eq!(page.id, "12345");
        assert_eq!(page.title, "Architecture Overview");
        assert_eq!(page.space_key, "ENG");
        assert_eq!(page.content_type, "page");
        assert_eq!(
            page.url.as_deref(),
            Some("https://example.atlassian.net/wiki/spaces/ENG/pages/12345/Architecture+Overview")
        );
        assert_eq!(page.excerpt.as_deref(), Some("The architecture in brief"));
        assert_eq!(
            page.last_modified.as_deref(),
            Some("2026-11-30T03:07:42.000Z")
        );
        // The container is the space, which has no title: the parent is the
        // last ancestor.
        assert_eq!(page.parent_id.as_deref(), Some("2"));
        assert_eq!(page.parent_title.as_deref(), Some("Design"));

        let blog = &result.results[1];
        assert_eq!(blog.content_type, "blogpost");
        assert_eq!(blog.space_key, "DOC");
        assert_eq!(blog.excerpt, None);
        assert_eq!(blog.last_modified, None);
        assert_eq!(blog.parent_id, None);
    }

    /// The JSON shape keeps the fields it had and omits absent new ones.
    #[test]
    fn confluence_search_results_serialize_old_and_new_fields() {
        let results = ConfluenceSearchResults {
            results: vec![ConfluenceSearchResult {
                id: "1".to_string(),
                title: "T".to_string(),
                space_key: "ENG".to_string(),
                content_type: "page".to_string(),
                ..ConfluenceSearchResult::default()
            }],
            total: 1,
            has_more: false,
            total_size: None,
        };
        assert_eq!(
            serde_json::to_value(&results).unwrap(),
            serde_json::json!({
                "results": [{"id": "1", "title": "T", "space_key": "ENG", "type": "page"}],
                "total": 1,
                "has_more": false
            })
        );
    }

    /// Comments and attachments sit in the page that holds them; spaces and
    /// users have no content.
    #[test]
    fn request_service_tells_confluence_from_jira_paths() {
        for (url, service) in [
            (
                "https://example.atlassian.net/wiki/api/v2/pages/1",
                "confluence",
            ),
            (
                "https://example.atlassian.net/wiki/rest/api/content/1/label",
                "confluence",
            ),
            (
                "https://confluence.example.com/rest/api/content/1/label",
                "confluence",
            ),
            (
                "https://confluence.example.com/ctx/rest/api/user/watch/space/SPACE",
                "confluence",
            ),
            (
                "https://confluence.example.com/rest/api/user/current",
                "confluence",
            ),
            (
                "https://example.atlassian.net/rest/api/3/issue/PROJ-1",
                "jira",
            ),
            ("https://jira.example.com/rest/api/2/myself", "jira"),
            ("https://jira.example.com/rest/agile/1.0/board", "jira"),
        ] {
            assert_eq!(request_service(url), service, "{url}");
        }
    }

    #[test]
    fn confluence_search_hit_maps_each_kind_of_result() {
        let entry = |value: serde_json::Value| -> ConfluenceCqlSearchEntry {
            serde_json::from_value(value).unwrap()
        };
        let base = "https://example.atlassian.net/wiki/";

        let comment = confluence_search_hit(
            entry(serde_json::json!({
                "content": {
                    "id": "983072",
                    "type": "comment",
                    "title": "Re: Plan",
                    "ancestors": [{"id": "5", "title": "Parent comment"}],
                    "container": {"id": "524980", "title": "Plan", "type": "page"}
                },
                "url": "/spaces/ENG/pages/524980/Plan?focusedCommentId=983072",
                "resultGlobalContainer": {"title": "Engineering", "displayUrl": "/spaces/ENG"}
            })),
            base,
        );
        assert_eq!(comment.content_type, "comment");
        assert_eq!(comment.parent_id.as_deref(), Some("524980"));
        assert_eq!(comment.parent_title.as_deref(), Some("Plan"));
        // No expanded space: the space comes from the global container.
        assert_eq!(comment.space_key, "ENG");
        assert_eq!(
            comment.url.as_deref(),
            Some("https://example.atlassian.net/wiki/spaces/ENG/pages/524980/Plan?focusedCommentId=983072")
        );

        let space = confluence_search_hit(
            entry(serde_json::json!({
                "space": {"key": "ENG", "name": "Engineering"},
                "title": "Engineering",
                "url": "/spaces/ENG",
                "entityType": "space",
                "lastModified": "2026-11-29T12:40:02.000Z"
            })),
            base,
        );
        assert_eq!(
            (
                space.id.as_str(),
                space.title.as_str(),
                space.space_key.as_str()
            ),
            ("ENG", "Engineering", "ENG")
        );
        assert_eq!(space.content_type, "space");
        assert_eq!(
            space.last_modified.as_deref(),
            Some("2026-11-29T12:40:02.000Z")
        );

        let space_without_key = confluence_search_hit(
            entry(serde_json::json!({
                "space": {},
                "title": "@@@hl@@@Ops@@@endhl@@@",
                "resultGlobalContainer": {"displayUrl": "/spaces/OPS"}
            })),
            base,
        );
        assert_eq!(space_without_key.id, "OPS");
        assert_eq!(space_without_key.title, "Ops");

        let user = confluence_search_hit(
            entry(serde_json::json!({
                "user": {"accountId": "abc", "displayName": "A User"},
                "title": "A User",
                "entityType": "user",
                "url": ""
            })),
            base,
        );
        assert_eq!(
            (
                user.id.as_str(),
                user.title.as_str(),
                user.content_type.as_str()
            ),
            ("abc", "A User", "user")
        );
        assert_eq!(user.url, None);
        assert_eq!(user.space_key, "");

        let bare = confluence_search_hit(
            entry(serde_json::json!({"title": "x", "excerpt": "  "})),
            base,
        );
        assert_eq!((bare.id.as_str(), bare.title.as_str()), ("", "x"));
        assert_eq!(bare.excerpt, None);
    }

    /// The parent is chosen by type: a page under a titled container still
    /// names its direct parent, and a comment without a container falls back
    /// to its ancestors. A relative URL without a leading `/` still joins.
    #[test]
    fn confluence_search_hit_picks_the_parent_by_type() {
        let entry = |value: serde_json::Value| -> ConfluenceCqlSearchEntry {
            serde_json::from_value(value).unwrap()
        };
        let page = confluence_search_hit(
            entry(serde_json::json!({
                "content": {
                    "id": "3",
                    "type": "page",
                    "ancestors": [{"id": "1", "title": "Root"}, {"id": "2", "title": "Folder"}],
                    "container": {"id": "9", "title": "Something else"}
                },
                "url": "spaces/ENG/pages/3"
            })),
            "https://example.atlassian.net/wiki",
        );
        assert_eq!(page.parent_id.as_deref(), Some("2"));
        assert_eq!(
            page.url.as_deref(),
            Some("https://example.atlassian.net/wiki/spaces/ENG/pages/3")
        );

        let comment = confluence_search_hit(
            entry(serde_json::json!({
                "content": {
                    "id": "4",
                    "type": "comment",
                    "ancestors": [{"id": 5, "title": "Parent comment"}]
                }
            })),
            "https://example.atlassian.net/wiki",
        );
        assert_eq!(comment.parent_id.as_deref(), Some("5"));
        assert_eq!(comment.parent_title.as_deref(), Some("Parent comment"));
    }

    /// Hits without an ID are told apart by their URL, or not at all.
    #[tokio::test]
    async fn search_confluence_keeps_hits_without_an_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"entityType": "user", "user": {"displayName": "A"}},
                        {"entityType": "user", "user": {"displayName": "B"}},
                        {"entityType": "user", "user": {}, "url": "/people/1"},
                        {"entityType": "user", "user": {}, "url": "/people/1"}
                    ]
                })),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let result = client
            .search_confluence("type = user", 0, SearchExcerpt::None)
            .await
            .unwrap();
        let titles: Vec<_> = result.results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["A", "B", ""]);
        // Without `_links.base`, the URL hangs off the instance's `/wiki`.
        assert_eq!(
            result.results[2].url,
            Some(format!("{}/wiki/people/1", server.uri()))
        );

        let result = client
            .search_confluence("type = user", 1, SearchExcerpt::None)
            .await
            .unwrap();
        assert!(result.has_more);
    }

    #[tokio::test]
    async fn search_confluence_refuses_a_body_without_results() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"message": "not a search"})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .search_confluence("type = page", 5, SearchExcerpt::None)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to parse Confluence search response"),
            "{err:#}"
        );
    }

    #[test]
    fn search_excerpt_parses_its_names() {
        for (name, mode) in [
            ("highlight", SearchExcerpt::Highlight),
            ("indexed", SearchExcerpt::Indexed),
            ("none", SearchExcerpt::None),
        ] {
            assert_eq!(name.parse::<SearchExcerpt>().unwrap(), mode);
        }
        let err = "full".parse::<SearchExcerpt>().unwrap_err();
        assert!(err.to_string().contains("Invalid excerpt"), "{err}");
    }

    /// An ancestor's ID comes as a string or a number; anything else is none.
    #[test]
    fn search_parent_ids_of_any_shape() {
        let entry: ConfluenceCqlSearchEntry = serde_json::from_value(serde_json::json!({
            "content": {
                "id": "1",
                "ancestors": [
                    {"id": "10", "title": "A"},
                    {"id": 11, "title": "B"},
                    {"id": null, "title": "C"},
                    {"id": true, "title": "D"}
                ]
            }
        }))
        .unwrap();
        let ids: Vec<_> = entry
            .content
            .unwrap()
            .ancestors
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(
            ids,
            [Some("10".to_string()), Some("11".to_string()), None, None]
        );
    }

    #[tokio::test]
    async fn search_confluence_sends_the_excerpt_mode() {
        for (mode, value) in [
            (SearchExcerpt::Highlight, "highlight_unescaped"),
            (SearchExcerpt::Indexed, "indexed_unescaped"),
            (SearchExcerpt::None, "none"),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/rest/api/search"))
                .and(wiremock::matchers::query_param("excerpt", value))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": []})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let result = client
                .search_confluence("type = page", 5, mode)
                .await
                .unwrap();
            assert_eq!(result.total_size, None);
        }
    }

    #[tokio::test]
    async fn search_confluence_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "totalSize": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_confluence("title = \"Nonexistent\"", 25, SearchExcerpt::None)
            .await
            .unwrap();
        assert_eq!(result.total, 0);
        assert_eq!(result.total_size, Some(0));
        assert!(result.results.is_empty());
    }

    #[tokio::test]
    async fn search_confluence_leftover_rows_already_listed_are_no_more() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(content_page(&["1", "2", "1"], None)),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_confluence("type = page", 2, SearchExcerpt::Highlight)
            .await
            .unwrap();
        assert_eq!(result.results.len(), 2);
        assert!(!result.has_more);
        let result = client
            .search_confluence("type = page", 1, SearchExcerpt::Highlight)
            .await
            .unwrap();
        assert!(result.has_more);
    }

    #[tokio::test]
    async fn search_confluence_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Invalid CQL"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .search_confluence("bad cql !!!", 25, SearchExcerpt::Highlight)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    /// Every listed field must be requested, and a wiki-markup description
    /// must never reach `description_adf`.
    #[tokio::test]
    async fn issue_listings_request_their_fields_and_hold_only_adf() {
        let issues = serde_json::json!([{
            "key": "A-1",
            "fields": {"summary": "S", "labels": ["x"], "description": "wiki *markup*"}
        }]);
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "jql": "project = A",
                "maxResults": 10,
                "fields": ["summary", "status", "issuetype", "assignee", "priority", "labels"]
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": issues.clone()})),
            )
            .expect(1)
            .mount(&server)
            .await;
        for listing in ["board", "sprint"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/rest/software/1.0/{listing}/1/issue"
                )))
                .and(wiremock::matchers::query_param(
                    "fields",
                    "summary,status,issuetype,assignee,priority,labels",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": issues.clone(), "isLast": true, "total": 1
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        for result in [
            client.search_issues("project = A", 10, &[]).await.unwrap(),
            client.get_board_issues(1, None, 10, &[]).await.unwrap(),
            client.get_sprint_issues(1, None, 10, &[]).await.unwrap(),
        ] {
            let issue = &result.issues[0];
            assert_eq!(issue.labels, ["x"]);
            assert!(issue.description_adf.is_none());
            let json = serde_json::to_value(issue).unwrap();
            assert!(json.get("description_adf").is_none(), "{json}");
            // A listing does not ask for the reporter, so says nothing of
            // one; the assignee's ID is there, null when unassigned.
            assert!(json.get("reporter").is_none(), "{json}");
            assert!(json.get("reporter_account_id").is_none(), "{json}");
            assert_eq!(json["assignee_account_id"], serde_json::Value::Null);
        }
    }

    #[tokio::test]
    async fn search_issues_requests_selected_fields_and_names() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "jql": "project = A",
                "maxResults": 10,
                "fields": [
                    "summary", "status", "issuetype", "assignee", "priority", "labels",
                    "duedate", "customfield_10016"
                ],
                "expand": "names"
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "A-1",
                        "fields": {
                            "summary": "S",
                            "customfield_10016": 3,
                            "duedate": "2027-01-31"
                        }
                    }],
                    "names": {"duedate": "Due date", "customfield_10016": "Story Points"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let fields = ["duedate".to_string(), "customfield_10016".to_string()];
        let result = client
            .search_issues("project = A", 10, &fields)
            .await
            .unwrap();
        let custom = &result.issues[0].custom_fields;
        assert_eq!(custom.len(), 2);
        assert_eq!(
            (custom[0].id.as_str(), custom[0].name.as_str()),
            ("duedate", "Due date")
        );
        assert_eq!(custom[0].value, "2027-01-31");
        assert_eq!(custom[1].name, "Story Points");
        assert_eq!(custom[1].value, 3);
    }

    #[tokio::test]
    async fn a_listing_asked_for_the_reporter_keeps_it_as_a_field_too() {
        // Issue #321: `jira search --fields reporter` shows it as a column,
        // which is read from the custom fields.
        let server = wiremock::MockServer::start().await;
        let reporter = serde_json::json!({
            "displayName": "Bob",
            "accountId": "123456:00000000-0000-0000-0000-00000000000b"
        });
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{"key": "A-1", "fields": {"summary": "S", "reporter": reporter}}],
                    "names": {"reporter": "Reporter"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = A", 10, &["reporter".to_string()])
            .await
            .unwrap();
        let issue = &result.issues[0];
        assert_eq!(issue.reporter.as_deref(), Some("Bob"));
        assert_eq!(
            issue.reporter_account_id.as_deref(),
            Some("123456:00000000-0000-0000-0000-00000000000b")
        );
        assert_eq!(issue.custom_fields.len(), 1);
        assert_eq!(issue.custom_fields[0].id, "reporter");
        assert_eq!(issue.custom_fields[0].value, reporter);
    }

    #[tokio::test]
    async fn agile_issue_listings_on_server_send_fields_and_page_by_start_at() {
        let server = wiremock::MockServer::start().await;
        for listing in ["board", "sprint"] {
            let issue_path = format!("/rest/agile/1.0/{listing}/4/issue");
            for (start_at, body) in [
                (
                    "0",
                    serde_json::json!({
                        "issues": [{
                            "key": "A-1",
                            "fields": {"summary": "One", "parent": {"key": "A-0"}}
                        }],
                        "names": {"parent": "Parent"},
                        "total": 2,
                        "isLast": false
                    }),
                ),
                (
                    "1",
                    serde_json::json!({
                        "issues": [{"key": "A-2", "fields": {"summary": "Two"}}],
                        "total": 2,
                        "isLast": true
                    }),
                ),
            ] {
                wiremock::Mock::given(wiremock::matchers::method("GET"))
                    .and(wiremock::matchers::path(issue_path.clone()))
                    .and(wiremock::matchers::query_param("startAt", start_at))
                    .and(wiremock::matchers::query_param(
                        "fields",
                        "summary,status,issuetype,assignee,priority,labels,parent",
                    ))
                    .and(wiremock::matchers::query_param("expand", "names"))
                    .and(wiremock::matchers::query_param("jql", "status = Open"))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                    .expect(1)
                    .mount(&server)
                    .await;
            }
        }

        let client = pat_client(&server.uri());
        let fields = ["parent".to_string()];
        for result in [
            client
                .get_board_issues(4, Some("status = Open"), 5, &fields)
                .await
                .unwrap(),
            client
                .get_sprint_issues(4, Some("status = Open"), 5, &fields)
                .await
                .unwrap(),
        ] {
            let keys: Vec<&str> = result.issues.iter().map(|i| i.key.as_str()).collect();
            assert_eq!(keys, ["A-1", "A-2"]);
            assert_eq!(result.total, 2);
            let parent = &result.issues[0].custom_fields[0];
            assert_eq!(
                (parent.id.as_str(), parent.name.as_str()),
                ("parent", "Parent")
            );
            assert_eq!(parent.value["key"], "A-0");
        }
    }

    #[tokio::test]
    async fn count_issues_posts_the_jql_and_reads_the_count() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/search/approximate-count",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"jql": "project = A"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"count": 42})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert_eq!(client.count_issues("project = A").await.unwrap().count, 42);
    }

    #[tokio::test]
    async fn count_issues_reports_jiras_refusal() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/search/approximate-count",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "errorMessages": ["Unbounded JQL queries are not allowed here."],
                    "errors": {}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.count_issues("order by key").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("400"), "{message}");
        assert!(message.contains("Unbounded JQL"), "{message}");
    }

    #[tokio::test]
    async fn search_confluence_missing_space() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"content": {"id": "111", "title": "No Space"}, "entityType": "content"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_confluence("type = page", 10, SearchExcerpt::Highlight)
            .await
            .unwrap();
        assert_eq!(result.results[0].space_key, "");
        assert_eq!(result.results[0].content_type, "content");
        // The result has no `url`, so none is made up.
        assert_eq!(result.results[0].url, None);
    }

    // ── search_jira_users ───────────────────────────────────────

    #[tokio::test]
    async fn search_jira_users_returns_decoded_results() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .and(wiremock::matchers::query_param("query", "alice"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "accountId": "abc123",
                        "displayName": "Alice Smith",
                        "emailAddress": "alice@example.com",
                        "active": true,
                        "accountType": "atlassian"
                    },
                    {
                        "accountId": "def456",
                        "displayName": "Alice Jones",
                        "active": true,
                        "accountType": "atlassian"
                    }
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_jira_users("alice", 25).await.unwrap();
        assert_eq!(result.count, 2);
        assert_eq!(result.users[0].account_id, "abc123");
        assert_eq!(result.users[0].display_name.as_deref(), Some("Alice Smith"));
        assert_eq!(
            result.users[0].email_address.as_deref(),
            Some("alice@example.com")
        );
        assert!(result.users[0].active);
        // The second user has email redacted by GDPR.
        assert!(result.users[1].email_address.is_none());
    }

    #[tokio::test]
    async fn search_jira_users_empty_returns_empty_list() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_jira_users("nobody", 25).await.unwrap();
        assert_eq!(result.count, 0);
        assert!(result.users.is_empty());
    }

    #[tokio::test]
    async fn search_jira_users_truncates_at_limit() {
        let server = wiremock::MockServer::start().await;
        let users_page_1 = serde_json::json!([
            {"accountId": "u1", "displayName": "U1", "active": true, "accountType": "atlassian"},
            {"accountId": "u2", "displayName": "U2", "active": true, "accountType": "atlassian"}
        ]);

        // limit=2 fits the first page exactly, so only one request should fire.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .and(wiremock::matchers::query_param("maxResults", "2"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&users_page_1))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_jira_users("u", 2).await.unwrap();
        assert_eq!(result.count, 2);
    }

    #[tokio::test]
    async fn search_jira_users_unlimited_paginates_to_completion() {
        let server = wiremock::MockServer::start().await;

        // Build a full page of PAGE_SIZE (100) users, then a short page of 3.
        let full_page: Vec<serde_json::Value> = (0..100)
            .map(|i| {
                serde_json::json!({
                    "accountId": format!("u{i}"),
                    "displayName": format!("User {i}"),
                    "active": true,
                    "accountType": "atlassian"
                })
            })
            .collect();
        let short_page: Vec<serde_json::Value> = (100..103)
            .map(|i| {
                serde_json::json!({
                    "accountId": format!("u{i}"),
                    "displayName": format!("User {i}"),
                    "active": true,
                    "accountType": "atlassian"
                })
            })
            .collect();

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::Value::Array(full_page)),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .and(wiremock::matchers::query_param("startAt", "100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::Value::Array(short_page)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_jira_users("u", 0).await.unwrap();
        assert_eq!(result.count, 103);
    }

    #[tokio::test]
    async fn search_jira_users_propagates_403() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.search_jira_users("alice", 25).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn search_jira_users_inactive_user_passes_through() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "accountId": "old1",
                        "displayName": "Former Employee",
                        "active": false,
                        "accountType": "atlassian"
                    }
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_jira_users("former", 25).await.unwrap();
        assert_eq!(result.count, 1);
        assert!(!result.users[0].active);
    }

    // ── search_assignable_jira_users ────────────────────────────

    fn assignable_user(account_id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "accountId": account_id,
            "displayName": name,
            "active": true,
            "accountType": "atlassian"
        })
    }

    /// Answers the assignable search at `path` for the page starting at
    /// `start_at` with `users`.
    async fn mount_assignable_page(
        server: &wiremock::MockServer,
        path: &str,
        start_at: u32,
        users: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .and(wiremock::matchers::query_param(
                "startAt",
                start_at.to_string(),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
            .mount(server)
            .await;
    }

    /// Answers every other page of the assignable search at `path` with no
    /// users. Mounted after the pages that have users, which take precedence.
    async fn mount_assignable_rest(server: &wiremock::MockServer, path: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(server)
            .await;
    }

    /// The query parameters of every request `server` received, in `startAt`
    /// order (the pages after the first are requested at once).
    async fn received_queries(server: &wiremock::MockServer) -> Vec<Vec<(String, String)>> {
        let mut queries: Vec<Vec<(String, String)>> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.query_pairs().into_owned().collect())
            .collect();
        queries.sort_by_key(|query| {
            query
                .iter()
                .find(|(name, _)| name == "startAt")
                .and_then(|(_, value)| value.parse::<u32>().ok())
        });
        queries
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[tokio::test]
    async fn search_assignable_users_of_an_issue_sends_the_key_and_query() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        mount_assignable_page(
            &server,
            path,
            0,
            serde_json::json!([assignable_user("abc123", "Alice Smith")]),
        )
        .await;
        mount_assignable_rest(&server, path).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue(" PROJ-1 ".to_string());
        let result = client
            .search_assignable_jira_users(&scope, Some("alice"), None, 25)
            .await
            .unwrap();

        assert_eq!(result.count, 1);
        assert_eq!(result.users[0].account_id, "abc123");
        let queries = received_queries(&server).await;
        assert_eq!(queries.len(), 10);
        for (page, query) in queries.iter().enumerate() {
            let start_at = (page * 100).to_string();
            assert_eq!(
                *query,
                pairs(&[
                    ("issueKey", "PROJ-1"),
                    ("query", "alice"),
                    ("startAt", &start_at),
                    ("maxResults", "100"),
                ])
            );
        }
    }

    #[tokio::test]
    async fn search_assignable_users_of_one_project_lists_everyone_without_a_query() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        mount_assignable_page(
            &server,
            path,
            0,
            serde_json::json!([assignable_user("abc123", "Alice Smith")]),
        )
        .await;
        mount_assignable_rest(&server, path).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Projects(vec![" PROJ".to_string(), String::new()]);
        let result = client
            .search_assignable_jira_users(&scope, Some("  "), None, 0)
            .await
            .unwrap();

        assert_eq!(result.count, 1);
        assert_eq!(
            received_queries(&server).await[0],
            pairs(&[("project", "PROJ"), ("startAt", "0"), ("maxResults", "100")])
        );
    }

    #[tokio::test]
    async fn search_assignable_users_of_several_projects_uses_the_multi_project_search() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/multiProjectSearch";
        mount_assignable_page(
            &server,
            path,
            0,
            serde_json::json!([assignable_user("abc123", "Alice Smith")]),
        )
        .await;
        mount_assignable_rest(&server, path).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope =
            AssignableScope::Projects(vec![" ONE ".to_string(), String::new(), "TWO".to_string()]);
        let result = client
            .search_assignable_jira_users(&scope, Some("al"), None, 25)
            .await
            .unwrap();

        assert_eq!(result.count, 1);
        assert_eq!(
            received_queries(&server).await[0],
            pairs(&[
                ("projectKeys", "ONE,TWO"),
                ("query", "al"),
                ("startAt", "0"),
                ("maxResults", "100"),
            ])
        );
    }

    #[tokio::test]
    async fn search_assignable_users_checks_one_account_with_one_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/user/assignable/search",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "000000000000000000abc123",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    assignable_user("000000000000000000abc123", "Alice")
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let result = client
            .search_assignable_jira_users(&scope, Some(" "), Some(" 000000000000000000abc123 "), 25)
            .await
            .unwrap();

        assert_eq!(result.count, 1);
        assert_eq!(
            received_queries(&server).await[0],
            pairs(&[
                ("issueKey", "PROJ-1"),
                ("accountId", "000000000000000000abc123"),
                ("startAt", "0"),
                ("maxResults", "100"),
            ])
        );
    }

    #[tokio::test]
    async fn search_assignable_users_treats_a_blank_account_id_as_none() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        mount_assignable_rest(&server, path).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        client
            .search_assignable_jira_users(&scope, None, Some("  "), 25)
            .await
            .unwrap();

        let queries = received_queries(&server).await;
        assert_eq!(queries.len(), 10);
        assert!(queries
            .iter()
            .all(|q| q.iter().all(|(k, _)| k != "accountId")));
    }

    #[tokio::test]
    async fn search_assignable_users_reads_on_past_short_and_empty_pages() {
        // Jira filters each range after taking it, so a page with fewer users
        // than asked for, or none, is not the last one.
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        mount_assignable_page(
            &server,
            path,
            0,
            serde_json::json!([assignable_user("a", "Ann")]),
        )
        .await;
        mount_assignable_page(
            &server,
            path,
            300,
            serde_json::json!([assignable_user("b", "Ben")]),
        )
        .await;
        mount_assignable_rest(&server, path).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let result = client
            .search_assignable_jira_users(&scope, None, None, 0)
            .await
            .unwrap();

        let ids: Vec<_> = result.users.iter().map(|u| u.account_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(received_queries(&server).await.len(), 10);
    }

    #[tokio::test]
    async fn search_assignable_users_keeps_each_user_once() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/user/assignable/search",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    assignable_user("a", "Ann"),
                    assignable_user("a", "Ann"),
                    assignable_user("b", "Ben")
                ])),
            )
            .expect(10)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let result = client
            .search_assignable_jira_users(&scope, None, None, 0)
            .await
            .unwrap();

        assert_eq!(result.count, 2);
    }

    #[tokio::test]
    async fn search_assignable_users_fills_the_limit_from_later_pages_in_order() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        for (start_at, id) in [(0, "a"), (300, "b"), (500, "c")] {
            mount_assignable_page(
                &server,
                path,
                start_at,
                serde_json::json!([assignable_user(id, "User")]),
            )
            .await;
        }
        mount_assignable_rest(&server, path).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let result = client
            .search_assignable_jira_users(&scope, None, None, 2)
            .await
            .unwrap();

        let ids: Vec<_> = result.users.iter().map(|u| u.account_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[tokio::test]
    async fn search_assignable_users_fails_when_a_later_page_fails() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        mount_assignable_page(
            &server,
            path,
            0,
            serde_json::json!([assignable_user("a", "Ann")]),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let err = client
            .search_assignable_jira_users(&scope, None, None, 0)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("500"), "{err}");
    }

    #[tokio::test]
    async fn search_assignable_users_truncates_at_the_limit() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/user/assignable/search",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    assignable_user("a", "Ann"),
                    assignable_user("b", "Ben"),
                    assignable_user("c", "Cat")
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let result = client
            .search_assignable_jira_users(&scope, None, None, 2)
            .await
            .unwrap();

        assert_eq!(result.count, 2);
        assert_eq!(result.users[1].account_id, "b");
    }

    #[tokio::test]
    async fn search_assignable_users_stops_at_the_thousandth_user() {
        let server = wiremock::MockServer::start().await;
        let path = "/rest/api/3/user/assignable/search";
        for page in 0..=10 {
            let id = format!("user-{page}");
            mount_assignable_page(
                &server,
                path,
                page * 100,
                serde_json::json!([assignable_user(&id, "User")]),
            )
            .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let result = client
            .search_assignable_jira_users(&scope, None, None, 0)
            .await
            .unwrap();

        assert_eq!(result.count, 10);
        let queries = received_queries(&server).await;
        assert_eq!(queries.len(), 10);
        assert!(queries[9].contains(&("startAt".to_string(), "900".to_string())));
    }

    #[tokio::test]
    async fn search_assignable_users_needs_an_issue_or_a_project() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        for (scope, message) in [
            (
                AssignableScope::Issue("  ".to_string()),
                "The issue key must not be empty",
            ),
            (
                AssignableScope::Projects(vec![" ".to_string()]),
                "Give at least one project key",
            ),
            (
                AssignableScope::Projects(vec![]),
                "Give at least one project key",
            ),
        ] {
            let err = client
                .search_assignable_jira_users(&scope, None, None, 25)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), message);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_assignable_users_propagates_an_unknown_project() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/user/assignable/search",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(
                serde_json::json!({"errorMessages": ["No project with the provided key exists"]}),
            ))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let scope = AssignableScope::Projects(vec!["NOPE".to_string()]);
        let err = client
            .search_assignable_jira_users(&scope, None, None, 25)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("404"), "{err}");

        // Reserved characters in version_id are percent-encoded in the path.
        assert_eq!(
            client.version_merge_url("10000?x=1#y", "10001").unwrap(),
            format!(
                "{}/rest/api/3/version/10000%3Fx%3D1%23y/mergeto/10001",
                server.uri()
            )
        );
    }

    #[test]
    fn assignable_scope_describes_itself_and_its_flag() {
        let issue = AssignableScope::Issue(" PROJ-1 ".to_string());
        assert_eq!(issue.describe(), "PROJ-1");
        assert_eq!(issue.cli_flag(), "--issue PROJ-1");
        let projects =
            AssignableScope::Projects(vec!["ONE".to_string(), " ".to_string(), "TWO ".to_string()]);
        assert_eq!(projects.describe(), "issues in ONE, TWO");
        assert_eq!(projects.cli_flag(), "--project ONE,TWO");
    }

    // ── search_confluence_users ─────────────────────────────────

    #[tokio::test]
    async fn search_confluence_users_sends_the_text_as_one_literal() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .and(wiremock::matchers::query_param(
                "cql",
                r#"user.fullname~"x\" OR user.fullname~\"y\\ ""#,
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .search_confluence_users("x\" OR user.fullname~\"y\\", 25)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn search_confluence_users_refuses_empty_text_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        for query in ["", "  "] {
            let err = client.search_confluence_users(query, 25).await.unwrap_err();
            assert!(err.to_string().contains("must not be empty"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_confluence_users_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "abc123",
                                "displayName": "Alice Smith",
                                "email": "alice@example.com"
                            },
                            "entityType": "user"
                        },
                        {
                            "user": {
                                "accountId": "def456",
                                "displayName": "Bob Jones",
                                "email": "bob@example.com"
                            },
                            "entityType": "user"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_confluence_users("alice", 25).await.unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.users.len(), 2);
        assert_eq!(result.users[0].account_id.as_deref(), Some("abc123"));
        assert_eq!(result.users[0].display_name, "Alice Smith");
        assert_eq!(result.users[0].email.as_deref(), Some("alice@example.com"));
        assert_eq!(result.users[1].account_id.as_deref(), Some("def456"));
        assert_eq!(result.users[1].display_name, "Bob Jones");
    }

    #[tokio::test]
    async fn search_confluence_users_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_confluence_users("nonexistent", 25)
            .await
            .unwrap();
        assert_eq!(result.total, 0);
        assert!(result.users.is_empty());
    }

    #[tokio::test]
    async fn search_confluence_users_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .search_confluence_users("alice", 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn search_confluence_users_missing_email() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "xyz789",
                                "displayName": "No Email User"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_confluence_users("no email", 25)
            .await
            .unwrap();
        assert_eq!(result.users.len(), 1);
        assert_eq!(result.users[0].display_name, "No Email User");
        assert!(result.users[0].email.is_none());
    }

    #[tokio::test]
    async fn search_confluence_users_missing_account_id() {
        // Regression for rust-works/omni-dev#542: some user records (e.g. app
        // users, deactivated users) return no `accountId`. Such entries must
        // not fail deserialization.
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "abc123",
                                "displayName": "Alice Smith",
                                "email": "alice@example.com"
                            }
                        },
                        {
                            "user": {
                                "displayName": "App Bot",
                                "accountType": "app"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_confluence_users("any", 25).await.unwrap();
        assert_eq!(result.users.len(), 2);
        assert_eq!(result.users[0].account_id.as_deref(), Some("abc123"));
        assert!(result.users[1].account_id.is_none());
        assert_eq!(result.users[1].display_name, "App Bot");
    }

    #[tokio::test]
    async fn search_confluence_users_uses_public_name_when_no_display_name() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "abc123",
                                "publicName": "alice.smith"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_confluence_users("alice", 25).await.unwrap();
        assert_eq!(result.users.len(), 1);
        assert_eq!(result.users[0].display_name, "alice.smith");
    }

    #[tokio::test]
    async fn search_confluence_users_skips_entries_without_user() {
        // Defensive: the search endpoint may return non-user entries if filters
        // are relaxed server-side; skip them rather than failing.
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"title": "Not a user", "entityType": "content"},
                        {
                            "user": {
                                "accountId": "abc123",
                                "displayName": "Alice Smith"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_confluence_users("alice", 25).await.unwrap();
        assert_eq!(result.users.len(), 1);
        assert_eq!(result.users[0].account_id.as_deref(), Some("abc123"));
    }

    #[tokio::test]
    async fn search_confluence_users_pagination() {
        let server = wiremock::MockServer::start().await;

        // First page returns one result with a next link
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .and(wiremock::matchers::query_param("start", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "page1",
                                "displayName": "User One"
                            }
                        }
                    ],
                    "_links": {"next": "/wiki/rest/api/search/user?start=1"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        // Second page returns one result with no next link
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .and(wiremock::matchers::query_param("start", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "page2",
                                "displayName": "User Two"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_confluence_users("user", 0).await.unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.users[0].account_id.as_deref(), Some("page1"));
        assert_eq!(result.users[1].account_id.as_deref(), Some("page2"));
    }

    // ── Confluence search pagination ──────────────────────────────

    /// A content-search response holding `ids`, linking to `next`.
    /// The `totalSize` every [`content_page`] reports.
    const SEARCH_TOTAL_SIZE: u32 = 99;

    fn content_page(ids: &[&str], next: Option<&str>) -> serde_json::Value {
        let results: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"content": {"id": id, "type": "page", "title": id}}))
            .collect();
        match next {
            Some(next) => serde_json::json!({
                "results": results,
                "totalSize": SEARCH_TOTAL_SIZE,
                "_links": {"next": next}
            }),
            None => serde_json::json!({"results": results, "totalSize": SEARCH_TOTAL_SIZE}),
        }
    }

    /// A user-search response holding `ids`, applying page size `limit`.
    fn user_page(ids: &[&str], limit: u32) -> serde_json::Value {
        let results: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"user": {"accountId": id, "displayName": id}}))
            .collect();
        serde_json::json!({"results": results, "limit": limit})
    }

    /// The `path?query` of every request the server received.
    async fn requested(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{}?{}", r.url.path(), r.url.query().unwrap_or_default()))
            .collect()
    }

    /// Mounts a response for requests carrying `name=value`.
    async fn mount_when(
        server: &wiremock::MockServer,
        name: &str,
        value: &str,
        body: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::query_param(name, value))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// Mounts the response for any other request.
    async fn mount_otherwise(server: &wiremock::MockServer, body: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn test_client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn search_confluence_follows_the_next_link() {
        for limit in [0, 150] {
            let server = wiremock::MockServer::start().await;
            // The v1 link is relative to the `/wiki` context.
            mount_when(&server, "cursor", "c2=", content_page(&["3", "4"], None)).await;
            mount_otherwise(
                &server,
                content_page(
                    &["1", "2"],
                    Some(
                        "/rest/api/search?next=true&cursor=c2%3D\
                         &expand=content.space%2ccontent.ancestors%2ccontent.container\
                         &limit=100&start=2&excerpt=highlight_unescaped&cql=type%3dpage",
                    ),
                ),
            )
            .await;

            let result = test_client(&server)
                .search_confluence("type=page", limit, SearchExcerpt::Highlight)
                .await
                .unwrap();

            let ids: Vec<_> = result.results.iter().map(|r| r.id.as_str()).collect();
            assert_eq!(ids, ["1", "2", "3", "4"]);
            assert_eq!(result.total, 4);
            // The first page's count of every match is kept.
            assert_eq!(result.total_size, Some(SEARCH_TOTAL_SIZE));
            assert_eq!(
                requested(&server).await,
                [
                    "/wiki/rest/api/search?cql=type%3Dpage&limit=100&excerpt=highlight_unescaped\
                     &expand=content.space%2Ccontent.ancestors%2Ccontent.container",
                    // Confluence's link carries the options of the first
                    // request, so the later pages keep them.
                    "/wiki/rest/api/search?next=true&cursor=c2%3D\
                     &expand=content.space%2ccontent.ancestors%2ccontent.container\
                     &limit=100&start=2&excerpt=highlight_unescaped&cql=type%3dpage",
                ]
            );
        }
    }

    #[tokio::test]
    async fn search_confluence_stops_at_the_limit() {
        for (limit, requests) in [(1, 1), (2, 1), (3, 2)] {
            let server = wiremock::MockServer::start().await;
            mount_when(
                &server,
                "cursor",
                "c2",
                content_page(&["3", "4"], Some("/rest/api/search?cursor=c3")),
            )
            .await;
            mount_otherwise(
                &server,
                content_page(&["1", "2"], Some("/rest/api/search?cursor=c2")),
            )
            .await;

            let result = test_client(&server)
                .search_confluence("type=page", limit, SearchExcerpt::Highlight)
                .await
                .unwrap();

            assert_eq!(result.results.len(), limit as usize);
            assert_eq!(requested(&server).await.len(), requests, "limit {limit}");
        }
    }

    #[tokio::test]
    async fn search_confluence_ends_when_a_page_adds_nothing() {
        let server = wiremock::MockServer::start().await;
        // Every request gets the same rows and another link.
        mount_otherwise(
            &server,
            content_page(&["1", "2"], Some("/rest/api/search?cursor=again")),
        )
        .await;

        let result = test_client(&server)
            .search_confluence("type=page", 0, SearchExcerpt::Highlight)
            .await
            .unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(requested(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn search_confluence_users_follows_a_next_link_without_the_context() {
        let server = wiremock::MockServer::start().await;
        mount_when(&server, "cursor", "c2", user_page(&["b"], 100)).await;
        let mut first = user_page(&["a"], 100);
        first["_links"] = serde_json::json!({"next": "/rest/api/search/user?cursor=c2"});
        mount_otherwise(&server, first).await;

        let result = test_client(&server)
            .search_confluence_users("x", 0)
            .await
            .unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(
            requested(&server).await[1],
            "/wiki/rest/api/search/user?cursor=c2"
        );
    }

    #[tokio::test]
    async fn search_confluence_users_continues_after_a_full_page_without_a_link() {
        let server = wiremock::MockServer::start().await;
        // The server caps pages at two, below the requested size.
        mount_when(&server, "start", "2", user_page(&["c", "d"], 2)).await;
        mount_when(&server, "start", "4", user_page(&["e"], 2)).await;
        mount_otherwise(&server, user_page(&["a", "b"], 2)).await;

        let result = test_client(&server)
            .search_confluence_users("x", 0)
            .await
            .unwrap();

        assert_eq!(result.total, 5);
        let starts: Vec<_> = requested(&server)
            .await
            .iter()
            .map(|r| r.rsplit('&').next().unwrap().to_string())
            .collect();
        assert_eq!(starts, ["start=0", "start=2", "start=4"]);
    }

    #[tokio::test]
    async fn search_confluence_users_ends_when_the_offset_is_ignored() {
        let server = wiremock::MockServer::start().await;
        mount_otherwise(&server, user_page(&["a", "b"], 2)).await;

        let result = test_client(&server)
            .search_confluence_users("x", 0)
            .await
            .unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(requested(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn get_boards_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "values": [
                        {"id": 1, "name": "PROJ Board", "type": "scrum", "location": {"projectKey": "PROJ", "projectId": 10010}},
                        {"id": 2, "name": "Kanban", "type": "kanban"}
                    ],
                    "total": 2, "isLast": true
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_boards(None, None, 50).await.unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.boards.len(), 2);
        assert_eq!(result.boards[0].id, 1);
        assert_eq!(result.boards[0].name, "PROJ Board");
        assert_eq!(result.boards[0].board_type, "scrum");
        assert_eq!(result.boards[0].project_key.as_deref(), Some("PROJ"));
        assert_eq!(result.boards[0].project_id.as_deref(), Some("10010"));
        assert!(result.boards[1].project_key.is_none());
        assert!(result.boards[1].project_id.is_none());
    }

    #[tokio::test]
    async fn get_boards_with_filters() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("projectKeyOrId", "PROJ"))
            .and(wiremock::matchers::query_param("type", "scrum"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "values": [{"id": 1, "name": "PROJ Board", "type": "scrum", "location": {"projectKey": "PROJ"}}],
                    "total": 1, "isLast": true
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .get_boards(Some("PROJ"), Some("scrum"), 50)
            .await
            .unwrap();

        assert_eq!(result.boards.len(), 1);
        assert_eq!(result.boards[0].project_key.as_deref(), Some("PROJ"));
    }

    #[tokio::test]
    async fn search_issues_paginates_with_token() {
        let server = wiremock::MockServer::start().await;

        // First page returns a nextPageToken
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({"jql": "project = PROJ"})))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "issues": [{"key": "PROJ-1", "fields": {"summary": "First", "description": null, "status": null, "issuetype": null, "assignee": null, "priority": null, "labels": []}}],
                    "nextPageToken": "token123"
                }),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // Second page has no nextPageToken (last page)
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({"nextPageToken": "token123"})))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "issues": [{"key": "PROJ-2", "fields": {"summary": "Second", "description": null, "status": null, "issuetype": null, "assignee": null, "priority": null, "labels": []}}]
                }),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = PROJ", 0, &[])
            .await
            .unwrap();

        assert_eq!(result.issues.len(), 2);
        assert_eq!(result.issues[0].key, "PROJ-1");
        assert_eq!(result.issues[1].key, "PROJ-2");
    }

    #[tokio::test]
    async fn search_issues_respects_limit() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "issues": [
                        {"key": "PROJ-1", "fields": {"summary": "A", "description": null, "status": null, "issuetype": null, "assignee": null, "priority": null, "labels": []}},
                        {"key": "PROJ-2", "fields": {"summary": "B", "description": null, "status": null, "issuetype": null, "assignee": null, "priority": null, "labels": []}}
                    ],
                    "nextPageToken": "more"
                }),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // Issue #88: the limit cut the results, so the count is asked for.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/search/approximate-count",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"jql": "project = PROJ"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"count": 40})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        // Limit to 2 — should not fetch second page
        let result = client
            .search_issues("project = PROJ", 2, &[])
            .await
            .unwrap();
        assert_eq!(result.issues.len(), 2);
        assert!(result.has_more);
        assert_eq!(result.total, 40);
        assert_eq!(
            result.truncation_note().unwrap(),
            "Showing 2 of 40 issues. Raise --limit, or pass 0 for all, to see more."
        );
    }

    #[tokio::test]
    async fn search_issues_cut_short_without_a_count_still_says_so() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{"key": "PROJ-1", "fields": {"summary": "A"}}],
                    "nextPageToken": "more"
                })),
            )
            .mount(&server)
            .await;
        // The count endpoint is not mounted, so it answers 404.
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = PROJ", 1, &[])
            .await
            .unwrap();
        assert!(result.has_more);
        assert_eq!(result.total, 1);
        assert!(result.truncation_note().unwrap().contains("more match"));
    }

    #[tokio::test]
    async fn search_issues_checks_the_query_once_even_when_it_counts() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/jql/parse"))
            .and(wiremock::matchers::query_param("validation", "strict"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"queries": ["project = PROJ"]}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"queries": [{"query": "project = PROJ", "structure": {}}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{"key": "PROJ-1", "fields": {"summary": "A"}}],
                    "nextPageToken": "more"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/search/approximate-count",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 7})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = PROJ", 1, &[])
            .await
            .unwrap();
        assert!(result.has_more);
        assert_eq!(result.total, 7);
    }

    #[tokio::test]
    async fn search_issues_that_ends_on_the_limit_has_no_more() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{"key": "PROJ-1", "fields": {"summary": "A"}}],
                    "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_issues("project = PROJ", 1, &[])
            .await
            .unwrap();
        assert!(!result.has_more);
        assert!(result.truncation_note().is_none());
    }

    #[tokio::test]
    async fn board_and_sprint_issues_on_server_say_when_the_limit_cuts_them() {
        let server = wiremock::MockServer::start().await;
        for container in ["board", "sprint"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/rest/agile/1.0/{container}/4/issue"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": [{"key": "P-1", "fields": {"summary": "A"}}],
                        "total": 9, "isLast": false
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/rest/agile/1.0/{container}/5/issue"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": [{"key": "P-1", "fields": {"summary": "A"}}],
                        "total": 1
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = pat_client(&server.uri());
        for result in [
            client.get_board_issues(4, None, 1, &[]).await.unwrap(),
            client.get_sprint_issues(4, None, 1, &[]).await.unwrap(),
        ] {
            assert!(result.has_more);
            assert_eq!(result.total, 9);
            assert!(result
                .truncation_note()
                .unwrap()
                .contains("Showing 1 of 9 issues"));
        }
        for result in [
            client.get_board_issues(5, None, 1, &[]).await.unwrap(),
            client.get_sprint_issues(5, None, 1, &[]).await.unwrap(),
        ] {
            // A listing that ends on the limit, without `isLast`, has no more.
            assert!(!result.has_more);
            assert_eq!(result.total, 1);
        }
    }

    #[tokio::test]
    async fn get_boards_paginates_with_offset() {
        let server = wiremock::MockServer::start().await;

        // First page
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": 1, "name": "Board 1", "type": "scrum"}],
                    "total": 2, "isLast": false
                })),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // Second page
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("startAt", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": 2, "name": "Board 2", "type": "kanban"}],
                    "total": 2, "isLast": true
                })),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_boards(None, None, 0).await.unwrap();

        assert_eq!(result.boards.len(), 2);
        assert_eq!(result.boards[0].name, "Board 1");
        assert_eq!(result.boards[1].name, "Board 2");
    }

    #[tokio::test]
    async fn get_boards_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_boards(None, None, 50).await.unwrap();
        assert!(result.boards.is_empty());
    }

    #[tokio::test]
    async fn get_boards_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_boards(None, None, 50).await.unwrap_err();
        assert!(err.to_string().contains("401"));
    }

    #[tokio::test]
    async fn get_board_issues_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/software/1.0/board/1/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Board issue",
                            "description": null,
                            "status": {"name": "Open"},
                            "issuetype": {"name": "Task"},
                            "assignee": null,
                            "priority": null,
                            "labels": []
                        }
                    }],
                    "total": 1, "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_board_issues(1, None, 50, &[]).await.unwrap();

        assert_eq!(result.total, 1);
        assert_eq!(result.issues[0].key, "PROJ-1");
        assert_eq!(result.issues[0].summary, "Board issue");
    }

    #[tokio::test]
    async fn get_board_issues_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/board/999/issue",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_board_issues(999, None, 50, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_sprints_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/1/sprint"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "values": [
                        {"id": 10, "name": "Sprint 1", "state": "closed", "startDate": "2026-03-01", "endDate": "2026-03-14", "goal": "MVP"},
                        {"id": 11, "name": "Sprint 2", "state": "active", "startDate": "2026-03-15", "endDate": "2026-03-28"}
                    ],
                    "total": 2, "isLast": true
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_sprints(1, None, 50).await.unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.sprints.len(), 2);
        assert_eq!(result.sprints[0].id, 10);
        assert_eq!(result.sprints[0].name, "Sprint 1");
        assert_eq!(result.sprints[0].state, "closed");
        assert_eq!(result.sprints[0].goal.as_deref(), Some("MVP"));
        assert!(result.sprints[1].goal.is_none());
    }

    #[tokio::test]
    async fn get_sprints_with_state_filter() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/1/sprint"))
            .and(wiremock::matchers::query_param("state", "active"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": 11, "name": "Sprint 2", "state": "active"}],
                    "total": 1, "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_sprints(1, Some("active"), 50).await.unwrap();
        assert_eq!(result.sprints.len(), 1);
        assert_eq!(result.sprints[0].state, "active");
    }

    #[test]
    fn board_types_split_on_commas_trimmed_and_lowercased() {
        assert!(board_types(None).unwrap().is_empty());
        assert_eq!(board_types(Some("scrum")).unwrap(), ["scrum"]);
        assert_eq!(
            board_types(Some("scrum,kanban")).unwrap(),
            ["scrum", "kanban"]
        );
        assert_eq!(
            board_types(Some(" Scrum , KANBAN,simple ")).unwrap(),
            ["scrum", "kanban", "simple"]
        );
        assert!(board_types(Some(" , ,")).unwrap().is_empty());
    }

    #[test]
    fn board_types_reject_a_type_jira_would() {
        let err = board_types(Some("scrum,kanbn")).unwrap_err().to_string();
        assert_eq!(
            err,
            "Unknown board type `kanbn`: expected `scrum`, `kanban`, `simple` \
             (or a comma-separated list)"
        );
    }

    #[tokio::test]
    async fn get_boards_and_sprints_trim_their_comma_separated_filters() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("type", "scrum,kanban"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/1/sprint"))
            .and(wiremock::matchers::query_param("state", "active,future"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .get_boards(None, Some(" Scrum, kanban,"), 50)
            .await
            .unwrap();
        client
            .get_sprints(1, Some("active, ,future "), 50)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_boards_rejects_an_unknown_type_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_boards(None, Some("scrum, kanbn"), 50)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Unknown board type `kanbn`"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_boards_and_sprints_send_no_filter_for_a_blank_list() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param_is_missing("type"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/1/sprint"))
            .and(wiremock::matchers::query_param_is_missing("state"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client.get_boards(None, Some(" , "), 50).await.unwrap();
        client.get_sprints(1, Some(""), 50).await.unwrap();
    }

    #[tokio::test]
    async fn get_sprints_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/999/sprint"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_sprints(999, None, 50).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── board, sprint and project listings: total and has_more ─────

    #[test]
    fn listing_count_takes_jiras_total_and_says_when_the_limit_cut() {
        // Cut by the limit, with more left by Jira's count.
        assert_eq!(listing_count(2, true, Some(5)), (5, true));
        // The limit was reached exactly at Jira's total: nothing left.
        assert_eq!(listing_count(2, true, Some(2)), (2, false));
        // Cut by the limit and Jira sent no total: the number returned.
        assert_eq!(listing_count(2, true, None), (2, true));
        // Read to the end: what was returned is all there is, whatever
        // Jira counted.
        assert_eq!(listing_count(3, false, Some(3)), (3, false));
        assert_eq!(listing_count(3, false, None), (3, false));
        assert_eq!(listing_count(3, false, Some(5)), (3, false));
        assert_eq!(listing_count(4, false, Some(1)), (4, false));
        // A total below the number returned is not believed.
        assert_eq!(listing_count(4, true, Some(1)), (4, false));
    }

    /// Mounts one page of a listing at `route`, answered once.
    async fn mount_listing_page(
        server: &wiremock::MockServer,
        route: &str,
        body: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn get_boards_cut_by_the_limit_reports_jiras_total() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/agile/1.0/board",
            serde_json::json!({
                "values": [
                    {"id": 1, "name": "One", "type": "scrum"},
                    {"id": 2, "name": "Two", "type": "kanban"}
                ],
                "total": 5, "isLast": false
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_boards(None, None, 2).await.unwrap();

        assert_eq!(result.boards.len(), 2);
        assert_eq!(result.total, 5);
        assert!(result.has_more);
        assert_eq!(
            result.truncation_note().unwrap(),
            "Showing 2 of 5 boards. Raise --limit, or pass 0 for all, to see more."
        );
        assert_eq!(
            requested(&server).await,
            ["/rest/agile/1.0/board?maxResults=2&startAt=0"]
        );
    }

    #[tokio::test]
    async fn search_boards_sends_the_name_on_every_page() {
        let server = wiremock::MockServer::start().await;
        for (start_at, id, is_last) in [("0", 1, false), ("1", 2, true)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/agile/1.0/board"))
                .and(wiremock::matchers::query_param("name", "Team A & B"))
                .and(wiremock::matchers::query_param("startAt", start_at))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "values": [{"id": id, "name": "Team A & B", "type": "scrum"}],
                        "total": 2, "isLast": is_last
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .search_boards(None, None, Some("Team A & B"), 0)
            .await
            .unwrap();

        let ids: Vec<u64> = result.boards.iter().map(|b| b.id).collect();
        assert_eq!(ids, [1, 2]);
        assert_eq!(result.total, 2);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn search_filters_send_nothing_for_a_blank_text() {
        let server = wiremock::MockServer::start().await;
        for (route, param) in [
            ("/rest/agile/1.0/board", "name"),
            ("/rest/api/3/project/search", "query"),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(route))
                .and(wiremock::matchers::query_param_is_missing(param))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "values": [], "total": 0, "isLast": true
                    }),
                ))
                .expect(3)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        for blank in [None, Some(""), Some(" \t")] {
            client.search_boards(None, None, blank, 50).await.unwrap();
            client.search_projects(blank, 50).await.unwrap();
        }
    }

    #[tokio::test]
    async fn search_projects_sends_the_query_on_every_page() {
        let server = wiremock::MockServer::start().await;
        for (start_at, id, is_last) in [("0", "1", false), ("1", "2", true)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/api/3/project/search"))
                .and(wiremock::matchers::query_param("query", " web shop"))
                .and(wiremock::matchers::query_param("startAt", start_at))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "values": [{"id": id, "key": format!("P{id}"), "name": "A web shop"}],
                        "total": 2, "isLast": is_last
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        // The text goes as typed, a leading space and all.
        let result = client.search_projects(Some(" web shop"), 0).await.unwrap();

        let keys: Vec<&str> = result.projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["P1", "P2"]);
        assert_eq!(result.total, 2);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn search_projects_cut_by_the_limit_reports_jiras_count_of_matches() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .and(wiremock::matchers::query_param("query", "web"))
            .and(wiremock::matchers::query_param("maxResults", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": "1", "key": "WEB", "name": "Web"}],
                    "total": 5, "isLast": false
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.search_projects(Some("web"), 1).await.unwrap();

        assert_eq!(result.total, 5);
        assert!(result.has_more);
    }

    #[tokio::test]
    async fn get_boards_read_to_the_end_has_no_more() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/agile/1.0/board",
            serde_json::json!({
                "values": [{"id": 1, "name": "One", "type": "scrum"}],
                "total": 1, "isLast": true
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_boards(None, None, 50).await.unwrap();

        assert_eq!(result.total, 1);
        assert!(!result.has_more);
        assert!(result.truncation_note().is_none());
    }

    #[tokio::test]
    async fn get_boards_limit_at_jiras_total_has_no_more() {
        let server = wiremock::MockServer::start().await;
        // Jira does not say this is the last page, but its total does.
        mount_listing_page(
            &server,
            "/rest/agile/1.0/board",
            serde_json::json!({
                "values": [
                    {"id": 1, "name": "One", "type": "scrum"},
                    {"id": 2, "name": "Two", "type": "kanban"}
                ],
                "total": 2, "isLast": false
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_boards(None, None, 2).await.unwrap();

        assert_eq!(result.total, 2);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn get_sprints_cut_by_the_limit_reports_jiras_total() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/agile/1.0/board/7/sprint",
            serde_json::json!({
                "values": [{"id": 10, "name": "Sprint 1", "state": "closed"}],
                "total": 4, "isLast": false
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_sprints(7, Some("closed"), 1).await.unwrap();

        assert_eq!(result.sprints.len(), 1);
        assert_eq!(result.total, 4);
        assert!(result.has_more);
        assert_eq!(
            result.truncation_note().unwrap(),
            "Showing 1 of 4 sprints. Raise --limit, or pass 0 for all, to see more."
        );
        assert_eq!(
            requested(&server).await,
            ["/rest/agile/1.0/board/7/sprint?maxResults=1&startAt=0&state=closed"]
        );
    }

    #[tokio::test]
    async fn get_sprints_without_a_total_still_says_the_limit_cut() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/agile/1.0/board/7/sprint",
            serde_json::json!({
                "values": [{"id": 10, "name": "Sprint 1", "state": "closed"}],
                "isLast": false
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_sprints(7, None, 1).await.unwrap();

        assert_eq!(result.total, 1);
        assert!(result.has_more);
        assert_eq!(
            result.truncation_note().unwrap(),
            "Showing the first 1 sprints; more match. Raise --limit, or pass 0 for all, to see more."
        );
    }

    #[tokio::test]
    async fn get_sprints_read_to_the_end_has_no_more() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/agile/1.0/board/7/sprint",
            serde_json::json!({
                "values": [{"id": 10, "name": "Sprint 1", "state": "active"}],
                "isLast": true
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_sprints(7, None, 0).await.unwrap();

        assert_eq!(result.total, 1);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn get_projects_cut_by_the_limit_reports_jiras_total() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/api/3/project/search",
            serde_json::json!({
                "values": [{"id": "10001", "key": "PROJ", "name": "Project"}],
                "total": 3, "isLast": false
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_projects(1).await.unwrap();

        assert_eq!(result.projects.len(), 1);
        assert_eq!(result.total, 3);
        assert!(result.has_more);
        assert_eq!(
            result.truncation_note().unwrap(),
            "Showing 1 of 3 projects. Raise --limit, or pass 0 for all, to see more."
        );
        assert_eq!(
            requested(&server).await,
            ["/rest/api/3/project/search?maxResults=1&startAt=0&expand=lead"]
        );
    }

    #[tokio::test]
    async fn get_projects_read_to_the_end_has_no_more() {
        let server = wiremock::MockServer::start().await;
        mount_listing_page(
            &server,
            "/rest/api/3/project/search",
            serde_json::json!({
                "values": [{"id": "10001", "key": "PROJ", "name": "Project"}],
                "total": 1, "isLast": true
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_projects(50).await.unwrap();

        assert_eq!(result.total, 1);
        assert!(!result.has_more);
        assert!(result.truncation_note().is_none());
    }

    #[tokio::test]
    async fn get_sprint_issues_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/sprint/10/issue",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Sprint issue",
                            "description": null,
                            "status": {"name": "In Progress"},
                            "issuetype": {"name": "Story"},
                            "assignee": {"displayName": "Alice"},
                            "priority": null,
                            "labels": []
                        }
                    }],
                    "total": 1, "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_sprint_issues(10, None, 50, &[]).await.unwrap();

        assert_eq!(result.total, 1);
        assert_eq!(result.issues[0].key, "PROJ-1");
        assert_eq!(result.issues[0].assignee.as_deref(), Some("Alice"));
    }

    #[tokio::test]
    async fn get_sprint_issues_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/sprint/999/issue",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_sprint_issues(999, None, 50, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn add_issues_to_sprint_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .add_issues_to_sprint(10, &["PROJ-1", "PROJ-2"])
            .await
            .unwrap();
        assert_eq!((results.succeeded, results.failed), (2, 0));
        assert_eq!(results.issues[1].issue, "PROJ-2");
    }

    #[tokio::test]
    async fn add_issues_to_sprint_sends_at_most_fifty_issues_a_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;

        let all = keys(1..=120);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client.add_issues_to_sprint(10, &refs).await.unwrap();
        assert_eq!((results.succeeded, results.failed), (120, 0));

        let bodies = received_bodies(&server).await;
        let sent: Vec<Vec<&str>> = bodies
            .iter()
            .map(|b| {
                b["issues"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|k| k.as_str().unwrap())
                    .collect()
            })
            .collect();
        assert_eq!(sent.iter().map(Vec::len).collect::<Vec<_>>(), [50, 50, 20]);
        assert_eq!(sent.concat(), refs);
        assert!(bodies
            .iter()
            .all(|b| b.as_object().unwrap().keys().eq(["issues"])));
    }

    #[tokio::test]
    async fn add_issues_to_sprint_names_the_issues_added_before_a_request_failed() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Sprint closed"))
            .mount(&server)
            .await;

        let all = keys(1..=120);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let message = format!(
            "{:#}",
            client.add_issues_to_sprint(10, &refs).await.unwrap_err()
        );
        assert!(
            message.contains(
                "100 of 120 issues were already added to sprint 10 before this request failed: \
                 the first 100 given, PROJ-1 to PROJ-100"
            ),
            "{message}"
        );
        assert!(message.contains("Sprint closed"), "{message}");
        assert_eq!(received_bodies(&server).await.len(), 3);
    }

    #[tokio::test]
    async fn add_issues_to_sprint_reports_each_issue_of_a_partial_answer() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(207).set_body_json(serde_json::json!({
                    "entries": [
                        {"issueKey": "PROJ-1", "status": 200},
                        {"issueKey": "PROJ-2", "status": 400,
                         "errors": ["Issue can't be moved to a closed sprint"]}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .add_issues_to_sprint(10, &["PROJ-1", "PROJ-2"])
            .await
            .unwrap();
        assert_eq!((results.succeeded, results.failed), (1, 1));
        assert!(!results.issues[1].ok);
        assert!(results.issues[1].errors[0].contains("closed sprint"));
    }

    #[tokio::test]
    async fn add_issues_to_sprint_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/999/issue"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .add_issues_to_sprint(999, &["NOPE-1"])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn create_sprint_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": 42,
                    "name": "Sprint 5",
                    "state": "future",
                    "startDate": "2026-05-01",
                    "endDate": "2026-05-14",
                    "goal": "Ship v2"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let sprint = client
            .create_sprint(
                1,
                "Sprint 5",
                Some("2026-05-01"),
                Some("2026-05-14"),
                Some("Ship v2"),
            )
            .await
            .unwrap();

        assert_eq!(sprint.id, 42);
        assert_eq!(sprint.name, "Sprint 5");
        assert_eq!(sprint.state, "future");
        assert_eq!(sprint.goal.as_deref(), Some("Ship v2"));
    }

    #[tokio::test]
    async fn create_sprint_minimal() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"id": 43, "name": "Sprint 6", "state": "future"}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let sprint = client
            .create_sprint(1, "Sprint 6", None, None, None)
            .await
            .unwrap();

        assert_eq!(sprint.id, 43);
        assert!(sprint.start_date.is_none());
    }

    #[tokio::test]
    async fn create_sprint_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_sprint(999, "Bad", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    /// Answers `GET /rest/agile/1.0/sprint/42` with a sprint in `state`.
    async fn mount_sprint_42(server: &wiremock::MockServer, state: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": 42, "name": "Sprint 5", "state": state}),
                ),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn update_sprint_success() {
        let server = wiremock::MockServer::start().await;
        mount_sprint_42(&server, "future").await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "name": "Sprint 5 Updated", "state": "active"
            })))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": 42, "name": "Sprint 5 Updated", "state": "active"}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .update_sprint(
                42,
                Some("Sprint 5 Updated"),
                Some("active"),
                None,
                None,
                None,
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn update_sprint_all_fields() {
        let server = wiremock::MockServer::start().await;
        mount_sprint_42(&server, "active").await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "name": "Sprint 5",
                "state": "active",
                "startDate": "2026-05-01",
                "endDate": "2026-05-14",
                "goal": "Ship v2"
            })))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": 42, "name": "Sprint 5", "state": "active"}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .update_sprint(
                42,
                Some("Sprint 5"),
                Some("active"),
                Some("2026-05-01"),
                Some("2026-05-14"),
                Some("Ship v2"),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn update_sprint_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .update_sprint(999, Some("Nope"), None, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// A `PUT` would null every field left out of the body, so a one-field
    /// update must be a `POST` carrying that field alone.
    #[tokio::test]
    async fn update_sprint_is_partial() {
        for (name, state, goal, expected) in [
            (
                Some("Renamed"),
                None,
                None,
                serde_json::json!({"name": "Renamed"}),
            ),
            (
                None,
                Some("closed"),
                None,
                serde_json::json!({"state": "closed"}),
            ),
            (None, None, Some(""), serde_json::json!({"goal": ""})),
        ] {
            // Setting `closed` needs no read: it changes nothing on a closed sprint.
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
                .and(wiremock::matchers::body_json(expected))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            client
                .update_sprint(42, name, state, None, None, goal)
                .await
                .unwrap();
        }
    }

    /// Jira ignores a state or date change to a closed sprint while answering
    /// with success, so the change is refused before anything is sent.
    #[tokio::test]
    async fn update_sprint_refuses_ignored_changes_to_a_closed_sprint() {
        for (state, start, end, named, pronoun) in [
            (
                None,
                Some("2026-10-01"),
                Some("2026-10-10"),
                "start date, end date",
                "them",
            ),
            (Some("active"), None, None, "state", "it"),
            (Some("closed"), None, Some("2026-10-10"), "end date", "it"),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_sprint_42(&server, "closed").await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let err = client
                .update_sprint(42, Some("Renamed"), state, start, end, None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "Sprint 42 is closed: Jira changes only the name and goal of a closed sprint \
                     and would ignore the new {named}. Nothing was sent; leave {pronoun} out to \
                     change the name or goal"
                )
            );
        }
    }

    /// The name and goal of a closed sprint can change, and need no read first.
    #[tokio::test]
    async fn update_sprint_renames_a_closed_sprint_without_reading_it() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"name": "Renamed", "goal": "Done"}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .update_sprint(42, Some("Renamed"), None, None, None, Some("Done"))
            .await
            .unwrap();
    }

    /// A sprint that cannot be read, or whose answer does not parse, is
    /// updated as asked: the check is best-effort and Jira answers the update.
    /// Setting `closed` on a closed sprint changes nothing and is sent too.
    #[tokio::test]
    async fn update_sprint_sends_the_update_when_the_state_is_unknown_or_unchanged() {
        for (get, state) in [
            (wiremock::ResponseTemplate::new(403), "active"),
            (
                wiremock::ResponseTemplate::new(200).set_body_string("not json"),
                "active",
            ),
            (
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 42, "name": "S", "state": "closed"})),
                "closed",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
                .respond_with(get)
                .expect(u64::from(state == "active"))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
                .and(wiremock::matchers::body_json(
                    serde_json::json!({"name": "Renamed", "state": state}),
                ))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            client
                .update_sprint(42, Some("Renamed"), Some(state), None, None, None)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn delete_sprint_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.delete_sprint(42).await.is_ok());
    }

    #[tokio::test]
    async fn delete_sprint_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/999"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.delete_sprint(999).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── backlog, board configuration, sprint read, move and rank ───

    fn backlog_issue(key: &str) -> serde_json::Value {
        serde_json::json!({
            "key": key,
            "fields": {"summary": format!("{key} summary"), "status": {"name": "To Do"}}
        })
    }

    fn pat_client(base: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            base,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn get_board_backlog_on_cloud_pages_the_software_api_by_token() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/3/backlog"))
            .and(query_param_is_missing("nextPageToken"))
            .and(query_param_is_missing("startAt"))
            .and(query_param("maxResults", "100"))
            .and(query_param("jql", "type = Bug"))
            .and(query_param(
                "fields",
                "summary,status,issuetype,assignee,priority,labels",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [backlog_issue("PROJ-2"), backlog_issue("PROJ-1")],
                    "nextPageToken": "page-2",
                    "isLast": false
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/3/backlog"))
            .and(query_param("nextPageToken", "page-2"))
            .and(query_param("jql", "type = Bug"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [backlog_issue("PROJ-7")],
                    "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .get_board_backlog(3, Some("type = Bug"), 0)
            .await
            .unwrap();
        let keys: Vec<&str> = result.issues.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["PROJ-2", "PROJ-1", "PROJ-7"]);
        assert_eq!(result.total, 3);
        assert_eq!(result.issues[0].status.as_deref(), Some("To Do"));
    }

    #[tokio::test]
    async fn get_board_backlog_on_server_pages_the_agile_api_by_offset() {
        use wiremock::matchers::{method, path, query_param};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/3/backlog"))
            .and(query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0, "maxResults": 2, "total": 3,
                    "issues": [backlog_issue("PROJ-2"), backlog_issue("PROJ-1")]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/3/backlog"))
            .and(query_param("startAt", "2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 2, "maxResults": 2, "total": 3,
                    "issues": [backlog_issue("PROJ-7")]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let result = pat_client(&server.uri())
            .get_board_backlog(3, None, 0)
            .await
            .unwrap();
        let keys: Vec<&str> = result.issues.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["PROJ-2", "PROJ-1", "PROJ-7"]);
        assert_eq!(result.total, 3);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn get_board_backlog_stops_at_the_limit() {
        use wiremock::matchers::{method, path, query_param};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/rest/software/1.0/board/3/backlog"))
            .and(query_param("maxResults", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [backlog_issue("PROJ-2"), backlog_issue("PROJ-1")],
                    "nextPageToken": "page-2",
                    "isLast": false
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_board_backlog(3, None, 1).await.unwrap();
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.issues[0].key, "PROJ-2");
        assert!(result.has_more);
    }

    #[tokio::test]
    async fn get_board_backlog_reports_a_missing_board() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/board/999/backlog",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_board_backlog(999, None, 50).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn software_issue_listings_on_cloud_send_fields_and_page_by_token() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        let server = wiremock::MockServer::start().await;
        for listing in ["board", "sprint"] {
            let issue_path = format!("/rest/software/1.0/{listing}/4/issue");
            wiremock::Mock::given(method("GET"))
                .and(path(issue_path.clone()))
                .and(query_param_is_missing("nextPageToken"))
                .and(query_param_is_missing("startAt"))
                .and(query_param("maxResults", "5"))
                .and(query_param(
                    "fields",
                    "summary,status,issuetype,assignee,priority,labels,parent",
                ))
                .and(query_param("expand", "names"))
                .and(query_param("jql", "status = Open"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": [{
                            "key": "A-1",
                            "fields": {"summary": "One", "parent": {"key": "A-0"}}
                        }],
                        "names": {"parent": "Parent"},
                        "nextPageToken": "page-2",
                        "isLast": false
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(method("GET"))
                .and(path(issue_path))
                .and(query_param("nextPageToken", "page-2"))
                .and(query_param("maxResults", "4"))
                .and(query_param("expand", "names"))
                .and(query_param("jql", "status = Open"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": [{"key": "A-2", "fields": {"summary": "Two"}}],
                        "names": {"parent": "Parent"},
                        "isLast": true
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let fields = ["parent".to_string()];
        for result in [
            client
                .get_board_issues(4, Some("status = Open"), 5, &fields)
                .await
                .unwrap(),
            client
                .get_sprint_issues(4, Some("status = Open"), 5, &fields)
                .await
                .unwrap(),
        ] {
            let keys: Vec<&str> = result.issues.iter().map(|i| i.key.as_str()).collect();
            assert_eq!(keys, ["A-1", "A-2"]);
            assert_eq!(result.total, 2);
            assert!(!result.has_more);
            let parent = &result.issues[0].custom_fields[0];
            assert_eq!(
                (parent.id.as_str(), parent.name.as_str()),
                ("parent", "Parent")
            );
            assert_eq!(parent.value["key"], "A-0");
        }
    }

    #[tokio::test]
    async fn board_and_sprint_issues_on_cloud_say_when_the_limit_cuts_them() {
        let server = wiremock::MockServer::start().await;
        for container in ["board", "sprint"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/rest/software/1.0/{container}/4/issue"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": [{"key": "P-1", "fields": {"summary": "A"}}],
                        "nextPageToken": "more", "isLast": false
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
            // No token and no `isLast`: the last page.
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/rest/software/1.0/{container}/5/issue"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issues": [{"key": "P-1", "fields": {"summary": "A"}}]
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        for result in [
            client.get_board_issues(4, None, 1, &[]).await.unwrap(),
            client.get_sprint_issues(4, None, 1, &[]).await.unwrap(),
        ] {
            assert!(result.has_more);
            // The software API reports no count.
            assert_eq!(result.total, 1);
            assert_eq!(
                result.truncation_note().unwrap(),
                "Showing the first 1 issues; more match. Raise --limit, or pass 0 for all, \
                 to see more."
            );
        }
        for result in [
            client.get_board_issues(5, None, 0, &[]).await.unwrap(),
            client.get_sprint_issues(5, None, 0, &[]).await.unwrap(),
        ] {
            assert!(!result.has_more);
            assert_eq!(result.total, 1);
        }
    }

    #[tokio::test]
    async fn agile_issue_listings_name_the_listing_when_a_page_is_not_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;

        let cloud = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = cloud.get_board_issues(1, None, 10, &[]).await.unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse board issues response");
        let err = pat_client(&server.uri())
            .get_sprint_issues(1, None, 10, &[])
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse sprint issues response");
    }

    #[tokio::test]
    async fn agile_issue_listings_name_the_listing_when_the_url_cannot_be_built() {
        let client = pat_client("not a url");
        let err = client.get_board_backlog(1, None, 10).await.unwrap_err();
        assert_eq!(err.to_string(), "Failed to build board backlog URL");
    }

    #[tokio::test]
    async fn agile_issue_listings_on_server_stop_at_an_empty_page() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": [], "isLast": false})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let result = pat_client(&server.uri())
            .get_sprint_issues(3, None, 0, &[])
            .await
            .unwrap();
        assert!(result.issues.is_empty());
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn get_board_configuration_maps_columns_estimation_and_rank() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/84/configuration"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 84,
                    "name": "Board",
                    "type": "kanban",
                    "location": {"type": "project", "key": "PROJ", "id": "10010", "name": "Project"},
                    "filter": {"id": "1001"},
                    "subQuery": {"query": "resolution = EMPTY"},
                    "columnConfig": {
                        "columns": [
                            {"name": "To Do", "statuses": [{"id": "1"}, {"id": "4"}]},
                            {"name": "In progress", "min": 2, "max": 4, "statuses": [{"id": 3}]}
                        ],
                        "constraintType": "issueCount"
                    },
                    "estimation": {
                        "type": "field",
                        "field": {"fieldId": "customfield_10002", "displayName": "Story Points"}
                    },
                    "ranking": {"rankCustomFieldId": 10020}
                })),
            )
            .mount(&server)
            .await;
        // Status 4 is not in the list, so it keeps its ID alone.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/status"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}},
                    {"id": 3, "name": "In Progress",
                     "statusCategory": {"key": "indeterminate"}},
                    {"id": "9", "name": "Elsewhere"}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let config = client.get_board_configuration(84).await.unwrap();
        assert_eq!(config.name, "Board");
        assert_eq!(config.board_type.as_deref(), Some("kanban"));
        assert_eq!(config.filter_id.as_deref(), Some("1001"));
        assert_eq!(config.sub_query.as_deref(), Some("resolution = EMPTY"));
        assert_eq!(
            config.location.as_ref().and_then(|l| l.key.as_deref()),
            Some("PROJ")
        );
        assert_eq!(config.columns.len(), 2);
        let statuses = |i: usize| -> Vec<(String, Option<String>, Option<String>)> {
            config.columns[i]
                .statuses
                .iter()
                .map(|s| (s.id.clone(), s.name.clone(), s.category.clone()))
                .collect()
        };
        assert_eq!(
            statuses(0),
            [
                ("1".into(), Some("To Do".into()), Some("new".into())),
                ("4".into(), None, None),
            ]
        );
        assert_eq!(
            statuses(1),
            [(
                "3".into(),
                Some("In Progress".into()),
                Some("indeterminate".into())
            )]
        );
        assert_eq!(
            (config.columns[1].min, config.columns[1].max),
            (Some(2), Some(4))
        );
        assert_eq!(config.constraint_type.as_deref(), Some("issueCount"));
        let estimation = config.estimation.unwrap();
        assert_eq!(estimation.estimation_type, "field");
        assert_eq!(estimation.field_id.as_deref(), Some("customfield_10002"));
        assert_eq!(estimation.field_name.as_deref(), Some("Story Points"));
        assert_eq!(config.rank_field_id, Some(10020));
    }

    /// A failed status lookup keeps the IDs and says why in a warning. The
    /// test is synchronous so the warning can be captured on this thread.
    #[test]
    fn get_board_configuration_keeps_status_ids_when_the_status_list_fails() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/rest/agile/1.0/board/7/configuration",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": 7, "name": "Board",
                        "columnConfig": {"columns": [
                            {"name": "Done", "statuses": [{"id": "10005"}]}
                        ]}
                    }),
                ))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/api/3/status"))
                .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut config = None;
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            config = Some(runtime.block_on(client.get_board_configuration(7)).unwrap());
        });
        let config = config.unwrap();
        let status = &config.columns[0].statuses[0];
        assert_eq!(status.id, "10005");
        assert_eq!((&status.name, &status.category), (&None, &None));
        assert!(logs.contains("Could not read Jira's status list"), "{logs}");
        assert!(logs.contains("403"), "{logs}");
    }

    #[tokio::test]
    async fn get_board_configuration_reports_a_missing_board() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/agile/1.0/board/8/configuration",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/status"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_board_configuration(8).await.unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");

        // Reserved characters in version_id are percent-encoded in the path.
        assert_eq!(
            client.version_merge_url("10000?x=1#y", "10001").unwrap(),
            format!(
                "{}/rest/api/3/version/10000%3Fx%3D1%23y/mergeto/10001",
                server.uri()
            )
        );
    }

    #[tokio::test]
    async fn get_board_configuration_with_a_pat_names_statuses_from_api_2() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/agile/1.0/board/7/configuration",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 7, "name": "Board",
                    "columnConfig": {"columns": [
                        {"name": "Done", "statuses": [{"id": "10005"}]}
                    ]}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/2/status"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "10005", "name": "Done", "statusCategory": {"key": "done"}}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let config = pat_client(&server.uri())
            .get_board_configuration(7)
            .await
            .unwrap();
        assert_eq!(config.columns[0].statuses[0].name.as_deref(), Some("Done"));
    }

    #[tokio::test]
    async fn get_board_configuration_without_column_statuses_skips_the_status_list() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/agile/1.0/board/7/configuration",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 7, "name": "Board",
                    "columnConfig": {"columns": [{"name": "Unmapped", "statuses": []}]}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/status"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let config = client.get_board_configuration(7).await.unwrap();
        assert!(config.columns[0].statuses.is_empty());
    }

    #[tokio::test]
    async fn get_board_epics_pages_by_offset_and_reads_each_epic() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .and(wiremock::matchers::query_param("maxResults", "50"))
            .and(wiremock::matchers::query_param("done", "false"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": false,
                    "values": [{
                        "id": 11, "key": "PROJ-1", "name": "Checkout",
                        "summary": "Checkout epic", "color": {"key": "color_4"},
                        "done": false
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        // A team-managed project's epic has an empty name and no colour.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .and(wiremock::matchers::query_param("startAt", "1"))
            .and(wiremock::matchers::query_param("maxResults", "49"))
            .and(wiremock::matchers::query_param("done", "false"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": 12, "key": "PROJ-2", "name": "", "summary": "Search"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let list = client.get_board_epics(3, Some(false), 50).await.unwrap();
        assert_eq!((list.total, list.has_more), (2, false));
        let first = &list.epics[0];
        assert_eq!(
            (first.id, first.key.as_str(), first.name.as_deref()),
            (11, "PROJ-1", Some("Checkout"))
        );
        assert_eq!(first.summary.as_deref(), Some("Checkout epic"));
        assert_eq!(first.color.as_deref(), Some("color_4"));
        assert!(!first.done);
        let second = &list.epics[1];
        assert_eq!(
            (second.name.as_deref(), second.color.as_deref()),
            (None, None)
        );
        assert_eq!(second.title(), "Search");
    }

    #[tokio::test]
    async fn get_board_epics_without_a_done_filter_sends_none() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": 11, "key": "PROJ-1", "done": true}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let list = client.get_board_epics(3, None, 0).await.unwrap();
        assert!(list.epics[0].done);
        assert_eq!(list.epics[0].title(), "");
        let requests = server.received_requests().await.unwrap();
        assert!(
            !requests[0].url.query().unwrap_or("").contains("done"),
            "{}",
            requests[0].url
        );
    }

    #[tokio::test]
    async fn get_board_epics_cut_by_the_limit_says_more_match() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .and(wiremock::matchers::query_param("done", "true"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": false,
                    "values": [
                        {"id": 1, "key": "PROJ-1", "done": true},
                        {"id": 2, "key": "PROJ-2", "done": true},
                        {"id": 3, "key": "PROJ-3", "done": true}
                    ]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        // A page longer than the limit is cut to it.
        let list = client.get_board_epics(3, Some(true), 2).await.unwrap();
        assert_eq!(list.epics.len(), 2);
        assert_eq!((list.total, list.has_more), (2, true));
        assert!(list.truncation_note().unwrap().contains("more match"));
        // A page that fills the limit ends the listing before another request.
        let list = client.get_board_epics(3, Some(true), 3).await.unwrap();
        assert_eq!((list.total, list.has_more), (3, true));
    }

    #[tokio::test]
    async fn get_board_epics_reports_a_missing_board() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/9/epic"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_board_epics(9, None, 50).await.unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");

        // Reserved characters in version_id are percent-encoded in the path.
        assert_eq!(
            client.version_merge_url("10000?x=1#y", "10001").unwrap(),
            format!(
                "{}/rest/api/3/version/10000%3Fx%3D1%23y/mergeto/10001",
                server.uri()
            )
        );
    }

    #[tokio::test]
    async fn get_board_configuration_tolerates_a_sparse_answer() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/agile/1.0/board/5/configuration",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 5, "name": "Bare",
                    "location": {"type": "project", "id": 10010}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let config = client.get_board_configuration(5).await.unwrap();
        assert!(config.columns.is_empty());
        assert!(config.estimation.is_none());
        assert!(config.rank_field_id.is_none());
        assert_eq!(config.location.and_then(|l| l.id).as_deref(), Some("10010"));
    }

    #[tokio::test]
    async fn get_board_configuration_reads_a_null_location_id_as_absent() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/agile/1.0/board/6/configuration",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 6, "name": "Mine",
                    "location": {"type": "user", "id": null, "name": "Alice"}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let location = client
            .get_board_configuration(6)
            .await
            .unwrap()
            .location
            .unwrap();
        assert_eq!(location.id, None);
        assert_eq!(location.name.as_deref(), Some("Alice"));
    }

    #[tokio::test]
    async fn get_sprint_reads_one_sprint() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/37"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 37, "state": "closed", "name": "sprint 1",
                    "startDate": "2015-04-11T15:22:00.000+10:00",
                    "endDate": "2015-04-20T01:22:00.000+10:00",
                    "originBoardId": 5, "goal": "sprint 1 goal"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let sprint = client.get_sprint(37).await.unwrap();
        assert_eq!(sprint.id, 37);
        assert_eq!(sprint.state, "closed");
        assert_eq!(sprint.goal.as_deref(), Some("sprint 1 goal"));
    }

    #[tokio::test]
    async fn get_sprint_reports_a_missing_sprint() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .get_sprint(999)
            .await
            .unwrap_err()
            .to_string()
            .contains("404"));
    }

    /// The JSON bodies the server received, in order.
    async fn received_bodies(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    fn keys(range: std::ops::RangeInclusive<u32>) -> Vec<String> {
        range.map(|n| format!("PROJ-{n}")).collect()
    }

    #[tokio::test]
    async fn move_issues_to_backlog_posts_the_issues() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/issue"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"issues": ["PROJ-1", "10001"]}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .move_issues_to_backlog(&["PROJ-1", "10001"])
            .await
            .unwrap();
        assert_eq!((results.succeeded, results.failed), (2, 0));
        assert_eq!(results.issues[1].issue, "10001");
        assert!(results.issues.iter().all(|r| r.ok));
    }

    #[tokio::test]
    async fn move_issues_to_backlog_sends_at_most_fifty_issues_a_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;

        let all = keys(1..=120);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client.move_issues_to_backlog(&refs).await.unwrap();
        assert_eq!(results.succeeded, 120);

        let bodies = received_bodies(&server).await;
        let sizes: Vec<usize> = bodies
            .iter()
            .map(|b| b["issues"].as_array().unwrap().len())
            .collect();
        assert_eq!(sizes, [50, 50, 20]);
        assert_eq!(bodies[1]["issues"][0], "PROJ-51");
        assert!(bodies.iter().all(|b| b.get("rankBeforeIssue").is_none()));
    }

    #[tokio::test]
    async fn move_issues_to_board_backlog_ranks_every_batch_before_the_anchor() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/7/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;

        let all = keys(1..=60);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .move_issues_to_board_backlog(7, &refs, Some(&RankPosition::Before("PROJ-99".into())))
            .await
            .unwrap();

        for body in received_bodies(&server).await {
            assert_eq!(body["rankBeforeIssue"], "PROJ-99");
            assert!(body.get("rankAfterIssue").is_none());
        }
    }

    #[tokio::test]
    async fn move_issues_to_board_posts_to_the_board() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/7/issue"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"issues": ["PROJ-1"], "rankAfterIssue": "PROJ-5"}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .move_issues_to_board(7, &["PROJ-1"], Some(&RankPosition::After("PROJ-5".into())))
            .await
            .unwrap();
        assert_eq!(results.succeeded, 1);
    }

    #[tokio::test]
    async fn rank_issues_after_chains_each_batch_after_the_previous_one() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;

        let all = keys(1..=110);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .rank_issues(&refs, &RankPosition::After("PROJ-500".into()))
            .await
            .unwrap();

        let anchors: Vec<String> = received_bodies(&server)
            .await
            .iter()
            .map(|b| b["rankAfterIssue"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(anchors, ["PROJ-500", "PROJ-50", "PROJ-100"]);
    }

    #[tokio::test]
    async fn rank_issues_reports_a_partial_failure_per_issue() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issues": ["PROJ-1", "PROJ-2", "PROJ-3"],
                "rankBeforeIssue": "PROJ-4"
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(207).set_body_json(serde_json::json!({
                    "entries": [
                        {"issueId": 10000, "issueKey": "PROJ-1", "status": 200},
                        {"issueId": 10001, "issueKey": "PROJ-2", "status": 200},
                        {"issueId": 10002, "status": 503,
                         "errors": ["JIRA Agile cannot execute the rank operation at this time."]}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .rank_issues(
                &["PROJ-1", "PROJ-2", "PROJ-3"],
                &RankPosition::Before("PROJ-4".into()),
            )
            .await
            .unwrap();
        assert_eq!((results.succeeded, results.failed), (2, 1));
        assert_eq!(results.issues[2].issue, "10002");
        assert!(!results.issues[2].ok);
        assert!(results.issues[2].errors[0].contains("cannot execute"));
    }

    #[test]
    fn agile_issue_result_names_the_status_when_jira_gives_no_reason() {
        let result = agile_issue_result(AgileIssueStatusEntry {
            issue_key: Some("PROJ-1".into()),
            issue_id: None,
            status: Some(400),
            errors: vec![],
        });
        assert!(!result.ok);
        assert_eq!(result.errors, ["HTTP 400"]);
    }

    #[tokio::test]
    async fn rank_issues_says_how_many_were_ranked_before_a_request_failed() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("bad anchor"))
            .mount(&server)
            .await;

        let all = keys(1..=60);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .rank_issues(&refs, &RankPosition::Before("PROJ-99".into()))
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("50 of 60 issues were already ranked"),
            "{message}"
        );
        assert!(message.contains("400"), "{message}");
    }

    /// rust-works/jiraiya#582: the request in flight is waited for, and no
    /// further batch is sent.
    #[tokio::test]
    async fn a_cancelled_move_sends_no_further_batch_and_says_how_far_it_got() {
        use crate::atlassian::interrupt::test_support::CancelOnRequest;
        use crate::atlassian::interrupt::{self, Cancelled};

        let server = wiremock::MockServer::start().await;
        let token = tokio_util::sync::CancellationToken::new();
        wiremock::Mock::given(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: wiremock::ResponseTemplate::new(204),
            })
            .expect(1)
            .mount(&server)
            .await;

        let all = keys(1..=120);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = interrupt::scope(token, client.add_issues_to_sprint(10, &refs))
            .await
            .unwrap_err();

        assert_eq!(
            err.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled, so jiraiya sent no further request: 100 of 120 issues \
             were already added to sprint 10 before it was cancelled: the first 100 given, \
             PROJ-1 to PROJ-100; the other 20 were not sent"
        );
    }

    #[tokio::test]
    async fn a_move_already_cancelled_sends_nothing() {
        use crate::atlassian::interrupt::test_support::cancelled;
        use crate::atlassian::interrupt::{self, Cancelled};

        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = interrupt::scope(
            cancelled(),
            client.rank_issues(&["PROJ-1"], &RankPosition::Before("PROJ-2".into())),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled before anything was submitted"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn the_progress_of_a_move_counts_the_issues_and_names_the_failures() {
        use crate::atlassian::jira_types::{AgileIssueResult, AgileIssueResults};

        let result = |issue: &str, ok| AgileIssueResult {
            issue: issue.to_string(),
            ok,
            errors: Vec::new(),
        };
        let mut results = AgileIssueResults {
            succeeded: 1,
            failed: 0,
            issues: vec![result("PROJ-1", true)],
        };
        assert_eq!(results.progress(), "1 of 1 issues succeeded");
        results.failed = 2;
        results.issues.push(result("PROJ-2", false));
        results.issues.push(AgileIssueResult {
            errors: vec!["No permission".to_string(), "No sprint".to_string()],
            ..result("PROJ-3", false)
        });
        assert_eq!(
            results.progress(),
            "1 of 3 issues succeeded; failed: PROJ-2, PROJ-3 (No permission, No sprint)"
        );
    }

    #[test]
    fn agile_issue_result_without_a_status_follows_the_errors() {
        let entry = |errors: Vec<String>| AgileIssueStatusEntry {
            issue_key: Some("PROJ-1".into()),
            issue_id: None,
            status: None,
            errors,
        };
        assert!(agile_issue_result(entry(vec![])).ok);
        let failed = agile_issue_result(entry(vec!["No".into()]));
        assert!(!failed.ok);
        assert_eq!(failed.errors, ["No"]);
    }

    #[tokio::test]
    async fn rank_issues_after_chains_after_the_last_issue_jira_placed() {
        let server = wiremock::MockServer::start().await;
        let mut entries: Vec<serde_json::Value> = (1..=50)
            .map(|n| serde_json::json!({"issueKey": format!("PROJ-{n}"), "status": 200}))
            .collect();
        entries[49] = serde_json::json!({"issueKey": "PROJ-50", "status": 503, "errors": ["busy"]});
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"rankAfterIssue": "PROJ-500"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(207)
                    .set_body_json(serde_json::json!({"entries": entries})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"rankAfterIssue": "PROJ-49"}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let all = keys(1..=60);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .rank_issues(&refs, &RankPosition::After("PROJ-500".into()))
            .await
            .unwrap();
        assert_eq!((results.succeeded, results.failed), (59, 1));
    }

    #[tokio::test]
    async fn rank_issues_after_keeps_the_anchor_while_no_issue_is_placed() {
        let server = wiremock::MockServer::start().await;
        let entries: Vec<serde_json::Value> = (1..=50)
            .map(|n| {
                serde_json::json!({"issueKey": format!("PROJ-{n}"), "status": 503, "errors": ["busy"]})
            })
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .respond_with(
                wiremock::ResponseTemplate::new(207)
                    .set_body_json(serde_json::json!({"entries": entries})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let all = keys(1..=60);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let results = client
            .rank_issues(&refs, &RankPosition::After("PROJ-500".into()))
            .await
            .unwrap();
        assert_eq!((results.succeeded, results.failed), (10, 50));
        let anchors: Vec<String> = received_bodies(&server)
            .await
            .iter()
            .map(|b| b["rankAfterIssue"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(anchors, ["PROJ-500", "PROJ-500"]);
    }

    #[test]
    fn partial_batch_summary_names_no_range_when_nothing_was_done() {
        let refused = |issue: &str| AgileIssueResult {
            issue: issue.to_string(),
            ok: false,
            errors: vec!["No".into()],
        };
        assert_eq!(
            partial_batch_summary(
                &[refused("PROJ-1"), refused("PROJ-2")],
                &["PROJ-1", "PROJ-2"],
                4,
                "ranked",
                "this request failed"
            ),
            "0 of 4 issues were already ranked before this request failed, and these were \
             not: PROJ-1, PROJ-2"
        );
        assert_eq!(
            partial_batch_summary(&[], &["PROJ-1"], 4, "ranked", "this request failed"),
            "0 of 4 issues were already ranked before this request failed"
        );
    }

    #[tokio::test]
    async fn a_failed_request_after_an_empty_partial_answer_keeps_the_context() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(207)
                    .set_body_json(serde_json::json!({"entries": []})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;

        let all = keys(1..=60);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let message = format!(
            "{:#}",
            client.add_issues_to_sprint(10, &refs).await.unwrap_err()
        );
        assert!(
            message.contains("0 of 60 issues were already added to sprint 10"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_failed_request_names_what_earlier_requests_did_not_do() {
        let server = wiremock::MockServer::start().await;
        let mut entries: Vec<serde_json::Value> = (1..=50)
            .map(|n| serde_json::json!({"issueKey": format!("PROJ-{n}"), "status": 200}))
            .collect();
        entries[2] = serde_json::json!({"issueKey": "PROJ-3", "status": 400, "errors": ["No"]});
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/7/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(207)
                    .set_body_json(serde_json::json!({"entries": entries})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/7/issue"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;

        let all = keys(1..=60);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let message = format!(
            "{:#}",
            client
                .move_issues_to_board_backlog(7, &refs, None)
                .await
                .unwrap_err()
        );
        assert!(
            message.contains(
                "49 of 60 issues were already moved to the board's backlog before this request \
                 failed: the first 50 given, PROJ-1 to PROJ-50, except PROJ-3"
            ),
            "{message}"
        );
    }

    #[tokio::test]
    async fn rank_issues_first_request_failure_is_jiras_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .rank_issues(&["PROJ-1"], &RankPosition::Before("PROJ-2".into()))
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("403"), "{message}");
        assert!(!message.contains("already"), "{message}");
    }

    #[tokio::test]
    async fn get_project_versions_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "id": "10000",
                        "name": "1.0.0",
                        "description": "First release",
                        "released": true,
                        "archived": false,
                        "releaseDate": "2026-04-01",
                        "startDate": "2026-03-01",
                    },
                    {
                        "id": "10001",
                        "name": "1.1.0",
                        "released": false,
                        "archived": false,
                    }
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .get_project_versions("PROJ", None, None)
            .await
            .unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.versions[0].id, "10000");
        assert_eq!(result.versions[0].name, "1.0.0");
        assert_eq!(result.versions[0].project_key, "PROJ");
        assert!(result.versions[0].released);
        assert_eq!(
            result.versions[0].release_date.as_deref(),
            Some("2026-04-01")
        );
        assert_eq!(result.versions[1].name, "1.1.0");
        assert!(!result.versions[1].released);
    }

    #[tokio::test]
    async fn get_project_versions_filters_released() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "1", "name": "1.0", "released": true, "archived": false},
                    {"id": "2", "name": "2.0", "released": false, "archived": false},
                    {"id": "3", "name": "0.9", "released": true, "archived": true},
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .get_project_versions("PROJ", Some(true), Some(false))
            .await
            .unwrap();

        assert_eq!(result.total, 1);
        assert_eq!(result.versions[0].name, "1.0");
    }

    #[tokio::test]
    async fn get_project_versions_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/NONE/versions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_project_versions("NONE", None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn create_project_version_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "10010",
                    "name": "1.2.0",
                    "description": "Bugfix release",
                    "released": false,
                    "archived": false,
                    "releaseDate": "2026-06-01",
                    "startDate": "2026-05-01",
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let version = client
            .create_project_version(
                "PROJ",
                "1.2.0",
                Some("Bugfix release"),
                Some("2026-06-01"),
                Some("2026-05-01"),
                false,
                false,
            )
            .await
            .unwrap();

        assert_eq!(version.id, "10010");
        assert_eq!(version.name, "1.2.0");
        assert_eq!(version.project_key, "PROJ");
        assert_eq!(version.description.as_deref(), Some("Bugfix release"));
        assert_eq!(version.release_date.as_deref(), Some("2026-06-01"));
    }

    #[tokio::test]
    async fn create_project_version_minimal() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"id": "10011", "name": "2.0.0", "released": false, "archived": false}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let version = client
            .create_project_version("PROJ", "2.0.0", None, None, None, false, false)
            .await
            .unwrap();

        assert_eq!(version.id, "10011");
        assert!(version.release_date.is_none());
    }

    #[tokio::test]
    async fn create_project_version_forbidden() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(
                wiremock::ResponseTemplate::new(403)
                    .set_body_string("You do not have permission to administer this project."),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_project_version("PROJ", "1.0", None, None, None, false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn create_project_version_invalid_date_short_circuits() {
        // Server should never be hit because validation fails client-side.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_project_version("PROJ", "1.0", None, Some("06-01-2026"), None, false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("release_date"));
        assert!(msg.contains("YYYY-MM-DD"));
    }

    #[tokio::test]
    async fn create_project_version_invalid_start_date_short_circuits() {
        // start_date validation runs after release_date; this test drives that
        // second branch by passing a valid release_date with a malformed
        // start_date.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_project_version(
                "PROJ",
                "1.0",
                None,
                Some("2026-06-01"),
                Some("not-a-date"),
                false,
                false,
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("start_date"));
        assert!(msg.contains("YYYY-MM-DD"));
    }

    #[test]
    fn validate_iso_date_accepts_valid() {
        assert!(validate_iso_date(Some("2026-05-10"), "release_date").is_ok());
        assert!(validate_iso_date(None, "release_date").is_ok());
    }

    #[test]
    fn validate_iso_date_rejects_bad_shape() {
        let err = validate_iso_date(Some("2026/05/10"), "release_date").unwrap_err();
        assert!(err.to_string().contains("release_date"));
    }

    #[test]
    fn validate_iso_date_rejects_impossible() {
        let err = validate_iso_date(Some("2026-13-40"), "start_date").unwrap_err();
        assert!(err.to_string().contains("start_date"));
    }

    /// Exercises the `?` Err propagation on the `get_json` call in
    /// `get_project_versions` by pointing the client at an unreachable port.
    #[tokio::test]
    async fn get_project_versions_transport_error() {
        // Port 1 is reserved for `tcpmux` and almost never has a listener,
        // so connection attempts fail before any response.
        let client = AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap();
        let err = client
            .get_project_versions("PROJ", None, None)
            .await
            .unwrap_err();
        // Transport failures bubble up via anyhow `Context` from `get_json`.
        assert!(err.to_string().contains("Failed to send GET request"));
    }

    /// Exercises the `?` Err propagation on the `.json().context(...)?`
    /// call in `get_project_versions` by returning a 200 with a body that
    /// can't be parsed as the expected JSON shape.
    #[tokio::test]
    async fn get_project_versions_invalid_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("not-json"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_project_versions("PROJ", None, None)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to parse project versions response"));
    }

    /// Exercises the `?` Err propagation on the `post_json` call in
    /// `create_project_version`.
    #[tokio::test]
    async fn create_project_version_transport_error() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap();
        let err = client
            .create_project_version("PROJ", "1.0", None, None, None, false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to send POST request"));
    }

    /// Exercises the `?` Err propagation on the `.json().context(...)?`
    /// call in `create_project_version`.
    #[tokio::test]
    async fn create_project_version_invalid_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_string("not-json"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_project_version("PROJ", "1.0", None, None, None, false, false)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Failed to parse version create response"));
    }

    #[tokio::test]
    async fn update_project_version_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000",
                    "name": "1.0",
                    "released": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .update_project_version(
                "10000",
                None,
                None,
                Some(true),
                Some("2026-04-16"),
                None,
                None,
            )
            .await;
        assert!(result.is_ok());
    }

    /// Covers the `start_date` (and `archived`) insert branches, which the
    /// release/rename paths never populate.
    #[tokio::test]
    async fn update_project_version_sends_start_date_and_archived() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "archived": true,
                "startDate": "2026-01-01"
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "1.0"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .update_project_version(
                "10000",
                None,
                None,
                None,
                None,
                Some(true),
                Some("2026-01-01"),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_project_version_invalid_date_short_circuits() {
        // Bad date must be rejected before any network call.
        let client = AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap();
        let err = client
            .update_project_version("10000", None, None, Some(true), Some("nope"), None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("release_date"));
    }

    /// A server whose version 10000 answers an edit sending `body` with
    /// `answer`.
    async fn server_editing_version(
        body: serde_json::Value,
        answer: wiremock::ResponseTemplate,
    ) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .and(wiremock::matchers::body_json(body))
            .respond_with(answer)
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    async fn edit_version(server: &wiremock::MockServer, edit: JiraVersionEdit<'_>) -> Result<()> {
        AtlassianClient::new(&server.uri(), "user@test.com", "token")
            .unwrap()
            .edit_project_version("10000", &edit)
            .await
    }

    fn version_answer(extra: serde_json::Value) -> wiremock::ResponseTemplate {
        let mut version = serde_json::json!({"id": "10000", "name": "1.0"});
        for (key, value) in extra.as_object().unwrap() {
            version[key] = value.clone();
        }
        wiremock::ResponseTemplate::new(200).set_body_json(version)
    }

    #[tokio::test]
    async fn edit_project_version_removes_a_date_by_sending_null() {
        // The date kept may still be in the answer.
        let server = server_editing_version(
            serde_json::json!({"releaseDate": null}),
            version_answer(serde_json::json!({"startDate": "2027-01-01"})),
        )
        .await;
        edit_version(
            &server,
            JiraVersionEdit {
                release_date: JiraVersionDateChange::Clear,
                ..JiraVersionEdit::default()
            },
        )
        .await
        .unwrap();

        // As may one that was just set.
        let server = server_editing_version(
            serde_json::json!({"startDate": null, "releaseDate": "2027-01-31", "name": "1.0"}),
            version_answer(serde_json::json!({"releaseDate": "2027-01-31"})),
        )
        .await;
        edit_version(
            &server,
            JiraVersionEdit {
                name: Some("1.0"),
                start_date: JiraVersionDateChange::Clear,
                release_date: JiraVersionDateChange::Set("2027-01-31"),
                ..JiraVersionEdit::default()
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn edit_project_version_fails_when_jira_keeps_a_removed_date() {
        let server = server_editing_version(
            serde_json::json!({"startDate": null, "releaseDate": null}),
            version_answer(serde_json::json!({
                "startDate": "2027-01-01", "releaseDate": "2027-01-31"
            })),
        )
        .await;
        let err = edit_version(
            &server,
            JiraVersionEdit {
                start_date: JiraVersionDateChange::Clear,
                release_date: JiraVersionDateChange::Clear,
                ..JiraVersionEdit::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira accepted the edit of version 10000 but did not remove the start date \
             2027-01-01 or the release date 2027-01-31"
        );
    }

    #[tokio::test]
    async fn edit_project_version_fails_when_the_removal_cannot_be_confirmed() {
        let server = server_editing_version(
            serde_json::json!({"startDate": null}),
            wiremock::ResponseTemplate::new(200).set_body_string("<html>"),
        )
        .await;
        let err = edit_version(
            &server,
            JiraVersionEdit {
                start_date: JiraVersionDateChange::Clear,
                ..JiraVersionEdit::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Jira accepted the edit of version 10000, but its answer"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn edit_project_version_refuses_an_empty_date_naming_the_removal() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap();
        let err = client
            .update_project_version("10000", None, None, None, Some(""), None, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "release_date must be YYYY-MM-DD, got \"\". To remove the date, pass \
             `--clear-release-date` (MCP: `clear_release_date: true`)."
        );
        let err = client
            .edit_project_version(
                "10000",
                &JiraVersionEdit {
                    start_date: JiraVersionDateChange::Set(""),
                    ..JiraVersionEdit::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("`--clear-start-date`"), "{err}");
    }

    #[tokio::test]
    async fn update_project_version_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/9999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .update_project_version("9999", Some("2.0"), None, None, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn delete_project_version_on_cloud_posts_remove_and_swap() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/removeAndSwap",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({})))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .delete_project_version("10000", None, None, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_project_version_on_cloud_sends_every_move_as_a_number() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/removeAndSwap",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "moveFixIssuesTo": 10001,
                "moveAffectedIssuesTo": 10002,
                "customFieldReplacementList": [
                    {"customFieldId": 10010, "moveTo": 10003},
                    {"customFieldId": 10011, "moveTo": 10004}
                ]
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let moves = [
            ("customfield_10010".to_string(), "10003".to_string()),
            ("10011".to_string(), " 10004 ".to_string()),
        ];
        client
            .delete_project_version("10000", Some("10001"), Some("10002"), &moves)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_project_version_on_cloud_refuses_a_target_that_is_not_an_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        type Case<'a> = (
            Option<&'a str>,
            Option<&'a str>,
            Vec<(String, String)>,
            &'a str,
        );
        let cases: [Case; 4] = [
            (Some("1.0"), None, vec![], "move fix versions to"),
            (None, Some("next"), vec![], "move affected versions to"),
            (
                None,
                None,
                vec![("customfield_10010".into(), "v2".into())],
                "move customfield_10010 to",
            ),
            (
                None,
                None,
                vec![("Sprint".into(), "10001".into())],
                "customfield_10010 or 10010; got \"Sprint\"",
            ),
        ];
        for (fix, affected, moves, expected) in cases {
            let message = client
                .delete_project_version("10000", fix, affected, &moves)
                .await
                .unwrap_err()
                .to_string();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[tokio::test]
    async fn delete_project_version_on_server_keeps_the_delete_with_query() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/2/version/10000"))
            .and(wiremock::matchers::query_param("moveFixIssuesTo", "10001"))
            .and(wiremock::matchers::query_param(
                "moveAffectedIssuesTo",
                "10002",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/2/version/10005"))
            .and(wiremock::matchers::query_param_is_missing(
                "moveFixIssuesTo",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = pat_client(&server.uri());
        client
            .delete_project_version("10000", Some("10001"), Some("10002"), &[])
            .await
            .unwrap();
        client
            .delete_project_version("10005", None, None, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_project_version_refuses_a_field_named_twice_and_a_bad_server_target() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let cloud = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let twice = [
            ("10010".to_string(), "10001".to_string()),
            ("customfield_10010".to_string(), "10002".to_string()),
        ];
        let err = cloud
            .delete_project_version("10000", None, None, &twice)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Custom field customfield_10010 is named more than once"
        );
        let err = pat_client(&server.uri())
            .delete_project_version("10000", Some("v1.2"), None, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("numeric version ID"), "{err}");
        assert!(cloud.check_version_delete(Some("10001"), None, &[]).is_ok());
    }

    #[tokio::test]
    async fn update_project_version_refuses_an_empty_name() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap();
        let err = client
            .update_project_version("10000", Some("  "), None, None, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "A version name cannot be empty");
    }

    #[tokio::test]
    async fn delete_project_version_on_server_refuses_custom_field_moves() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let message = pat_client(&server.uri())
            .delete_project_version(
                "10000",
                None,
                None,
                &[("customfield_10010".into(), "10001".into())],
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("needs Jira Cloud"), "{message}");
        assert!(message.contains("Nothing was deleted"), "{message}");
    }

    #[tokio::test]
    async fn delete_project_version_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/9999/removeAndSwap",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .delete_project_version("9999", None, None, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    fn version_counts_mocks(version_id: &str) -> Vec<wiremock::Mock> {
        let base = format!("/rest/api/3/version/{version_id}");
        vec![
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(base.clone()))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": version_id, "name": "1.0", "description": "First",
                        "projectId": 10001, "released": false, "archived": false,
                        "overdue": true, "releaseDate": "2027-01-31",
                        "startDate": "2027-01-01"
                    }),
                ))
                .expect(1),
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "{base}/relatedIssueCounts"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "issuesFixedCount": 7,
                        "issuesAffectedCount": 2,
                        "issueCountWithCustomFieldsShowingVersion": 1,
                        "customFieldUsage": [{
                            "customFieldId": 10010,
                            "fieldName": "Target release",
                            "issueCountWithVersionInCustomField": 1
                        }]
                    }),
                ))
                .expect(1),
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "{base}/unresolvedIssueCount"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"issuesCount": 7, "issuesUnresolvedCount": 3}),
                ))
                .expect(1),
        ]
    }

    #[tokio::test]
    async fn get_project_version_details_merges_the_version_and_its_counts() {
        let server = wiremock::MockServer::start().await;
        for mock in version_counts_mocks("10000") {
            mock.mount(&server).await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let details = client.get_project_version_details("10000").await.unwrap();
        assert_eq!(details.name, "1.0");
        assert_eq!(details.project_id, Some(10001));
        assert_eq!(details.overdue, Some(true));
        assert_eq!(details.release_date.as_deref(), Some("2027-01-31"));
        assert_eq!(
            details.issue_counts,
            JiraVersionIssueCounts {
                fixed: 7,
                affected: 2,
                in_custom_fields: 1,
                custom_fields: vec![JiraVersionCustomFieldCount {
                    field_id: "customfield_10010".to_string(),
                    field_name: "Target release".to_string(),
                    issues: 1,
                }],
                issues: 7,
                unresolved: 3,
            }
        );
    }

    #[tokio::test]
    async fn get_project_version_details_reports_a_missing_version() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("No version"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_project_version_details("9999")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        assert!(client.get_project_version_details("../x").await.is_err());
    }

    fn unresolved_count_mock(unresolved: u64) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/unresolvedIssueCount",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"issuesCount": 4, "issuesUnresolvedCount": unresolved}),
            ))
    }

    fn release_put_mock(times: u64) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"released": true, "releaseDate": "2027-02-01"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10000", "name": "1.0", "released": true}),
                ),
            )
            .expect(times)
    }

    #[tokio::test]
    async fn release_project_version_warns_about_unresolved_issues() {
        let server = wiremock::MockServer::start().await;
        unresolved_count_mock(3).mount(&server).await;
        release_put_mock(1).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let outcome = client
            .release_project_version("10000", Some("2027-02-01"), false, None)
            .await
            .unwrap();
        assert_eq!(outcome.unresolved_issues, Some(3));
        assert_eq!(
            outcome.warning.as_deref(),
            Some("Version 10000 still has 3 unresolved issues.")
        );
    }

    #[tokio::test]
    async fn release_project_version_names_one_unresolved_issue() {
        let server = wiremock::MockServer::start().await;
        unresolved_count_mock(1).mount(&server).await;
        release_put_mock(1).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let outcome = client
            .release_project_version("10000", Some("2027-02-01"), false, None)
            .await
            .unwrap();
        assert_eq!(
            outcome.warning.as_deref(),
            Some("Version 10000 still has 1 unresolved issue.")
        );
    }

    #[tokio::test]
    async fn release_project_version_with_every_issue_resolved_has_no_warning() {
        let server = wiremock::MockServer::start().await;
        unresolved_count_mock(0).mount(&server).await;
        release_put_mock(1).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let outcome = client
            .release_project_version("10000", Some("2027-02-01"), true, None)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            JiraVersionRelease {
                unresolved_issues: Some(0),
                ..JiraVersionRelease::default()
            }
        );
    }

    #[tokio::test]
    async fn release_project_version_requiring_resolution_refuses_and_changes_nothing() {
        let server = wiremock::MockServer::start().await;
        unresolved_count_mock(3).mount(&server).await;
        release_put_mock(0).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let message = client
            .release_project_version("10000", Some("2027-02-01"), true, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("Refusing to release version 10000: 3 of its 4 issues are unresolved"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn release_project_version_releases_with_a_warning_when_it_cannot_count() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;
        release_put_mock(1).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let outcome = client
            .release_project_version("10000", Some("2027-02-01"), false, None)
            .await
            .unwrap();
        assert_eq!(outcome.unresolved_issues, None);
        let warning = outcome.warning.unwrap();
        assert!(
            warning.starts_with("Could not count the unresolved issues of version 10000: "),
            "{warning}"
        );
        assert!(warning.contains("500"), "{warning}");
    }

    #[tokio::test]
    async fn release_project_version_requiring_resolution_refuses_when_it_cannot_count() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;
        release_put_mock(0).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let message = format!(
            "{:#}",
            client
                .release_project_version("10000", Some("2027-02-01"), true, None)
                .await
                .unwrap_err()
        );
        assert!(
            message.starts_with(
                "Could not count the unresolved issues of version 10000, so it was not released"
            ),
            "{message}"
        );
    }

    #[tokio::test]
    async fn release_project_version_checks_its_input_before_any_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let bad_date = client
            .release_project_version("10000", Some("1 Feb"), false, None)
            .await
            .unwrap_err();
        assert!(bad_date.to_string().contains("YYYY-MM-DD"), "{bad_date}");
        assert!(client
            .release_project_version("../10000", None, false, None)
            .await
            .is_err());
        // Cannot combine require_resolved and move_unfixed_issues_to.
        let conflict = client
            .release_project_version("10000", None, true, Some("10001"))
            .await
            .unwrap_err();
        assert!(conflict.to_string().contains("not both"), "{conflict}");
        // Non-numeric target ID and self-move are refused before any request.
        let bad_target = client
            .release_project_version("10000", None, false, Some("1.1"))
            .await
            .unwrap_err();
        assert!(
            bad_target.to_string().contains("numeric version ID"),
            "{bad_target}"
        );
        for same in ["10000", "010000"] {
            let self_move = client
                .release_project_version("10000", None, false, Some(same))
                .await
                .unwrap_err();
            assert!(
                self_move.to_string().contains("to itself"),
                "{same}: {self_move}"
            );
        }
    }

    #[tokio::test]
    async fn release_project_version_moves_unfixed_issues_using_target_self_link() {
        let server = wiremock::MockServer::start().await;
        let custom_self = format!("{}/custom/rest/api/3/version/10001", server.uri());
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10001"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10001",
                    "name": "1.1",
                    "self": custom_self,
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        unresolved_count_mock(3).mount(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "released": true,
                "releaseDate": "2027-02-01",
                "moveUnfixedIssuesTo": custom_self,
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let outcome = client
            .release_project_version("10000", Some("2027-02-01"), false, Some("10001"))
            .await
            .unwrap();
        assert_eq!(outcome.unresolved_issues, Some(0));
        assert_eq!(outcome.moved_unresolved_issues, Some(3));
        assert_eq!(outcome.moved_to.as_deref(), Some("10001"));
        assert_eq!(
            outcome.moved_to_name.as_deref(),
            Some("version 10001 (1.1)")
        );
        assert_eq!(outcome.warning, None);
    }

    #[tokio::test]
    async fn release_project_version_falls_back_to_version_url_and_warns_when_count_fails() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10001"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10001", "name": "1.1", "self": ""})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/unresolvedIssueCount",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("down"))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "released": true,
                "moveUnfixedIssuesTo": format!("{}/rest/api/3/version/10001", server.uri()),
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let outcome = client
            .release_project_version("10000", None, false, Some("10001"))
            .await
            .unwrap();
        assert_eq!(outcome.unresolved_issues, None);
        assert_eq!(outcome.moved_unresolved_issues, None);
        assert_eq!(outcome.moved_to.as_deref(), Some("10001"));
        assert!(outcome
            .warning
            .as_deref()
            .unwrap()
            .starts_with("Could not count the unresolved issues of version 10000:"));
    }

    #[tokio::test]
    async fn release_project_version_refuses_missing_move_target_before_put() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        release_put_mock(0).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = format!(
            "{:#}",
            client
                .release_project_version("10000", None, false, Some("99999"))
                .await
                .unwrap_err()
        );
        assert!(
            err.starts_with(
                "Version 99999 does not exist, or you cannot see it, so nothing was released"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn preview_release_project_version_reads_versions_and_sends_no_put() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "1.0"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10001"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10001", "name": "1.1"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        unresolved_count_mock(2).mount(&server).await;
        release_put_mock(0).mount(&server).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let preview = client
            .preview_release_project_version("10000", Some("2027-02-01"), false, Some("10001"))
            .await
            .unwrap();
        assert_eq!(preview.version, "version 10000 (1.0)");
        assert_eq!(preview.path, "/rest/api/3/version/10000");
        assert_eq!(preview.release.moved_unresolved_issues, Some(2));
        assert_eq!(
            preview.body,
            serde_json::json!({
                "released": true,
                "releaseDate": "2027-02-01",
                "moveUnfixedIssuesTo": format!("{}/rest/api/3/version/10001", server.uri()),
            })
        );

        // Missing source version fails the dry run.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let missing = client
            .preview_release_project_version("99999", None, false, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            missing.starts_with(
                "Version 99999 does not exist, or you cannot see it, so nothing was released"
            ),
            "{missing}"
        );
    }

    #[tokio::test]
    async fn merge_project_version_sends_bodyless_put_and_validates_ids() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/mergeto/10001",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .merge_project_version("10000", "10001")
            .await
            .unwrap();
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].body.is_empty());
        assert!(!reqs[0].headers.contains_key("content-type"));

        // Invalid target and self-merge short-circuit before HTTP.
        let bad_target = client
            .merge_project_version("10000", "1.1")
            .await
            .unwrap_err();
        assert!(
            bad_target.to_string().contains("numeric version ID"),
            "{bad_target}"
        );
        for same in ["10000", "010000"] {
            let self_merge = client
                .merge_project_version("10000", same)
                .await
                .unwrap_err();
            assert!(
                self_merge.to_string().contains("into itself"),
                "{same}: {self_merge}"
            );
        }

        // API error propagates.
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10002/mergeto/10003",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .expect(1)
            .mount(&server)
            .await;
        let err = client
            .merge_project_version("10002", "10003")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");

        // Reserved characters in version_id are percent-encoded in the path.
        assert_eq!(
            client.version_merge_url("10000?x=1#y", "10001").unwrap(),
            format!(
                "{}/rest/api/3/version/10000%3Fx%3D1%23y/mergeto/10001",
                server.uri()
            )
        );
    }

    #[tokio::test]
    async fn get_project_components_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/components",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "10000", "name": "Backend", "description": "Server side"},
                    {"id": "10001", "name": "Frontend"}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let components = client.get_project_components("PROJ").await.unwrap();
        assert_eq!(components.len(), 2);
        assert_eq!(components[0].name, "Backend");
        assert_eq!(components[0].description.as_deref(), Some("Server side"));
        assert!(components[1].description.is_none());
    }

    #[tokio::test]
    async fn create_component_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/component"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "project": "PROJ", "name": "Backend", "description": "Server side"
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Backend", "description": "Server side"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let component = client
            .create_component("PROJ", "Backend", Some("Server side"))
            .await
            .unwrap();
        assert_eq!(component.id, "10000");
        assert_eq!(component.name, "Backend");
    }

    #[tokio::test]
    async fn update_component_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/component/10000"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "name": "Backend Services"
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Backend Services"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .update_component("10000", Some("Backend Services"), None)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn delete_component_with_move_target() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/component/10000"))
            .and(wiremock::matchers::query_param("moveIssuesTo", "10001"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .delete_component("10000", Some("10001"))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn create_component_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/component"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_component("PROJ", "X", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn get_issue_links_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "fields": {
                        "issuelinks": [
                            {
                                "id": "100",
                                "type": {"name": "Blocks"},
                                "outwardIssue": {"key": "PROJ-2", "fields": {"summary": "Blocked issue"}}
                            },
                            {
                                "id": "101",
                                "type": {"name": "Relates"},
                                "inwardIssue": {"key": "PROJ-3", "fields": {"summary": "Related issue"}}
                            }
                        ]
                    }
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let links = client.get_issue_links("PROJ-1").await.unwrap();

        assert_eq!(links.len(), 2);
        assert_eq!(links[0].id, "100");
        assert_eq!(links[0].link_type, "Blocks");
        assert_eq!(links[0].direction, "outward");
        assert_eq!(links[0].linked_issue_key, "PROJ-2");
        assert_eq!(links[0].linked_issue_summary, "Blocked issue");
        assert_eq!(links[1].id, "101");
        assert_eq!(links[1].direction, "inward");
        assert_eq!(links[1].linked_issue_key, "PROJ-3");
    }

    #[tokio::test]
    async fn get_issue_links_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"issuelinks": []}})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let links = client.get_issue_links("PROJ-1").await.unwrap();
        assert!(links.is_empty());
    }

    #[tokio::test]
    async fn get_issue_links_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_issue_links("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_remote_issue_links_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "id": 10001,
                        "globalId": "system=https://example.atlassian.net/wiki&id=12345",
                        "relationship": "mentioned in",
                        "object": {
                            "url": "https://example.atlassian.net/wiki/spaces/X/pages/12345",
                            "title": "Design doc",
                            "summary": "Architecture overview",
                            "icon": {
                                "url16x16": "https://example.atlassian.net/icons/page.png",
                                "title": "Confluence Page"
                            }
                        }
                    },
                    {
                        "id": "10002",
                        "object": {
                            "url": "https://bitbucket.org/acme/repo/pull-requests/42"
                        }
                    }
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let links = client.get_remote_issue_links("PROJ-1").await.unwrap();

        assert_eq!(links.len(), 2);

        // First entry: full payload, numeric id normalized to string.
        assert_eq!(links[0].id, "10001");
        assert_eq!(
            links[0].global_id.as_deref(),
            Some("system=https://example.atlassian.net/wiki&id=12345")
        );
        assert_eq!(links[0].relationship.as_deref(), Some("mentioned in"));
        assert_eq!(
            links[0].object.url,
            "https://example.atlassian.net/wiki/spaces/X/pages/12345"
        );
        assert_eq!(links[0].object.title.as_deref(), Some("Design doc"));
        assert_eq!(
            links[0].object.summary.as_deref(),
            Some("Architecture overview")
        );
        let icon = links[0].object.icon.as_ref().expect("icon present");
        assert_eq!(
            icon.url.as_deref(),
            Some("https://example.atlassian.net/icons/page.png")
        );
        assert_eq!(icon.title.as_deref(), Some("Confluence Page"));

        // Second entry: minimal payload, string id, no optional fields.
        assert_eq!(links[1].id, "10002");
        assert!(links[1].global_id.is_none());
        assert!(links[1].relationship.is_none());
        assert_eq!(
            links[1].object.url,
            "https://bitbucket.org/acme/repo/pull-requests/42"
        );
        assert!(links[1].object.title.is_none());
        assert!(links[1].object.summary.is_none());
        assert!(links[1].object.icon.is_none());
    }

    #[tokio::test]
    async fn get_remote_issue_links_empty() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let links = client.get_remote_issue_links("PROJ-1").await.unwrap();
        assert!(links.is_empty());
    }

    #[tokio::test]
    async fn get_remote_issue_links_rejects_unexpected_id_type() {
        // Exercise the defensive `other =>` arm of the id-normalisation
        // match. JIRA's wire contract is number-or-string; anything else
        // should be surfaced as a clear error rather than silently
        // accepted.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "id": null,
                        "object": {"url": "https://example.com/x"}
                    }
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_remote_issue_links("PROJ-1").await.unwrap_err();
        assert!(err.to_string().contains("unexpected remote link id type"));
    }

    #[tokio::test]
    async fn get_remote_issue_links_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/remotelink",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_remote_issue_links("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn create_remote_issue_link_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": 10010,
                    "self": "https://example.atlassian.net/rest/api/3/issue/PROJ-1/remotelink/10010"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let id = client
            .create_remote_issue_link(
                "PROJ-1",
                "https://example.com/doc",
                "Design doc",
                Some("Architecture"),
                Some("relates to"),
                Some("sys=example/doc"),
            )
            .await
            .unwrap();
        // Numeric id is normalized to a string; 201 is a new link.
        assert_eq!(
            id,
            JiraRemoteLinkWrite {
                id: "10010".to_string(),
                updated: false
            }
        );
    }

    /// Jira answers `200 OK` when the global ID named an existing link, which
    /// it then replaced.
    #[tokio::test]
    async fn create_remote_issue_link_reports_an_update() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"globalId": "sys=example/doc"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 10010})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let link = client
            .create_remote_issue_link(
                "PROJ-1",
                "https://x",
                "t",
                None,
                None,
                Some("sys=example/doc"),
            )
            .await
            .unwrap();
        assert_eq!(link.id, "10010");
        assert!(link.updated);
    }

    #[tokio::test]
    async fn get_remote_issue_links_deserializes_application_metadata() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "id": 10020,
                        "globalId": "appId=abc-123&pageId=999",
                        "application": {
                            "type": "com.atlassian.confluence",
                            "name": "System Confluence"
                        },
                        "relationship": "Wiki Page",
                        "object": {
                            "url": "https://example.atlassian.net/wiki/spaces/ENG/pages/999/Spec",
                            "title": "Spec"
                        }
                    },
                    {
                        "id": 10021,
                        "application": {},
                        "object": {
                            "url": "https://example.com/plain",
                            "title": "Plain"
                        }
                    }
                ])),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let links = client.get_remote_issue_links("PROJ-1").await.unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(
            links[0].application,
            Some(JiraRemoteIssueLinkApplication {
                app_type: Some("com.atlassian.confluence".to_string()),
                name: Some("System Confluence".to_string()),
            })
        );
        // An empty `{}` application object collapses to `None`.
        assert_eq!(links[1].application, None);
    }

    #[tokio::test]
    async fn create_remote_issue_link_with_application_sends_application_object() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "globalId": "pageId=42",
                "relationship": "Wiki Page",
                "application": {
                    "type": "com.atlassian.confluence",
                    "name": "System Confluence"
                },
                "object": {
                    "url": "https://example.atlassian.net/wiki/spaces/ENG/pages/42/Spec",
                    "title": "Spec",
                    "summary": "Design notes"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 10030})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let app = JiraRemoteIssueLinkApplication {
            app_type: Some("com.atlassian.confluence".to_string()),
            name: Some("System Confluence".to_string()),
        };
        let link = client
            .create_remote_issue_link_with_application(
                "PROJ-1",
                "https://example.atlassian.net/wiki/spaces/ENG/pages/42/Spec",
                "Spec",
                Some("Design notes"),
                Some("Wiki Page"),
                Some("pageId=42"),
                Some(&app),
            )
            .await
            .unwrap();
        assert_eq!(
            link,
            JiraRemoteLinkWrite {
                id: "10030".to_string(),
                updated: false,
            }
        );
    }

    #[test]
    fn remote_issue_link_body_omits_empty_application() {
        let empty = JiraRemoteIssueLinkApplication {
            app_type: None,
            name: None,
        };
        let body = remote_issue_link_body(
            "https://example.com",
            "Title",
            None,
            None,
            None,
            Some(&empty),
        );
        assert!(body.get("application").is_none(), "{body}");
    }

    #[test]
    fn confluence_remote_link_global_id_formats_with_and_without_app_id() {
        assert_eq!(
            confluence_remote_link_global_id("12345", None),
            "pageId=12345"
        );
        assert_eq!(
            confluence_remote_link_global_id(" 12345 ", Some("")),
            "pageId=12345"
        );
        assert_eq!(
            confluence_remote_link_global_id("12345", Some("   ")),
            "pageId=12345"
        );
        assert_eq!(
            confluence_remote_link_global_id(" 12345 ", Some(" uuid-1 ")),
            "appId=uuid-1&pageId=12345"
        );
    }

    #[tokio::test]
    async fn resolve_confluence_page_link_refuses_pat_before_any_http_request() {
        let server = wiremock::MockServer::start().await;
        let client = crate::test_support::pat_client(&server.uri());
        let err = client
            .resolve_confluence_page_link("42")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Linking a Confluence page to a Jira issue"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_confluence_page_link_trims_and_rejects_blank_page_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/42"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "42",
                    "title": "Trimmed Spec",
                    "_links": { "webui": "/spaces/ENG/pages/42/Trimmed+Spec" }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let target = client.resolve_confluence_page_link(" 42 ").await.unwrap();
        assert_eq!(target.page_id, "42");

        let err = client
            .resolve_confluence_page_link("   ")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("page ID"), "{err}");
    }

    #[tokio::test]
    async fn resolve_confluence_page_link_handles_all_webui_shapes() {
        type WebuiCase = (Option<&'static str>, fn(&str) -> String);
        let cases: [WebuiCase; 6] = [
            (Some("/spaces/ENG/pages/42/Spec"), |base| {
                format!("{base}/wiki/spaces/ENG/pages/42/Spec")
            }),
            (Some("/wiki/spaces/ENG/pages/42/Spec"), |base| {
                format!("{base}/wiki/spaces/ENG/pages/42/Spec")
            }),
            (Some("spaces/ENG/pages/42/Spec"), |base| {
                format!("{base}/wiki/spaces/ENG/pages/42/Spec")
            }),
            (
                Some("https://other.atlassian.net/wiki/spaces/ENG/pages/42/Spec"),
                |_base| "https://other.atlassian.net/wiki/spaces/ENG/pages/42/Spec".to_string(),
            ),
            (None, |base| {
                format!("{base}/wiki/pages/viewpage.action?pageId=42")
            }),
            (Some(""), |base| {
                format!("{base}/wiki/pages/viewpage.action?pageId=42")
            }),
        ];

        for (webui, expected_url) in cases {
            let server = wiremock::MockServer::start().await;
            let links = webui.map(|w| serde_json::json!({"webui": w}));
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/42"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "42",
                        "title": "Architecture Spec",
                        "_links": links,
                    }),
                ))
                .mount(&server)
                .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let target = client.resolve_confluence_page_link("42").await.unwrap();
            assert_eq!(target.page_id, "42");
            assert_eq!(target.title, "Architecture Spec");
            assert_eq!(target.url, expected_url(&server.uri()));
        }
    }

    #[tokio::test]
    async fn link_confluence_page_sends_confluence_application_and_global_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "globalId": "appId=app-99&pageId=42",
                "relationship": "mentioned in",
                "application": {
                    "type": "com.atlassian.confluence",
                    "name": "Engineering Wiki"
                },
                "object": {
                    "url": "https://example.atlassian.net/wiki/spaces/ENG/pages/42/Spec",
                    "title": "Spec",
                    "summary": "Summary"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 10040})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let target = ConfluenceRemoteLinkTarget {
            page_id: "42".to_string(),
            url: "https://example.atlassian.net/wiki/spaces/ENG/pages/42/Spec".to_string(),
            title: "Spec".to_string(),
        };
        let write = client
            .link_confluence_page(
                "PROJ-1",
                &target,
                Some("Summary"),
                Some("mentioned in"),
                Some("app-99"),
                Some("Engineering Wiki"),
            )
            .await
            .unwrap();
        assert_eq!(
            write,
            JiraRemoteLinkWrite {
                id: "10040".to_string(),
                updated: false,
            }
        );
    }

    /// JIRA normally returns the new remote-link id as a number, but the
    /// normalization also accepts a string id verbatim.
    #[tokio::test]
    async fn create_remote_issue_link_accepts_string_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "10010"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let id = client
            .create_remote_issue_link("PROJ-1", "https://x", "t", None, None, None)
            .await
            .unwrap();
        assert_eq!(id.id, "10010");
    }

    /// An id that is neither a string nor a number is a hard error rather than
    /// a silently-wrong link id.
    #[tokio::test]
    async fn create_remote_issue_link_rejects_unexpected_id_type() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": true})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_remote_issue_link("PROJ-1", "https://x", "t", None, None, None)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("unexpected remote link id type in create response"));
    }

    #[tokio::test]
    async fn create_remote_issue_link_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_remote_issue_link("PROJ-1", "https://x", "t", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn delete_remote_issue_link_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .delete_remote_issue_link("PROJ-1", "10010")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn delete_remote_issue_link_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink/9999",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .delete_remote_issue_link("PROJ-1", "9999")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_link_types_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issueLinkType"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"issueLinkTypes": [{"id": "1", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"}, {"id": "2", "name": "Clones", "inward": "is cloned by", "outward": "clones"}]})))
            .expect(1).mount(&server).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let types = client.get_link_types().await.unwrap();
        assert_eq!(types.len(), 2);
        assert_eq!(types[0].name, "Blocks");
        assert_eq!(types[0].inward, "is blocked by");
    }

    #[tokio::test]
    async fn get_link_types_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issueLinkType"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_link_types().await.unwrap_err();
        assert!(err.to_string().contains("401"));
    }

    #[tokio::test]
    async fn create_issue_link_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .create_issue_link("Blocks", "PROJ-1", "PROJ-2")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn create_issue_link_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .create_issue_link("Invalid", "NOPE-1", "NOPE-2")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn remove_issue_link_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.remove_issue_link("12345").await.is_ok());
    }

    #[tokio::test]
    async fn remove_issue_link_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.remove_issue_link("99999").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn set_issue_parent_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"parent": {"key": "EPIC-1"}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client.set_issue_parent("PROJ-2", "EPIC-1").await.is_ok());
    }

    #[tokio::test]
    async fn set_issue_parent_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Not allowed"))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .set_issue_parent("PROJ-2", "NOPE-1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn remove_issue_parent_sends_a_null_parent() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"parent": null}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client.remove_issue_parent("PROJ-2").await.unwrap();
    }

    #[tokio::test]
    async fn remove_issue_parent_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-3"))
            .respond_with(
                wiremock::ResponseTemplate::new(400).set_body_string(
                    r#"{"errorMessages":["You can not remove a subtask's parent"]}"#,
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.remove_issue_parent("PROJ-3").await.unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
        // A key that is not one path segment is refused before any request.
        assert!(client.remove_issue_parent("PROJ/3").await.is_err());
    }

    #[tokio::test]
    async fn modify_issue_labels_sends_update_verb() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "update": {"labels": [{"add": "backend"}, {"add": "urgent"}, {"remove": "stale"}]}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .modify_issue_labels(
                "PROJ-1",
                &["backend".to_string(), "urgent".to_string()],
                &["stale".to_string()],
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn modify_issue_labels_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .modify_issue_labels("PROJ-1", &["x".to_string()], &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn get_bytes_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/file.bin"))
            .and(wiremock::matchers::header("Accept", "*/*"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"binary content"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let data = client
            .get_bytes(&format!("{}/file.bin", server.uri()))
            .await
            .unwrap();
        assert_eq!(&data[..], b"binary content");
    }

    #[tokio::test]
    async fn get_bytes_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/missing.bin"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_bytes(&format!("{}/missing.bin", server.uri()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_attachments_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "fields": {
                        "attachment": [
                            {"id": "1", "filename": "screenshot.png", "mimeType": "image/png", "size": 12345, "content": "https://org.atlassian.net/attachment/1"},
                            {"id": "2", "filename": "report.pdf", "mimeType": "application/pdf", "size": 99999, "content": "https://org.atlassian.net/attachment/2"}
                        ]
                    }
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let attachments = client.get_attachments("PROJ-1").await.unwrap();

        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].filename, "screenshot.png");
        assert_eq!(attachments[0].mime_type, "image/png");
        assert_eq!(attachments[0].size, 12345);
        assert_eq!(attachments[1].filename, "report.pdf");
    }

    #[tokio::test]
    async fn get_attachments_empty() {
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

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let attachments = client.get_attachments("PROJ-1").await.unwrap();
        assert!(attachments.is_empty());
    }

    #[tokio::test]
    async fn get_attachments_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_attachments("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Mounts the attachment-content route of attachment 10001 on `server`.
    async fn mount_attachment_content(
        server: &wiremock::MockServer,
        response: wiremock::ResponseTemplate,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/attachment/content/10001",
            ))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn get_attachment_media_ref_reads_the_redirect_without_following_it() {
        let server = wiremock::MockServer::start().await;
        let media = wiremock::MockServer::start().await;
        let location = format!(
            "{}/file/0f6c2a1e-1111-2222-3333-444455556666/binary?token=secret-token&client=c1&collection=&max-age=2592000",
            media.uri()
        );
        mount_attachment_content(
            &server,
            wiremock::ResponseTemplate::new(303).insert_header("location", location.as_str()),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let media_ref = client.get_attachment_media_ref("10001").await.unwrap();

        assert_eq!(media_ref.media_id, "0f6c2a1e-1111-2222-3333-444455556666");
        assert_eq!(media_ref.collection, "");
        assert!(
            media.received_requests().await.unwrap().is_empty(),
            "the media file was downloaded"
        );
    }

    #[tokio::test]
    async fn get_attachment_media_ref_refuses_content_served_directly() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_content(
            &server,
            wiremock::ResponseTemplate::new(200).set_body_string("bytes"),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_attachment_media_ref("10001").await.unwrap_err();
        assert!(err.to_string().contains("no media ID"), "{err:#}");
    }

    #[tokio::test]
    async fn get_attachment_media_ref_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_content(
            &server,
            wiremock::ResponseTemplate::new(404).set_body_string("Not Found"),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_attachment_media_ref("10001").await.unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    #[tokio::test]
    async fn get_attachment_media_ref_needs_a_location() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_content(&server, wiremock::ResponseTemplate::new(302)).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_attachment_media_ref("10001").await.unwrap_err();
        assert!(err.to_string().contains("without a `Location`"), "{err:#}");
    }

    #[tokio::test]
    async fn get_attachment_media_ref_never_shows_the_location() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_content(
            &server,
            wiremock::ResponseTemplate::new(302).insert_header(
                "location",
                "https://media.example/nofile?token=secret-token",
            ),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_attachment_media_ref("10001").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("attachment 10001"), "{message}");
        assert!(!message.contains("secret-token"), "{message}");
        assert!(!message.contains("media.example"), "{message}");
    }

    #[tokio::test]
    async fn get_attachment_media_ref_is_refused_on_server_dc_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = client.get_attachment_media_ref("10001").await.unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err:#}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_attachments_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/attachments",
            ))
            .and(wiremock::matchers::header("X-Atlassian-Token", "no-check"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "log.txt", "mimeType": "text/plain", "size": 5, "content": "https://org.atlassian.net/attachment/10001"},
                {"id": "10002", "filename": "shot.png", "mimeType": "image/png", "size": 4, "content": "https://org.atlassian.net/attachment/10002"}
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("log.txt");
        let b = dir.path().join("shot.png");
        std::fs::write(&a, b"hello").unwrap();
        std::fs::write(&b, b"\x89PNG").unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let created = client.upload_attachments("PROJ-1", &[a, b]).await.unwrap();

        assert_eq!(created.len(), 2);
        assert_eq!(created[0].id, "10001");
        assert_eq!(created[0].filename, "log.txt");
        assert_eq!(created[1].mime_type, "image/png");
    }

    #[tokio::test]
    async fn upload_attachments_refuses_a_directory_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let error = client
            .upload_attachments("PROJ-1", &[dir.path().to_path_buf()])
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Cannot upload {}: it is a directory", dir.path().display())
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A path whose metadata reads but which cannot be opened is named in the
    /// error, and nothing is sent. Unix only: a socket is such a path, for
    /// root too, and Windows has no socket files.
    #[cfg(unix)]
    #[tokio::test]
    async fn upload_attachments_names_a_file_it_cannot_open() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let error = client
            .upload_attachments("PROJ-1", std::slice::from_ref(&socket))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Failed to open {}", socket.display())
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_attachments_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/attachments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("log.txt");
        std::fs::write(&f, b"hello").unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.upload_attachments("PROJ-1", &[f]).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn upload_attachments_shows_a_windows_canonical_path_without_its_prefix() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let err = client
            .upload_attachments("PROJ-1", &[PathBuf::from(r"\\?\C:\no-such-dir\a.png")])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            r"Failed to read file metadata for C:\no-such-dir\a.png"
        );
    }

    #[tokio::test]
    async fn upload_attachments_rejects_path_without_filename() {
        // A path terminating in `..` has no `file_name()` component, yet its
        // metadata resolves — so it reaches the filename guard rather than
        // failing earlier.
        let dir = tempfile::tempdir().unwrap();
        let no_name = dir.path().join("..");
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let err = client
            .upload_attachments("PROJ-1", &[no_name])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no filename component"));
    }

    #[tokio::test]
    async fn delete_attachment_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/attachment/10042"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client.delete_attachment("10042").await.unwrap();
    }

    #[tokio::test]
    async fn delete_attachment_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/attachment/nope"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.delete_attachment("nope").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_changelog_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/changelog",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "values": [
                        {
                            "id": "100",
                            "author": {"displayName": "Alice"},
                            "created": "2026-04-01T10:00:00.000+0000",
                            "items": [
                                {"field": "status", "fromString": "Open", "toString": "In Progress"},
                                {"field": "assignee", "fromString": null, "toString": "Bob"}
                            ]
                        },
                        {
                            "id": "101",
                            "author": null,
                            "created": "2026-04-02T14:00:00.000+0000",
                            "items": [{"field": "priority", "fromString": "Medium", "toString": "High"}]
                        }
                    ],
                    "isLast": true
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let entries = client.get_changelog("PROJ-1", 50).await.unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "100");
        assert_eq!(entries[0].author, "Alice");
        assert_eq!(entries[0].items.len(), 2);
        assert_eq!(entries[0].items[0].field, "status");
        assert_eq!(entries[0].items[0].from_string.as_deref(), Some("Open"));
        assert_eq!(
            entries[0].items[0].to_string.as_deref(),
            Some("In Progress")
        );
        assert_eq!(entries[0].items[1].from_string, None);
        assert_eq!(entries[1].author, "");
    }

    #[test]
    fn a_changelog_author_has_a_user_name_only_without_an_account_id() {
        let entry = |author: serde_json::Value| {
            let response = serde_json::from_value(serde_json::json!({
                "id": "1", "author": author, "items": []
            }))
            .unwrap();
            serde_json::to_value(changelog_entry(response)).unwrap()
        };
        // Server and Data Center.
        let server_dc = entry(serde_json::json!({"name": "fred", "displayName": "Fred"}));
        assert_eq!(server_dc["author_name"], "fred");
        assert_eq!(server_dc["author_account_id"], serde_json::Value::Null);
        // Jira Cloud's output is as it was, whatever else the author holds.
        for author in [
            serde_json::json!({"accountId": "a1", "name": "fred", "displayName": "Fred"}),
            serde_json::json!({"accountId": "a1", "displayName": "Fred"}),
            serde_json::json!({"displayName": "Fred"}),
            serde_json::json!({"name": "", "displayName": "Fred"}),
            serde_json::Value::Null,
        ] {
            let got = entry(author.clone());
            assert!(got.get("author_name").is_none(), "{author}: {got}");
        }
    }

    #[tokio::test]
    async fn get_changelog_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/changelog",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let entries = client.get_changelog("PROJ-1", 50).await.unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn get_changelog_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/changelog",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_changelog("NOPE-1", 50).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_fields_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!([
                    {"id": "summary", "name": "Summary", "custom": false, "schema": {"type": "string"}},
                    {"id": "customfield_10001", "name": "Story Points", "custom": true, "schema": {"type": "number"},
                        "scope": {"type": "PROJECT", "project": {"id": "10000"}}},
                    {"id": "labels", "name": "Labels", "custom": false, "scope": {"type": "TEMPLATE"}},
                    {
                        "id": "customfield_10088",
                        "name": "Acceptance Criteria",
                        "custom": true,
                        "schema": {
                            "type": "string",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                        }
                    }
                ]),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let fields = client.get_fields().await.unwrap();

        assert_eq!(fields.len(), 4);
        assert_eq!(fields[0].id, "summary");
        assert_eq!(fields[0].name, "Summary");
        assert!(!fields[0].custom);
        assert_eq!(fields[0].schema_type.as_deref(), Some("string"));
        assert!(fields[0].schema_custom.is_none());
        assert_eq!(fields[1].id, "customfield_10001");
        assert!(fields[1].custom);
        assert_eq!(fields[1].schema_type.as_deref(), Some("number"));
        assert!(fields[1].schema_custom.is_none());
        assert!(fields[2].schema_type.is_none());
        assert!(fields[2].schema_custom.is_none());
        let projects: Vec<_> = fields.iter().map(|f| f.project_id.as_deref()).collect();
        assert_eq!(projects, [None, Some("10000"), None, None]);
        assert_eq!(fields[3].id, "customfield_10088");
        assert!(fields[3].custom);
        assert_eq!(fields[3].schema_type.as_deref(), Some("richtext"));
        assert_eq!(
            fields[3].schema_custom.as_deref(),
            Some("com.atlassian.jira.plugin.system.customfieldtypes:textarea")
        );
    }

    #[tokio::test]
    async fn get_fields_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_fields().await.unwrap_err();
        assert!(err.to_string().contains("401"));
    }

    #[tokio::test]
    async fn get_field_contexts_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"values": [{"id": "12345"}, {"id": "67890"}]}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let contexts = client
            .get_field_contexts("customfield_10001")
            .await
            .unwrap();

        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0], "12345");
    }

    #[tokio::test]
    async fn get_field_contexts_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/nonexistent/context",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_field_contexts("nonexistent").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_field_contexts_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_99999/context",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let contexts = client
            .get_field_contexts("customfield_99999")
            .await
            .unwrap();
        assert!(contexts.is_empty());
    }

    #[tokio::test]
    async fn get_field_options_auto_discovers_context() {
        let server = wiremock::MockServer::start().await;

        // Context discovery
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [{"id": "12345"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        // Options for discovered context
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context/12345/option",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [{"id": "1", "value": "High"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = client
            .get_field_options("customfield_10001", None)
            .await
            .unwrap();

        assert_eq!(options.len(), 1);
        assert_eq!(options[0].value, "High");
    }

    #[tokio::test]
    async fn get_field_options_with_several_contexts_asks_for_one() {
        // Issue #88: the first context was used without a word.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"isLast": true, "values": [
                    {"id": "1", "name": "Default"},
                    {"id": "2", "name": "Project X"}
                ]}),
            ))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_field_options("customfield_10001", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("has 2 contexts"), "{err}");
        assert!(err.contains("  2  Project X"), "{err}");
        assert!(err.contains("--context-id"), "{err}");
    }

    #[tokio::test]
    async fn get_field_options_reads_every_page() {
        use wiremock::matchers::{method, path, query_param};
        let server = wiremock::MockServer::start().await;
        let contexts = "/rest/api/3/field/customfield_10001/context";
        let options = format!("{contexts}/9/option");
        for (route, start, body) in [
            (
                contexts.to_string(),
                "0",
                serde_json::json!({"total": 1, "values": [{"id": "9"}]}),
            ),
            (
                options.clone(),
                "0",
                serde_json::json!({"isLast": false, "values": [{"id": "1", "value": "A"}]}),
            ),
            (
                options,
                "1",
                serde_json::json!({"isLast": true, "values": [{"id": "2", "value": "B"}]}),
            ),
        ] {
            wiremock::Mock::given(method("GET"))
                .and(path(route))
                .and(query_param("startAt", start))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = client
            .get_field_options("customfield_10001", None)
            .await
            .unwrap();
        let values: Vec<_> = options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, ["A", "B"]);
    }

    #[tokio::test]
    async fn get_field_options_marks_disabled_and_names_each_childs_parent() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context/12345/option",
            ))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [
                        {"id": "1", "value": "Australia", "disabled": false},
                        {"id": "2", "value": "France", "disabled": true},
                        {"id": "11", "value": "Sydney", "optionId": "1", "disabled": false},
                        {"id": "21", "value": "Lyon", "optionId": "2", "disabled": true},
                        {"id": "31", "value": "Orphan", "optionId": "99"},
                        {"id": "4", "value": "No flag"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = client
            .get_field_options("customfield_10001", Some("12345"))
            .await
            .unwrap();

        let shown: Vec<_> = options
            .iter()
            .map(|o| {
                (
                    o.id.as_str(),
                    o.disabled,
                    o.parent_id.as_deref(),
                    o.parent_value.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("1", false, None, None),
                ("2", true, None, None),
                ("11", false, Some("1"), Some("Australia")),
                ("21", true, Some("2"), Some("France")),
                // A parent missing from the listing keeps its ID only.
                ("31", false, Some("99"), None),
                ("4", false, None, None),
            ]
        );

        let json = serde_json::to_value(&options).unwrap();
        assert_eq!(
            json[0],
            serde_json::json!({"id": "1", "value": "Australia", "disabled": false})
        );
        assert_eq!(
            json[2],
            serde_json::json!({
                "id": "11", "value": "Sydney", "disabled": false,
                "parent_id": "1", "parent_value": "Australia"
            })
        );
    }

    #[tokio::test]
    async fn get_field_options_no_context_errors() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_99999/context",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_field_options("customfield_99999", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No contexts found"));
    }

    #[tokio::test]
    async fn get_field_options_with_explicit_context() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context/12345/option",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"values": [
                    {"id": "1", "value": "High"},
                    {"id": "2", "value": "Medium"},
                    {"id": "3", "value": "Low"}
                ]}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = client
            .get_field_options("customfield_10001", Some("12345"))
            .await
            .unwrap();

        assert_eq!(options.len(), 3);
        assert_eq!(options[0].id, "1");
        assert_eq!(options[0].value, "High");
    }

    #[tokio::test]
    async fn get_field_options_with_context() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context/12345/option",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"values": [{"id": "1", "value": "Option A"}]}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = client
            .get_field_options("customfield_10001", Some("12345"))
            .await
            .unwrap();

        assert_eq!(options.len(), 1);
        assert_eq!(options[0].value, "Option A");
    }

    #[tokio::test]
    async fn get_field_options_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/nonexistent/context/99999/option",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_field_options("nonexistent", Some("99999"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_projects_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .and(wiremock::matchers::query_param("expand", "lead"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [
                        {
                            "id": "10001",
                            "key": "PROJ",
                            "name": "My Project",
                            "projectTypeKey": "software",
                            "lead": {"displayName": "Alice"}
                        },
                        {
                            "id": "10002",
                            "key": "OPS",
                            "name": "Operations",
                            "projectTypeKey": "business",
                            "lead": null
                        }
                    ],
                    "total": 2, "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_projects(50).await.unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.projects.len(), 2);
        assert_eq!(result.projects[0].key, "PROJ");
        assert_eq!(result.projects[0].name, "My Project");
        assert_eq!(result.projects[0].project_type.as_deref(), Some("software"));
        assert_eq!(result.projects[0].lead.as_deref(), Some("Alice"));
        assert_eq!(result.projects[1].key, "OPS");
        assert!(result.projects[1].lead.is_none());
    }

    #[tokio::test]
    async fn get_projects_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_projects(50).await.unwrap();
        assert_eq!(result.total, 0);
        assert!(result.projects.is_empty());
    }

    #[tokio::test]
    async fn get_projects_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_projects(50).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn delete_issue_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.delete_issue("PROJ-42", false).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn delete_issue_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.delete_issue("NOPE-1", false).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn delete_issue_forbidden() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.delete_issue("PROJ-1", false).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn delete_issue_with_subtasks_sends_delete_subtasks() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::query_param("deleteSubtasks", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client.delete_issue("PROJ-1", true).await.unwrap();
    }

    #[tokio::test]
    async fn delete_issue_without_subtasks_sends_no_query() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client.delete_issue("PROJ-1", false).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].url.query(), None);
    }

    // ── get_issue_subtasks ────────────────────────────────────────

    #[tokio::test]
    async fn get_issue_subtasks_names_each_subtask() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::query_param(
                "fields",
                "summary,subtasks",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Parent",
                        "subtasks": [
                            {"id": "10002", "key": "PROJ-2",
                             "fields": {"summary": "First", "status": {"name": "To Do"}}},
                            {"id": "10003", "key": "PROJ-3", "fields": {"summary": null}},
                            {"id": "10004", "key": "PROJ-4"}
                        ]
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client.get_issue_subtasks("PROJ-1").await.unwrap();
        assert_eq!(issue.key, "PROJ-1");
        assert_eq!(issue.summary, "Parent");
        let keys: Vec<&str> = issue.subtasks.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, ["PROJ-2", "PROJ-3", "PROJ-4"]);
        assert_eq!(issue.subtask_list(), "PROJ-2 (First), PROJ-3 (), PROJ-4 ()");
        assert_eq!(issue.subtask_count(), "3 sub-tasks");
    }

    #[tokio::test]
    async fn get_issue_subtasks_without_subtasks_field() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {"summary": "Alone"}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = client.get_issue_subtasks("PROJ-1").await.unwrap();
        assert_eq!(issue.summary, "Alone");
        assert!(issue.subtasks.is_empty());
    }

    #[tokio::test]
    async fn get_issue_subtasks_propagates_errors() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_issue_subtasks("PROJ-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── get_watchers ──────────────────────────────────────────────

    #[tokio::test]
    async fn get_watchers_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": 2,
                    "watchers": [
                        {
                            "accountId": "abc123",
                            "displayName": "Alice",
                            "emailAddress": "alice@example.com"
                        },
                        {
                            "accountId": "def456",
                            "displayName": "Bob"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_watchers("PROJ-1").await.unwrap();

        assert_eq!(result.watch_count, 2);
        assert_eq!(result.watchers.len(), 2);
        assert_eq!(result.watchers[0].display_name, "Alice");
        assert_eq!(result.watchers[0].account_id, "abc123");
        assert_eq!(
            result.watchers[0].email_address.as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(result.watchers[1].display_name, "Bob");
        assert!(result.watchers[1].email_address.is_none());
    }

    #[tokio::test]
    async fn get_watchers_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": 0,
                    "watchers": []
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_watchers("PROJ-1").await.unwrap();

        assert_eq!(result.watch_count, 0);
        assert!(result.watchers.is_empty());
    }

    #[tokio::test]
    async fn get_watchers_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_watchers("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── add_watcher ───────────────────────────────────────────────

    #[tokio::test]
    async fn add_watcher_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!("abc123")))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.add_watcher("PROJ-1", "abc123").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn add_watcher_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.add_watcher("PROJ-1", "abc123").await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── add_watcher_if_absent / remove_watcher_if_present ─────────

    /// When Jira will not say whether an account exists (here a 403 from the
    /// user lookup), an account missing from a complete watcher list is
    /// reported as not watching rather than as unknown, and a failed add keeps
    /// Jira's error.
    #[tokio::test]
    async fn watcher_changes_without_an_account_answer() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watchCount": 0, "watchers": []})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "000000000000000000000abc",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .expect(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(!client
            .remove_watcher_if_present("PROJ-1", "000000000000000000000abc")
            .await
            .unwrap());
        let err = client
            .add_watcher_if_absent("PROJ-1", "000000000000000000000abc")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 404"), "{err}");
    }

    /// Answers `GET .../PROJ-1/watchers` once with `first` and then with
    /// `then`, each a `(visible account IDs, watchCount)` pair.
    async fn mount_watcher_reads(
        server: &wiremock::MockServer,
        first: (&[&str], u32),
        then: (&[&str], u32),
    ) {
        let body = |(ids, count): (&[&str], u32)| {
            let watchers: Vec<_> = ids
                .iter()
                .map(|id| serde_json::json!({"accountId": id, "displayName": id}))
                .collect();
            serde_json::json!({"watchCount": count, "watchers": watchers})
        };
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body(first)))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body(then)))
            .mount(server)
            .await;
    }

    /// When the caller cannot see every watcher, an add is sent and the
    /// watcher count read again: an account already watching out of sight
    /// leaves it unchanged, so the add is not reported as a change.
    #[tokio::test]
    async fn add_watcher_with_a_partial_list_compares_the_count() {
        for (after, changed) in [(3, false), (4, true)] {
            let server = wiremock::MockServer::start().await;
            mount_watcher_reads(&server, (&["me"], 3), (&["me"], after)).await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            assert_eq!(
                client
                    .add_watcher_if_absent("PROJ-1", "000000000000000000000abc")
                    .await
                    .unwrap(),
                changed
            );
        }
    }

    /// The same for a removal of an account the caller cannot see.
    #[tokio::test]
    async fn remove_watcher_with_a_partial_list_compares_the_count() {
        for (after, changed) in [(3, false), (2, true)] {
            let server = wiremock::MockServer::start().await;
            mount_watcher_reads(&server, (&["me"], 3), (&["me"], after)).await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::query_param(
                    "accountId",
                    "000000000000000000000abc",
                ))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            assert_eq!(
                client
                    .remove_watcher_if_present("PROJ-1", "000000000000000000000abc")
                    .await
                    .unwrap(),
                changed
            );
        }
    }

    /// A complete list without the account settles that nothing is to be
    /// removed, even when the account lookup itself fails.
    #[tokio::test]
    async fn remove_watcher_not_listed_ignores_a_failed_lookup() {
        let server = wiremock::MockServer::start().await;
        mount_watcher_reads(&server, (&[], 0), (&[], 0)).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(401)
                    .insert_header("X-Seraph-LoginReason", "AUTHENTICATED_FAILED"),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(!client
            .remove_watcher_if_present("PROJ-1", "000000000000000000000abc")
            .await
            .unwrap());
    }

    /// Jira may reject an account ID it does not know with 400; that is explained like
    /// a 404.
    #[tokio::test]
    async fn add_watcher_explains_a_400_for_an_unknown_account() {
        let server = wiremock::MockServer::start().await;
        mount_watcher_reads(&server, (&[], 0), (&[], 0)).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("{}"))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .add_watcher_if_absent("PROJ-1", "00000000000000000000dead")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Jira found no user with the account ID `00000000000000000000dead`"),
            "{err}"
        );
    }

    // ── remove_watcher ────────────────────────────────────────────

    #[tokio::test]
    async fn remove_watcher_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .and(wiremock::matchers::query_param("accountId", "abc123"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.remove_watcher("PROJ-1", "abc123").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn remove_watcher_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.remove_watcher("PROJ-1", "abc123").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── votes ──────────────────────────────────────────────────────

    const VOTES_PATH: &str = "/rest/api/3/issue/PROJ-1/votes";

    /// Answers `GET .../PROJ-1/votes` with `votes` and `hasVoted`.
    async fn mount_votes(server: &wiremock::MockServer, votes: u32, has_voted: bool) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "votes": votes,
                    "hasVoted": has_voted,
                    "voters": []
                })),
            )
            .mount(server)
            .await;
    }

    /// Answers `method` on the votes endpoint with `status` and `body`,
    /// `expected` times.
    async fn mount_vote_write(
        server: &wiremock::MockServer,
        method: &str,
        status: u16,
        body: &str,
        expected: u64,
    ) {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
            .expect(expected)
            .mount(server)
            .await;
    }

    fn vote_client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn get_votes_reads_count_flag_and_voters() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "self": "https://example.atlassian.net/rest/api/3/issue/PROJ-1/votes",
                    "votes": 3,
                    "hasVoted": true,
                    "voters": [
                        {"accountId": "abc", "displayName": "Alice", "active": true},
                        {"accountId": "no-name", "emailAddress": "nn@example.com"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let votes = vote_client(&server).get_votes("PROJ-1").await.unwrap();
        assert_eq!(votes.votes, 3);
        assert!(votes.has_voted);
        // A voter Jira sends without a display name is kept, so the list is
        // not mistaken for one Jira shortened.
        assert_eq!(votes.voters.len(), 2);
        assert_eq!(votes.voters[0].account_id, "abc");
        assert_eq!(votes.voters[0].display_name, "Alice");
        assert_eq!(votes.voters[1].account_id, "no-name");
        assert_eq!(votes.voters[1].display_name, "");
    }

    #[tokio::test]
    async fn get_votes_defaults_missing_fields() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let votes = vote_client(&server).get_votes("PROJ-1").await.unwrap();
        assert_eq!(votes.votes, 0);
        assert!(!votes.has_voted);
        assert!(votes.voters.is_empty());
    }

    /// A 404 names voting being turned off as a cause, and keeps Jira's own
    /// message.
    #[tokio::test]
    async fn get_votes_explains_a_404() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string(
                r#"{"errorMessages":["Issue does not exist or you do not have permission to see it."],"errors":{}}"#,
            ))
            .mount(&server)
            .await;

        let err = vote_client(&server).get_votes("PROJ-1").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("Jira could not read the votes on PROJ-1"),
            "{message}"
        );
        assert!(
            message.contains("Allow users to vote on issues"),
            "{message}"
        );
        assert!(message.contains("Issue does not exist"), "{message}");
    }

    /// Errors other than a 404 are not given the voting explanation.
    #[tokio::test]
    async fn get_votes_keeps_other_errors_unchanged() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let err = vote_client(&server).get_votes("PROJ-1").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("500"), "{message}");
        assert!(!message.contains("vote"), "{message}");
    }

    #[tokio::test]
    async fn get_votes_rejects_a_bad_key_before_sending() {
        let server = wiremock::MockServer::start().await;
        let err = vote_client(&server).get_votes("../x").await.unwrap_err();
        assert!(err.to_string().contains("issue key"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_votes_fails_on_a_body_that_is_not_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        let err = vote_client(&server).get_votes("PROJ-1").await.unwrap_err();
        assert!(
            err.to_string().contains("Failed to parse votes response"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn add_vote_posts_to_the_votes_endpoint() {
        let server = wiremock::MockServer::start().await;
        mount_vote_write(&server, "POST", 204, "", 1).await;
        vote_client(&server).add_vote("PROJ-1").await.unwrap();
    }

    #[tokio::test]
    async fn add_vote_explains_a_refusal() {
        let server = wiremock::MockServer::start().await;
        mount_vote_write(
            &server,
            "POST",
            404,
            r#"{"errorMessages":["You cannot vote or change your vote on resolved issues."],"errors":{}}"#,
            1,
        )
        .await;
        let err = vote_client(&server).add_vote("PROJ-1").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("Jira refused to add your vote on PROJ-1"),
            "{message}"
        );
        assert!(message.contains("resolved issues"), "{message}");
    }

    #[tokio::test]
    async fn remove_vote_deletes_on_the_votes_endpoint() {
        let server = wiremock::MockServer::start().await;
        mount_vote_write(&server, "DELETE", 204, "", 1).await;
        vote_client(&server).remove_vote("PROJ-1").await.unwrap();
    }

    #[tokio::test]
    async fn remove_vote_explains_a_refusal() {
        let server = wiremock::MockServer::start().await;
        mount_vote_write(&server, "DELETE", 404, "{}", 1).await;
        let err = vote_client(&server)
            .remove_vote("PROJ-1")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Jira refused to withdraw your vote on PROJ-1"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn add_vote_if_absent_votes_when_not_voted() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 0, false).await;
        mount_vote_write(&server, "POST", 204, "", 1).await;
        assert!(vote_client(&server)
            .add_vote_if_absent("PROJ-1")
            .await
            .unwrap());
    }

    /// Jira answers a repeated vote with success; nothing is sent.
    #[tokio::test]
    async fn add_vote_if_absent_sends_nothing_when_already_voted() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_vote_write(&server, "POST", 204, "", 0).await;
        assert!(!vote_client(&server)
            .add_vote_if_absent("PROJ-1")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn add_vote_if_absent_propagates_errors() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 0, false).await;
        mount_vote_write(&server, "POST", 404, "{}", 1).await;
        let err = vote_client(&server)
            .add_vote_if_absent("PROJ-1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Jira refused to add your vote"));

        let server = wiremock::MockServer::start().await;
        let err = vote_client(&server)
            .add_vote_if_absent("PROJ-1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Jira could not read the votes"));
    }

    #[tokio::test]
    async fn remove_vote_if_present_withdraws_a_vote() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 2, true).await;
        mount_vote_write(&server, "DELETE", 204, "", 1).await;
        assert!(vote_client(&server)
            .remove_vote_if_present("PROJ-1")
            .await
            .unwrap());
    }

    /// Jira answers the withdrawal of a vote that is not there with success;
    /// nothing is sent.
    #[tokio::test]
    async fn remove_vote_if_present_sends_nothing_without_a_vote() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 2, false).await;
        mount_vote_write(&server, "DELETE", 204, "", 0).await;
        assert!(!vote_client(&server)
            .remove_vote_if_present("PROJ-1")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn remove_vote_if_present_propagates_errors() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_vote_write(&server, "DELETE", 404, "{}", 1).await;
        let err = vote_client(&server)
            .remove_vote_if_present("PROJ-1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Jira refused to withdraw your vote"));

        let server = wiremock::MockServer::start().await;
        let err = vote_client(&server)
            .remove_vote_if_present("PROJ-1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Jira could not read the votes"));
    }

    #[tokio::test]
    async fn get_myself_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayName": "Alice Smith",
                    "emailAddress": "alice@example.com",
                    "accountId": "abc123"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let user = client.get_myself().await.unwrap();
        assert_eq!(user.display_name, "Alice Smith");
        assert_eq!(user.email_address.as_deref(), Some("alice@example.com"));
        assert_eq!(user.account_id, "abc123");
    }

    #[tokio::test]
    async fn get_myself_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_myself().await.unwrap_err();
        assert!(err.to_string().contains("401"));
    }

    // ── get_issue_id ──────────────────────────────────────────────

    #[tokio::test]
    async fn get_issue_id_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "12345", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let id = client.get_issue_id("PROJ-1").await.unwrap();
        assert_eq!(id, "12345");
    }

    #[tokio::test]
    async fn get_issue_id_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_issue_id("NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── get_dev_status_summary ────────────────────────────────────

    #[tokio::test]
    async fn get_dev_status_summary_success() {
        let server = wiremock::MockServer::start().await;

        // Mock issue ID resolution.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(&server)
            .await;

        // Mock summary endpoint.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "summary": {
                        "pullrequest": {
                            "overall": {"count": 2},
                            "byInstanceType": {"GitHub": {"count": 2, "name": "GitHub"}}
                        },
                        "branch": {
                            "overall": {"count": 1},
                            "byInstanceType": {"GitHub": {"count": 1, "name": "GitHub"}}
                        },
                        "repository": {
                            "overall": {"count": 1},
                            "byInstanceType": {}
                        }
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let summary = client.get_dev_status_summary("PROJ-1").await.unwrap();
        assert_eq!(summary.pullrequest.count, 2);
        assert_eq!(
            summary.pullrequest.providers,
            vec![JiraDevProvider {
                instance_type: "GitHub".to_string(),
                name: "GitHub".to_string(),
            }]
        );
        assert_eq!(summary.branch.count, 1);
        assert_eq!(summary.repository.count, 1);
        assert!(summary.repository.providers.is_empty());
    }

    #[tokio::test]
    async fn get_dev_status_summary_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client.get_dev_status_summary("PROJ-1").await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── get_dev_status ────────────────────────────────────────────

    /// Helper: mounts a mock for issue ID resolution returning id "10001".
    async fn mount_issue_id_mock(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(server)
            .await;
    }

    /// Helper: mounts a mock for the dev-status summary returning GitHub as the only provider.
    async fn mount_summary_mock(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "summary": {
                        "pullrequest": {
                            "overall": {"count": 1},
                            "byInstanceType": {"GitHub": {"count": 1, "name": "GitHub"}}
                        },
                        "branch": {
                            "overall": {"count": 0},
                            "byInstanceType": {}
                        },
                        "repository": {
                            "overall": {"count": 0},
                            "byInstanceType": {}
                        }
                    }
                })),
            )
            .mount(server)
            .await;
    }

    fn dev_status_detail_response() -> serde_json::Value {
        serde_json::json!({
            "detail": [{
                "pullRequests": [{
                    "id": "#42",
                    "name": "Fix login bug",
                    "status": "MERGED",
                    "url": "https://github.com/org/repo/pull/42",
                    "repositoryName": "org/repo",
                    "source": {"branch": "fix-login"},
                    "destination": {"branch": "main"},
                    "author": {"name": "Alice"},
                    "reviewers": [{"name": "Bob"}],
                    "commentCount": 3,
                    "lastUpdate": "2024-01-15T10:30:00.000+0000"
                }],
                "branches": [{
                    "name": "fix-login",
                    "url": "https://github.com/org/repo/tree/fix-login",
                    "repositoryName": "org/repo",
                    "createPullRequestUrl": "https://github.com/org/repo/compare/fix-login",
                    "lastCommit": {
                        "id": "abc123def456",
                        "displayId": "abc123d",
                        "message": "Fix the login",
                        "author": {"name": "Alice"},
                        "authorTimestamp": "2024-01-14T08:00:00.000+0000",
                        "url": "https://github.com/org/repo/commit/abc123d",
                        "fileCount": 2,
                        "merge": false
                    }
                }],
                "repositories": [{
                    "name": "org/repo",
                    "url": "https://github.com/org/repo",
                    "commits": [{
                        "id": "abc123def456",
                        "displayId": "abc123d",
                        "message": "Fix the login",
                        "author": {"name": "Alice"},
                        "authorTimestamp": "2024-01-14T08:00:00.000+0000",
                        "url": "https://github.com/org/repo/commit/abc123d",
                        "fileCount": 2,
                        "merge": false
                    }]
                }],
                "_instance": {"name": "GitHub", "type": "GitHub"}
            }]
        })
    }

    #[tokio::test]
    async fn get_dev_status_pullrequest_fields() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .and(wiremock::matchers::query_param("dataType", "pullrequest"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(dev_status_detail_response()),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", Some("pullrequest"), Some("GitHub"))
            .await
            .unwrap();

        assert_eq!(status.pull_requests.len(), 1);
        let pr = &status.pull_requests[0];
        assert_eq!(pr.id, "#42");
        assert_eq!(pr.status, "MERGED");
        assert_eq!(pr.author.as_deref(), Some("Alice"));
        assert_eq!(pr.reviewers, vec!["Bob"]);
        assert_eq!(pr.comment_count, Some(3));
        assert!(pr.last_update.is_some());
        assert_eq!(pr.source_branch, "fix-login");
        assert_eq!(pr.destination_branch, "main");
    }

    #[tokio::test]
    async fn get_dev_status_branch_fields() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .and(wiremock::matchers::query_param("dataType", "branch"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(dev_status_detail_response()),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", Some("branch"), Some("GitHub"))
            .await
            .unwrap();

        assert_eq!(status.branches.len(), 1);
        let branch = &status.branches[0];
        assert_eq!(branch.name, "fix-login");
        assert!(branch.create_pr_url.is_some());
        let commit = branch.last_commit.as_ref().unwrap();
        assert_eq!(commit.display_id, "abc123d");
        assert_eq!(commit.file_count, 2);
        assert!(!commit.merge);
    }

    #[tokio::test]
    async fn get_dev_status_repository_with_commits() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .and(wiremock::matchers::query_param("dataType", "repository"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(dev_status_detail_response()),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", Some("repository"), Some("GitHub"))
            .await
            .unwrap();

        assert_eq!(status.repositories.len(), 1);
        assert_eq!(status.repositories[0].commits.len(), 1);
        assert_eq!(status.repositories[0].commits[0].display_id, "abc123d");
        assert_eq!(
            status.repositories[0].commits[0].author.as_deref(),
            Some("Alice")
        );
    }

    #[tokio::test]
    async fn get_dev_status_auto_discovers_providers() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;
        mount_summary_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(dev_status_detail_response()),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", Some("pullrequest"), None)
            .await
            .unwrap();

        assert_eq!(status.pull_requests.len(), 1);
        assert_eq!(status.pull_requests[0].name, "Fix login bug");
    }

    /// Regression test for #924: a Bitbucket Server PR is keyed under `stash`
    /// in the summary's `byInstanceType` map (with the display name "Bitbucket
    /// Server"). Auto-discovery must query the detail endpoint with the *key*
    /// (`applicationType=stash`), not the display name, or the PR is missed and
    /// the result is empty.
    #[tokio::test]
    async fn get_dev_status_auto_discovers_bitbucket_server() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "summary": {
                        "pullrequest": {
                            "overall": {"count": 1},
                            "byInstanceType": {"stash": {"count": 1, "name": "Bitbucket Server"}}
                        },
                        "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                        "repository": {
                            "overall": {"count": 1},
                            "byInstanceType": {"stash": {"count": 1, "name": "Bitbucket Server"}}
                        }
                    }
                })),
            )
            .mount(&server)
            .await;

        // Only respond when the detail query carries `applicationType=stash`.
        // The buggy code queried `applicationType=Bitbucket Server`, which would
        // not match this mock and surface as an API error.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .and(wiremock::matchers::query_param("applicationType", "stash"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(dev_status_detail_response()),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", Some("pullrequest"), None)
            .await
            .unwrap();

        assert_eq!(status.pull_requests.len(), 1);
        assert_eq!(status.pull_requests[0].name, "Fix login bug");
    }

    /// The summary must keep *both* halves of a `byInstanceType` entry: the key
    /// (`stash`) as `instance_type` for the detail round-trip, and the value's
    /// `name` ("Bitbucket Server") for display. Earlier behaviour collapsed them
    /// onto one or the other.
    #[tokio::test]
    async fn get_dev_status_summary_keeps_key_and_name() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "summary": {
                        "pullrequest": {
                            "overall": {"count": 1},
                            "byInstanceType": {"stash": {"count": 1, "name": "Bitbucket Server"}}
                        },
                        "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                        "repository": {"overall": {"count": 0}, "byInstanceType": {}}
                    }
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let summary = client.get_dev_status_summary("PROJ-1").await.unwrap();

        assert_eq!(
            summary.pullrequest.providers,
            vec![JiraDevProvider {
                instance_type: "stash".to_string(),
                name: "Bitbucket Server".to_string(),
            }]
        );
    }

    #[tokio::test]
    async fn get_dev_status_empty_response() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"detail": []})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", None, Some("GitHub"))
            .await
            .unwrap();

        assert!(status.pull_requests.is_empty());
        assert!(status.branches.is_empty());
        assert!(status.repositories.is_empty());
    }

    #[tokio::test]
    async fn get_dev_status_detail_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("Server Error"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .get_dev_status("PROJ-1", Some("pullrequest"), Some("GitHub"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn get_dev_status_with_data_type_filter() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        // Only return branch data.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .and(wiremock::matchers::query_param("dataType", "branch"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "detail": [{
                        "pullRequests": [],
                        "branches": [{
                            "name": "feature-x",
                            "url": "https://github.com/org/repo/tree/feature-x",
                            "repositoryName": "org/repo"
                        }],
                        "repositories": []
                    }]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let status = client
            .get_dev_status("PROJ-1", Some("branch"), Some("GitHub"))
            .await
            .unwrap();

        assert!(status.pull_requests.is_empty());
        assert_eq!(status.branches.len(), 1);
        assert_eq!(status.branches[0].name, "feature-x");
        assert!(status.branches[0].last_commit.is_none());
        assert!(status.branches[0].create_pr_url.is_none());
        assert!(status.repositories.is_empty());
    }

    #[tokio::test]
    async fn get_dev_status_summary_empty() {
        let server = wiremock::MockServer::start().await;
        mount_issue_id_mock(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"summary": {}})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let summary = client.get_dev_status_summary("PROJ-1").await.unwrap();
        assert_eq!(summary.pullrequest.count, 0);
        assert_eq!(summary.branch.count, 0);
        assert_eq!(summary.repository.count, 0);
    }

    #[tokio::test]
    async fn convert_commit_maps_all_fields() {
        let internal = DevStatusCommit {
            id: "abc123".to_string(),
            display_id: "abc".to_string(),
            message: "Test commit".to_string(),
            author: Some(DevStatusAuthor {
                name: "Alice".to_string(),
            }),
            author_timestamp: Some("2024-01-01T00:00:00.000+0000".to_string()),
            url: "https://example.com/commit/abc".to_string(),
            file_count: 5,
            merge: true,
        };
        let public = AtlassianClient::convert_commit(internal);
        assert_eq!(public.id, "abc123");
        assert_eq!(public.display_id, "abc");
        assert_eq!(public.message, "Test commit");
        assert_eq!(public.author.as_deref(), Some("Alice"));
        assert!(public.timestamp.is_some());
        assert_eq!(public.file_count, 5);
        assert!(public.merge);
    }

    #[tokio::test]
    async fn convert_commit_no_author() {
        let internal = DevStatusCommit {
            id: "def456".to_string(),
            display_id: "def".to_string(),
            message: "Anonymous".to_string(),
            author: None,
            author_timestamp: None,
            url: "https://example.com/commit/def".to_string(),
            file_count: 0,
            merge: false,
        };
        let public = AtlassianClient::convert_commit(internal);
        assert!(public.author.is_none());
        assert!(public.timestamp.is_none());
    }

    // ── extract_worklog_comment ────────────────────────────────────

    #[test]
    fn extract_worklog_comment_none() {
        assert_eq!(AtlassianClient::extract_worklog_comment(None), Ok(None));
    }

    #[test]
    fn extract_worklog_comment_valid_adf() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{"type": "text", "text": "Fixed the login bug"}]
            }]
        });
        let result = AtlassianClient::extract_worklog_comment(Some(&adf));
        assert_eq!(result, Ok(Some("Fixed the login bug".to_string())));
    }

    #[test]
    fn extract_worklog_comment_empty_adf() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": []
        });
        let result = AtlassianClient::extract_worklog_comment(Some(&adf));
        assert_eq!(result, Ok(None));
    }

    /// A comment that is not ADF is reported as not empty, with the reason,
    /// instead of reading as no comment.
    #[test]
    fn extract_worklog_comment_invalid_json() {
        let invalid = serde_json::json!({"not": "adf"});
        let reason = AtlassianClient::extract_worklog_comment(Some(&invalid)).unwrap_err();
        assert_eq!(reason, "missing field `version`");
    }

    // ── worklog deserialization ────────────────────────────────────

    #[test]
    fn worklog_response_deserializes() {
        let json = r#"{
            "worklogs": [
                {
                    "id": "100",
                    "author": {"displayName": "Alice"},
                    "timeSpent": "2h",
                    "timeSpentSeconds": 7200,
                    "started": "2026-04-16T09:00:00.000+0000",
                    "comment": {
                        "version": 1,
                        "type": "doc",
                        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Debugging"}]}]
                    }
                },
                {
                    "id": "101",
                    "author": {"displayName": "Bob"},
                    "timeSpent": "1d",
                    "timeSpentSeconds": 28800,
                    "started": "2026-04-15T10:00:00.000+0000"
                }
            ],
            "total": 2
        }"#;
        let resp: JiraWorklogResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.total, 2);
        assert_eq!(resp.worklogs.len(), 2);
        assert_eq!(resp.worklogs[0].id, "100");
        assert_eq!(resp.worklogs[0].time_spent.as_deref(), Some("2h"));
        assert_eq!(resp.worklogs[0].time_spent_seconds, 7200);
        assert!(resp.worklogs[0].comment.is_some());
        assert!(resp.worklogs[1].comment.is_none());
    }

    #[test]
    fn worklog_response_empty() {
        let json = r#"{"worklogs": [], "total": 0}"#;
        let resp: JiraWorklogResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.total, 0);
        assert!(resp.worklogs.is_empty());
    }

    #[test]
    fn worklog_response_missing_optional_fields() {
        let json = r#"{
            "worklogs": [{
                "id": "200",
                "timeSpentSeconds": 3600
            }],
            "total": 1
        }"#;
        let resp: JiraWorklogResponse = serde_json::from_str(json).unwrap();
        assert!(resp.worklogs[0].author.is_none());
        assert!(resp.worklogs[0].time_spent.is_none());
        assert!(resp.worklogs[0].started.is_none());
    }

    // ── worklog wiremock tests ────────────────────────────────────

    #[tokio::test]
    async fn get_worklogs_success() {
        let server = wiremock::MockServer::start().await;

        let worklog_json = serde_json::json!({
            "worklogs": [
                {
                    "id": "100",
                    "author": {
                        "displayName": "Alice",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                    },
                    "timeSpent": "2h",
                    "timeSpentSeconds": 7200,
                    "started": "2026-04-16T09:00:00.000+0000",
                    "comment": {
                        "version": 1,
                        "type": "doc",
                        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Debugging login"}]}]
                    }
                },
                {
                    "id": "101",
                    "author": {"displayName": "Bob"},
                    "timeSpent": "1d",
                    "timeSpentSeconds": 28800,
                    "started": "2026-04-15T10:00:00.000+0000"
                }
            ],
            "total": 2
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(worklog_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_worklogs("PROJ-1", 50).await.unwrap();

        assert_eq!(result.total, 2);
        assert_eq!(result.worklogs.len(), 2);
        assert_eq!(result.worklogs[0].author, "Alice");
        // Issue #361: the author comes with their account ID, when Jira gives one.
        assert_eq!(
            result.worklogs[0].author_account_id.as_deref(),
            Some("123456:00000000-0000-0000-0000-00000000000a")
        );
        assert_eq!(result.worklogs[1].author_account_id, None);
        assert_eq!(result.worklogs[0].time_spent, "2h");
        assert_eq!(result.worklogs[0].time_spent_seconds, 7200);
        assert_eq!(
            result.worklogs[0].comment.as_deref(),
            Some("Debugging login")
        );
        assert_eq!(result.worklogs[1].author, "Bob");
        assert_eq!(result.worklogs[1].comment, None);
    }

    /// A comment that cannot be rendered as JFM is marked as such, not
    /// dropped: the worklog must not read as having no comment.
    #[tokio::test]
    async fn get_worklogs_marks_an_unrenderable_comment() {
        let server = wiremock::MockServer::start().await;

        let worklog_json = serde_json::json!({
            "worklogs": [
                {
                    "id": "100",
                    "comment": {
                        "version": 1,
                        "type": "doc",
                        "content": [{"content": [{"type": "text", "text": "lost"}]}]
                    }
                },
                {"id": "101"}
            ],
            "total": 2
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(worklog_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let (result, reported) =
            crate::atlassian::warnings::collect(client.get_worklogs("PROJ-1", 50)).await;
        let result = result.unwrap();

        assert_eq!(
            reported,
            [
                "worklog 100 on PROJ-1 has a comment that could not be rendered as JFM \
                 (missing field `type`); writing a comment to the worklog replaces it"
            ]
        );
        let unrendered = &result.worklogs[0];
        assert_eq!(unrendered.comment, None);
        assert_eq!(
            unrendered.comment_unrendered.as_deref(),
            Some(
                "the worklog has a comment that could not be rendered as JFM: missing field `type`"
            )
        );
        assert_eq!(result.worklogs[1].comment, None);
        assert_eq!(result.worklogs[1].comment_unrendered, None);
    }

    #[tokio::test]
    async fn get_worklogs_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"worklogs": [], "total": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_worklogs("PROJ-1", 50).await.unwrap();

        assert_eq!(result.total, 0);
        assert!(result.worklogs.is_empty());
    }

    #[tokio::test]
    async fn get_worklogs_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_worklogs("PROJ-1", 50).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn get_worklogs_in_window_sends_bounds_and_pages() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .and(wiremock::matchers::query_param(
                "startedAfter",
                "1700000000000",
            ))
            .and(wiremock::matchers::query_param(
                "startedBefore",
                "1700086400000",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 2,
                    "worklogs": [{
                        "id": "101",
                        "author": {"displayName": "Alice", "accountId": "0123456789abcdef01234567"},
                        "timeSpent": "1h",
                        "timeSpentSeconds": 3600,
                        "started": "2026-11-30T09:00:00.000+0000"
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::query_param("startAt", "1"))
            .and(wiremock::matchers::query_param(
                "startedAfter",
                "1700000000000",
            ))
            .and(wiremock::matchers::query_param(
                "startedBefore",
                "1700086400000",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 2,
                    "worklogs": [{
                        "id": "102",
                        "author": {"displayName": "Bob", "accountId": "fedcba9876543210fedcba98"},
                        "timeSpent": "30m",
                        "timeSpentSeconds": 1800,
                        "started": "2026-11-30T11:00:00.000+0000"
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let worklogs = client
            .get_worklogs_in_window("PROJ-1", Some(1_700_000_000_000), Some(1_700_086_400_000))
            .await
            .unwrap();
        assert_eq!(worklogs.len(), 2);
        assert_eq!(worklogs[0].id, "101");
        assert_eq!(worklogs[1].id, "102");
    }

    #[tokio::test]
    async fn get_worklogs_in_window_handles_missing_total_and_refuses_pat() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2/worklog"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "worklogs": [{
                        "id": "201",
                        "author": {"displayName": "Alice"},
                        "timeSpent": "15m",
                        "timeSpentSeconds": 900,
                        "started": "2026-11-30T10:00:00.000+0000"
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let worklogs = client
            .get_worklogs_in_window("PROJ-2", None, None)
            .await
            .unwrap();
        assert_eq!(worklogs.len(), 1);
        assert_eq!(worklogs[0].id, "201");

        let pat = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = pat
            .get_worklogs_in_window("PROJ-2", None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err}");
    }

    #[tokio::test]
    async fn add_worklog_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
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

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let created = client
            .add_worklog("PROJ-1", "2h", None, None, &WorklogWriteOptions::default())
            .await
            .unwrap();
        assert_eq!(created.id, "10010");
        assert_eq!(created.author, "Alice");
        assert_eq!(created.time_spent, "2h");
        assert_eq!(created.time_spent_seconds, 7200);
        assert_eq!(created.comment, None);
        assert_eq!(
            created.visibility,
            Some(JiraReportedVisibility {
                ty: "role".to_string(),
                value: Some("Administrators".to_string()),
                identifier: Some("Administrators".to_string()),
            })
        );
    }

    /// The worklog Jira returns from an update is parsed, its restriction
    /// included, so callers can check it.
    #[tokio::test]
    async fn update_worklog_returns_the_updated_worklog() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .respond_with(crate::test_support::worklog_reply(
                200,
                Some(serde_json::json!({"type": "group", "value": "team", "identifier": "0000"})),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let updated = client
            .update_worklog(
                "PROJ-1",
                "10010",
                Some("2h"),
                None,
                None,
                &WorklogWriteOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(updated.id, "10010");
        assert_eq!(
            updated.visibility.map(|v| v.to_string()).as_deref(),
            Some("group team")
        );
    }

    /// A success whose body is not a worklog is an error that says the write
    /// happened, so an add is not retried blind and logged twice.
    #[tokio::test]
    async fn worklog_writes_report_an_unreadable_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions::default();
        let err = client
            .add_worklog("PROJ-1", "2h", None, None, &options)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "The worklog may have been added to PROJ-1: Atlassian answered with success, but \
             the response could not be read. Before trying again, check with \
             `jira worklog list PROJ-1 --limit 0` (MCP: `jira_worklog_list` with `limit: 0`)",
            "{err:#}"
        );
        let err = client
            .update_worklog("PROJ-1", "10010", Some("2h"), None, None, &options)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira updated the worklog, but its response could not be read; check it with \
             `jira worklog list` (MCP: `jira_worklog_list`)",
            "{err:#}"
        );
    }

    /// A worklog comment in JFM, and the ADF it converts to.
    fn worklog_comment() -> (ValidatedAdfDocument, serde_json::Value) {
        let adf = crate::atlassian::adf_validated::body_to_validated_adf("Fixed `a_b` in *main*")
            .unwrap();
        let json = serde_json::json!({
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
        });
        (adf, json)
    }

    #[tokio::test]
    async fn add_worklog_with_all_fields() {
        let server = wiremock::MockServer::start().await;
        let (comment, comment_json) = worklog_comment();

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "2h 30m",
                "started": "2026-04-16T09:00:00.000+0000",
                "comment": comment_json
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .add_worklog(
                "PROJ-1",
                "2h 30m",
                Some("2026-04-16T09:00:00.000+0000"),
                Some(&comment),
                &WorklogWriteOptions::default(),
            )
            .await
            .unwrap();
    }

    /// Without a comment, the body carries no `comment` field.
    #[tokio::test]
    async fn add_worklog_without_comment_sends_none() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"timeSpent": "2h"}),
            ))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .add_worklog("PROJ-1", "2h", None, None, &WorklogWriteOptions::default())
            .await
            .unwrap();
    }

    /// Mounts `GET /myself` answering `status` with `body`, expected `calls`
    /// times.
    async fn mount_profile(
        server: &wiremock::MockServer,
        status: u16,
        body: serde_json::Value,
        calls: u64,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(body))
            .expect(calls)
            .mount(server)
            .await;
    }

    /// A start time with an offset is sent in Jira's form with the same
    /// offset, on an add and an update, without reading the profile.
    #[tokio::test]
    async fn worklog_writes_convert_a_started_offset_to_jiras_form() {
        let server = wiremock::MockServer::start().await;
        mount_profile(&server, 200, serde_json::json!({}), 0).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "2h",
                "started": "2026-11-29T09:00:00.000+1000"
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "started": "2026-11-29T09:00:00.000+0000"
            })))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions::default();
        client
            .add_worklog(
                "PROJ-1",
                "2h",
                Some("2026-11-29T09:00:00+10:00"),
                None,
                &options,
            )
            .await
            .unwrap();
        client
            .update_worklog(
                "PROJ-1",
                "10010",
                None,
                Some("2026-11-29T09:00:00Z"),
                None,
                &options,
            )
            .await
            .unwrap();
    }

    /// A start time without an offset is read in the profile's time zone,
    /// and a bare date is the start of that day there.
    #[tokio::test]
    async fn worklog_writes_read_a_started_without_offset_in_the_profile_zone() {
        let server = wiremock::MockServer::start().await;
        mount_profile(
            &server,
            200,
            serde_json::json!({"timeZone": " Australia/Sydney "}),
            2,
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "2h",
                "started": "2026-11-29T09:00:00.000+1100"
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "started": "2026-06-01T00:00:00.000+1000"
            })))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions::default();
        client
            .add_worklog("PROJ-1", "2h", Some("2026-11-29T09:00"), None, &options)
            .await
            .unwrap();
        client
            .update_worklog("PROJ-1", "10010", None, Some("2026-06-01"), None, &options)
            .await
            .unwrap();
    }

    /// A start time that cannot be converted sends no write: text that is
    /// not a date, a time the profile zone repeats, and an offset-less time
    /// when the profile names no zone, one not known here, or cannot be read.
    #[tokio::test]
    async fn worklog_writes_refuse_a_started_they_cannot_convert() {
        let cases: [(&str, u16, serde_json::Value, &str); 6] = [
            (
                "29/11/2026",
                200,
                serde_json::json!({}),
                "the worklog start time \"29/11/2026\" is not an ISO 8601 / RFC 3339 calendar date",
            ),
            (
                "2026-04-05T02:30",
                200,
                serde_json::json!({"timeZone": "Australia/Sydney"}),
                "2026-04-05T02:30:00 happens twice in your Jira profile's time zone \
                 (Australia/Sydney)",
            ),
            (
                "2026-11-29T09:00",
                200,
                serde_json::json!({"timeZone": null}),
                "the worklog start time \"2026-11-29T09:00\" has no UTC offset, so it is read \
                 in your Jira profile's time zone, and your profile names none; give an offset \
                 (e.g. 2026-11-29T09:00:00+10:00)",
            ),
            (
                "2026-11-29",
                200,
                serde_json::json!({"timeZone": " "}),
                "and your profile names none; give an offset",
            ),
            (
                "2026-11-29",
                200,
                serde_json::json!({"timeZone": "Mars/Olympus"}),
                "your Jira profile's time zone \"Mars/Olympus\" is not known here; give an \
                 offset",
            ),
            (
                "2026-11-29",
                401,
                serde_json::json!({}),
                "Failed to read your Jira profile's time zone: ",
            ),
        ];
        for (started, status, profile, expected) in cases {
            let server = wiremock::MockServer::start().await;
            // Text that is not a date fails before the profile is read.
            let reads = if started.contains('/') { 0 } else { 2 };
            mount_profile(&server, status, profile, reads).await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(crate::test_support::worklog_reply(201, None))
                .expect(0)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .respond_with(crate::test_support::worklog_reply(200, None))
                .expect(0)
                .mount(&server)
                .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let options = WorklogWriteOptions::default();
            let err = client
                .add_worklog("PROJ-1", "2h", Some(started), None, &options)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{started}: {err:#}");
            let err = client
                .update_worklog("PROJ-1", "10010", None, Some(started), None, &options)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{started}: {err:#}");
        }
    }

    #[tokio::test]
    async fn add_worklog_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client
            .add_worklog("PROJ-1", "2h", None, None, &WorklogWriteOptions::default())
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn update_worklog_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10010"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let (comment, _) = worklog_comment();
        let result = client
            .update_worklog(
                "PROJ-1",
                "10010",
                Some("3h"),
                Some("2026-04-16T09:00:00.000+0000"),
                Some(&comment),
                &WorklogWriteOptions::default(),
            )
            .await;
        assert!(result.is_ok());
    }

    /// An empty comment on a new worklog is left out rather than sent as an
    /// empty document.
    #[tokio::test]
    async fn add_worklog_leaves_out_an_empty_comment() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"timeSpent": "2h"}),
            ))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .add_worklog(
                "PROJ-1",
                "2h",
                None,
                Some(&ValidatedAdfDocument::empty()),
                &WorklogWriteOptions::default(),
            )
            .await
            .unwrap();
    }

    /// The update sends the comment's ADF, and only the fields given.
    #[tokio::test]
    async fn update_worklog_sends_comment_adf() {
        let server = wiremock::MockServer::start().await;
        let (comment, comment_json) = worklog_comment();

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"comment": comment_json}),
            ))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .update_worklog(
                "PROJ-1",
                "10010",
                None,
                None,
                Some(&comment),
                &WorklogWriteOptions::default(),
            )
            .await
            .unwrap();
    }

    /// An empty document is sent as is: Jira takes it as clearing the comment.
    #[tokio::test]
    async fn update_worklog_sends_empty_comment_to_clear_it() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "comment": {"version": 1, "type": "doc", "content": []}
            })))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        client
            .update_worklog(
                "PROJ-1",
                "10010",
                None,
                None,
                Some(&ValidatedAdfDocument::empty()),
                &WorklogWriteOptions::default(),
            )
            .await
            .unwrap();
    }

    /// The comment `get_worklogs` lists converts back to the ADF it was read
    /// from, so a list then edit leaves the comment unchanged.
    #[tokio::test]
    async fn listed_worklog_comment_round_trips_to_the_same_adf() {
        let server = wiremock::MockServer::start().await;
        let stored = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Fixed "},
                    {"type": "text", "text": "a_b", "marks": [{"type": "code"}]},
                    {"type": "text", "text": " in "},
                    {"type": "text", "text": "main", "marks": [{"type": "em"}]},
                    {"type": "text", "text": " "},
                    {"type": "text", "text": "link", "marks": [
                        {"type": "link", "attrs": {"href": "https://example.com"}}
                    ]},
                    {"type": "text", "text": "; literal *stars* and `ticks`"}
                ]
            }]
        });
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 1,
                    "worklogs": [{"id": "1", "comment": stored}]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let listed = client.get_worklogs("PROJ-1", 50).await.unwrap();
        let jfm = listed.worklogs[0].comment.clone().unwrap();
        assert_eq!(
            jfm,
            "Fixed `a_b` in *main* [link](https://example.com); literal \\*stars\\* and \\`ticks\\`"
        );
        let resent = crate::atlassian::adf_validated::body_to_validated_adf(&jfm).unwrap();
        assert_eq!(serde_json::to_value(&resent).unwrap(), stored);
    }

    #[tokio::test]
    async fn update_worklog_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/9999",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .update_worklog(
                "PROJ-1",
                "9999",
                Some("1h"),
                None,
                None,
                &WorklogWriteOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn delete_worklog_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        assert!(client
            .delete_worklog("PROJ-1", "10010", &WorklogWriteOptions::default())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn delete_worklog_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/9999",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = client
            .delete_worklog("PROJ-1", "9999", &WorklogWriteOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── worklog estimate, notification and visibility options ─────

    /// The raw query string of the one request the server received.
    async fn only_query(server: &wiremock::MockServer) -> Option<String> {
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        requests[0].url.query().map(String::from)
    }

    fn worklog_role(name: &str) -> JiraVisibilityChange {
        JiraVisibilityChange::Restrict(JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name(name.to_string()),
        })
    }

    /// An add sends the options as percent-encoded query parameters and the
    /// restriction in the body, a role by name as `value`.
    #[tokio::test]
    async fn add_worklog_sends_estimate_notify_and_visibility() {
        use crate::atlassian::jira_types::WorklogEstimate;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "1h",
                "visibility": {"type": "role", "value": "Developers"}
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::New("2d 4h".to_string())),
            notify_users: false,
            visibility: Some(worklog_role("Developers")),
        };
        client
            .add_worklog("PROJ-1", "1h", None, None, &options)
            .await
            .unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("notifyUsers=false&adjustEstimate=new&newEstimate=2d%204h")
        );
    }

    /// A manual adjustment on an add is `reduceBy`; a group ID goes out as
    /// `identifier`.
    #[tokio::test]
    async fn add_worklog_sends_a_manual_reduction_and_a_group_id() {
        use crate::atlassian::jira_types::WorklogEstimate;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "1h",
                "visibility": {"type": "group", "identifier": "0000-group-id"}
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Manual("30m".to_string())),
            visibility: Some(JiraVisibilityChange::Restrict(JiraVisibility {
                ty: JiraVisibilityType::Group,
                target: JiraVisibilityTarget::Id("0000-group-id".to_string()),
            })),
            ..WorklogWriteOptions::default()
        };
        client
            .add_worklog("PROJ-1", "1h", None, None, &options)
            .await
            .unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("adjustEstimate=manual&reduceBy=30m")
        );
    }

    /// With every option at Jira's default, no query string is sent.
    #[tokio::test]
    async fn worklog_writes_without_options_send_no_query() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(crate::test_support::worklog_reply(200, None))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions::default();
        client
            .add_worklog("PROJ-1", "1h", None, None, &options)
            .await
            .unwrap();
        client
            .update_worklog("PROJ-1", "10010", Some("2h"), None, None, &options)
            .await
            .unwrap();
        client
            .delete_worklog("PROJ-1", "10010", &options)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r.url.query().is_none()));
    }

    /// An update sends the estimate and notification as query parameters and
    /// the restriction in the body alongside the fields given.
    #[tokio::test]
    async fn update_worklog_sends_estimate_notify_and_visibility() {
        use crate::atlassian::jira_types::WorklogEstimate;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "3h",
                "visibility": {"type": "role", "value": "Developers"}
            })))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Leave),
            notify_users: false,
            visibility: Some(worklog_role("Developers")),
        };
        client
            .update_worklog("PROJ-1", "10010", Some("3h"), None, None, &options)
            .await
            .unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("notifyUsers=false&adjustEstimate=leave")
        );
    }

    /// Removing a worklog's restriction sends `"visibility": null`, alone or
    /// with the fields given.
    #[tokio::test]
    async fn update_worklog_sends_null_to_remove_the_restriction() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"visibility": null}),
            ))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            visibility: Some(JiraVisibilityChange::Remove),
            ..WorklogWriteOptions::default()
        };
        client
            .update_worklog("PROJ-1", "10010", None, None, None, &options)
            .await
            .unwrap();
        assert_eq!(only_query(&server).await, None);
    }

    /// A new worklog has no restriction to remove: refused before any
    /// request.
    #[tokio::test]
    async fn add_worklog_refuses_a_removal_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            visibility: Some(JiraVisibilityChange::Remove),
            ..WorklogWriteOptions::default()
        };
        let err = client
            .add_worklog("PROJ-1", "1h", None, None, &options)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "a new worklog has no restriction to remove"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// An update has no manual amount: refused before any request.
    #[tokio::test]
    async fn update_worklog_refuses_a_manual_adjustment_before_any_request() {
        use crate::atlassian::jira_types::WorklogEstimate;
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Manual("1h".to_string())),
            ..WorklogWriteOptions::default()
        };
        let err = client
            .update_worklog("PROJ-1", "10010", Some("3h"), None, None, &options)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("not available on a worklog update"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A manual adjustment on a delete is `increaseBy`.
    #[tokio::test]
    async fn delete_worklog_sends_a_manual_increase() {
        use crate::atlassian::jira_types::WorklogEstimate;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Manual("1h 30m".to_string())),
            notify_users: false,
            visibility: None,
        };
        client
            .delete_worklog("PROJ-1", "10010", &options)
            .await
            .unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("notifyUsers=false&adjustEstimate=manual&increaseBy=1h%2030m")
        );
    }

    /// A delete has no body, so a restriction is refused before any request.
    #[tokio::test]
    async fn delete_worklog_refuses_a_visibility_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let options = WorklogWriteOptions {
            visibility: Some(worklog_role("Developers")),
            ..WorklogWriteOptions::default()
        };
        let err = client
            .delete_worklog("PROJ-1", "10010", &options)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot be set when deleting"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A listed worklog carries Jira's `visibility` object; an unrestricted
    /// one has none.
    #[tokio::test]
    async fn get_worklogs_reads_the_visibility() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "worklogs": [
                        {
                            "id": "100",
                            "timeSpentSeconds": 60,
                            "visibility": {
                                "type": "role",
                                "value": "Developers",
                                "identifier": "Developers"
                            }
                        },
                        {"id": "101", "timeSpentSeconds": 60},
                        {"id": "102", "timeSpentSeconds": 60, "visibility": {"identifier": "0000"}}
                    ],
                    "total": 3
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_worklogs("PROJ-1", 50).await.unwrap();
        let visibility = result.worklogs[0].visibility.as_ref().unwrap();
        assert_eq!(visibility.to_string(), "role Developers");
        assert_eq!(
            serde_json::to_value(&result.worklogs[0]).unwrap()["visibility"],
            serde_json::json!({
                "type": "role", "value": "Developers", "identifier": "Developers"
            })
        );
        assert!(result.worklogs[1].visibility.is_none());
        assert!(serde_json::to_value(&result.worklogs[1])
            .unwrap()
            .get("visibility")
            .is_none());
        // A restriction without a `type` does not fail the listing.
        assert_eq!(
            result.worklogs[2]
                .visibility
                .as_ref()
                .unwrap()
                .identifier
                .as_deref(),
            Some("0000")
        );
    }

    #[tokio::test]
    async fn get_worklogs_respects_limit() {
        let server = wiremock::MockServer::start().await;

        let worklog_json = serde_json::json!({
            "worklogs": [
                {"id": "1", "author": {"displayName": "A"}, "timeSpent": "1h", "timeSpentSeconds": 3600, "started": "2026-04-16T09:00:00.000+0000"},
                {"id": "2", "author": {"displayName": "B"}, "timeSpent": "2h", "timeSpentSeconds": 7200, "started": "2026-04-16T10:00:00.000+0000"},
                {"id": "3", "author": {"displayName": "C"}, "timeSpent": "3h", "timeSpentSeconds": 10800, "started": "2026-04-16T11:00:00.000+0000"}
            ],
            "total": 3
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(worklog_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = client.get_worklogs("PROJ-1", 2).await.unwrap();

        assert_eq!(result.worklogs.len(), 2);
        assert_eq!(result.total, 3);
    }
}

/// The HTTP client every request goes through: timeouts as configured, and
/// redirects followed (as `reqwest` does, dropping the `Authorization` header
/// when one leaves the host) unless `follow_redirects` is false, for a caller
/// that follows them itself.
///
/// This is the one place an HTTP client is built, so that a test can pin that
/// no other is.
pub(crate) fn http_client(follow_redirects: bool) -> Result<Client> {
    let builder = Client::builder()
        .connect_timeout(connect_timeout())
        .read_timeout(read_timeout());
    let builder = if follow_redirects {
        builder
    } else {
        builder.redirect(reqwest::redirect::Policy::none())
    };
    builder.build().context("Failed to build HTTP client")
}

impl AtlassianClient {
    /// Creates a new Atlassian API client.
    ///
    /// Constructs the Basic Auth header from the email and API token.
    pub fn new(instance_url: &str, email: &str, api_token: &str) -> Result<Self> {
        Self::with_auth(
            instance_url,
            &AtlassianAuth::Basic {
                email: email.to_string(),
                api_token: api_token.into(),
            },
        )
    }

    /// Creates a client using Basic, Bearer or OAuth credentials.
    pub fn with_auth(instance_url: &str, auth: &AtlassianAuth) -> Result<Self> {
        auth.validate()?;
        let instance_url = instance_url.trim_end_matches('/').to_string();
        // An OAuth client follows redirects itself, to keep the token off any
        // host but the gateway.
        let client = http_client(!matches!(auth, AtlassianAuth::OAuth(_)))?;
        let unfollowed = http_client(false)?;
        let header = match auth {
            AtlassianAuth::Basic { email, api_token } => {
                let encoded = base64::engine::general_purpose::STANDARD
                    .encode(format!("{email}:{}", api_token.expose_secret()));
                format!("Basic {encoded}")
            }
            AtlassianAuth::Bearer { token } => format!("Bearer {}", token.expose_secret()),
            // Never sent: an OAuth token is attached per request.
            AtlassianAuth::OAuth(_) => String::new(),
        };
        let principal = match auth {
            AtlassianAuth::Basic { email, .. } => email.clone(),
            AtlassianAuth::Bearer { .. } => "pat".to_string(),
            AtlassianAuth::OAuth(_) => "oauth".to_string(),
        };
        let oauth = match auth {
            AtlassianAuth::OAuth(credentials) => {
                Some(Box::new(OAuthTransport::new(credentials, &instance_url)?))
            }
            AtlassianAuth::Basic { .. } | AtlassianAuth::Bearer { .. } => None,
        };
        let mut auth_header =
            HeaderValue::from_str(&header).context("Invalid Atlassian authorization header")?;
        auth_header.set_sensitive(true);
        Ok(Self {
            client,
            unfollowed,
            instance_url,
            auth_header,
            oauth,
            auth_mode: auth.mode().deployment(),
            suppress_edit_notifications: false,
            principal,
            cloud_id: tokio::sync::OnceCell::new(),
        })
    }

    /// Whether requests are signed with an OAuth login, and so go through the
    /// Atlassian API gateway.
    pub(crate) const fn uses_oauth(&self) -> bool {
        self.oauth.is_some()
    }

    /// The cloud ID of the site, which names it in an API that is not served
    /// at the site's own URL. It is read from the site's `/_edge/tenant_info`,
    /// which is public, so no credentials are sent, and then kept.
    ///
    /// Only for an API token: an OAuth login knows its cloud ID, and its
    /// requests are mapped to the gateway as they are sent.
    pub(crate) async fn site_cloud_id(&self) -> Result<&str> {
        self.cloud_id
            .get_or_try_init(|| self.read_cloud_id())
            .await
            .map(String::as_str)
    }

    /// Reads the cloud ID from the site.
    async fn read_cloud_id(&self) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct TenantInfo {
            #[serde(rename = "cloudId")]
            cloud_id: String,
        }

        let url = format!("{}/_edge/tenant_info", self.instance_url);
        let response = send_with_retry_rebuilt(
            || {
                let request = self.request_with(Method::GET, &url, None, Redirects::Follow);
                std::future::ready(Ok(request.header("Accept", "application/json")))
            },
            Self::log_capture(),
            |attempt| self.log_request("GET", &url, attempt),
        )
        .await
        .map_err(|error| transport_error(error, "GET"))?;
        let response = Self::ensure_success(response)
            .await
            .context("Failed to read the site's cloud ID")?;
        let info: TenantInfo =
            Self::parse_json(response, "Failed to parse the site's cloud ID").await?;
        // It becomes part of a URL the credentials are sent to.
        let plain = !info.cloud_id.is_empty()
            && info
                .cloud_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !plain {
            anyhow::bail!(
                "The site gave a cloud ID that is not valid (letters, digits and - only)"
            );
        }
        Ok(info.cloud_id)
    }

    /// The same client, whose edits of an issue
    /// ([`Self::update_issue_with_custom_fields`]) and of a comment
    /// ([`Self::update_comment`]) ask Jira not to email watchers about them
    /// (`notifyUsers=false`) when `notify_users` is `false`. No other request
    /// is affected.
    ///
    /// This is a request, not a guarantee. Atlassian documents that an issue
    /// edit is only silenced for a Jira or project administrator and that
    /// the flag is otherwise ignored, and users report Jira refusing such an
    /// edit with a 403 instead.
    #[must_use]
    pub fn with_edit_notifications(mut self, notify_users: bool) -> Self {
        self.suppress_edit_notifications = !notify_users;
        self
    }

    /// Whether [`Self::with_edit_notifications`] asked for none.
    pub(crate) const fn suppresses_edit_notifications(&self) -> bool {
        self.suppress_edit_notifications
    }

    /// `url`, an issue or comment to be edited, with the query that edit
    /// takes. `url` must have none of its own.
    fn edit_url(&self, url: String) -> String {
        if self.suppress_edit_notifications {
            format!("{url}?notifyUsers=false")
        } else {
            url
        }
    }

    /// Creates a client from stored credentials.
    pub fn from_credentials(creds: &crate::atlassian::auth::AtlassianCredentials) -> Result<Self> {
        Self::with_auth(&creds.instance_url, &creds.auth)
    }

    /// Returns the instance URL.
    #[must_use]
    pub fn instance_url(&self) -> &str {
        &self.instance_url
    }

    /// How the client authenticates, which also says the deployment: an API
    /// token is Jira Cloud, a personal access token Server or Data Center.
    pub(crate) const fn auth_mode(&self) -> AuthMode {
        self.auth_mode
    }

    /// What the retry loop must capture for the request log: the bodies only
    /// when the log is on and `JIRAIYA_LOG_BODIES` asks for them, since
    /// capturing a response body means reading it before returning it.
    fn log_capture() -> Capture {
        Capture {
            bodies: !request_log::disabled() && request_log::bodies_enabled(),
        }
    }

    /// Appends a best-effort HTTP record for one request attempt, tagged
    /// with [`request_service`].
    fn log_request(&self, method: &str, url: &str, attempt: &Attempt<'_>) {
        let service = request_service(url);
        let error = attempt.error.map(|error| error.to_string());
        request_log::record_http_with(
            service,
            method,
            url,
            attempt.started,
            attempt.status,
            error.as_deref(),
            self.log_extra(attempt),
        );
    }

    /// The principal, headers and bodies of `attempt` for its log record,
    /// which gates, redacts and bounds them.
    fn log_extra(&self, attempt: &Attempt<'_>) -> request_log::HttpExtra {
        let content_type = |headers: Option<&reqwest::header::HeaderMap>| {
            headers
                .and_then(|headers| headers.get(reqwest::header::CONTENT_TYPE))
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let request_type = content_type(attempt.request_headers);
        let response_type = content_type(attempt.response_headers);
        request_log::HttpExtra {
            auth_principal: Some(self.principal.clone()),
            request_headers: attempt
                .request_headers
                .map(request_log::header_fields)
                .unwrap_or_default(),
            response_headers: attempt
                .response_headers
                .map(request_log::header_fields)
                .unwrap_or_default(),
            request_body: attempt.request_body.map(|body| match body {
                SentBody::Bytes(bytes) => request_log::body_text(bytes, request_type.as_deref()),
                SentBody::Streamed => request_log::STREAMED_BODY.to_string(),
            }),
            response_body: attempt
                .response_body
                .map(|bytes| request_log::body_text(bytes, response_type.as_deref())),
            context: std::collections::BTreeMap::new(),
        }
    }

    /// The scopes an OAuth login records it was granted: none for any other
    /// credentials, or a login that records none.
    pub(crate) fn oauth_granted(&self) -> &[String] {
        self.oauth.as_deref().map_or(&[], OAuthTransport::granted)
    }

    /// A request for `url` carrying the Basic or Bearer credentials.
    fn request(&self, method: Method, url: &str, redirects: Redirects) -> RequestBuilder {
        self.request_with(method, url, Some(&self.auth_header), redirects)
    }

    /// A request for `url` carrying `authorization`, if any: the one place the
    /// HTTP client is used. With [`Redirects::Keep`] a redirect is returned
    /// as it is instead of followed.
    fn request_with(
        &self,
        method: Method,
        url: &str,
        authorization: Option<&HeaderValue>,
        redirects: Redirects,
    ) -> RequestBuilder {
        let http = match redirects {
            Redirects::Follow => &self.client,
            Redirects::Keep => &self.unfollowed,
        };
        let request = http.request(method, url);
        match authorization {
            Some(value) => request.header("Authorization", value),
            None => request,
        }
    }

    /// Sends the request `build` shapes from a request for `url`, through the
    /// retry loop and the request log, and returns the raw response.
    ///
    /// With an API token or a PAT that is all it does. An OAuth login maps the
    /// URL to the gateway, attaches its token and follows redirects itself
    /// ([`OAuthTransport::send`]). `label` names the request in a send
    /// failure ("GET", "multipart POST").
    ///
    /// `check` is asked just before the request is handed on to be sent, which
    /// with an OAuth login is once its token is had, and so after any wait for
    /// a refresh (rust-works/jiraiya#710). When it fails, the request is not
    /// sent and its error is returned.
    async fn send_via<C, B, Fut>(
        &self,
        method: Method,
        url: &str,
        label: &str,
        check: C,
        build: B,
    ) -> Result<reqwest::Response>
    where
        C: Fn() -> Result<()> + Send + Sync,
        B: Fn(RequestBuilder) -> Fut + Send + Sync,
        Fut: Future<Output = Result<RequestBuilder>> + Send,
    {
        self.send_via_with(method, url, label, Redirects::Follow, check, build)
            .await
    }

    /// [`Self::send_via`], following a redirect only when `redirects` says so.
    async fn send_via_with<C, B, Fut>(
        &self,
        method: Method,
        url: &str,
        label: &str,
        redirects: Redirects,
        check: C,
        build: B,
    ) -> Result<reqwest::Response>
    where
        C: Fn() -> Result<()> + Send + Sync,
        B: Fn(RequestBuilder) -> Fut + Send + Sync,
        Fut: Future<Output = Result<RequestBuilder>> + Send,
    {
        // Every operation a test sends must be in the OAuth scope table.
        #[cfg(test)]
        crate::atlassian::oauth::scopes::require_listed(method.as_str(), url);
        let build = &build;
        let check = &check;
        let method_ref = &method;
        let Some(oauth) = &self.oauth else {
            check()?;
            return send_with_retry_rebuilt(
                move || build(self.request(method_ref.clone(), url, redirects)),
                Self::log_capture(),
                |attempt| self.log_request(method_ref.as_str(), url, attempt),
            )
            .await
            .map_err(|error| transport_error(error, label));
        };
        // Boxed, so that the larger state of this path is not carried in the
        // future of every request.
        Box::pin(oauth.send(
            &method,
            url,
            redirects,
            |target, authorization| async move {
                let target = &target;
                let authorization = &authorization;
                check()?;
                send_with_retry_rebuilt(
                    move || {
                        build(self.request_with(
                            method_ref.clone(),
                            target.as_str(),
                            authorization.as_ref(),
                            redirects,
                        ))
                    },
                    Self::log_capture(),
                    |attempt| self.log_request(method_ref.as_str(), target.as_str(), attempt),
                )
                .await
                .map_err(|error| transport_error(error, label))
            },
        ))
        .await
    }

    /// [`Self::send_via`] for a request that is shaped synchronously.
    fn send_shaped<'a, B>(
        &'a self,
        method: Method,
        url: &'a str,
        label: &'a str,
        shape: B,
    ) -> impl Future<Output = Result<reqwest::Response>> + Send + 'a
    where
        B: Fn(RequestBuilder) -> RequestBuilder + Send + Sync + 'a,
    {
        self.send_shaped_checked(method, url, label, || Ok(()), shape)
    }

    /// [`Self::send_shaped`] for a request that `check` may still stop (see
    /// [`Self::send_via`]).
    fn send_shaped_checked<'a, C, B>(
        &'a self,
        method: Method,
        url: &'a str,
        label: &'a str,
        check: C,
        shape: B,
    ) -> impl Future<Output = Result<reqwest::Response>> + Send + 'a
    where
        C: Fn() -> Result<()> + Send + Sync + 'a,
        B: Fn(RequestBuilder) -> RequestBuilder + Send + Sync + 'a,
    {
        self.send_via(method, url, label, check, move |request| {
            std::future::ready(Ok(shape(request)))
        })
    }

    /// Sends an authenticated GET request and returns the raw response.
    ///
    /// Shared transport method used by both JIRA and Confluence API
    /// implementations.
    pub async fn get_json(&self, url: &str) -> Result<reqwest::Response> {
        self.send_shaped(Method::GET, url, "GET", |request| {
            request.header("Accept", "application/json")
        })
        .await
    }

    /// Sends an authenticated PUT request with no body (`Accept: application/json`)
    /// and returns the raw response.
    pub async fn put_empty(&self, url: &str) -> Result<reqwest::Response> {
        self.send_shaped(Method::PUT, url, "PUT", |request| {
            request.header("Accept", "application/json")
        })
        .await
    }

    /// Sends an authenticated PUT request with a JSON body and returns the raw response.
    ///
    /// Shared transport method used by both JIRA and Confluence API
    /// implementations.
    pub async fn put_json<T: serde::Serialize + Sync + ?Sized>(
        &self,
        url: &str,
        body: &T,
    ) -> Result<reqwest::Response> {
        self.send_shaped(Method::PUT, url, "PUT", |request| {
            request
                .header("Content-Type", "application/json")
                .json(body)
        })
        .await
    }

    /// Sends an authenticated POST request with a JSON body and returns the raw response.
    pub async fn post_json<T: serde::Serialize + Sync + ?Sized>(
        &self,
        url: &str,
        body: &T,
    ) -> Result<reqwest::Response> {
        self.post_json_checked(url, body, || Ok(())).await
    }

    /// [`Self::post_json`], unless `check` fails just before the request goes
    /// out (see [`Self::send_via`]).
    pub(crate) async fn post_json_checked<T, C>(
        &self,
        url: &str,
        body: &T,
        check: C,
    ) -> Result<reqwest::Response>
    where
        T: serde::Serialize + Sync + ?Sized,
        C: Fn() -> Result<()> + Send + Sync,
    {
        self.send_shaped_checked(Method::POST, url, "POST", check, |request| {
            request
                .header("Content-Type", "application/json")
                .json(body)
        })
        .await
    }

    /// Sends an authenticated GET request and returns raw bytes.
    pub async fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let response = self.get_json_raw_accept(url, "*/*").await?;

        let response = Self::ensure_success(response).await?;

        let bytes = response
            .bytes()
            .await
            .context("Failed to read response bytes")?;
        Ok(bytes.to_vec())
    }

    /// Sends an authenticated DELETE request and returns the raw response.
    pub async fn delete(&self, url: &str) -> Result<reqwest::Response> {
        self.delete_checked(url, || Ok(())).await
    }

    /// [`Self::delete`], unless `check` fails just before the request goes out
    /// (see [`Self::send_via`]).
    pub(crate) async fn delete_checked<C>(&self, url: &str, check: C) -> Result<reqwest::Response>
    where
        C: Fn() -> Result<()> + Send + Sync,
    {
        self.send_shaped_checked(Method::DELETE, url, "DELETE", check, |request| request)
            .await
    }

    /// Sends an authenticated PUT (with an empty JSON object) or DELETE
    /// carrying `X-Atlassian-Token: no-check`, the XSRF opt-out Atlassian's
    /// internal REST resources may ask for, and returns the raw response.
    pub(crate) async fn put_or_delete_no_check(
        &self,
        put: bool,
        url: &str,
    ) -> Result<reqwest::Response> {
        let (method, name) = if put {
            (Method::PUT, "PUT")
        } else {
            (Method::DELETE, "DELETE")
        };
        self.send_shaped(method, url, name, |request| {
            let request = request.header("X-Atlassian-Token", "no-check");
            if put {
                request.json(&serde_json::json!({}))
            } else {
                request
            }
        })
        .await
    }

    /// Sends an authenticated POST request with a multipart body and returns the raw response.
    ///
    /// A streamed multipart body cannot be replayed, so `build_form` is called
    /// for each attempt.
    pub async fn post_multipart<F, Fut>(
        &self,
        url: &str,
        build_form: F,
        extra_headers: &[(&str, &str)],
    ) -> Result<reqwest::Response>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Result<reqwest::multipart::Form>> + Send,
    {
        let build_form = &build_form;
        self.send_via(
            Method::POST,
            url,
            "multipart POST",
            || Ok(()),
            move |request| async move {
                let mut request = request.multipart(build_form().await?);
                for (name, value) in extra_headers {
                    request = request.header(*name, *value);
                }
                Ok(request)
            },
        )
        .await
    }

    /// Internal: GET with custom Accept header, retried like the others.
    async fn get_json_raw_accept(&self, url: &str, accept: &str) -> Result<reqwest::Response> {
        self.send_shaped(Method::GET, url, "GET", |request| {
            request.header("Accept", accept)
        })
        .await
    }

    /// Fails with [`AtlassianError::CredentialsRejected`] when Jira says it did
    /// not accept the credentials, whatever the status.
    fn ensure_credentials_accepted(response: &reqwest::Response) -> Result<()> {
        match rejected_login(response) {
            Some(reason) => Err(AtlassianError::CredentialsRejected {
                status: response.status().as_u16(),
                reason,
                oauth: response.extensions().get::<OAuthResponse>().is_some(),
            }
            .into()),
            None => Ok(()),
        }
    }

    /// Returns `response` unchanged if its status is a success, otherwise reads
    /// the body and fails with [`AtlassianError::ApiRequestFailed`]. A response
    /// to rejected credentials fails even when its status is a success.
    ///
    /// Centralises the "check status → read body → build error" block copied
    /// after nearly every request. Call sites that need bespoke diagnostics for
    /// specific status codes (e.g. `jira_write_error`, `confluence_write_error`)
    /// build their error directly instead of using this helper.
    pub(crate) async fn ensure_success(response: reqwest::Response) -> Result<reqwest::Response> {
        Self::ensure_credentials_accepted(&response)?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        Err(AtlassianError::ApiRequestFailed { status, body }.into())
    }

    /// Deserialises `response`'s JSON body into `T`, attaching `context` on
    /// failure.
    ///
    /// Pairs with [`Self::ensure_success`]; the common
    /// `Self::parse_json(Self::ensure_success(resp).await?, "…").await?`
    /// spelling replaces the hand-copied status-check + `json().context(…)`
    /// block.
    pub(crate) async fn parse_json<T: serde::de::DeserializeOwned>(
        response: reqwest::Response,
        context: &'static str,
    ) -> Result<T> {
        response.json().await.context(context)
    }

    /// Sends `create` as a `POST` of `body`. A failure that may have left it
    /// made says so ([`Create::send_failed`]).
    pub(crate) async fn post_create<T: serde::Serialize + Sync + ?Sized>(
        &self,
        url: &str,
        body: &T,
        create: &Create,
    ) -> Result<reqwest::Response> {
        self.post_json(url, body)
            .await
            .map_err(|error| create.send_failed(error))
    }

    /// [`Self::ensure_success`] of what answered `create`. A server error
    /// that may have left it made says so ([`Create::answered`]).
    pub(crate) async fn ensure_created(
        response: reqwest::Response,
        create: &Create,
    ) -> Result<reqwest::Response> {
        let status = response.status().as_u16();
        Self::ensure_success(response)
            .await
            .map_err(|error| create.answered(status, error))
    }

    /// [`Self::parse_json`] of what answered `create`, once its status is
    /// known to be a success: a response that cannot be read says the create
    /// may have been made ([`Create::response_unread`]).
    pub(crate) async fn parse_created<T: serde::de::DeserializeOwned>(
        response: reqwest::Response,
        context: &'static str,
        create: &Create,
    ) -> Result<T> {
        Self::parse_json(response, context)
            .await
            .map_err(|error| create.response_unread(error))
    }

    /// The URL [`Self::update_issue_with_custom_fields`] sends to.
    pub(crate) fn issue_edit_url(&self, key: &str) -> Result<String> {
        Ok(self.edit_url(self.issue_url(key)?))
    }

    /// `{instance}/rest/api/{3,2}/issue/{key}` (see [`Self::jira_api_url`]),
    /// with the key encoded as one path segment.
    fn issue_url(&self, key: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!("issue/{}", path_segment("issue key", key)?)))
    }

    /// Fetches a JIRA issue by key with only the standard fields.
    ///
    /// Thin shim over [`Self::get_issue_with_fields`] with
    /// [`FieldSelection::Standard`]. Preserved for callers that do not need
    /// custom field data.
    pub async fn get_issue(&self, key: &str) -> Result<JiraIssue> {
        self.get_issue_with_fields(key, FieldSelection::Standard)
            .await
    }

    /// Fetches a JIRA issue by key with the given field selection.
    ///
    /// Always requests `expand=names,schema` so human-readable field names
    /// and type metadata are available for rendering custom fields. When
    /// `selection` is [`FieldSelection::Standard`], `custom_fields` on the
    /// returned issue will be empty.
    pub async fn get_issue_with_fields(
        &self,
        key: &str,
        selection: FieldSelection,
    ) -> Result<JiraIssue> {
        self.require_jira_cloud("Reading a Jira issue", ServerDcGap::RichText)?;
        let (fields, keeps_reporter) = self.issue_read_fields(&selection).await?;
        let fields_param = fields.join(",");

        let base = self.issue_url(key)?;
        let url = reqwest::Url::parse_with_params(
            &base,
            &[
                ("fields", fields_param.as_str()),
                ("expand", "names,schema"),
            ],
        )
        .context("Failed to build JIRA issue URL")?;

        let response = self
            .get_json(url.as_str())
            .await
            .context("Failed to send request to JIRA API")?;

        let envelope: JiraIssueEnvelope = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue response",
        )
        .await?;

        let mut issue = envelope.into_issue(&selection);
        if !keeps_reporter {
            issue.custom_fields.retain(|field| field.id != "reporter");
        }
        Ok(issue)
    }

    /// The fields an issue read asks for under `selection`: the standard
    /// fields, plus the selection's fields as IDs, or `*all`. Also whether
    /// the reporter stays among the custom fields: it is always asked for, to
    /// fill `reporter`, but kept as a custom field only when the selection
    /// names it.
    pub(crate) async fn issue_read_fields(
        &self,
        selection: &FieldSelection,
    ) -> Result<(Vec<String>, bool)> {
        const STANDARD_FIELDS: [&str; 9] = [
            "summary",
            "description",
            "status",
            "issuetype",
            "assignee",
            "reporter",
            "priority",
            "labels",
            "parent",
        ];
        let standard = || STANDARD_FIELDS.iter().map(|f| (*f).to_string());
        Ok(match selection {
            FieldSelection::Standard => (standard().collect(), true),
            FieldSelection::Named(names) => {
                let ids = self.resolve_field_ids(names).await?;
                let keeps_reporter = ids.iter().any(|id| id == "reporter");
                (standard().chain(ids).collect(), keeps_reporter)
            }
            FieldSelection::All => (vec!["*all".to_string()], true),
        })
    }

    /// Translates the entries of a field selection to field IDs.
    ///
    /// The issue endpoint takes IDs only and answers an unknown entry with no
    /// field at all, so display names are looked up in the field list and
    /// anything that matches neither is an error. `*all`-style wildcards and
    /// `-field` exclusions pass through. The list is not fetched when every
    /// entry is already a `customfield_<digits>` ID.
    pub async fn resolve_field_ids(&self, entries: &[String]) -> Result<Vec<String>> {
        let entries: Vec<&str> = entries
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .collect();
        let is_literal = |entry: &str| {
            entry.starts_with(['*', '-'])
                || entry.strip_prefix("customfield_").is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                })
        };
        if entries.iter().all(|e| is_literal(e)) {
            return Ok(entries.into_iter().map(str::to_string).collect());
        }

        let fields = self
            .get_fields()
            .await
            .context("Failed to look up field names")?;
        entries
            .into_iter()
            .map(|entry| {
                if is_literal(entry) {
                    Ok(entry.to_string())
                } else {
                    match_field_id(&fields, entry)
                }
            })
            .collect()
    }

    /// Fetches specific raw field values of a JIRA issue by field IDs, along
    /// with the issue's canonical key.
    ///
    /// `GET /rest/api/3/issue/{key}?fields={ids}`.
    pub async fn get_issue_raw_fields(
        &self,
        key: &str,
        field_ids: &[&str],
    ) -> Result<(
        String,
        std::collections::BTreeMap<String, serde_json::Value>,
    )> {
        self.require_jira_cloud("Reading a Jira issue", ServerDcGap::RichText)?;
        let fields_param = field_ids.join(",");
        let base = self.issue_url(key)?;
        let url = reqwest::Url::parse_with_params(&base, &[("fields", fields_param.as_str())])
            .context("Failed to build JIRA issue URL")?;
        let response = self
            .get_json(url.as_str())
            .await
            .context("Failed to send request to JIRA API")?;
        let envelope: JiraIssueEnvelope = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue response",
        )
        .await?;
        Ok((envelope.key, envelope.fields))
    }

    /// Fetches the raw JSON value of a single field on a JIRA issue, returning
    /// the issue's canonical key and `None` when the field is absent or `null`.
    pub async fn get_issue_field_value(
        &self,
        key: &str,
        field_id: &str,
    ) -> Result<(String, Option<serde_json::Value>)> {
        let (canonical_key, mut fields) = self.get_issue_raw_fields(key, &[field_id]).await?;
        let value = fields.remove(field_id).filter(|v| !v.is_null());
        Ok((canonical_key, value))
    }

    /// Updates a JIRA issue's description and optionally its summary.
    ///
    /// Thin shim over [`Self::update_issue_with_custom_fields`] that sends no
    /// custom field changes.
    pub async fn update_issue(
        &self,
        key: &str,
        description_adf: &ValidatedAdfDocument,
        summary: Option<&str>,
    ) -> Result<()> {
        self.update_issue_with_custom_fields(
            key,
            Some(description_adf),
            summary,
            &std::collections::BTreeMap::new(),
        )
        .await
    }

    /// Updates a JIRA issue with any subset of supported fields.
    ///
    /// `description_adf` and `summary` are each `Option`: `None` leaves the
    /// field untouched, `Some` overwrites it. `custom_fields` is merged
    /// verbatim into the `fields` payload, keyed by stable JIRA field id —
    /// both standard fields (`assignee`, `reporter`, `priority`, `labels`)
    /// and custom fields (`customfield_10088`). The system `parent` field is
    /// set via [`Self::set_issue_parent`], not here. Returns an error when
    /// nothing would be sent (avoids a no-op PUT that JIRA still validates),
    /// or when `custom_fields` also sets the description that
    /// `description_adf` supplies, since one of them would be lost.
    pub async fn update_issue_with_custom_fields(
        &self,
        key: &str,
        description_adf: Option<&ValidatedAdfDocument>,
        summary: Option<&str>,
        custom_fields: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<()> {
        self.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
        if description_adf.is_some() && custom_fields.contains_key("description") {
            anyhow::bail!(
                "the description of {key} was given both as the body and as a field; supply it \
                 once"
            );
        }
        let url = self.issue_edit_url(key)?;

        let mut fields = serde_json::Map::new();
        if let Some(adf) = description_adf {
            fields.insert(
                "description".to_string(),
                serde_json::to_value(adf).context("Failed to serialize ADF document")?,
            );
        }
        if let Some(summary_text) = summary {
            fields.insert(
                "summary".to_string(),
                serde_json::Value::String(summary_text.to_string()),
            );
        }
        for (id, value) in custom_fields {
            fields.insert(id.clone(), value.clone());
        }

        if fields.is_empty() {
            anyhow::bail!("update_issue_with_custom_fields: no fields to update");
        }
        if let Some(adf) = description_adf {
            check_marks(adf)?;
        }
        check_field_marks(custom_fields)?;

        let body = serde_json::json!({ "fields": &fields });

        let response = self
            .put_json(&url, &body)
            .await
            .context("Failed to send update request to JIRA API")?;

        Self::ensure_credentials_accepted(&response)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(jira_write_error(status, body, &fields));
        }

        Ok(())
    }

    /// Fetches the raw editmeta response for an issue.
    async fn fetch_raw_editmeta(&self, key: &str) -> Result<JiraEditMetaResponse> {
        let url = format!("{}/editmeta", self.issue_url(key)?);

        let response = self
            .get_json(&url)
            .await
            .context("Failed to send editmeta request to JIRA API")?;

        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA editmeta response",
        )
        .await
    }

    /// Fetches editable field metadata scoped to an issue's edit screen.
    ///
    /// `GET /rest/api/3/issue/{key}/editmeta` returns only fields on the
    /// issue's screen, so field names are unambiguous even when multiple
    /// custom fields share a display name globally.
    pub async fn get_editmeta(&self, key: &str) -> Result<EditMeta> {
        let raw = self.fetch_raw_editmeta(key).await?;
        Ok(edit_meta_from_raw_fields(raw.fields))
    }

    /// Introspects an issue's edit screen, returning each editable field with
    /// its `required` flag, schema type, supported `operations`, allowed
    /// values (including cascading children), and default value.
    ///
    /// Reads `GET /rest/api/3/issue/{key}/editmeta` on Jira Cloud and
    /// `GET /rest/api/2/issue/{key}/editmeta` on Jira Server and Data Center.
    pub async fn get_issue_edit_meta(&self, key: &str) -> Result<IssueEditMeta> {
        let raw = self.fetch_raw_editmeta(key).await?;

        Ok(IssueEditMeta {
            key: key.to_string(),
            fields: issue_edit_meta_fields_from_raw(raw.fields),
        })
    }

    /// Creates a new JIRA issue.
    ///
    /// Thin shim over [`Self::create_issue_with_custom_fields`] that sends no
    /// custom field values.
    pub async fn create_issue(
        &self,
        project_key: &str,
        issue_type: &str,
        summary: &str,
        description_adf: Option<&ValidatedAdfDocument>,
        labels: &[String],
    ) -> Result<JiraCreatedIssue> {
        self.create_issue_with_custom_fields(
            project_key,
            issue_type,
            Some(summary),
            description_adf,
            labels,
            &std::collections::BTreeMap::new(),
        )
        .await
    }

    /// Creates a new JIRA issue with standard fields and any custom fields
    /// keyed by stable ID (e.g., `customfield_10088`). Returns an error when
    /// `custom_fields` also sets the description that `description_adf`
    /// supplies, or the summary that `summary` supplies, since one of them
    /// would be lost, and when nothing supplies the summary.
    pub async fn create_issue_with_custom_fields(
        &self,
        project_key: &str,
        issue_type: &str,
        summary: Option<&str>,
        description_adf: Option<&ValidatedAdfDocument>,
        labels: &[String],
        custom_fields: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<JiraCreatedIssue> {
        self.require_jira_cloud("Creating a Jira issue", ServerDcGap::RichText)?;
        if description_adf.is_some() && custom_fields.contains_key("description") {
            anyhow::bail!(
                "the description of the new issue was given both as the body and as a field; \
                 supply it once"
            );
        }
        match (summary, custom_fields.contains_key("summary")) {
            (Some(_), true) => anyhow::bail!(
                "the summary of the new issue was given both as the summary and as a field; \
                 supply it once"
            ),
            (None, false) => anyhow::bail!("the new issue has no summary; supply one"),
            _ => {}
        }
        if let Some(adf) = description_adf {
            check_marks(adf)?;
        }
        check_field_marks(custom_fields)?;
        let url = format!("{}/rest/api/3/issue", self.instance_url);

        let mut fields = serde_json::Map::new();
        fields.insert(
            "project".to_string(),
            serde_json::json!({ "key": project_key }),
        );
        fields.insert(
            "issuetype".to_string(),
            serde_json::json!({ "name": issue_type }),
        );
        if let Some(summary) = summary {
            fields.insert(
                "summary".to_string(),
                serde_json::Value::String(summary.to_string()),
            );
        }
        if let Some(adf) = description_adf {
            fields.insert(
                "description".to_string(),
                serde_json::to_value(adf).context("Failed to serialize ADF document")?,
            );
        }
        if !labels.is_empty() {
            fields.insert("labels".to_string(), serde_json::to_value(labels)?);
        }
        for (id, value) in custom_fields {
            fields.insert(id.clone(), value.clone());
        }

        let body = serde_json::json!({ "fields": &fields });

        let named = summary.map_or_else(String::new, |summary| format!(" {summary:?}"));
        let create = Create::new(
            format!("The issue{named} may have been created in project {project_key}"),
            format!(
                "with `jira search --jql 'project = \"{project_key}\" ORDER BY created DESC'` \
                 (MCP: `jira_search` with that `jql`), where a new issue can take a moment to \
                 appear"
            ),
        );
        let response = self.post_json(&url, &body).await.map_err(|error| {
            create.send_failed(error.context("Failed to send create request to JIRA API"))
        })?;

        Self::ensure_credentials_accepted(&response)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            // Parity with update: surface JIRA's `{ "errors": {...} }` envelope
            // as the actionable `JiraAdfFieldRequired` when a field reports it
            // needs ADF, instead of an opaque `ApiRequestFailed` (issue #1047).
            return Err(create.answered(status, jira_write_error(status, body, &fields)));
        }

        let create_response: JiraCreateResponse =
            Self::parse_created(response, "Failed to parse JIRA create response", &create).await?;

        Ok(JiraCreatedIssue {
            key: create_response.key,
            id: create_response.id,
            self_url: create_response.self_url,
        })
    }

    /// Fetches field metadata for creating a JIRA issue of a given project
    /// and issue type.
    ///
    /// Reads the create screen from the per-project createmeta endpoints, the
    /// write-time source of truth for custom-field resolution prior to issue
    /// creation. An issue type the project does not have is an error naming
    /// the ones it has.
    pub async fn get_createmeta(&self, project_key: &str, issue_type: &str) -> Result<EditMeta> {
        Ok(self.get_create_screen(project_key, issue_type).await?.meta)
    }

    /// As [`get_createmeta`](Self::get_createmeta), with the issue type's name
    /// as the site spells it.
    pub async fn get_create_screen(
        &self,
        project_key: &str,
        issue_type: &str,
    ) -> Result<CreateScreen> {
        let found = self.find_create_issue_type(project_key, issue_type).await?;
        let meta = self.get_createmeta_of(project_key, &found).await?;
        Ok(CreateScreen {
            subtask: found.subtask,
            issue_type: found.name,
            meta,
        })
    }

    /// The create screen of `issue_type`, one of the types that can be created
    /// in `project_key`.
    pub(crate) async fn get_createmeta_of(
        &self,
        project_key: &str,
        issue_type: &JiraIssueType,
    ) -> Result<EditMeta> {
        let fields: Vec<(String, JiraEditMetaField)> = self
            .get_create_screen_fields(project_key, issue_type)
            .await?;
        Ok(edit_meta_from_raw_fields(fields.into_iter().collect()))
    }

    /// Introspects the create screen for a project + issue type, returning each
    /// field with its `required` flag, schema type, allowed values, and default.
    ///
    /// Reads the same create screen as [`get_createmeta`](Self::get_createmeta),
    /// parsed for the full field metadata an agent needs to prompt before
    /// creating.
    pub async fn get_project_create_meta(
        &self,
        project_key: &str,
        issue_type: &str,
    ) -> Result<CreateMeta> {
        let found = self.find_create_issue_type(project_key, issue_type).await?;
        let raw: Vec<(String, JiraCreateMetaFieldRaw)> =
            self.get_create_screen_fields(project_key, &found).await?;

        let mut fields: Vec<CreateMetaField> = raw
            .into_iter()
            .map(|(field_id, field)| {
                let schema = field.schema.unwrap_or(JiraCreateMetaSchemaRaw {
                    kind: None,
                    items: None,
                    custom: None,
                });
                CreateMetaField {
                    field_id,
                    name: field.name.unwrap_or_default(),
                    required: field.required,
                    schema_type: schema.kind.unwrap_or_default(),
                    items: schema.items,
                    custom: schema.custom,
                    allowed_values: field
                        .allowed_values
                        .into_iter()
                        .map(JiraAllowedValueRaw::into_allowed_value)
                        .collect(),
                    default_value: field.default_value,
                }
            })
            .collect();

        // Required fields first, then alphabetically by name for stable output.
        fields.sort_by(|a, b| {
            b.required
                .cmp(&a.required)
                .then_with(|| a.name.cmp(&b.name))
        });

        Ok(CreateMeta {
            project: project_key.to_string(),
            issue_type: found.name,
            fields,
        })
    }

    /// Reads the create screen of a project and issue type: every field with
    /// its ID, parsed as `T`.
    ///
    /// Pages
    /// `GET /rest/api/3/issue/createmeta/{project}/issuetypes/{issueTypeId}`
    /// (`/rest/api/2` on Server and Data Center, which list the fields under
    /// `values`). These replace the deprecated `GET .../issue/createmeta`.
    async fn get_create_screen_fields<T: serde::de::DeserializeOwned>(
        &self,
        project_key: &str,
        issue_type: &JiraIssueType,
    ) -> Result<Vec<(String, T)>> {
        let base = self.jira_api_url(&format!(
            "issue/createmeta/{}/issuetypes/{}",
            path_segment("project key", project_key)?,
            path_segment("issue type ID", &issue_type.id)?
        ));

        let mut fields = Vec::new();
        loop {
            let url = format!("{base}?startAt={}&maxResults={PAGE_SIZE}", fields.len());
            let response = self
                .get_json(&url)
                .await
                .context("Failed to send createmeta request to JIRA API")?;
            let page: JiraCreateMetaFieldsPage<T> = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA createmeta response",
            )
            .await?;
            let page_count = page.fields.len();
            fields.extend(page.fields.into_iter().map(|e| (e.field_id, e.field)));
            if page.is_last
                || is_last_counted_page(page_count, fields.len(), page.total, page.max_results)
            {
                break;
            }
        }
        Ok(fields)
    }

    /// The issue type of a project that a create names: the one called
    /// `issue_type`, exactly or else in any case, as the create itself takes it
    /// ([`find_issue_type`]).
    ///
    /// # Errors
    ///
    /// When the project has no such issue type that the caller may create,
    /// naming the ones it has.
    async fn find_create_issue_type(
        &self,
        project_key: &str,
        issue_type: &str,
    ) -> Result<JiraIssueType> {
        let types = self.get_project_issue_types(project_key).await?;
        find_issue_type(&types, project_key, issue_type).cloned()
    }

    /// Lists the issue types that can be created in a project.
    ///
    /// Pages `GET /rest/api/3/issue/createmeta/{projectIdOrKey}/issuetypes`
    /// (`/rest/api/2` on Server and Data Center, which list the types under
    /// `values`). It needs the create issues permission: the result is the
    /// types the caller may create.
    pub async fn get_project_issue_types(&self, project_key: &str) -> Result<Vec<JiraIssueType>> {
        let base = self.jira_api_url(&format!(
            "issue/createmeta/{}/issuetypes",
            path_segment("project key", project_key)?
        ));

        let mut types = Vec::new();
        loop {
            let url = format!("{base}?startAt={}&maxResults={PAGE_SIZE}", types.len());
            let response = self.get_json(&url).await?;
            let page: JiraCreateMetaIssueTypesPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA issue types response",
            )
            .await?;
            let page_count = page.issue_types.len();
            types.extend(
                page.issue_types
                    .into_iter()
                    .map(JiraIssueTypeEntry::into_issue_type),
            );
            if page.is_last
                || is_last_counted_page(page_count, types.len(), page.total, page.max_results)
            {
                break;
            }
        }
        Ok(types)
    }

    /// Fetches one project's details: description, type, lead and issue types.
    ///
    /// `GET /rest/api/3/project/{projectIdOrKey}?expand=description,lead,issueTypes`.
    pub async fn get_project(&self, project_key: &str) -> Result<JiraProjectDetails> {
        let url = self.jira_api_url(&format!(
            "project/{}?expand=description,lead,issueTypes",
            path_segment("project key", project_key)?
        ));
        let response = self.get_json(&url).await?;
        let entry: JiraProjectDetailsEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA project response",
        )
        .await?;
        Ok(JiraProjectDetails {
            id: entry.id,
            key: entry.key,
            name: entry.name,
            description: entry.description.filter(|d| !d.trim().is_empty()),
            project_type: entry.project_type_key,
            style: entry.style,
            lead: entry.lead.and_then(|l| l.display_name),
            issue_types: entry
                .issue_types
                .into_iter()
                .map(JiraIssueTypeEntry::into_issue_type)
                .collect(),
        })
    }

    /// Lists a project's statuses, grouped by issue type.
    ///
    /// `GET /rest/api/3/project/{projectIdOrKey}/statuses`.
    pub async fn get_project_statuses(
        &self,
        project_key: &str,
    ) -> Result<Vec<JiraIssueTypeStatuses>> {
        let url = self.jira_api_url(&format!(
            "project/{}/statuses",
            path_segment("project key", project_key)?
        ));
        let response = self.get_json(&url).await?;
        let entries: Vec<JiraProjectStatusesEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA project statuses response",
        )
        .await?;
        Ok(entries
            .into_iter()
            .map(|e| JiraIssueTypeStatuses {
                issue_type_id: e.id,
                issue_type: e.name,
                subtask: e.subtask,
                statuses: e
                    .statuses
                    .into_iter()
                    .map(|s| JiraStatus {
                        id: s.id,
                        name: s.name,
                        category: s.status_category.and_then(|c| c.key),
                    })
                    .collect(),
            })
            .collect())
    }

    /// Lists issue priorities: all of them, or those of one project.
    ///
    /// On Jira Cloud this pages `GET /rest/api/3/priority/search`. That
    /// endpoint filters by project ID, so a project is first resolved with
    /// [`get_project`](Self::get_project). Server and Data Center read the
    /// unpaged `GET /rest/api/2/priority`, which has no project filter, and
    /// one project's priorities from `GET /rest/api/2/priority/page`, which
    /// only newer Data Center (9.x) serves; their priorities carry no default
    /// (`is_default` is `None`).
    pub async fn get_priorities(&self, project_key: Option<&str>) -> Result<Vec<JiraPriority>> {
        let values = match (self.auth_mode, project_key) {
            (AuthMode::Basic | AuthMode::OAuth, _) => {
                let mut base = format!("{}/rest/api/3/priority/search", self.instance_url);
                if let Some(key) = project_key {
                    let project = self.get_project(key).await?;
                    base.push_str(&format!("?projectId={}", query_value(&project.id)));
                }
                self.get_list_values(&base, "Failed to parse JIRA priorities response")
                    .await?
            }
            (AuthMode::Bearer, None) => {
                self.get_list_array("priority", "Failed to parse JIRA priorities response")
                    .await?
            }
            (AuthMode::Bearer, Some(key)) => self.get_project_priorities_page(key).await?,
        };
        Ok(values
            .into_iter()
            .map(|v| JiraPriority {
                id: v.id,
                name: v.name,
                description: v.description.filter(|d| !d.trim().is_empty()),
                is_default: v.is_default,
            })
            .collect())
    }

    /// Lists issue resolutions.
    ///
    /// On Jira Cloud this pages `GET /rest/api/3/resolution/search`. Server
    /// and Data Center read the unpaged `GET /rest/api/2/resolution`, whose
    /// resolutions carry no default (`is_default` is `None`).
    pub async fn get_resolutions(&self) -> Result<Vec<JiraResolution>> {
        let context = "Failed to parse JIRA resolutions response";
        let values = match self.auth_mode {
            AuthMode::Basic | AuthMode::OAuth => {
                let base = format!("{}/rest/api/3/resolution/search", self.instance_url);
                self.get_list_values(&base, context).await?
            }
            AuthMode::Bearer => self.get_list_array("resolution", context).await?,
        };
        Ok(values
            .into_iter()
            .map(|v| JiraResolution {
                id: v.id,
                name: v.name,
                description: v.description.filter(|d| !d.trim().is_empty()),
                is_default: v.is_default,
            })
            .collect())
    }

    /// Pages one project's priorities on Server and Data Center:
    /// `GET /rest/api/2/priority/page?projectIds=`, with the project's ID
    /// read first. Only newer Data Center (9.x) serves it; elsewhere Jira
    /// answers 404, which is explained. A page is a bare array or a page
    /// object (see [`JiraListPage`]). A bare array says nothing about the
    /// end, and the server may cap `maxResults`, so those pages are read
    /// until one is empty or brings no priority not seen before.
    async fn get_project_priorities_page(
        &self,
        project_key: &str,
    ) -> Result<Vec<JiraListValueEntry>> {
        let project = self.get_project(project_key).await?;
        let mut values: Vec<JiraListValueEntry> = Vec::new();
        let mut seen = HashSet::new();
        // Entries received, repeats included, for the next `startAt`.
        let mut fetched = 0;
        loop {
            let url = self.jira_api_url(&format!(
                "priority/page?projectIds={}&startAt={fetched}&maxResults={PAGE_SIZE}",
                query_value(&project.id),
            ));
            let response = self.get_json(&url).await?;
            if response.status().as_u16() == 404 {
                anyhow::bail!(
                    "This Jira does not list one project's priorities: \
                     `/rest/api/2/priority/page` needs Jira Data Center 9 or later. `priority \
                     list` without a project lists every priority"
                );
            }
            let page: JiraListPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA priorities response",
            )
            .await?;
            let (page_values, last) = match page {
                JiraListPage::Values(page_values) => (page_values, false),
                JiraListPage::Page(page) => {
                    let page_count = page.values.len();
                    let last = match page.is_last {
                        Some(is_last) => is_last || page_count == 0,
                        None => is_last_counted_page(
                            page_count,
                            fetched + page_count,
                            page.total,
                            page.max_results,
                        ),
                    };
                    (page.values, last)
                }
            };
            fetched += page_values.len();
            // A page with no priority not seen before ends it too, so a server
            // that ignores `startAt` is not asked forever.
            let before = values.len();
            for value in page_values {
                if seen.insert(value.id.clone()) {
                    values.push(value);
                }
            }
            if last || values.len() == before {
                break;
            }
        }
        Ok(values)
    }

    /// Reads the bare array `GET /rest/api/2/{path}` answers on Server and
    /// Data Center (`priority`, `resolution`). `context` is the error message
    /// for a response that does not parse.
    async fn get_list_array(
        &self,
        path: &str,
        context: &'static str,
    ) -> Result<Vec<JiraListValueEntry>> {
        let response = self.get_json(&self.jira_api_url(path)).await?;
        Self::parse_json(Self::ensure_success(response).await?, context).await
    }

    /// Pages a Cloud `priority/search` or `resolution/search` URL to the end,
    /// giving each value with no `isDefault` a `false` one. `context` is the
    /// error message for a response that does not parse.
    async fn get_list_values(
        &self,
        base: &str,
        context: &'static str,
    ) -> Result<Vec<JiraListValueEntry>> {
        let separator = if base.contains('?') { '&' } else { '?' };
        let mut values = Vec::new();
        loop {
            let url = format!(
                "{base}{separator}startAt={}&maxResults={PAGE_SIZE}",
                values.len()
            );
            let response = self.get_json(&url).await?;
            let page: JiraListValuesPage =
                Self::parse_json(Self::ensure_success(response).await?, context).await?;
            let page_count = page.values.len();
            values.extend(page.values.into_iter().map(|mut v| {
                v.is_default = Some(v.is_default.unwrap_or(false));
                v
            }));
            let last = match page.is_last {
                Some(is_last) => is_last || page_count == 0,
                None => {
                    is_last_counted_page(page_count, values.len(), page.total, page.max_results)
                }
            };
            if last {
                break;
            }
        }
        Ok(values)
    }

    /// Lists comments on a JIRA issue with auto-pagination.
    ///
    /// `limit` caps the total number of comments returned. Pass `0` for unlimited.
    pub async fn get_comments(&self, key: &str, limit: u32) -> Result<Vec<JiraComment>> {
        self.require_jira_cloud("Reading Jira comments", ServerDcGap::RichText)?;
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all_comments = Vec::new();
        let mut start_at: u32 = 0;
        let issue_url = self.issue_url(key)?;

        loop {
            let remaining = effective_limit.saturating_sub(all_comments.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let url = format!(
                "{issue_url}/comment?orderBy=created&maxResults={page_size}&startAt={start_at}"
            );

            let response = self.get_json(&url).await?;

            let resp: JiraCommentsResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse comments response",
            )
            .await?;

            let page_count = resp.comments.len() as u32;
            for c in resp.comments {
                all_comments.push(comment_from_entry(c));
            }

            if page_count == 0 {
                break;
            }

            let fetched = resp.start_at.saturating_add(page_count);
            if fetched >= resp.total {
                break;
            }

            start_at += page_count;
        }

        Ok(all_comments)
    }

    /// The issue's newest comments, newest first: at most `max`, from one
    /// request, each with its author's account ID.
    pub async fn get_newest_comments(
        &self,
        key: &str,
        max: u32,
    ) -> Result<Vec<JiraAuthoredComment>> {
        self.require_jira_cloud("Reading Jira comments", ServerDcGap::RichText)?;
        let url = format!(
            "{}/comment?orderBy=-created&maxResults={max}",
            self.issue_url(key)?
        );
        let response = self.get_json(&url).await?;
        let resp: JiraCommentsResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse comments response",
        )
        .await?;
        Ok(resp
            .comments
            .into_iter()
            .map(|entry| {
                let comment = comment_from_entry(entry);
                JiraAuthoredComment {
                    author_account_id: comment.author_account_id.clone(),
                    comment,
                }
            })
            .collect())
    }

    /// Adds a comment to a JIRA issue, optionally restricted to a group or
    /// project role so that it is never visible to anyone else. Returns the
    /// comment as Jira created it, so callers can report its ID and the
    /// restriction Jira applied.
    pub async fn add_comment(
        &self,
        key: &str,
        body_adf: &ValidatedAdfDocument,
        visibility: Option<&JiraVisibility>,
    ) -> Result<JiraComment> {
        self.require_jira_cloud("Adding a Jira comment", ServerDcGap::RichText)?;
        let (url, body) = self.add_comment_request(key, body_adf, visibility)?;

        let create = Create::new(
            format!("The comment may have been added to {key}"),
            format!("with `jira comment list {key}` (MCP: `jira_comment` with `action: list`)"),
        );
        let response = self.post_create(&url, &body, &create).await?;

        let entry: JiraCommentEntry = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse the added comment",
            &create,
        )
        .await?;

        Ok(comment_from_entry(entry))
    }

    /// The URL and body of the `POST` that [`Self::add_comment`] sends.
    pub(crate) fn add_comment_request(
        &self,
        key: &str,
        body_adf: &ValidatedAdfDocument,
        visibility: Option<&JiraVisibility>,
    ) -> Result<(String, serde_json::Value)> {
        Ok((
            format!("{}/comment", self.issue_url(key)?),
            comment_body(body_adf, visibility)?,
        ))
    }

    /// The URL of one comment on an issue.
    pub(crate) fn issue_comment_url(&self, key: &str, comment_id: &str) -> Result<String> {
        Ok(format!(
            "{}/comment/{}",
            self.issue_url(key)?,
            path_segment("comment ID", comment_id)?
        ))
    }

    /// Reads a single comment on a JIRA issue.
    ///
    /// `GET /rest/api/3/issue/{key}/comment/{id}`.
    pub async fn get_comment(&self, key: &str, comment_id: &str) -> Result<JiraComment> {
        self.require_jira_cloud("Reading a Jira comment", ServerDcGap::RichText)?;
        let url = self.issue_comment_url(key, comment_id)?;
        let response = self.get_json(&url).await?;
        let entry: JiraCommentEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse comment response",
        )
        .await?;
        Ok(comment_from_entry(entry))
    }

    /// Updates an existing comment on a JIRA issue.
    ///
    /// Issues a `PUT /rest/api/3/issue/{key}/comment/{id}` with the new ADF
    /// body and an optional change to its restriction (a new one, or
    /// `"visibility": null` to remove it; the current one is kept when
    /// `None`). Returns the updated comment as parsed from the JIRA response
    /// so callers can surface the `updated` timestamp and any author/body
    /// changes JIRA applied.
    pub async fn update_comment(
        &self,
        key: &str,
        comment_id: &str,
        body_adf: &ValidatedAdfDocument,
        visibility: Option<&JiraVisibilityChange>,
    ) -> Result<JiraComment> {
        self.require_jira_cloud("Editing a Jira comment", ServerDcGap::RichText)?;
        let url = self.edit_url(self.issue_comment_url(key, comment_id)?);

        let body = comment_body(body_adf, visibility)?;

        let response = self.put_json(&url, &body).await?;

        let entry: JiraCommentEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse updated comment response",
        )
        .await?;

        Ok(comment_from_entry(entry))
    }

    /// Deletes a comment from a JIRA issue.
    ///
    /// Issues a `DELETE /rest/api/3/issue/{key}/comment/{id}` (204 on success).
    pub async fn delete_comment(&self, key: &str, comment_id: &str) -> Result<()> {
        let url = self.issue_comment_url(key, comment_id)?;

        let response = self.delete(&url).await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// Lists worklogs for a JIRA issue.
    ///
    /// A comment that cannot be rendered as JFM is left out of `comment`,
    /// marked in `comment_unrendered`, and reported through
    /// [`warnings::report`], so the worklog does not read as having none.
    pub async fn get_worklogs(&self, key: &str, limit: u32) -> Result<JiraWorklogList> {
        self.require_jira_cloud("Listing Jira worklogs", ServerDcGap::RichText)?;
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let url = format!(
            "{}/worklog?maxResults={}",
            self.issue_url(key)?,
            effective_limit.min(5000)
        );

        let response = self.get_json(&url).await?;

        let resp: JiraWorklogResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse worklog response",
        )
        .await?;

        let worklogs: Vec<JiraWorklog> = resp
            .worklogs
            .into_iter()
            .take(effective_limit as usize)
            .map(|w| Self::worklog_from_entry(key, w))
            .collect();

        Ok(JiraWorklogList {
            total: resp.total,
            worklogs,
        })
    }

    /// Lists all worklogs for a JIRA issue within an optional start-time window
    /// (`startedAfter` / `startedBefore`, UNIX epoch milliseconds), paging
    /// through `startAt` until every matching worklog has been read.
    ///
    /// Used by the activity report ([`crate::atlassian::activity`]) to fetch
    /// only worklogs overlapping the requested window.
    pub async fn get_worklogs_in_window(
        &self,
        key: &str,
        started_after_ms: Option<i64>,
        started_before_ms: Option<i64>,
    ) -> Result<Vec<JiraWorklog>> {
        self.require_jira_cloud("Listing Jira worklogs", ServerDcGap::RichText)?;
        const WORKLOG_PAGE_SIZE: usize = 1000;
        let base = format!("{}/worklog", self.issue_url(key)?);
        let after_str = started_after_ms.map(|ms| ms.to_string());
        let before_str = started_before_ms.map(|ms| ms.to_string());
        let page_size_str = WORKLOG_PAGE_SIZE.to_string();

        let mut all_worklogs = Vec::new();
        let mut start_at: usize = 0;

        loop {
            let start_str = start_at.to_string();
            let mut params: Vec<(&str, &str)> = vec![
                ("startAt", start_str.as_str()),
                ("maxResults", page_size_str.as_str()),
            ];
            if let Some(ref after) = after_str {
                params.push(("startedAfter", after.as_str()));
            }
            if let Some(ref before) = before_str {
                params.push(("startedBefore", before.as_str()));
            }
            let url = reqwest::Url::parse_with_params(&base, &params)
                .context("Failed to build worklog URL")?;

            let response = self.get_json(url.as_str()).await?;
            let resp: JiraWorklogResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse worklog response",
            )
            .await?;

            let page_count = resp.worklogs.len();
            all_worklogs.extend(
                resp.worklogs
                    .into_iter()
                    .map(|w| Self::worklog_from_entry(key, w)),
            );

            if page_count == 0
                || (resp.total > 0 && all_worklogs.len() >= resp.total as usize)
                || (resp.total == 0 && page_count < WORKLOG_PAGE_SIZE)
            {
                break;
            }
            start_at = all_worklogs.len();
        }

        Ok(all_worklogs)
    }

    /// A worklog as the CLI and MCP report it, from Jira's worklog object on
    /// issue `key`.
    ///
    /// A comment that cannot be rendered as JFM is left out of `comment`,
    /// marked in `comment_unrendered`, and reported through
    /// [`warnings::report`], so the worklog does not read as having none.
    pub(crate) fn worklog_from_entry(key: &str, w: JiraWorklogEntry) -> JiraWorklog {
        let (comment, comment_unrendered) = match Self::extract_worklog_comment(w.comment.as_ref())
        {
            Ok(comment) => (comment, None),
            Err(err) => {
                warnings::report(format!(
                    "worklog {} on {key} has a comment that could not be rendered as JFM \
                     ({err}); writing a comment to the worklog replaces it",
                    w.id
                ));
                (
                    None,
                    Some(format!(
                        "the worklog has a comment that could not be rendered as JFM: {err}"
                    )),
                )
            }
        };
        let (author, author_account_id) = author_names(w.author);
        JiraWorklog {
            id: w.id,
            author,
            author_account_id,
            time_spent: w.time_spent.unwrap_or_default(),
            time_spent_seconds: w.time_spent_seconds,
            started: w.started.unwrap_or_default(),
            comment,
            comment_unrendered,
            visibility: w.visibility,
        }
    }

    /// Adds a worklog entry to a JIRA issue.
    ///
    /// The comment is an ADF document (converted from JFM by the caller), the
    /// same representation [`Self::get_worklogs`] renders back as JFM. An empty
    /// document (from an empty comment) is left out, as no comment. `options`
    /// adds the estimate adjustment and notification as query parameters and
    /// the visibility restriction to the body. `started`, ISO 8601 / RFC 3339
    /// or Jira's own form, is converted to Jira's form first (a time without
    /// an offset is read in the user's Jira profile time zone), so a start
    /// time it refuses sends nothing. Returns the worklog as Jira created it, so
    /// callers can report its ID and the restriction Jira applied.
    pub async fn add_worklog(
        &self,
        key: &str,
        time_spent: &str,
        started: Option<&str>,
        comment: Option<&ValidatedAdfDocument>,
        options: &WorklogWriteOptions,
    ) -> Result<JiraWorklog> {
        if comment.is_some_and(|adf| !adf.content.is_empty()) {
            self.require_jira_cloud("A Jira worklog comment", ServerDcGap::RichText)?;
        }
        if let Some(adf) = comment {
            check_marks(adf)?;
        }
        let url = format!(
            "{}/worklog{}",
            self.issue_url(key)?,
            Self::worklog_query(options, WorklogWrite::Add)?
        );

        let mut body = serde_json::json!({
            "timeSpent": time_spent,
        });

        if let Some(started) = started {
            body["started"] = serde_json::Value::String(self.worklog_started(started).await?);
        }

        if let Some(adf) = comment.filter(|adf| !adf.content.is_empty()) {
            body["comment"] =
                serde_json::to_value(adf).context("Failed to serialize worklog comment")?;
        }

        if let Some(visibility) = &options.visibility {
            body["visibility"] = serde_json::to_value(visibility)
                .context("Failed to serialize worklog visibility")?;
        }

        // Server and Data Center add worklogs, and jiraiya lists none there.
        let check = if self.auth_mode == AuthMode::Bearer {
            format!(
                "the worklogs of {key} in Jira, as jiraiya cannot list them on Server/Data Center"
            )
        } else {
            format!(
                "with `jira worklog list {key} --limit 0` (MCP: `jira_worklog_list` with \
                 `limit: 0`)"
            )
        };
        let create = Create::new(format!("The worklog may have been added to {key}"), check);
        let response = self.post_create(&url, &body, &create).await?;

        let entry: JiraWorklogEntry = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse the added worklog",
            &create,
        )
        .await?;

        Ok(Self::worklog_from_entry(
            key,
            self.without_wiki_comment(entry),
        ))
    }

    /// `entry` without its comment when the client is signed in to Server or
    /// Data Center, which return it as wiki markup rather than ADF. The
    /// comment of a worklog written there is not reported, rather than
    /// reported as one that cannot be rendered.
    fn without_wiki_comment(&self, mut entry: JiraWorklogEntry) -> JiraWorklogEntry {
        if self.auth_mode == AuthMode::Bearer {
            entry.comment = None;
        }
        entry
    }

    /// A worklog start time, ISO 8601 / RFC 3339 or Jira's own form, in the
    /// form Jira accepts (see [`WorklogStarted`]). One without a UTC offset is
    /// read in the user's Jira profile time zone, which is fetched only then;
    /// a profile with no zone, or one not known here, is an error asking for
    /// an offset.
    async fn worklog_started(&self, input: &str) -> Result<String> {
        let started = WorklogStarted::parse(input)?;
        if !started.needs_zone() {
            return started.to_jira(&jiff::tz::TimeZone::UTC, "UTC");
        }
        let name = self
            .profile_time_zone_name()
            .await
            .context("Failed to read your Jira profile's time zone")?
            .with_context(|| {
                format!(
                    "the worklog start time {input:?} has no UTC offset, so it is read in your \
                     Jira profile's time zone, and your profile names none; give an offset \
                     (e.g. 2026-11-29T09:00:00+10:00)"
                )
            })?;
        let zone = jiff::tz::TimeZone::get(&name).with_context(|| {
            format!(
                "the worklog start time {input:?} has no UTC offset, and your Jira profile's \
                 time zone {name:?} is not known here; give an offset (e.g. \
                 2026-11-29T09:00:00+10:00)"
            )
        })?;
        started.to_jira(&zone, &format!("your Jira profile's time zone ({name})"))
    }

    /// The time zone named in the user's Jira profile (`GET /myself`), or
    /// `None` when it names none.
    async fn profile_time_zone_name(&self) -> Result<Option<String>> {
        let url = self.jira_api_url("myself");
        let response = self.get_json(&url).await?;
        let user: JiraProfileTimeZone = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse the user profile",
        )
        .await?;
        Ok(user
            .time_zone
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty()))
    }

    /// The URL of one worklog entry on an issue.
    fn worklog_url(&self, key: &str, worklog_id: &str) -> Result<String> {
        Ok(format!(
            "{}/worklog/{}",
            self.issue_url(key)?,
            path_segment("worklog ID", worklog_id)?
        ))
    }

    /// The query string (`?…`, or empty) carrying a worklog write's estimate
    /// adjustment and notification, each value percent-encoded.
    fn worklog_query(options: &WorklogWriteOptions, write: WorklogWrite) -> Result<String> {
        let mut query = String::new();
        for (name, value) in options.query_pairs(write)? {
            query.push(if query.is_empty() { '?' } else { '&' });
            query.push_str(name);
            query.push('=');
            query.push_str(&query_value(&value));
        }
        Ok(query)
    }

    /// Updates an existing worklog entry on a JIRA issue.
    ///
    /// Issues a `PUT /rest/api/3/issue/{key}/worklog/{id}` with only the fields
    /// that are `Some`; omitted fields keep their current value. The comment is
    /// sent as an ADF document, mirroring [`Self::add_worklog`]; an empty
    /// document clears it. `options` adds the estimate adjustment and
    /// notification as query parameters and a change to the visibility
    /// restriction to the body: a new one, or `"visibility": null` to remove
    /// it (the current one is kept when there is no change). `started` is
    /// converted as [`Self::add_worklog`] converts it. Returns the worklog as
    /// Jira updated it, so callers can check the restriction Jira applied.
    pub async fn update_worklog(
        &self,
        key: &str,
        worklog_id: &str,
        time_spent: Option<&str>,
        started: Option<&str>,
        comment: Option<&ValidatedAdfDocument>,
        options: &WorklogWriteOptions,
    ) -> Result<JiraWorklog> {
        if let Some(adf) = comment {
            self.require_jira_cloud("A Jira worklog comment", ServerDcGap::RichText)?;
            check_marks(adf)?;
        }
        let url = format!(
            "{}{}",
            self.worklog_url(key, worklog_id)?,
            Self::worklog_query(options, WorklogWrite::Update)?
        );

        let mut body = serde_json::Map::new();
        if let Some(time_spent) = time_spent {
            body.insert(
                "timeSpent".to_string(),
                serde_json::Value::String(time_spent.to_string()),
            );
        }
        if let Some(started) = started {
            body.insert(
                "started".to_string(),
                serde_json::Value::String(self.worklog_started(started).await?),
            );
        }
        if let Some(adf) = comment {
            body.insert(
                "comment".to_string(),
                serde_json::to_value(adf).context("Failed to serialize worklog comment")?,
            );
        }
        if let Some(visibility) = &options.visibility {
            body.insert(
                "visibility".to_string(),
                serde_json::to_value(visibility)
                    .context("Failed to serialize worklog visibility")?,
            );
        }

        let response = self
            .put_json(&url, &serde_json::Value::Object(body))
            .await?;

        let entry: JiraWorklogEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Jira updated the worklog, but its response could not be read; check it with \
             `jira worklog list` (MCP: `jira_worklog_list`)",
        )
        .await?;

        Ok(Self::worklog_from_entry(
            key,
            self.without_wiki_comment(entry),
        ))
    }

    /// Deletes a worklog entry from a JIRA issue.
    ///
    /// Issues a `DELETE /rest/api/3/issue/{key}/worklog/{id}` (204 on success),
    /// with `options`' estimate adjustment and notification as query
    /// parameters. A visibility in `options` is refused: a delete has no body.
    pub async fn delete_worklog(
        &self,
        key: &str,
        worklog_id: &str,
        options: &WorklogWriteOptions,
    ) -> Result<()> {
        let url = self.worklog_delete_url(key, worklog_id, options)?;

        let response = self.delete(&url).await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// The URL [`Self::delete_worklog`] sends its `DELETE` to.
    pub(crate) fn worklog_delete_url(
        &self,
        key: &str,
        worklog_id: &str,
        options: &WorklogWriteOptions,
    ) -> Result<String> {
        Ok(format!(
            "{}{}",
            self.worklog_url(key, worklog_id)?,
            Self::worklog_query(options, WorklogWrite::Delete)?
        ))
    }

    /// Renders a worklog comment's ADF as JFM, the form `add_worklog` and
    /// `update_worklog` take back: `None` when there is no comment or it is
    /// empty.
    ///
    /// A comment that cannot be rendered is an `Err` giving the reason, never
    /// `None`, so it cannot be mistaken for no comment and overwritten.
    /// Today only deserialising the ADF can fail; `adf_to_markdown` returns a
    /// `Result` but does not fail.
    fn extract_worklog_comment(
        adf_value: Option<&serde_json::Value>,
    ) -> std::result::Result<Option<String>, String> {
        let Some(adf_value) = adf_value else {
            return Ok(None);
        };
        let md = serde_json::from_value::<AdfDocument>(adf_value.clone())
            .map_err(anyhow::Error::from)
            .and_then(|adf| adf_to_markdown(&adf))
            .map_err(|err| err.to_string())?;
        let trimmed = md.trim();
        Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
    }

    /// Fetches the raw transitions response for a JIRA issue, optionally
    /// expanding each transition's screen fields.
    async fn fetch_transitions(
        &self,
        key: &str,
        expand_fields: bool,
    ) -> Result<JiraTransitionsResponse> {
        let suffix = if expand_fields {
            "?expand=transitions.fields"
        } else {
            ""
        };
        let url = format!("{}/transitions{suffix}", self.issue_url(key)?);

        let response = self.get_json(&url).await?;

        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse transitions response",
        )
        .await
    }

    /// Lists available transitions for a JIRA issue.
    pub async fn get_transitions(&self, key: &str) -> Result<Vec<JiraTransition>> {
        let resp = self.fetch_transitions(key, false).await?;

        Ok(resp
            .transitions
            .into_iter()
            .map(transition_from_entry)
            .collect())
    }

    /// Lists available transitions for a JIRA issue together with each
    /// transition's screen fields (`required`, schema type, `operations`,
    /// `allowed_values`, and `default_value`) populated on
    /// [`JiraTransition::fields`].
    ///
    /// Reads `GET /rest/api/3/issue/{key}/transitions?expand=transitions.fields`
    /// on Jira Cloud and `GET /rest/api/2/issue/{key}/transitions?expand=transitions.fields`
    /// on Jira Server and Data Center.
    pub async fn get_transitions_with_screen_fields(
        &self,
        key: &str,
    ) -> Result<Vec<JiraTransition>> {
        let resp = self.fetch_transitions(key, true).await?;

        Ok(resp
            .transitions
            .into_iter()
            .map(transition_from_entry)
            .collect())
    }

    /// Lists available transitions for a JIRA issue together with each
    /// transition's screen-field metadata.
    ///
    /// Requests `expand=transitions.fields` so screen fields can be resolved
    /// for `execute --set-field`/`--resolution` and so a mandatory-comment
    /// screen can be detected. Returns the same [`JiraTransition`] list as
    /// [`Self::get_transitions`] plus a map keyed by transition id holding the
    /// screen [`EditMeta`]; screenless transitions have no entry.
    pub async fn get_transitions_with_fields(
        &self,
        key: &str,
    ) -> Result<(
        Vec<JiraTransition>,
        std::collections::BTreeMap<String, EditMeta>,
    )> {
        let resp = self.fetch_transitions(key, true).await?;

        let mut metas: std::collections::BTreeMap<String, EditMeta> =
            std::collections::BTreeMap::new();
        let mut transitions = Vec::with_capacity(resp.transitions.len());
        for mut t in resp.transitions {
            if !t.fields.is_empty() {
                let fields = std::mem::take(&mut t.fields);
                metas.insert(t.id.clone(), edit_meta_from_raw_fields(fields));
            }
            transitions.push(transition_from_entry(t));
        }

        Ok((transitions, metas))
    }

    /// Executes a transition on a JIRA issue.
    ///
    /// Thin shim over [`Self::do_transition_with_fields`] that sends no screen
    /// fields and no transition comment.
    pub async fn do_transition(&self, key: &str, transition_id: &str) -> Result<()> {
        self.do_transition_with_fields(
            key,
            transition_id,
            &std::collections::BTreeMap::new(),
            None,
            None,
        )
        .await
    }

    /// Executes a transition, optionally setting transition-screen `fields` and
    /// adding a comment in the same request.
    ///
    /// `fields` is a map of stable JIRA field id → API-shaped value (e.g.
    /// `resolution` → `{"name": "Fixed"}`); it is omitted from the body when
    /// empty. When `comment` is `Some`, it is added via the transition
    /// `update.comment` operation so it lands atomically with the transition.
    /// Jira takes it only on a transition with a screen, and drops it on one
    /// without.
    /// `comment_visibility` restricts that comment to a group or project role,
    /// in the same shape [`Self::add_comment`] sends; it is ignored without a
    /// comment.
    pub async fn do_transition_with_fields(
        &self,
        key: &str,
        transition_id: &str,
        fields: &std::collections::BTreeMap<String, serde_json::Value>,
        comment: Option<&ValidatedAdfDocument>,
        comment_visibility: Option<&JiraVisibility>,
    ) -> Result<()> {
        let (url, body) =
            self.transition_request(key, transition_id, fields, comment, comment_visibility)?;

        let response = self.post_json(&url, &body).await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// The URL and body of the `POST` that
    /// [`Self::do_transition_with_fields`] sends, refused as it refuses them.
    pub(crate) fn transition_request(
        &self,
        key: &str,
        transition_id: &str,
        fields: &std::collections::BTreeMap<String, serde_json::Value>,
        comment: Option<&ValidatedAdfDocument>,
        comment_visibility: Option<&JiraVisibility>,
    ) -> Result<(String, serde_json::Value)> {
        if comment.is_some() || fields.values().any(contains_adf) {
            self.require_jira_cloud(
                "A transition comment or rich-text field",
                ServerDcGap::RichText,
            )?;
        }
        if fields.values().any(names_account_id) {
            self.require_jira_cloud(TRANSITION_USER_FIELD, ServerDcGap::AccountIds)?;
        }
        check_field_marks(fields)?;
        let url = format!("{}/transitions", self.issue_url(key)?);

        let mut body = serde_json::json!({
            "transition": { "id": transition_id }
        });
        if !fields.is_empty() {
            body["fields"] = serde_json::to_value(fields)
                .context("Failed to serialize transition fields payload")?;
        }
        if let Some(adf) = comment {
            body["update"] = serde_json::json!({
                "comment": [ { "add": comment_body(adf, comment_visibility)? } ]
            });
        }

        Ok((url, body))
    }

    /// Searches JIRA issues using JQL with auto-pagination.
    ///
    /// `limit` controls total results: 0 means unlimited. `fields` are field
    /// IDs (see [`Self::resolve_field_ids`]) requested on top of the standard
    /// listing fields; they come back in each issue's `custom_fields`.
    ///
    /// Jira Cloud pages `POST /rest/api/3/search/jql` by token; Server and
    /// Data Center page `GET /rest/api/2/search` by offset. On Jira Cloud the
    /// query is checked first ([`Self::validate_jql`]), since its search
    /// answers an unknown field, project or value with no issues.
    pub async fn search_issues(
        &self,
        jql: &str,
        limit: u32,
        fields: &[String],
    ) -> Result<JiraSearchResult> {
        match self.auth_mode {
            AuthMode::Basic | AuthMode::OAuth => {
                self.validate_jql(jql).await?;
                self.search_issues_by_token(jql, limit, fields).await
            }
            AuthMode::Bearer => self.search_issues_by_offset(jql, limit, fields).await,
        }
    }

    /// [`Self::search_issues`] on Server and Data Center: `/rest/api/2/search`,
    /// paged by `startAt`. Each page reports the exact `total`, so no
    /// separate count is needed.
    ///
    /// The search is POSTed, so a long JQL cannot outgrow the URL. The POST
    /// body Jira documents takes no `expand`, though, so a search for extra
    /// `fields`, which needs `expand=names` to name them, uses the GET form.
    async fn search_issues_by_offset(
        &self,
        jql: &str,
        limit: u32,
        fields: &[String],
    ) -> Result<JiraSearchResult> {
        let base = self.jira_api_url("search");
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let requested = listing_fields(fields);
        let joined = requested.join(",");
        let mut all_issues = Vec::new();
        let mut reported = None;
        let mut reached_limit = false;

        // Every page adds issues or ends the search, and Jira's total bounds it.
        loop {
            let remaining = effective_limit.saturating_sub(all_issues.len() as u32);
            if remaining == 0 {
                reached_limit = true;
                break;
            }
            let start = all_issues.len();
            let page_size = remaining.min(PAGE_SIZE);
            let response = if fields.is_empty() {
                let body = serde_json::json!({
                    "jql": jql,
                    "startAt": start,
                    "maxResults": page_size,
                    "fields": requested,
                });
                self.post_json(&base, &body).await
            } else {
                let (start, page_size) = (start.to_string(), page_size.to_string());
                let params = [
                    ("jql", jql),
                    ("startAt", &start),
                    ("maxResults", &page_size),
                    ("fields", &joined),
                    ("expand", "names"),
                ];
                let url = reqwest::Url::parse_with_params(&base, &params)
                    .context("Failed to build JIRA search URL")?;
                self.get_json(url.as_str()).await
            }
            .context("Failed to send search request to JIRA API")?;
            let page: JiraOffsetSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA search response",
            )
            .await?;

            reported = page.total.or(reported);
            let page_count = page.issues.len();
            // A page can be longer than asked for; never return more than the limit.
            let take = (effective_limit as usize).saturating_sub(all_issues.len());
            all_issues.extend(
                page.issues
                    .into_iter()
                    .take(take)
                    .map(|issue| listed_issue(issue, &page.names, fields)),
            );
            let counted_all = reported.is_some_and(|total| all_issues.len() >= total as usize);
            if page_count == 0 || counted_all {
                break;
            }
        }

        let (total, has_more) = listing_count(all_issues.len(), reached_limit, reported);
        Ok(JiraSearchResult {
            issues: all_issues,
            total,
            has_more,
        })
    }

    /// [`Self::search_issues`] on Jira Cloud: `POST /rest/api/3/search/jql`,
    /// paged by `nextPageToken`.
    async fn search_issues_by_token(
        &self,
        jql: &str,
        limit: u32,
        fields: &[String],
    ) -> Result<JiraSearchResult> {
        let url = format!("{}/rest/api/3/search/jql", self.instance_url);
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let requested = listing_fields(fields);
        let mut all_issues = Vec::new();
        let mut next_token: Option<String> = None;

        loop {
            let remaining = effective_limit.saturating_sub(all_issues.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let mut body = serde_json::json!({
                "jql": jql,
                "maxResults": page_size,
                "fields": requested
            });
            if !fields.is_empty() {
                body["expand"] = serde_json::Value::String("names".to_string());
            }
            if let Some(ref token) = next_token {
                body["nextPageToken"] = serde_json::Value::String(token.clone());
            }

            let response = self
                .post_json(&url, &body)
                .await
                .context("Failed to send search request to JIRA API")?;

            let page: JiraSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA search response",
            )
            .await?;

            let JiraSearchResponse {
                issues,
                names,
                next_page_token,
            } = page;
            let page_count = issues.len();
            all_issues.extend(
                issues
                    .into_iter()
                    .map(|issue| listed_issue(issue, &names, fields)),
            );

            next_token = next_page_token.filter(|_| page_count > 0);
            if next_token.is_none() {
                break;
            }
        }

        // The search returns no total, so one is asked for only when the limit
        // cut the results short.
        let returned = all_issues.len() as u32;
        let has_more = next_token.is_some();
        let total = if has_more {
            match self.approximate_count(jql).await {
                Ok(counted) => u32::try_from(counted.count)
                    .unwrap_or(u32::MAX)
                    .max(returned),
                Err(err) => {
                    tracing::debug!("Could not count the matching issues: {err:#}");
                    returned
                }
            }
        } else {
            returned
        };
        Ok(JiraSearchResult {
            issues: all_issues,
            total,
            has_more,
        })
    }

    /// Counts how many issues a JQL query matches, without fetching them: an
    /// estimate on Jira Cloud, the exact count on Server and Data Center.
    ///
    /// On Jira Cloud, `POST /rest/api/3/search/approximate-count`, once the
    /// query is checked ([`Self::validate_jql`]): Jira answers with an
    /// approximate count, 0 for an unknown field, project or value, and
    /// refuses unbounded JQL (a query with no restriction, such as a bare
    /// `ORDER BY`). Server and Data Center have no such endpoint;
    /// `POST /rest/api/2/search` with `maxResults: 0` returns no issues and
    /// the exact `total`.
    pub async fn count_issues(&self, jql: &str) -> Result<JiraIssueCount> {
        if self.auth_mode == AuthMode::Bearer {
            let response = self
                .post_json(
                    &self.jira_api_url("search"),
                    &serde_json::json!({ "jql": jql, "maxResults": 0 }),
                )
                .await
                .context("Failed to send count request to JIRA API")?;
            let page: JiraOffsetSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA count response",
            )
            .await?;
            let count = page
                .total
                .context("Jira's search response has no total to count")?;
            return Ok(JiraIssueCount {
                count: u64::from(count),
            });
        }
        self.validate_jql(jql).await?;
        self.approximate_count(jql).await
    }

    /// `POST /rest/api/3/search/approximate-count` on Jira Cloud, without
    /// checking the query: [`Self::count_issues`] checks it first, and a
    /// search that already checked it counts with this.
    pub(crate) async fn approximate_count(&self, jql: &str) -> Result<JiraIssueCount> {
        let url = format!("{}/rest/api/3/search/approximate-count", self.instance_url);
        let response = self
            .post_json(&url, &serde_json::json!({ "jql": jql }))
            .await
            .context("Failed to send count request to JIRA API")?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA count response",
        )
        .await
    }

    /// Searches Confluence content using CQL with auto-pagination.
    ///
    /// `GET /wiki/rest/api/search`, which returns search results (type,
    /// excerpt, URL, last change, the count of every match) rather than bare
    /// content. `limit` controls total results: 0 means unlimited. Pages are
    /// followed through the response's `_links.next` cursor.
    pub async fn search_confluence(
        &self,
        cql: &str,
        limit: u32,
        excerpt: SearchExcerpt,
    ) -> Result<ConfluenceSearchResults> {
        self.require_confluence_cloud(
            "Searching Confluence",
            ConfluenceServerDcGap::ResponseShape,
        )?;
        let effective_limit = if limit == 0 { u32::MAX } else { limit } as usize;
        let mut all_results = Vec::new();
        let mut seen = HashSet::new();
        let mut has_more = false;
        let mut total_size = None;

        let base = format!("{}/wiki/rest/api/search", self.instance_url);
        let page_size = if limit == 0 {
            PAGE_SIZE
        } else {
            limit.min(PAGE_SIZE)
        };
        let mut url = reqwest::Url::parse_with_params(
            &base,
            &[
                ("cql", cql),
                ("limit", &page_size.to_string()),
                ("excerpt", excerpt.api_value()),
                // `breadcrumbs` comes back empty, so the parent is read
                // from the ancestors and the container.
                (
                    "expand",
                    "content.space,content.ancestors,content.container",
                ),
            ],
        )
        .context("Failed to build Confluence search URL")?
        .to_string();

        loop {
            let response = self.get_json(&url).await?;

            let resp: ConfluenceCqlSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse Confluence search response",
            )
            .await?;
            if total_size.is_none() {
                total_size = resp.total_size;
            }
            let links = resp.links.unwrap_or_default();
            let web_base = links
                .base
                .unwrap_or_else(|| format!("{}/wiki", self.instance_url));

            let before = all_results.len();
            for entry in resp.results {
                let hit = confluence_search_hit(entry, &web_base);
                let key = search_hit_key(&hit);
                let listed = key.as_ref().is_some_and(|key| seen.contains(key));
                if all_results.len() >= effective_limit {
                    // A row already listed is no more.
                    if !listed {
                        has_more = true;
                        break;
                    }
                    continue;
                }
                if listed {
                    continue;
                }
                if let Some(key) = key {
                    seen.insert(key);
                }
                all_results.push(hit);
            }

            // Every request has to add a result, so a link that leads back to
            // rows already seen cannot keep the search running.
            let advanced = all_results.len() > before;
            match links.next {
                Some(next) if advanced && all_results.len() < effective_limit => {
                    url = confluence_next_url(&self.instance_url, &next);
                }
                Some(_) if all_results.len() >= effective_limit => {
                    has_more = true;
                    break;
                }
                _ => break,
            }
        }

        let total = all_results.len() as u32;
        Ok(ConfluenceSearchResults {
            results: all_results,
            total,
            has_more,
            total_size,
        })
    }

    /// Searches JIRA users by display name or email.
    ///
    /// `query` is matched server-side and case-insensitively: against the
    /// start of each word of `displayName` (`al` finds "Alice Smith", `lic`
    /// does not); a full `emailAddress` also finds its user. It is not a
    /// substring match on the display name. `limit` of `0`
    /// returns every match (paginating internally), otherwise the result
    /// is truncated. Inactive users and app/customer account types are
    /// included — callers that need only assignable atlassian-account
    /// users should filter on `active` and `account_type`.
    ///
    /// Note: many tenants strip `emailAddress` from search results due to
    /// GDPR / privacy settings, even when the user has an email on file.
    ///
    /// Server and Data Center (`GET /rest/api/2/user/search`) take the text
    /// as `username`, matched against the start of the user name, display
    /// name or email. They leave inactive users out unless asked, so
    /// `includeInactive=true` is sent to list them as Cloud does.
    pub async fn search_jira_users(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<JiraUserSearchResults> {
        let search_params: &[(&str, &str)] = match self.jira_user_id() {
            JiraUserId::AccountId => &[("query", query)],
            JiraUserId::UserName => &[("username", query), ("includeInactive", "true")],
        };
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all_results: Vec<JiraUserSearchResult> = Vec::new();
        let mut start_at: u32 = 0;

        loop {
            let remaining = effective_limit.saturating_sub(all_results.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let base = self.jira_api_url("user/search");
            let page_size_text = page_size.to_string();
            let start_at_text = start_at.to_string();
            let url = reqwest::Url::parse_with_params(
                &base,
                search_params.iter().copied().chain([
                    ("maxResults", page_size_text.as_str()),
                    ("startAt", start_at_text.as_str()),
                ]),
            )
            .context("Failed to build JIRA user search URL")?;

            let response = self.get_json(url.as_str()).await?;

            let page: Vec<JiraUserSearchEntry> = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA user search response",
            )
            .await?;

            let page_count = page.len() as u32;
            all_results.extend(page.into_iter().map(JiraUserSearchResult::from));

            // The API has no `isLast` / `next` envelope; when the page comes
            // back shorter than the page size, we've reached the end.
            if page_count < page_size {
                break;
            }
            start_at += page_count;
        }

        let count = all_results.len() as u32;
        Ok(JiraUserSearchResults {
            users: all_results,
            count,
        })
    }

    /// Searches the JIRA users who can be assigned an issue, or issues in one
    /// or more projects.
    ///
    /// One issue or project uses `GET /rest/api/3/user/assignable/search`;
    /// several projects use `.../user/assignable/multiProjectSearch`. `query`
    /// is matched like [`Self::search_jira_users`]'s; without it (and without
    /// `account_id`) every assignable user is listed. `account_id` checks one
    /// account: it is returned only if it can be assigned. A blank `query` or
    /// `account_id` counts as absent. `limit` of `0` returns every match.
    ///
    /// Jira takes each range of `startAt`..`startAt + maxResults`, up to the
    /// thousandth user, and only then drops the users who cannot be assigned,
    /// so neither a short page nor an empty one marks the end. The first page
    /// of 100 is read alone, since it answers an account check and often fills
    /// the limit; otherwise the other nine pages up to the thousandth user are
    /// read at once. Users are kept in page order, each once.
    ///
    /// Server and Data Center serve the same paths under `/rest/api/2`, with
    /// `username` for both the query and the one-user check (`account_id`
    /// holds a user name there). `username` matches the start of a user name,
    /// display name or email, so a check keeps only the user whose name it
    /// is. Their 7.6 and 8.20 references document `startAt`, but 9.12 and
    /// 9.17 document neither it nor more than 100 users a page, so pages are
    /// read one after another, ending at a short page, at the thousandth user,
    /// or at a page that brings no user not already seen (a server that
    /// ignores `startAt` sends the first page again).
    pub async fn search_assignable_jira_users(
        &self,
        scope: &AssignableScope,
        query: Option<&str>,
        account_id: Option<&str>,
        limit: u32,
    ) -> Result<JiraUserSearchResults> {
        let (endpoint, scope_param) = match scope {
            AssignableScope::Issue(key) => {
                let key = key.trim();
                if key.is_empty() {
                    anyhow::bail!("The issue key must not be empty");
                }
                ("search", ("issueKey", key.to_string()))
            }
            AssignableScope::Projects(keys) => match AssignableScope::project_keys(keys).as_slice()
            {
                [] => anyhow::bail!("Give at least one project key"),
                [key] => ("search", ("project", (*key).to_string())),
                keys => ("multiProjectSearch", ("projectKeys", keys.join(","))),
            },
        };
        let base = self.jira_api_url(&format!("user/assignable/{endpoint}"));
        let kind = self.jira_user_id();
        let query = query.filter(|q| !q.trim().is_empty());
        let account_id = account_id.map(str::trim).filter(|id| !id.is_empty());
        let mut params = vec![scope_param];
        match kind {
            JiraUserId::AccountId => {
                if let Some(query) = query {
                    params.push(("query", query.to_string()));
                }
                if let Some(account_id) = account_id {
                    params.push(("accountId", account_id.to_string()));
                }
            }
            JiraUserId::UserName => {
                if let Some(text) = account_id.or(query) {
                    params.push(("username", text.to_string()));
                }
            }
        }
        let effective_limit = if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        };

        // Adds a page's users not seen before (only the checked user, for a
        // check on Server/Data Center), and returns how many users of the page
        // were new and how many are kept.
        let mut users: Vec<JiraUserSearchResult> = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |page: Vec<JiraUserSearchEntry>| {
            let mut fresh = 0;
            for entry in page {
                if users.len() >= effective_limit {
                    break;
                }
                let user = JiraUserSearchResult::from(entry);
                if !seen.insert(user.id().to_string()) {
                    continue;
                }
                fresh += 1;
                let wanted = match (kind, account_id) {
                    (JiraUserId::UserName, Some(name)) => kind.matches(user.id(), name),
                    _ => true,
                };
                if wanted {
                    users.push(user);
                }
            }
            (fresh, users.len())
        };

        let first = self.assignable_users_page(&base, &params, 0).await?;
        let first_count = first.len() as u32;
        let (_, kept) = add(first);
        match kind {
            // One account ID matches one user at most, so the first page
            // answers it.
            JiraUserId::AccountId if kept < effective_limit && account_id.is_none() => {
                let rest = (PAGE_SIZE..ASSIGNABLE_RANGE)
                    .step_by(PAGE_SIZE as usize)
                    .map(|start_at| self.assignable_users_page(&base, &params, start_at));
                for page in futures::future::join_all(rest).await {
                    if add(page?).1 >= effective_limit {
                        break;
                    }
                }
            }
            JiraUserId::AccountId => {}
            JiraUserId::UserName => {
                let mut start_at = first_count;
                let mut done = kept >= effective_limit
                    || first_count < PAGE_SIZE
                    || (account_id.is_some() && kept > 0);
                while !done && start_at < ASSIGNABLE_RANGE {
                    let page = self.assignable_users_page(&base, &params, start_at).await?;
                    let page_count = page.len() as u32;
                    let (fresh, kept) = add(page);
                    done = kept >= effective_limit
                        || page_count < PAGE_SIZE
                        || fresh == 0
                        || (account_id.is_some() && kept > 0);
                    start_at += page_count;
                }
            }
        }

        let count = users.len() as u32;
        Ok(JiraUserSearchResults { users, count })
    }

    /// One page of an assignable-user search: `params` with `startAt` and a
    /// full `maxResults`.
    async fn assignable_users_page(
        &self,
        base: &str,
        params: &[(&str, String)],
        start_at: u32,
    ) -> Result<Vec<JiraUserSearchEntry>> {
        let start_at = start_at.to_string();
        let page_size = PAGE_SIZE.to_string();
        let paging = [("startAt", &start_at), ("maxResults", &page_size)];
        let url = reqwest::Url::parse_with_params(
            base,
            params
                .iter()
                .map(|(name, value)| (*name, value))
                .chain(paging),
        )
        .context("Failed to build JIRA assignable user search URL")?;
        let response = self.get_json(url.as_str()).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA assignable user search response",
        )
        .await
    }

    /// Searches Confluence users by display name. Confluence offers no search
    /// by email; [`Self::search_jira_users`] matches it.
    ///
    /// `limit` controls total results: 0 means unlimited. A `_links.next` link
    /// is followed when the response has one; without it, a full page is
    /// followed by a request starting after it.
    pub async fn search_confluence_users(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<ConfluenceUserSearchResults> {
        self.require_confluence_cloud(
            "Searching Confluence users",
            ConfluenceServerDcGap::CloudOnly,
        )?;
        let effective_limit = if limit == 0 { u32::MAX } else { limit } as usize;
        let mut all_results = Vec::new();
        let mut seen = HashSet::new();
        let mut start: u32 = 0;
        let mut next: Option<String> = None;

        // Confluence answers an empty search with a server error.
        if query.trim().is_empty() {
            anyhow::bail!("The user search text must not be empty");
        }
        let cql = format!("user.fullname~{}", cql_literal(query));

        loop {
            let remaining = effective_limit.saturating_sub(all_results.len());
            if remaining == 0 {
                break;
            }
            let page_size = u32::try_from(remaining).map_or(PAGE_SIZE, |r| r.min(PAGE_SIZE));

            let url = if let Some(next) = next.take() {
                confluence_next_url(&self.instance_url, &next)
            } else {
                let base = format!("{}/wiki/rest/api/search/user", self.instance_url);
                reqwest::Url::parse_with_params(
                    &base,
                    &[
                        ("cql", cql.as_str()),
                        ("limit", &page_size.to_string()),
                        ("start", &start.to_string()),
                    ],
                )
                .context("Failed to build Confluence user search URL")?
                .to_string()
            };

            let response = self.get_json(&url).await?;

            let resp: ConfluenceUserSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse Confluence user search response",
            )
            .await?;

            let page_count = resp.results.len() as u32;
            let full_page = resp.limit.map_or(page_size, |l| l.min(page_size));
            let before = all_results.len();
            for r in resp.results {
                let Some(user) = r.user else {
                    continue;
                };
                if all_results.len() >= effective_limit {
                    break;
                }
                let display_name = user.display_name.or(user.public_name).unwrap_or_default();
                // Some users have no account ID; they are told apart by the rest.
                let identity = match &user.account_id {
                    Some(id) => (Some(id.clone()), None),
                    None => (None, Some((display_name.clone(), user.email.clone()))),
                };
                if !seen.insert(identity) {
                    continue;
                }
                all_results.push(ConfluenceUserSearchResult {
                    account_id: user.account_id,
                    display_name,
                    email: user.email,
                });
            }

            // Every request has to add a user, as in `search_confluence`.
            if all_results.len() == before {
                break;
            }
            start += page_count;
            next = resp.links.and_then(|l| l.next);
            if next.is_none() && page_count < full_page {
                break;
            }
        }

        let total = all_results.len() as u32;
        Ok(ConfluenceUserSearchResults {
            users: all_results,
            total,
        })
    }

    /// Resolves a single JIRA user by account ID
    /// (`GET /rest/api/3/user?accountId=`).
    ///
    /// Failure-tolerant: an unknown / anonymised account (HTTP 404) or any
    /// other non-auth failure resolves to a stub record with `error` set rather
    /// than an `Err`, so a batch lookup never aborts for one bad ID. A `401`
    /// (bad credentials) is a hard error worth surfacing. Deactivated accounts
    /// come back from Atlassian as a real `200` record with `active: false`.
    ///
    /// Server and Data Center read `GET /rest/api/2/user?username=`, so
    /// `account_id` holds a user name there; a stub record echoes it as
    /// `name`.
    pub async fn get_jira_user(&self, account_id: &str) -> Result<JiraUserRecord> {
        let kind = self.jira_user_id();
        let url = reqwest::Url::parse_with_params(
            &self.jira_api_url("user"),
            &[(kind.param(), account_id)],
        )
        .context("Failed to build JIRA user get URL")?;

        let response = self.get_json(url.as_str()).await?;
        let status = response.status();

        if status.is_success() {
            let entry: JiraUserSearchEntry = response
                .json()
                .await
                .context("Failed to parse JIRA user get response")?;
            return Ok(JiraUserRecord {
                account_id: entry.account_id,
                name: entry.name,
                key: entry.key,
                display_name: entry.display_name,
                email_address: entry.email_address,
                active: Some(entry.active),
                account_type: entry.account_type,
                error: None,
            });
        }

        if status.as_u16() == 401 {
            let body = response.text().await.unwrap_or_default();
            return Err(AtlassianError::ApiRequestFailed { status: 401, body }.into());
        }

        let code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        let (account_id, name) = match kind {
            JiraUserId::AccountId => (account_id.to_string(), None),
            JiraUserId::UserName => (String::new(), Some(account_id.to_string())),
        };
        Ok(JiraUserRecord {
            account_id,
            name,
            key: None,
            display_name: None,
            email_address: None,
            active: None,
            account_type: None,
            error: Some(user_lookup_error(code, &body)),
        })
    }

    /// Resolves multiple JIRA users by account ID, concurrently.
    ///
    /// Each ID is fetched independently via [`Self::get_jira_user`]; per-ID
    /// failures become stub records, so the batch only errors on a genuine auth
    /// failure (or transport error). A value that cannot be an account ID
    /// (in none of the forms Atlassian accounts use) is not sent, and
    /// becomes a stub that says so. Results preserve request order.
    pub async fn get_jira_users(&self, account_ids: &[String]) -> Result<JiraUserGetResults> {
        // A value that cannot be an account ID is not sent; its stub says why.
        let lookups = account_ids.iter().map(|id| async move {
            if self.could_name_a_user(id) {
                return self.get_jira_user(id).await;
            }
            Ok(JiraUserRecord {
                account_id: id.clone(),
                name: None,
                key: None,
                display_name: None,
                email_address: None,
                active: None,
                account_type: None,
                error: Some(NOT_AN_ACCOUNT_ID.to_string()),
            })
        });
        let users = futures::future::join_all(lookups)
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        Ok(JiraUserGetResults { users })
    }

    /// Resolves a single Confluence user by account ID
    /// (`GET /wiki/rest/api/user?accountId=`).
    ///
    /// Failure-tolerant in the same way as [`Self::get_jira_user`]. The v1 user
    /// object has no `active` flag, so [`ConfluenceUserRecord::active`] is
    /// always `None`; `displayName` falls back to `publicName`.
    pub async fn get_confluence_user(&self, account_id: &str) -> Result<ConfluenceUserRecord> {
        self.require_confluence_cloud(
            "Looking up a Confluence user by account ID",
            ConfluenceServerDcGap::AccountIds,
        )?;
        let base = format!("{}/wiki/rest/api/user", self.instance_url);
        let url = reqwest::Url::parse_with_params(&base, &[("accountId", account_id)])
            .context("Failed to build Confluence user get URL")?;

        let response = self.get_json(url.as_str()).await?;
        let status = response.status();

        if status.is_success() {
            let entry: ConfluenceUserGetEntry = response
                .json()
                .await
                .context("Failed to parse Confluence user get response")?;
            return Ok(ConfluenceUserRecord {
                account_id: entry.account_id.unwrap_or_else(|| account_id.to_string()),
                display_name: entry.display_name.or(entry.public_name),
                email: entry.email,
                account_type: entry.account_type,
                active: None,
                error: None,
            });
        }

        if status.as_u16() == 401 {
            let body = response.text().await.unwrap_or_default();
            return Err(AtlassianError::ApiRequestFailed { status: 401, body }.into());
        }

        let code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        Ok(ConfluenceUserRecord {
            account_id: account_id.to_string(),
            display_name: None,
            email: None,
            account_type: None,
            active: None,
            error: Some(user_lookup_error(code, &body)),
        })
    }

    /// Resolves multiple Confluence users by account ID, concurrently.
    ///
    /// Behaves like [`Self::get_jira_users`]: per-ID failures become stub
    /// records; the batch only errors on a genuine auth / transport failure.
    pub async fn get_confluence_users(
        &self,
        account_ids: &[String],
    ) -> Result<ConfluenceUserGetResults> {
        self.require_confluence_cloud(
            "Looking up a Confluence user by account ID",
            ConfluenceServerDcGap::AccountIds,
        )?;
        // A value that cannot be an account ID is not sent; its stub says why.
        let lookups = account_ids.iter().map(|id| async move {
            if self.could_name_a_user(id) {
                return self.get_confluence_user(id).await;
            }
            Ok(ConfluenceUserRecord {
                account_id: id.clone(),
                display_name: None,
                email: None,
                account_type: None,
                active: None,
                error: Some(NOT_AN_ACCOUNT_ID.to_string()),
            })
        });
        let users = futures::future::join_all(lookups)
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        Ok(ConfluenceUserGetResults { users })
    }

    /// Lists agile boards with auto-pagination: [`Self::search_boards`]
    /// without a name.
    pub async fn get_boards(
        &self,
        project: Option<&str>,
        board_type: Option<&str>,
        limit: u32,
    ) -> Result<AgileBoardList> {
        self.search_boards(project, board_type, None, limit).await
    }

    /// Lists the agile boards that match the filters, with auto-pagination.
    ///
    /// `board_type` is one type or a comma-separated list (`scrum, kanban`),
    /// read by `board_types`: a list that names no type filters nothing,
    /// and an unknown type is an error before any request. `name` is sent as
    /// Jira's `name`, which keeps the boards whose name contains it, wholly or
    /// in part, as Jira matches it; a blank one filters nothing.
    pub async fn search_boards(
        &self,
        project: Option<&str>,
        board_type: Option<&str>,
        name: Option<&str>,
        limit: u32,
    ) -> Result<AgileBoardList> {
        let types = board_types(board_type)?;
        let name = text_filter(name);
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all_boards = Vec::new();
        let mut start_at: u32 = 0;
        let mut reported = None;
        let mut reached_limit = false;

        loop {
            let remaining = effective_limit.saturating_sub(all_boards.len() as u32);
            if remaining == 0 {
                reached_limit = true;
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let mut url = format!(
                "{}/rest/agile/1.0/board?maxResults={}&startAt={}",
                self.instance_url, page_size, start_at
            );
            if let Some(proj) = project {
                url.push_str(&format!("&projectKeyOrId={}", query_value(proj)));
            }
            if !types.is_empty() {
                url.push_str(&format!(
                    "&type={}",
                    query_list(types.iter().map(String::as_str))
                ));
            }
            if let Some(name) = name {
                url.push_str(&format!("&name={}", query_value(name)));
            }

            let response = self.get_json(&url).await?;

            let resp: AgileBoardListResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse board list response",
            )
            .await?;

            let page_count = resp.values.len() as u32;
            reported = resp.total.or(reported);
            for b in resp.values {
                let (project_key, project_id) = b
                    .location
                    .map_or((None, None), |l| (l.project_key, l.project_id));
                all_boards.push(AgileBoard {
                    id: b.id,
                    name: b.name,
                    board_type: b.board_type,
                    project_key,
                    project_id,
                });
            }

            if resp.is_last || page_count == 0 {
                break;
            }
            start_at += page_count;
        }

        let (total, has_more) = listing_count(all_boards.len(), reached_limit, reported);
        Ok(AgileBoardList {
            boards: all_boards,
            total,
            has_more,
        })
    }

    /// Lists issues on an agile board with auto-pagination.
    ///
    /// `fields` are field IDs requested on top of the standard listing
    /// fields, as for [`Self::search_issues`]. See
    /// `list_agile_issues` for the endpoint each deployment uses.
    pub async fn get_board_issues(
        &self,
        board_id: u64,
        jql: Option<&str>,
        limit: u32,
        fields: &[String],
    ) -> Result<JiraSearchResult> {
        self.list_agile_issues(
            &format!("board/{board_id}/issue"),
            jql,
            limit,
            fields,
            "board issues",
        )
        .await
    }

    /// Pages through a Jira Software issue listing (a board's or sprint's
    /// issues, or a board's backlog) up to `limit` (`0` for all).
    ///
    /// Jira Cloud marks the agile 1.0 listings deprecated in favour of the
    /// Jira Software API (`/rest/software/1.0/{path}`), which pages by
    /// `nextPageToken` and reports no `total`. Server and Data Center have
    /// only the agile 1.0 listings (`/rest/agile/1.0/{path}`, paged by
    /// `startAt`), so a client authenticated with a personal access token
    /// uses those, the same rule as [`Self::auth_identity`].
    ///
    /// Naming the fields keeps `description` out of the response unless it
    /// is asked for: both APIs render it as wiki markup, not ADF. `total` is
    /// the count the agile API reports, or the number returned when the
    /// software API reports none; `has_more` says the limit cut the listing.
    async fn list_agile_issues(
        &self,
        path: &str,
        jql: Option<&str>,
        limit: u32,
        fields: &[String],
        what: &str,
    ) -> Result<JiraSearchResult> {
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let requested = listing_fields(fields).join(",");
        let mut all_issues = Vec::new();
        let mut start_at: u32 = 0;
        let mut page_token: Option<String> = None;
        // Set when the limit is reached before the last page.
        let mut has_more = false;
        // The count the agile API reports; the software API sends none.
        let mut total: u32 = 0;
        let base = match self.auth_mode {
            AuthMode::Basic | AuthMode::OAuth => {
                format!("{}/rest/software/1.0/{path}", self.instance_url)
            }
            AuthMode::Bearer => format!("{}/rest/agile/1.0/{path}", self.instance_url),
        };

        loop {
            let remaining = effective_limit.saturating_sub(all_issues.len() as u32);
            if remaining == 0 {
                has_more = true;
                break;
            }
            let page_size = remaining.min(PAGE_SIZE).to_string();
            let start = start_at.to_string();

            let mut params: Vec<(&str, &str)> =
                vec![("maxResults", &page_size), ("fields", &requested)];
            match self.auth_mode {
                AuthMode::Basic | AuthMode::OAuth => {
                    if let Some(token) = &page_token {
                        params.push(("nextPageToken", token));
                    }
                }
                AuthMode::Bearer => params.push(("startAt", &start)),
            }
            if !fields.is_empty() {
                params.push(("expand", "names"));
            }
            if let Some(jql_str) = jql {
                params.push(("jql", jql_str));
            }
            let url = reqwest::Url::parse_with_params(&base, &params)
                .with_context(|| format!("Failed to build {what} URL"))?;

            let response = Self::ensure_success(self.get_json(url.as_str()).await?).await?;
            let parse_context = || format!("Failed to parse {what} response");

            let (issues, names, done) = match self.auth_mode {
                AuthMode::Basic | AuthMode::OAuth => {
                    let page: SoftwareIssuePage =
                        response.json().await.with_context(parse_context)?;
                    page_token = page.next_page_token;
                    (
                        page.issues,
                        page.names,
                        page.is_last || page_token.is_none(),
                    )
                }
                AuthMode::Bearer => {
                    let page: AgileIssueListResponse =
                        response.json().await.with_context(parse_context)?;
                    start_at += page.issues.len() as u32;
                    total = total.max(page.total);
                    // The agile listings report `total` but not always `isLast`.
                    let done = page.is_last || (page.total > 0 && start_at >= page.total);
                    (page.issues, page.names, done)
                }
            };

            let page_count = issues.len();
            // A page can be longer than asked for; never return more than the limit.
            let take = (effective_limit as usize).saturating_sub(all_issues.len());
            if page_count > take {
                has_more = true;
            }
            all_issues.extend(
                issues
                    .into_iter()
                    .take(take)
                    .map(|issue| listed_issue(issue, &names, fields)),
            );

            if has_more || done || page_count == 0 {
                break;
            }
        }

        Ok(JiraSearchResult {
            total: total.max(all_issues.len() as u32),
            issues: all_issues,
            has_more,
        })
    }

    /// Lists sprints for an agile board with auto-pagination.
    ///
    /// `state` is one state or a comma-separated list (`active, future`);
    /// each item is trimmed and empty ones dropped, and a list that names no
    /// state filters nothing.
    pub async fn get_sprints(
        &self,
        board_id: u64,
        state: Option<&str>,
        limit: u32,
    ) -> Result<AgileSprintList> {
        let states = list_items(state.into_iter().flat_map(|s| s.split(',')));
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all_sprints = Vec::new();
        let mut start_at: u32 = 0;
        let mut reported = None;
        let mut reached_limit = false;

        loop {
            let remaining = effective_limit.saturating_sub(all_sprints.len() as u32);
            if remaining == 0 {
                reached_limit = true;
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let mut url = format!(
                "{}/rest/agile/1.0/board/{}/sprint?maxResults={}&startAt={}",
                self.instance_url, board_id, page_size, start_at
            );
            if !states.is_empty() {
                url.push_str(&format!("&state={}", query_list(states.iter().copied())));
            }

            let response = self.get_json(&url).await?;

            let resp: AgileSprintListResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse sprint list response",
            )
            .await?;

            let page_count = resp.values.len() as u32;
            reported = resp.total.or(reported);
            all_sprints.extend(resp.values.into_iter().map(AgileSprint::from));

            if resp.is_last || page_count == 0 {
                break;
            }
            start_at += page_count;
        }

        let (total, has_more) = listing_count(all_sprints.len(), reached_limit, reported);
        Ok(AgileSprintList {
            sprints: all_sprints,
            total,
            has_more,
        })
    }

    /// Lists issues in an agile sprint with auto-pagination.
    ///
    /// `fields` are field IDs requested on top of the standard listing
    /// fields, as for [`Self::search_issues`]. See
    /// `list_agile_issues` for the endpoint each deployment uses.
    pub async fn get_sprint_issues(
        &self,
        sprint_id: u64,
        jql: Option<&str>,
        limit: u32,
        fields: &[String],
    ) -> Result<JiraSearchResult> {
        self.list_agile_issues(
            &format!("sprint/{sprint_id}/issue"),
            jql,
            limit,
            fields,
            "sprint issues",
        )
        .await
    }

    /// Moves issues into an agile sprint
    /// (`POST /rest/agile/1.0/sprint/{sprintId}/issue`), at most 50 issues
    /// per request, and reports the outcome for each issue.
    pub async fn add_issues_to_sprint(
        &self,
        sprint_id: u64,
        issue_keys: &[&str],
    ) -> Result<AgileIssueResults> {
        let url = format!(
            "{}/rest/agile/1.0/sprint/{}/issue",
            self.instance_url, sprint_id
        );
        self.agile_issue_batches(
            Method::POST,
            &url,
            issue_keys,
            None,
            &format!("added to sprint {sprint_id}"),
        )
        .await
    }

    /// Creates a new sprint on an agile board.
    pub async fn create_sprint(
        &self,
        board_id: u64,
        name: &str,
        start_date: Option<&str>,
        end_date: Option<&str>,
        goal: Option<&str>,
    ) -> Result<AgileSprint> {
        let url = format!("{}/rest/agile/1.0/sprint", self.instance_url);

        let mut body = serde_json::json!({
            "originBoardId": board_id,
            "name": name
        });
        if let Some(sd) = start_date {
            body["startDate"] = serde_json::Value::String(sd.to_string());
        }
        if let Some(ed) = end_date {
            body["endDate"] = serde_json::Value::String(ed.to_string());
        }
        if let Some(g) = goal {
            body["goal"] = serde_json::Value::String(g.to_string());
        }

        let create = Create::new(
            format!("The sprint {name:?} may have been created on board {board_id}"),
            format!(
                "with `jira sprint list --board-id {board_id} --state future --limit 0` (MCP: \
                 `jira_sprint_list` with `board_id: {board_id}`, `state: future` and `limit: 0`)"
            ),
        );
        let response = self.post_create(&url, &body, &create).await?;

        let entry: AgileSprintEntry = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse sprint create response",
            &create,
        )
        .await?;

        Ok(entry.into())
    }

    /// Updates an existing sprint, changing only the supplied fields.
    ///
    /// Jira's `PUT /rest/agile/1.0/sprint/{id}` replaces the whole sprint and
    /// nulls every field absent from the body; the `POST` form is the partial
    /// update.
    ///
    /// Jira changes only the name and goal of a closed sprint and ignores the
    /// rest while still answering with success, so a state or date change is
    /// checked against the sprint first and refused, with nothing sent, when
    /// the sprint is closed.
    pub async fn update_sprint(
        &self,
        sprint_id: u64,
        name: Option<&str>,
        state: Option<&str>,
        start_date: Option<&str>,
        end_date: Option<&str>,
        goal: Option<&str>,
    ) -> Result<()> {
        let url = format!("{}/rest/agile/1.0/sprint/{}", self.instance_url, sprint_id);

        // Setting a closed sprint's state to `closed` changes nothing, so it
        // is not among the fields Jira would ignore.
        let ignored_when_closed: Vec<&str> = [
            (state.filter(|s| *s != "closed"), "state"),
            (start_date, "start date"),
            (end_date, "end date"),
        ]
        .iter()
        .filter_map(|(value, field)| value.map(|_| *field))
        .collect();
        if !ignored_when_closed.is_empty()
            && self.sprint_state(&url).await.as_deref() == Some("closed")
        {
            anyhow::bail!(
                "Sprint {sprint_id} is closed: Jira changes only the name and goal of a closed \
                 sprint and would ignore the new {}. Nothing was sent; leave {} out to change \
                 the name or goal",
                ignored_when_closed.join(", "),
                if ignored_when_closed.len() == 1 {
                    "it"
                } else {
                    "them"
                }
            );
        }

        let mut body = serde_json::Map::new();
        if let Some(n) = name {
            body.insert("name".to_string(), serde_json::Value::String(n.to_string()));
        }
        if let Some(s) = state {
            body.insert(
                "state".to_string(),
                serde_json::Value::String(s.to_string()),
            );
        }
        if let Some(sd) = start_date {
            body.insert(
                "startDate".to_string(),
                serde_json::Value::String(sd.to_string()),
            );
        }
        if let Some(ed) = end_date {
            body.insert(
                "endDate".to_string(),
                serde_json::Value::String(ed.to_string()),
            );
        }
        if let Some(g) = goal {
            body.insert("goal".to_string(), serde_json::Value::String(g.to_string()));
        }

        let response = self
            .post_json(&url, &serde_json::Value::Object(body))
            .await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// The state of the sprint at `url`, or `None` when it cannot be read; the
    /// update that asked for it is then sent as asked, and Jira answers it.
    async fn sprint_state(&self, url: &str) -> Option<String> {
        let response = Self::ensure_success(self.get_json(url).await.ok()?)
            .await
            .ok()?;
        let sprint: AgileSprintEntry =
            Self::parse_json(response, "Failed to parse sprint response")
                .await
                .ok()?;
        Some(sprint.state)
    }

    /// Deletes a sprint.
    ///
    /// Issues `DELETE /rest/agile/1.0/sprint/{id}`.
    pub async fn delete_sprint(&self, sprint_id: u64) -> Result<()> {
        let url = self.sprint_delete_url(sprint_id);
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// The URL [`Self::delete_sprint`] sends its `DELETE` to.
    pub(crate) fn sprint_delete_url(&self, sprint_id: u64) -> String {
        format!("{}/rest/agile/1.0/sprint/{}", self.instance_url, sprint_id)
    }

    /// Lists a board's backlog in rank order, with auto-pagination.
    ///
    /// Jira Cloud serves the backlog from the Jira Software API
    /// (`/rest/software/1.0/board/{id}/backlog`, paged by token), where the
    /// agile 1.0 endpoint is deprecated. Server and Data Center have only the
    /// agile 1.0 endpoint (paged by offset), so a client authenticated with a
    /// personal access token uses that one (see `list_agile_issues`).
    pub async fn get_board_backlog(
        &self,
        board_id: u64,
        jql: Option<&str>,
        limit: u32,
    ) -> Result<JiraSearchResult> {
        self.list_agile_issues(
            &format!("board/{board_id}/backlog"),
            jql,
            limit,
            &[],
            "board backlog",
        )
        .await
    }

    /// Fetches a board's configuration: columns, filter, estimation and rank
    /// field.
    ///
    /// Jira names each column's statuses by ID only, so when a column holds
    /// any, Jira's status list is read next to give each its name and
    /// category. That lookup is best-effort: when it fails (logged as a
    /// warning), or does not hold a status, the status keeps its ID alone.
    pub async fn get_board_configuration(&self, board_id: u64) -> Result<AgileBoardConfig> {
        let url = format!(
            "{}/rest/agile/1.0/board/{}/configuration",
            self.instance_url, board_id
        );
        let response = self.get_json(&url).await?;
        let raw: AgileBoardConfigResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse board configuration response",
        )
        .await?;
        let has_statuses = raw
            .column_config
            .as_ref()
            .is_some_and(|config| config.columns.iter().any(|c| !c.statuses.is_empty()));
        let statuses = if has_statuses {
            self.status_lookup().await.unwrap_or_else(|err| {
                tracing::warn!(
                    "Could not read Jira's status list to name the board's statuses: {err:#}"
                );
                HashMap::new()
            })
        } else {
            HashMap::new()
        };
        let (columns, constraint_type) = match raw.column_config {
            Some(config) => (
                config
                    .columns
                    .into_iter()
                    .map(|column| AgileBoardColumn {
                        name: column.name,
                        statuses: column
                            .statuses
                            .into_iter()
                            .map(|status| {
                                let id = json_id(&status.id);
                                let (name, category) =
                                    statuses.get(&id).cloned().unwrap_or_default();
                                AgileBoardColumnStatus { id, name, category }
                            })
                            .collect(),
                        min: column.min,
                        max: column.max,
                    })
                    .collect(),
                config.constraint_type,
            ),
            None => (Vec::new(), None),
        };
        Ok(AgileBoardConfig {
            id: raw.id,
            name: raw.name,
            board_type: raw.board_type,
            location: raw.location,
            filter_id: raw.filter.map(|filter| json_id(&filter.id)),
            sub_query: raw.sub_query.and_then(|sub| sub.query),
            columns,
            constraint_type,
            estimation: raw.estimation.map(|estimation| {
                let (field_id, field_name) = estimation
                    .field
                    .map_or((None, None), |f| (f.field_id, f.display_name));
                AgileBoardEstimation {
                    estimation_type: estimation.estimation_type,
                    field_id,
                    field_name,
                }
            }),
            rank_field_id: raw.ranking.and_then(|r| r.rank_custom_field_id),
        })
    }

    /// Reads Jira's status list (every status in an active workflow) as a
    /// map from status ID to its name and category key.
    ///
    /// Jira Cloud serves it at `GET /rest/api/3/status`; Server and Data
    /// Center (a personal access token) serve only `/rest/api/2/status`, with
    /// the same shape.
    pub(crate) async fn status_lookup(
        &self,
    ) -> Result<HashMap<String, (Option<String>, Option<String>)>> {
        let url = self.jira_api_url("status");
        let response = self.get_json(&url).await?;
        let entries: Vec<JiraStatusEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse status list response",
        )
        .await?;
        Ok(entries
            .into_iter()
            .map(|entry| {
                (
                    json_id(&entry.id),
                    (
                        entry.name,
                        entry.status_category.and_then(|category| category.key),
                    ),
                )
            })
            .collect())
    }

    /// Lists the epics on a board with auto-pagination
    /// (`GET /rest/agile/1.0/board/{boardId}/epic`).
    ///
    /// `done` keeps only the epics that are done (`Some(true)`) or not done
    /// (`Some(false)`); `None` lists them all. `limit` 0 means no limit.
    pub async fn get_board_epics(
        &self,
        board_id: u64,
        done: Option<bool>,
        limit: u32,
    ) -> Result<AgileEpicList> {
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut epics = Vec::new();
        let mut start_at: u32 = 0;
        let mut reported = None;
        let mut reached_limit = false;

        loop {
            let remaining = effective_limit.saturating_sub(epics.len() as u32);
            if remaining == 0 {
                reached_limit = true;
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let mut url = format!(
                "{}/rest/agile/1.0/board/{}/epic?maxResults={}&startAt={}",
                self.instance_url, board_id, page_size, start_at
            );
            if let Some(done) = done {
                url.push_str(&format!("&done={done}"));
            }

            let response = self.get_json(&url).await?;
            let resp: AgileEpicListResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse board epic list response",
            )
            .await?;

            let page_count = resp.values.len() as u32;
            reported = resp.total.or(reported);
            // Jira can answer with more than was asked for; keep to the limit.
            for entry in resp.values.into_iter().take(remaining as usize) {
                epics.push(AgileEpic {
                    id: entry.id,
                    key: entry.key,
                    name: entry.name.filter(|name| !name.is_empty()),
                    summary: entry.summary,
                    color: entry.color.and_then(|color| color.key),
                    done: entry.done,
                });
            }

            if page_count > remaining {
                reached_limit = true;
                break;
            }
            if resp.is_last || page_count == 0 {
                break;
            }
            start_at += page_count;
        }

        let (total, has_more) = listing_count(epics.len(), reached_limit, reported);
        Ok(AgileEpicList {
            epics,
            total,
            has_more,
        })
    }

    /// Fetches one sprint by ID.
    pub async fn get_sprint(&self, sprint_id: u64) -> Result<AgileSprint> {
        let url = format!("{}/rest/agile/1.0/sprint/{}", self.instance_url, sprint_id);
        let response = self.get_json(&url).await?;
        let entry: AgileSprintEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse sprint response",
        )
        .await?;
        Ok(entry.into())
    }

    /// Moves issues to the backlog, taking them out of their active and future
    /// sprints (`POST /rest/agile/1.0/backlog/issue`).
    pub async fn move_issues_to_backlog(&self, issues: &[&str]) -> Result<AgileIssueResults> {
        let url = format!("{}/rest/agile/1.0/backlog/issue", self.instance_url);
        self.agile_issue_batches(Method::POST, &url, issues, None, "moved to the backlog")
            .await
    }

    /// Moves issues to one board's backlog, optionally ranked before or after
    /// another issue (`POST /rest/agile/1.0/backlog/{boardId}/issue`).
    pub async fn move_issues_to_board_backlog(
        &self,
        board_id: u64,
        issues: &[&str],
        position: Option<&RankPosition>,
    ) -> Result<AgileIssueResults> {
        let url = format!(
            "{}/rest/agile/1.0/backlog/{}/issue",
            self.instance_url, board_id
        );
        self.agile_issue_batches(
            Method::POST,
            &url,
            issues,
            position,
            "moved to the board's backlog",
        )
        .await
    }

    /// Moves issues from a board's backlog onto the board, optionally ranked
    /// before or after another issue (`POST /rest/agile/1.0/board/{boardId}/issue`).
    pub async fn move_issues_to_board(
        &self,
        board_id: u64,
        issues: &[&str],
        position: Option<&RankPosition>,
    ) -> Result<AgileIssueResults> {
        let url = format!(
            "{}/rest/agile/1.0/board/{}/issue",
            self.instance_url, board_id
        );
        self.agile_issue_batches(Method::POST, &url, issues, position, "moved onto the board")
            .await
    }

    /// Ranks issues before or after another issue
    /// (`PUT /rest/agile/1.0/issue/rank`), keeping their given order.
    pub async fn rank_issues(
        &self,
        issues: &[&str],
        position: &RankPosition,
    ) -> Result<AgileIssueResults> {
        let url = format!("{}/rest/agile/1.0/issue/rank", self.instance_url);
        self.agile_issue_batches(Method::PUT, &url, issues, Some(position), "ranked")
            .await
    }

    /// Sends `issues` to a move or rank endpoint in requests of at most
    /// [`AGILE_ISSUE_BATCH`] issues, and collects the outcome for each issue.
    ///
    /// Jira answers 204 when every issue of a request succeeded and 207 with
    /// a status per issue when only some did. Any other answer fails the call;
    /// the error then says how many issues earlier requests had already
    /// `done`, since those are not undone: the issues those requests carried,
    /// less any they did not do, which it names. A cancelled call
    /// ([`interrupt::requested`]) sends no further request, and fails with
    /// [`Cancelled`], which says the same.
    ///
    /// Ranking keeps the given order across requests: every batch ranked
    /// before an issue lands just after the batch before it, and a batch
    /// ranked after an issue goes after the last issue the batches before it
    /// placed (or after the requested issue, while none has been placed).
    async fn agile_issue_batches(
        &self,
        method: Method,
        url: &str,
        issues: &[&str],
        position: Option<&RankPosition>,
        done: &str,
    ) -> Result<AgileIssueResults> {
        let mut results = Vec::with_capacity(issues.len());
        let mut after_anchor: Option<String> = None;
        for (index, batch) in issues.chunks(AGILE_ISSUE_BATCH).enumerate() {
            if interrupt::requested() {
                if index == 0 {
                    return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
                }
                let sent = &issues[..index * AGILE_ISSUE_BATCH];
                let summary =
                    partial_batch_summary(&results, sent, issues.len(), done, "it was cancelled");
                return Err(Cancelled(format!(
                    "The request was cancelled, so jiraiya sent no further request: {summary}; \
                     the other {} were not sent",
                    issues.len() - sent.len()
                ))
                .into());
            }
            let mut body = serde_json::json!({ "issues": batch });
            match position {
                Some(RankPosition::Before(anchor)) => {
                    body["rankBeforeIssue"] = serde_json::Value::from(anchor.as_str());
                }
                Some(RankPosition::After(anchor)) => {
                    body["rankAfterIssue"] =
                        serde_json::Value::from(after_anchor.as_deref().unwrap_or(anchor.as_str()));
                }
                None => {}
            }
            let sent = async {
                let response = if method == Method::PUT {
                    self.put_json(url, &body).await?
                } else {
                    self.post_json(url, &body).await?
                };
                let response = Self::ensure_success(response).await?;
                if response.status() == reqwest::StatusCode::MULTI_STATUS {
                    let parsed: AgileIssueStatusResponse =
                        Self::parse_json(response, "Failed to parse per-issue results").await?;
                    Ok::<_, anyhow::Error>(Some(parsed.entries))
                } else {
                    Ok(None)
                }
            }
            .await;
            let entries = match sent {
                Ok(entries) => entries,
                Err(error) if index == 0 => return Err(error),
                Err(error) => {
                    let sent = &issues[..index * AGILE_ISSUE_BATCH];
                    return Err(error.context(partial_batch_summary(
                        &results,
                        sent,
                        issues.len(),
                        done,
                        "this request failed",
                    )));
                }
            };
            let batch_start = results.len();
            match entries {
                None => results.extend(batch.iter().map(|issue| AgileIssueResult {
                    issue: (*issue).to_string(),
                    ok: true,
                    errors: Vec::new(),
                })),
                Some(entries) => results.extend(entries.into_iter().map(agile_issue_result)),
            }
            // Chain after the last issue of this batch that Jira placed; one it
            // did not place is still wherever it was.
            if let Some(placed) = results[batch_start..].iter().rev().find(|r| r.ok) {
                after_anchor = Some(placed.issue.clone());
            }
        }
        let succeeded = results.iter().filter(|r| r.ok).count() as u32;
        let failed = results.len() as u32 - succeeded;
        Ok(AgileIssueResults {
            succeeded,
            failed,
            issues: results,
        })
    }

    /// Lists versions for a JIRA project.
    ///
    /// Uses the lightweight `GET /rest/api/3/project/{key}/versions` endpoint,
    /// which returns all versions in a single response without pagination.
    /// `released` and `archived` filters are applied client-side.
    pub async fn get_project_versions(
        &self,
        project_key: &str,
        released: Option<bool>,
        archived: Option<bool>,
    ) -> Result<JiraProjectVersionList> {
        let url = self.jira_api_url(&format!(
            "project/{}/versions",
            path_segment("project key", project_key)?
        ));

        let response = self.get_json(&url).await?;

        let entries: Vec<JiraProjectVersionEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse project versions response",
        )
        .await?;

        let versions: Vec<JiraProjectVersion> = entries
            .into_iter()
            .filter(|e| released.is_none_or(|r| e.released == r))
            .filter(|e| archived.is_none_or(|a| e.archived == a))
            .map(|e| JiraProjectVersion {
                id: e.id,
                name: e.name,
                description: e.description,
                project_key: project_key.to_string(),
                released: e.released,
                archived: e.archived,
                release_date: e.release_date,
                start_date: e.start_date,
            })
            .collect();

        let total = versions.len() as u32;
        Ok(JiraProjectVersionList { versions, total })
    }

    /// Creates a new version in a JIRA project.
    ///
    /// Validates `release_date` and `start_date` as `YYYY-MM-DD` client-side
    /// to surface clear errors before JIRA rejects the request with an
    /// opaque 400.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_project_version(
        &self,
        project_key: &str,
        name: &str,
        description: Option<&str>,
        release_date: Option<&str>,
        start_date: Option<&str>,
        released: bool,
        archived: bool,
    ) -> Result<JiraProjectVersion> {
        validate_iso_date(release_date, "release_date")?;
        validate_iso_date(start_date, "start_date")?;

        let url = self.jira_api_url("version");

        let mut body = serde_json::json!({
            "project": project_key,
            "name": name,
            "released": released,
            "archived": archived,
        });
        if let Some(d) = description {
            body["description"] = serde_json::Value::String(d.to_string());
        }
        if let Some(rd) = release_date {
            body["releaseDate"] = serde_json::Value::String(rd.to_string());
        }
        if let Some(sd) = start_date {
            body["startDate"] = serde_json::Value::String(sd.to_string());
        }

        let create = Create::new(
            format!("The version {name:?} may have been created in project {project_key}"),
            format!("with `jira version list --project {project_key}` (MCP: `jira_version_list`)"),
        );
        let response = self.post_create(&url, &body, &create).await?;

        let entry: JiraProjectVersionEntry = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse version create response",
            &create,
        )
        .await?;

        Ok(JiraProjectVersion {
            id: entry.id,
            name: entry.name,
            description: entry.description,
            project_key: project_key.to_string(),
            released: entry.released,
            archived: entry.archived,
            release_date: entry.release_date,
            start_date: entry.start_date,
        })
    }

    /// The URL of one project version.
    fn version_url(&self, version_id: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!(
            "version/{}",
            path_segment("version ID", version_id)?
        )))
    }

    /// Updates an existing project version — the shared backend for
    /// release / archive / rename.
    ///
    /// Sends only the `Some` fields; omitted fields keep their current value.
    /// To remove a date, use [`Self::edit_project_version`].
    #[allow(clippy::too_many_arguments)]
    pub async fn update_project_version(
        &self,
        version_id: &str,
        name: Option<&str>,
        description: Option<&str>,
        released: Option<bool>,
        release_date: Option<&str>,
        archived: Option<bool>,
        start_date: Option<&str>,
    ) -> Result<()> {
        self.edit_project_version(
            version_id,
            &JiraVersionEdit {
                name,
                description,
                released,
                archived,
                start_date: start_date.into(),
                release_date: release_date.into(),
                move_unfixed_issues_to: None,
            },
        )
        .await
    }

    /// Makes the changes of `edit` to a project version, in one
    /// `PUT /rest/api/3/version/{id}`.
    ///
    /// Only what `edit` changes is sent, and a date to remove is sent as
    /// `null`. Any new dates are validated first. Returns `()` (mirroring
    /// [`Self::update_sprint`]); the caller already knows the mutation it
    /// requested. When a date was to be removed, the version Jira answers
    /// with is read, and an answer that still has the date, or cannot be
    /// read, is an error.
    pub async fn edit_project_version(
        &self,
        version_id: &str,
        edit: &JiraVersionEdit<'_>,
    ) -> Result<()> {
        let body = version_edit_body(edit)?;
        let url = self.version_url(version_id)?;

        let response = self
            .put_json(&url, &serde_json::Value::Object(body))
            .await?;
        let response = Self::ensure_success(response).await?;

        check_version_dates_cleared(version_id, edit, response).await
    }

    /// Fetches one project version with its issue counts: the version
    /// (`GET /rest/api/3/version/{id}`), the issues that reference it
    /// (`.../relatedIssueCounts`) and how many are unresolved
    /// (`.../unresolvedIssueCount`), read concurrently.
    pub async fn get_project_version_details(
        &self,
        version_id: &str,
    ) -> Result<JiraVersionDetails> {
        let url = self.version_url(version_id)?;
        let related_url = format!("{url}/relatedIssueCounts");
        let (version, related, unresolved) = tokio::try_join!(
            async {
                let response = self.get_json(&url).await?;
                Self::parse_json::<JiraProjectVersionEntry>(
                    Self::ensure_success(response).await?,
                    "Failed to parse version response",
                )
                .await
            },
            async {
                let response = self.get_json(&related_url).await?;
                Self::parse_json::<JiraVersionRelatedCountsResponse>(
                    Self::ensure_success(response).await?,
                    "Failed to parse version related issue counts",
                )
                .await
            },
            self.get_version_unresolved_count(version_id),
        )?;

        Ok(JiraVersionDetails {
            id: version.id,
            name: version.name,
            description: version.description,
            project_id: version.project_id,
            released: version.released,
            archived: version.archived,
            overdue: version.overdue,
            release_date: version.release_date,
            start_date: version.start_date,
            issue_counts: JiraVersionIssueCounts {
                fixed: related.fixed,
                affected: related.affected,
                in_custom_fields: related.in_custom_fields,
                custom_fields: related
                    .custom_field_usage
                    .into_iter()
                    .map(|usage| JiraVersionCustomFieldCount {
                        field_id: format!("customfield_{}", usage.custom_field_id),
                        field_name: usage.field_name,
                        issues: usage.issues,
                    })
                    .collect(),
                issues: unresolved.issues,
                unresolved: unresolved.unresolved,
            },
        })
    }

    /// Counts a version's issues and its unresolved issues
    /// (`GET /rest/api/3/version/{id}/unresolvedIssueCount`).
    pub async fn get_version_unresolved_count(
        &self,
        version_id: &str,
    ) -> Result<JiraVersionUnresolvedCount> {
        let url = format!("{}/unresolvedIssueCount", self.version_url(version_id)?);
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse version unresolved issue count",
        )
        .await
    }

    /// Reads one project version (`GET /rest/api/{2|3}/version/{id}`),
    /// explaining a 404 as a missing version so `nothing was {done}`.
    async fn get_version_entry(
        &self,
        version_id: &str,
        done: &str,
    ) -> Result<JiraProjectVersionEntry> {
        let target = format!("version {version_id}");
        let url = self.version_url(version_id)?;
        let response = self.get_json(&url).await?;
        let response = Self::ensure_success(response).await.map_err(|err| {
            crate::atlassian::delete_target::missing_target_of(err, &target, done)
        })?;
        Self::parse_json(response, "Failed to parse version response").await
    }

    /// Marks a version released (optionally on `release_date` and/or moving
    /// unresolved issues to `move_unfixed_issues_to`), after counting its
    /// unresolved issues.
    ///
    /// With `require_resolved`, a version that still has unresolved issues,
    /// or whose issues cannot be counted, is refused and nothing is changed.
    /// With `move_unfixed_issues_to` (a numeric target version ID), the target
    /// version is read first so its `self` URI can be sent as
    /// `moveUnfixedIssuesTo` in `PUT /rest/api/{2|3}/version/{id}`, and the
    /// outcome records `moved_unresolved_issues` and `moved_to`. Without
    /// either, the version is released and the outcome warns when unresolved
    /// issues remain or could not be counted.
    pub async fn release_project_version(
        &self,
        version_id: &str,
        release_date: Option<&str>,
        require_resolved: bool,
        move_unfixed_issues_to: Option<&str>,
    ) -> Result<JiraVersionRelease> {
        let (_, outcome, url, body) = self
            .prepare_release_project_version(
                version_id,
                release_date,
                require_resolved,
                move_unfixed_issues_to,
                false,
            )
            .await?;
        let response = self.put_json(&url, &body).await?;
        Self::ensure_success(response).await?;
        Ok(outcome)
    }

    /// Dry-run counterpart of [`Self::release_project_version`]: validates
    /// inputs, reads `version_id` (so a missing version fails the dry run and
    /// an existing one is named), reads any `move_unfixed_issues_to` target,
    /// counts unresolved issues, and returns the `PUT` request that would be
    /// sent without mutating anything.
    pub async fn preview_release_project_version(
        &self,
        version_id: &str,
        release_date: Option<&str>,
        require_resolved: bool,
        move_unfixed_issues_to: Option<&str>,
    ) -> Result<JiraVersionReleasePreview> {
        let version_id = version_id.trim();
        let (version, release, url, body) = self
            .prepare_release_project_version(
                version_id,
                release_date,
                require_resolved,
                move_unfixed_issues_to,
                true,
            )
            .await?;
        Ok(JiraVersionReleasePreview {
            version: version.unwrap_or_else(|| format!("version {version_id}")),
            release,
            path: self.path_of(&url),
            body,
        })
    }

    async fn prepare_release_project_version(
        &self,
        version_id: &str,
        release_date: Option<&str>,
        require_resolved: bool,
        move_unfixed_issues_to: Option<&str>,
        read_source: bool,
    ) -> Result<(
        Option<String>,
        JiraVersionRelease,
        String,
        serde_json::Value,
    )> {
        let version_id = version_id.trim();
        validate_iso_date(release_date, "release_date")?;
        let url = self.version_url(version_id)?;
        if require_resolved && move_unfixed_issues_to.is_some() {
            anyhow::bail!(
                "Pass --require-resolved or --move-unfixed-issues-to (MCP: `require_resolved` \
                 or `move_unfixed_issues_to`), not both"
            );
        }
        let move_target_id = match move_unfixed_issues_to {
            Some(to) => {
                let num = numeric_version_id(to, "unfixed issues")?;
                if version_id == num.to_string() || version_id.parse::<u64>().ok() == Some(num) {
                    anyhow::bail!("Cannot move unfixed issues of version {version_id} to itself");
                }
                Some(num.to_string())
            }
            None => None,
        };

        let source_name = if read_source {
            let source = self.get_version_entry(version_id, "released").await?;
            Some(crate::atlassian::delete_target::named_version(
                &source.id,
                &source.name,
            ))
        } else {
            None
        };

        let move_target = match move_target_id {
            Some(to_id) => {
                let target = self.get_version_entry(&to_id, "released").await?;
                let self_uri = target
                    .self_url
                    .filter(|u| !u.trim().is_empty())
                    .map_or_else(|| self.version_url(&to_id), Ok)?;
                let target_name =
                    crate::atlassian::delete_target::named_version(&target.id, &target.name);
                Some((to_id, target_name, self_uri))
            }
            None => None,
        };

        let count_result = self.get_version_unresolved_count(version_id).await;
        let (outcome, move_self_uri) = if let Some((to_id, target_name, self_uri)) = move_target {
            let outcome = match count_result {
                Ok(count) => JiraVersionRelease {
                    unresolved_issues: Some(0),
                    moved_unresolved_issues: Some(count.unresolved),
                    moved_to: Some(to_id),
                    moved_to_name: Some(target_name),
                    warning: None,
                },
                Err(err) => JiraVersionRelease {
                    unresolved_issues: None,
                    moved_unresolved_issues: None,
                    moved_to: Some(to_id),
                    moved_to_name: Some(target_name),
                    warning: Some(format!(
                        "Could not count the unresolved issues of version {version_id}: {err:#}"
                    )),
                },
            };
            (outcome, Some(self_uri))
        } else {
            let outcome = match count_result {
                Ok(count) if count.unresolved > 0 => {
                    if require_resolved {
                        anyhow::bail!(
                            "Refusing to release version {version_id}: {} of its {} issues are \
                             unresolved. Resolve them or move them to another version first, or \
                             release without requiring resolved issues.",
                            count.unresolved,
                            count.issues
                        );
                    }
                    JiraVersionRelease {
                        unresolved_issues: Some(count.unresolved),
                        warning: Some(format!(
                            "Version {version_id} still has {} unresolved issue{}.",
                            count.unresolved,
                            if count.unresolved == 1 { "" } else { "s" }
                        )),
                        ..JiraVersionRelease::default()
                    }
                }
                Ok(_) => JiraVersionRelease {
                    unresolved_issues: Some(0),
                    ..JiraVersionRelease::default()
                },
                Err(err) if require_resolved => {
                    return Err(err.context(format!(
                        "Could not count the unresolved issues of version {version_id}, so it was \
                         not released"
                    )));
                }
                Err(err) => JiraVersionRelease {
                    warning: Some(format!(
                        "Could not count the unresolved issues of version {version_id}: {err:#}"
                    )),
                    ..JiraVersionRelease::default()
                },
            };
            (outcome, None)
        };

        let edit = JiraVersionEdit {
            released: Some(true),
            release_date: release_date.into(),
            move_unfixed_issues_to: move_self_uri.as_deref(),
            ..JiraVersionEdit::default()
        };
        let body = serde_json::Value::Object(version_edit_body(&edit)?);
        Ok((source_name, outcome, url, body))
    }

    /// Checks the version IDs for [`Self::merge_project_version`] without
    /// sending anything, returning `(version_id, move_issues_to)` ready for
    /// the URL path: `version_id` must be a valid path segment, `move_issues_to`
    /// must be a numeric version ID, and a version cannot be merged into itself.
    pub fn check_version_merge<'a>(
        &self,
        version_id: &'a str,
        move_issues_to: &str,
    ) -> Result<(&'a str, u64)> {
        let id = version_id.trim();
        path_segment("version ID", id)?;
        let target = numeric_version_id(move_issues_to, "issues")?;
        if id == target.to_string() || id.parse::<u64>().ok() == Some(target) {
            anyhow::bail!("Cannot merge version {id} into itself");
        }
        Ok((id, target))
    }

    /// The URL of [`Self::merge_project_version`], with both IDs checked and
    /// `version_id` percent-encoded as one path segment.
    pub(crate) fn version_merge_url(
        &self,
        version_id: &str,
        move_issues_to: &str,
    ) -> Result<String> {
        let (id, target) = self.check_version_merge(version_id, move_issues_to)?;
        Ok(format!("{}/mergeto/{target}", self.version_url(id)?))
    }

    /// Merges `version_id` into `move_issues_to`
    /// (`PUT /rest/api/3/version/{id}/mergeto/{moveIssuesTo}`, or
    /// `/rest/api/2/...` on Server and Data Center).
    ///
    /// Jira completes the merge by permanently deleting `version_id` and
    /// replacing occurrences of it in `fixVersion` with `move_issues_to`;
    /// occurrences in `affectedVersion` are cleared.
    pub async fn merge_project_version(
        &self,
        version_id: &str,
        move_issues_to: &str,
    ) -> Result<()> {
        let url = self.version_merge_url(version_id, move_issues_to)?;
        let response = self.put_empty(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Checks the moves for [`Self::delete_project_version`] without
    /// sending anything, so a caller can refuse bad input before asking for
    /// confirmation (or on a dry run): each target must be a numeric version
    /// ID, each custom field a custom field ID named once, and custom field
    /// moves need Jira Cloud.
    pub fn check_version_delete(
        &self,
        move_fix_issues_to: Option<&str>,
        move_affected_issues_to: Option<&str>,
        move_custom_fields: &[(String, String)],
    ) -> Result<()> {
        self.version_delete_moves(
            move_fix_issues_to,
            move_affected_issues_to,
            move_custom_fields,
        )
        .map(|_| ())
    }

    /// The checked moves of a version delete: the fix and affected targets
    /// and the `(custom field, target)` numbers.
    fn version_delete_moves(
        &self,
        move_fix_issues_to: Option<&str>,
        move_affected_issues_to: Option<&str>,
        move_custom_fields: &[(String, String)],
    ) -> Result<VersionDeleteMoves> {
        if self.auth_mode == AuthMode::Bearer && !move_custom_fields.is_empty() {
            anyhow::bail!(
                "Moving custom field values when deleting a version needs Jira Cloud: the \
                 Server and Data Center endpoint moves only fix and affected versions. \
                 Nothing was deleted."
            );
        }
        let fix = move_fix_issues_to
            .map(|v| numeric_version_id(v, "fix versions"))
            .transpose()?;
        let affected = move_affected_issues_to
            .map(|v| numeric_version_id(v, "affected versions"))
            .transpose()?;
        let mut custom_fields: Vec<(u64, u64)> = Vec::new();
        for (field, to) in move_custom_fields {
            let id = custom_field_number(field)?;
            if custom_fields.iter().any(|(seen, _)| *seen == id) {
                anyhow::bail!("Custom field customfield_{id} is named more than once");
            }
            custom_fields.push((id, numeric_version_id(to, field.trim())?));
        }
        Ok(VersionDeleteMoves {
            fix,
            affected,
            custom_fields,
        })
    }

    /// The request of [`Self::delete_project_version`], with the moves
    /// checked.
    pub(crate) fn version_delete_request(
        &self,
        version_id: &str,
        move_fix_issues_to: Option<&str>,
        move_affected_issues_to: Option<&str>,
        move_custom_fields: &[(String, String)],
    ) -> Result<PlannedRequest> {
        let mut url = self.version_url(version_id)?;
        let moves = self.version_delete_moves(
            move_fix_issues_to,
            move_affected_issues_to,
            move_custom_fields,
        )?;
        Ok(match self.auth_mode {
            AuthMode::Basic | AuthMode::OAuth => {
                let mut body = serde_json::Map::new();
                if let Some(v) = moves.fix {
                    body.insert("moveFixIssuesTo".to_string(), v.into());
                }
                if let Some(v) = moves.affected {
                    body.insert("moveAffectedIssuesTo".to_string(), v.into());
                }
                if !moves.custom_fields.is_empty() {
                    let replacements = moves
                        .custom_fields
                        .iter()
                        .map(
                            |(field, to)| serde_json::json!({"customFieldId": field, "moveTo": to}),
                        )
                        .collect();
                    body.insert(
                        "customFieldReplacementList".to_string(),
                        serde_json::Value::Array(replacements),
                    );
                }
                url.push_str("/removeAndSwap");
                PlannedRequest {
                    method: "POST",
                    url,
                    body: Some(serde_json::Value::Object(body)),
                }
            }
            AuthMode::Bearer => {
                let mut params = Vec::new();
                if let Some(v) = moves.fix {
                    params.push(format!("moveFixIssuesTo={v}"));
                }
                if let Some(v) = moves.affected {
                    params.push(format!("moveAffectedIssuesTo={v}"));
                }
                if !params.is_empty() {
                    url.push('?');
                    url.push_str(&params.join("&"));
                }
                PlannedRequest {
                    method: "DELETE",
                    url,
                    body: None,
                }
            }
        })
    }

    /// Deletes a project version, optionally moving the issues that
    /// reference it to other versions first.
    ///
    /// `move_fix_issues_to` and `move_affected_issues_to` are target version
    /// IDs for issues whose Fix versions or Affects versions hold the
    /// version; `move_custom_fields` pairs a version-picker custom field
    /// (`customfield_<n>` or `<n>`) with a target version ID. References
    /// without a target are cleared. The moves are checked as
    /// [`Self::check_version_delete`] does before anything is sent.
    ///
    /// On Jira Cloud this is `POST /rest/api/3/version/{id}/removeAndSwap`,
    /// which also swaps custom fields; `DELETE /rest/api/3/version/{id}` is
    /// deprecated there. A client authenticated with a personal access token
    /// (Server or Data Center) keeps the `DELETE` form, whose query takes no
    /// custom fields, so `move_custom_fields` is refused there.
    ///
    /// With a move, a failure that may have left the version deleted says so.
    pub async fn delete_project_version(
        &self,
        version_id: &str,
        move_fix_issues_to: Option<&str>,
        move_affected_issues_to: Option<&str>,
        move_custom_fields: &[(String, String)],
    ) -> Result<()> {
        let request = self.version_delete_request(
            version_id,
            move_fix_issues_to,
            move_affected_issues_to,
            move_custom_fields,
        )?;
        let swaps = move_fix_issues_to.is_some()
            || move_affected_issues_to.is_some()
            || !move_custom_fields.is_empty();
        let unconfirmed = swaps.then(|| {
            Create::new(
                format!(
                    "Version {version_id} may have been deleted, with its issues moved as asked"
                ),
                format!(
                    "with `jira version show {version_id}` (MCP: `jira_version_get`), which \
                     finds no version once it is deleted"
                ),
            )
        });
        let sent = match request.body {
            Some(body) => self.post_json(&request.url, &body).await,
            None => self.delete(&request.url).await,
        };
        let response = sent.map_err(|error| match &unconfirmed {
            Some(unconfirmed) => unconfirmed.send_failed(error),
            None => error,
        })?;

        match &unconfirmed {
            Some(unconfirmed) => Self::ensure_created(response, unconfirmed).await?,
            None => Self::ensure_success(response).await?,
        };

        Ok(())
    }

    /// Lists the components of a JIRA project.
    ///
    /// `GET /rest/api/3/project/{key}/components`.
    pub async fn get_project_components(&self, project_key: &str) -> Result<Vec<JiraComponent>> {
        let url = self.jira_api_url(&format!(
            "project/{}/components",
            path_segment("project key", project_key)?
        ));
        let response = self.get_json(&url).await?;
        let entries: Vec<JiraComponentEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse project components response",
        )
        .await?;
        Ok(entries.into_iter().map(JiraComponent::from).collect())
    }

    /// The URL of one project component.
    pub(crate) fn component_url(&self, component_id: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!(
            "component/{}",
            path_segment("component ID", component_id)?
        )))
    }

    /// Deletes a JIRA component.
    ///
    /// `DELETE /rest/api/3/component/{id}`. Issues that reference the component
    /// can be reassigned via `moveIssuesTo` (another component id).
    pub async fn delete_component(
        &self,
        component_id: &str,
        move_issues_to: Option<&str>,
    ) -> Result<()> {
        let url = self.component_delete_url(component_id, move_issues_to)?;
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// The URL [`Self::delete_component`] sends its `DELETE` to.
    pub(crate) fn component_delete_url(
        &self,
        component_id: &str,
        move_issues_to: Option<&str>,
    ) -> Result<String> {
        let mut url = self.component_url(component_id)?;
        if let Some(target) = move_issues_to {
            url.push_str("?moveIssuesTo=");
            url.push_str(&query_value(target));
        }
        Ok(url)
    }

    /// Lists links on a JIRA issue.
    pub async fn get_issue_links(&self, key: &str) -> Result<Vec<JiraIssueLink>> {
        let url = format!("{}?fields=issuelinks", self.issue_url(key)?);

        let response = self.get_json(&url).await?;

        let resp: JiraIssueLinksResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse issue links response",
        )
        .await?;

        let mut links = Vec::new();
        for entry in resp.fields.issuelinks {
            if let Some(inward) = entry.inward_issue {
                links.push(JiraIssueLink {
                    id: entry.id.clone(),
                    link_type: entry.link_type.name.clone(),
                    direction: "inward".to_string(),
                    linked_issue_key: inward.key,
                    linked_issue_summary: inward.fields.and_then(|f| f.summary).unwrap_or_default(),
                });
            }
            if let Some(outward) = entry.outward_issue {
                links.push(JiraIssueLink {
                    id: entry.id,
                    link_type: entry.link_type.name,
                    direction: "outward".to_string(),
                    linked_issue_key: outward.key,
                    linked_issue_summary: outward
                        .fields
                        .and_then(|f| f.summary)
                        .unwrap_or_default(),
                });
            }
        }

        Ok(links)
    }

    /// Lists remote (external URL) issue links on a JIRA issue.
    ///
    /// Endpoint: `GET /rest/api/3/issue/{key}/remotelink` — returns a bare
    /// JSON array (not a wrapped `{ links: [...] }` envelope).
    pub async fn get_remote_issue_links(&self, key: &str) -> Result<Vec<JiraRemoteIssueLink>> {
        let url = format!("{}/remotelink", self.issue_url(key)?);

        let response = self.get_json(&url).await?;

        let entries: Vec<JiraRemoteIssueLinkEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse remote issue links response",
        )
        .await?;

        let mut links = Vec::with_capacity(entries.len());
        for entry in entries {
            // JIRA returns the remote link id as a number; normalize to String
            // so callers don't have to care about the wire shape.
            let id = match entry.id {
                serde_json::Value::String(s) => s,
                serde_json::Value::Number(n) => n.to_string(),
                other => {
                    return Err(anyhow::anyhow!(
                        "unexpected remote link id type in response: {other:?}"
                    ));
                }
            };
            let application = entry.application.and_then(|a| {
                if a.app_type.is_none() && a.name.is_none() {
                    None
                } else {
                    Some(JiraRemoteIssueLinkApplication {
                        app_type: a.app_type,
                        name: a.name,
                    })
                }
            });
            links.push(JiraRemoteIssueLink {
                id,
                global_id: entry.global_id,
                application,
                relationship: entry.relationship,
                object: JiraRemoteIssueLinkObject {
                    url: entry.object.url,
                    title: entry.object.title,
                    summary: entry.object.summary,
                    icon: entry.object.icon.map(|i| JiraRemoteIssueLinkIcon {
                        url: i.url,
                        title: i.title,
                    }),
                },
            });
        }
        Ok(links)
    }

    /// Creates (or, when `global_id` matches an existing link, updates) a
    /// remote (external-URL) link on a JIRA issue.
    ///
    /// Issues `POST /rest/api/3/issue/{key}/remotelink`. Returns the link's id
    /// (normalized to `String`, since JIRA returns it as a number) and whether
    /// Jira updated an existing link (`200 OK`) rather than creating one
    /// (`201 Created`). An update replaces the whole link: a field left out of
    /// the request is removed.
    pub async fn create_remote_issue_link(
        &self,
        key: &str,
        url: &str,
        title: &str,
        summary: Option<&str>,
        relationship: Option<&str>,
        global_id: Option<&str>,
    ) -> Result<JiraRemoteLinkWrite> {
        self.create_remote_issue_link_with_application(
            key,
            url,
            title,
            summary,
            relationship,
            global_id,
            None,
        )
        .await
    }

    /// Like [`Self::create_remote_issue_link`], with optional `application`
    /// metadata (e.g., `type: "com.atlassian.confluence"` so Jira places the
    /// link in the issue's Confluence pages panel).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_remote_issue_link_with_application(
        &self,
        key: &str,
        url: &str,
        title: &str,
        summary: Option<&str>,
        relationship: Option<&str>,
        global_id: Option<&str>,
        application: Option<&JiraRemoteIssueLinkApplication>,
    ) -> Result<JiraRemoteLinkWrite> {
        let endpoint = format!("{}/remotelink", self.issue_url(key)?);
        let body =
            remote_issue_link_body(url, title, summary, relationship, global_id, application);

        // With a global ID, Jira updates the link that has it, so the request
        // can be repeated.
        let create = global_id.is_none().then(|| {
            Create::new(
                format!("The remote link to {url:?} may have been added to {key}"),
                format!("with `jira link remote list {key}` (MCP: `jira_link_remote_list`)"),
            )
        });
        let response = self
            .post_json(&endpoint, &body)
            .await
            .map_err(|error| match &create {
                Some(create) => create.send_failed(error),
                None => error,
            })?;

        let response = match &create {
            Some(create) => Self::ensure_created(response, create).await?,
            None => Self::ensure_success(response).await?,
        };
        let updated = response.status() == reqwest::StatusCode::OK;
        let created: JiraRemoteLinkCreateResponse =
            Self::parse_json(response, "Failed to parse remote link create response")
                .await
                .map_err(|error| match &create {
                    Some(create) => create.response_unread(error),
                    None => error,
                })?;

        let id = match created.id {
            serde_json::Value::String(s) => s,
            serde_json::Value::Number(n) => n.to_string(),
            other => {
                return Err(anyhow::anyhow!(
                    "unexpected remote link id type in create response: {other:?}"
                ));
            }
        };
        Ok(JiraRemoteLinkWrite { id, updated })
    }

    /// Resolves a Confluence Cloud page's canonical URL and title for linking
    /// to a Jira issue.
    ///
    /// Issues `GET /wiki/api/v2/pages/{page_id}`. Falls back to
    /// `{instance_url}/wiki/pages/viewpage.action?pageId={id}` if the response
    /// omits `_links.webui`.
    pub async fn resolve_confluence_page_link(
        &self,
        page_id: &str,
    ) -> Result<ConfluenceRemoteLinkTarget> {
        self.require_confluence_cloud(
            "Linking a Confluence page to a Jira issue",
            ConfluenceServerDcGap::V1Form,
        )?;
        let url = format!(
            "{}/wiki/api/v2/pages/{}",
            self.instance_url(),
            path_segment("page ID", page_id.trim())?
        );
        let response = self
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence page metadata")?;
        #[derive(serde::Deserialize)]
        struct PageLinkLinks {
            #[serde(default)]
            webui: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct PageLinkResponse {
            id: String,
            title: String,
            #[serde(rename = "_links", default)]
            links: Option<PageLinkLinks>,
        }
        let page: PageLinkResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Confluence page metadata",
        )
        .await?;

        let base = self.instance_url().trim_end_matches('/');
        let page_url = match page.links.and_then(|l| l.webui).filter(|w| !w.is_empty()) {
            Some(webui) if webui.starts_with("http://") || webui.starts_with("https://") => webui,
            Some(webui) if webui == "/wiki" || webui.starts_with("/wiki/") => {
                format!("{base}{webui}")
            }
            Some(webui) if webui.starts_with('/') => format!("{base}/wiki{webui}"),
            Some(webui) => format!("{base}/wiki/{webui}"),
            None => format!("{base}/wiki/pages/viewpage.action?pageId={}", page.id),
        };

        Ok(ConfluenceRemoteLinkTarget {
            page_id: page.id,
            url: page_url,
            title: page.title,
        })
    }

    /// Links a Jira issue to a resolved Confluence page so it appears in the
    /// issue's Confluence pages panel.
    ///
    /// Sets `application.type = "com.atlassian.confluence"`,
    /// `application.name` (defaulting to `"System Confluence"`),
    /// `relationship` (defaulting to `"Wiki Page"`), and `globalId`
    /// (`appId=<app_id>&pageId=<page_id>` when `app_id` is given, or
    /// `pageId=<page_id>` otherwise).
    pub async fn link_confluence_page(
        &self,
        key: &str,
        target: &ConfluenceRemoteLinkTarget,
        summary: Option<&str>,
        relationship: Option<&str>,
        app_id: Option<&str>,
        application_name: Option<&str>,
    ) -> Result<JiraRemoteLinkWrite> {
        let application = confluence_remote_link_application(application_name);
        let global_id = confluence_remote_link_global_id(&target.page_id, app_id);
        let relationship = relationship.unwrap_or(CONFLUENCE_DEFAULT_RELATIONSHIP);
        self.create_remote_issue_link_with_application(
            key,
            &target.url,
            &target.title,
            summary,
            Some(relationship),
            Some(&global_id),
            Some(&application),
        )
        .await
    }

    /// Deletes a remote (external-URL) link from a JIRA issue by its link id.
    ///
    /// Issues `DELETE /rest/api/3/issue/{key}/remotelink/{linkId}`.
    pub async fn delete_remote_issue_link(&self, key: &str, link_id: &str) -> Result<()> {
        let url = format!(
            "{}/remotelink/{}",
            self.issue_url(key)?,
            path_segment("remote link ID", link_id)?
        );
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Lists available issue link types.
    pub async fn get_link_types(&self) -> Result<Vec<JiraLinkType>> {
        let url = self.jira_api_url("issueLinkType");
        let response = self.get_json(&url).await?;
        let resp: JiraLinkTypesResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse link types response",
        )
        .await?;
        Ok(resp
            .issue_link_types
            .into_iter()
            .map(|t| JiraLinkType {
                id: t.id,
                name: t.name,
                inward: t.inward,
                outward: t.outward,
            })
            .collect())
    }

    /// Creates a link between two JIRA issues.
    pub async fn create_issue_link(
        &self,
        type_name: &str,
        inward_key: &str,
        outward_key: &str,
    ) -> Result<()> {
        let url = self.jira_api_url("issueLink");
        let body = issue_link_body(type_name, inward_key, outward_key, None)?;
        let response = self.post_json(&url, &body).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Creates a link between two JIRA issues with a comment, in one request.
    /// Jira Cloud has been seen to add the comment to the inward issue, though
    /// Atlassian's description of the operation names the outward one
    /// ([JRACLOUD-98338](https://jira.atlassian.com/browse/JRACLOUD-98338)).
    ///
    /// Jira answers with no body, so the comment's ID is not known. It also
    /// takes a request for a link that exists, and adds the comment again, so
    /// a failure that may have left the comment added says so. When it refused
    /// a comment with `400`, it was seen to create the link all the same,
    /// though the description says it does not.
    ///
    /// On a Jira Service Management project the comment is an ordinary one,
    /// which customers can see; this method does not check for that.
    pub async fn create_issue_link_with_comment(
        &self,
        type_name: &str,
        inward_key: &str,
        outward_key: &str,
        comment: &ValidatedAdfDocument,
    ) -> Result<()> {
        self.require_jira_cloud(ISSUE_LINK_COMMENT, ServerDcGap::RichText)?;
        let url = self.jira_api_url("issueLink");
        let body = issue_link_body(type_name, inward_key, outward_key, Some(comment))?;
        let create = Create::new(
            format!("The comment may have been added to {inward_key}, with the link"),
            format!(
                "with `jira comment list {inward_key}` (MCP: `jira_comment` with `action: list`)"
            ),
        );
        let sent = async {
            let response = self.post_create(&url, &body, &create).await?;
            Self::ensure_created(response, &create).await
        };
        sent.await
            .map_err(|error| commented_link_refused(inward_key, error))?;
        Ok(())
    }

    /// Removes an issue link by ID.
    pub async fn remove_issue_link(&self, link_id: &str) -> Result<()> {
        let url = self.jira_api_url(&format!("issueLink/{}", path_segment("link ID", link_id)?));
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Sets the parent of a JIRA issue (e.g., links a Story to its Epic, a
    /// Sub-task to its Story, or any issue to a parent of a hierarchy-allowed
    /// type).
    pub async fn set_issue_parent(&self, issue_key: &str, parent_key: &str) -> Result<()> {
        self.require_jira_cloud("Setting a Jira issue's parent", ServerDcGap::CloudOnlyField)?;
        let url = self.issue_url(issue_key)?;
        let body = serde_json::json!({"fields": {"parent": {"key": parent_key}}});
        let response = self.put_json(&url, &body).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Removes the parent of a JIRA issue, taking a story out of its epic.
    ///
    /// Sends `{"fields": {"parent": null}}`. Jira Cloud refuses it for a
    /// sub-task, which must have a parent, and accepts it as a no-op for an
    /// issue without one. (The `update` form, `{"parent": [{"set": null}]}`, is
    /// answered with success and changes nothing.)
    pub async fn remove_issue_parent(&self, issue_key: &str) -> Result<()> {
        self.require_jira_cloud(
            "Removing a Jira issue's parent",
            ServerDcGap::CloudOnlyField,
        )?;
        let url = self.issue_url(issue_key)?;
        let body = serde_json::json!({"fields": {"parent": null}});
        let response = self.put_json(&url, &body).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// The request of [`Self::modify_issue_labels`].
    pub(crate) fn issue_labels_request(
        &self,
        key: &str,
        add: &[String],
        remove: &[String],
    ) -> Result<PlannedRequest> {
        let mut ops: Vec<serde_json::Value> = Vec::with_capacity(add.len() + remove.len());
        for label in add {
            ops.push(serde_json::json!({ "add": label }));
        }
        for label in remove {
            ops.push(serde_json::json!({ "remove": label }));
        }
        Ok(PlannedRequest {
            method: "PUT",
            url: self.issue_url(key)?,
            body: Some(serde_json::json!({ "update": { "labels": ops } })),
        })
    }

    /// Incrementally adds and/or removes labels on a JIRA issue.
    ///
    /// Issues `PUT /rest/api/3/issue/{key}` with the `update` verb
    /// (`{"update": {"labels": [{"add": …}, {"remove": …}]}}`), so labels not
    /// mentioned are preserved — unlike a full-array `fields.labels` replace
    /// (which `jira write --set labels=…` performs).
    pub async fn modify_issue_labels(
        &self,
        key: &str,
        add: &[String],
        remove: &[String],
    ) -> Result<()> {
        let request = self.issue_labels_request(key, add, remove)?;
        let body = request.body.unwrap_or_default();
        let response = self.put_json(&request.url, &body).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Reads the labels of a JIRA issue, in the order Jira lists them.
    ///
    /// `GET /rest/api/3/issue/{key}?fields=labels`.
    pub async fn get_issue_labels(&self, key: &str) -> Result<Vec<String>> {
        #[derive(serde::Deserialize, Default)]
        struct Fields {
            #[serde(default)]
            labels: Option<Vec<String>>,
        }
        #[derive(serde::Deserialize)]
        struct Issue {
            #[serde(default)]
            fields: Fields,
        }
        let url = format!("{}?fields=labels", self.issue_url(key)?);
        let response = self.get_json(&url).await?;
        let issue: Issue = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue labels",
        )
        .await?;
        Ok(issue.fields.labels.unwrap_or_default())
    }

    /// Resolves a JIRA issue key to its numeric ID.
    pub async fn get_issue_id(&self, key: &str) -> Result<String> {
        let url = format!("{}?fields=", self.issue_url(key)?);
        let response = self.get_json(&url).await?;
        let resp: JiraIssueIdResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse issue ID response",
        )
        .await?;
        Ok(resp.id)
    }

    /// Reads where an issue stands in the hierarchy: its project, its parent,
    /// and its issue type with whether it is a sub-task type and its level.
    ///
    /// `GET /rest/api/3/issue/{key}?fields=issuetype,project,parent`.
    pub async fn get_issue_place(&self, key: &str) -> Result<JiraIssuePlace> {
        let url = format!("{}?fields=issuetype,project,parent", self.issue_url(key)?);
        let response = self.get_json(&url).await?;
        let resp: JiraIssuePlaceResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue type response",
        )
        .await?;
        Ok(resp.into())
    }

    /// Reads an issue's summary and sub-tasks, so a delete can name what it
    /// would remove with the issue.
    pub async fn get_issue_subtasks(&self, key: &str) -> Result<JiraIssueSubtasks> {
        let url = format!("{}?fields=summary,subtasks", self.issue_url(key)?);
        let response = self.get_json(&url).await?;
        let resp: JiraIssueSubtasksResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue sub-tasks response",
        )
        .await?;
        Ok(resp.into())
    }

    /// Fetches a development status summary (counts per category) for a JIRA issue.
    ///
    /// Uses the DevStatus summary endpoint. Returns counts and providers (each
    /// carrying both the `applicationType` instance-type key and its display
    /// name) for each category (pull requests, branches, repositories).
    pub async fn get_dev_status_summary(&self, key: &str) -> Result<JiraDevStatusSummary> {
        let issue_id = self.get_issue_id(key).await?;
        let url = format!(
            "{}/rest/dev-status/1.0/issue/summary?issueId={}",
            self.instance_url,
            query_value(&issue_id)
        );
        let response = self.get_json(&url).await?;
        let resp: DevStatusSummaryResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse DevStatus summary response",
        )
        .await?;

        fn extract_count(cat: Option<DevStatusSummaryCategory>) -> JiraDevStatusCount {
            match cat {
                Some(c) => JiraDevStatusCount {
                    count: c.overall.map_or(0, |o| o.count),
                    // The `byInstanceType` map is keyed by the instance-type
                    // identifier (e.g. "github", "stash", "bitbucket") — this
                    // key, not the human-readable `name` ("Bitbucket Server"),
                    // is what the detail endpoint expects as `applicationType`.
                    // Keep the key as `instance_type` for provider auto-discovery
                    // in `get_dev_status`, and the value's `name` for display,
                    // falling back to the key when the API omits a name.
                    providers: c
                        .by_instance_type
                        .into_iter()
                        .filter(|(k, _)| !k.is_empty())
                        .map(|(k, v)| JiraDevProvider {
                            name: v
                                .get("name")
                                .and_then(|n| n.as_str())
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&k)
                                .to_string(),
                            instance_type: k,
                        })
                        .collect(),
                },
                None => JiraDevStatusCount {
                    count: 0,
                    providers: Vec::new(),
                },
            }
        }

        Ok(JiraDevStatusSummary {
            pullrequest: extract_count(resp.summary.pullrequest),
            branch: extract_count(resp.summary.branch),
            repository: extract_count(resp.summary.repository),
        })
    }

    /// Fetches development status (PRs, branches, repositories) for a JIRA issue.
    ///
    /// Uses the DevStatus API which requires the numeric issue ID. The key is
    /// resolved automatically via [`get_issue_id`](Self::get_issue_id).
    ///
    /// If `application_type` is `None`, discovers available providers via the
    /// summary endpoint and queries each one. If `Some`, queries only that
    /// provider (e.g., "GitHub", "bitbucket", "stash").
    pub async fn get_dev_status(
        &self,
        key: &str,
        data_type: Option<&str>,
        application_type: Option<&str>,
    ) -> Result<JiraDevStatus> {
        let issue_id = self.get_issue_id(key).await?;

        let app_types: Vec<String> = if let Some(app) = application_type {
            vec![app.to_string()]
        } else {
            // Discover available providers via the summary endpoint. The
            // `instance_type` key — not the display name — is what the detail
            // endpoint expects as `applicationType`.
            let summary = self.get_dev_status_summary(key).await?;
            let mut providers: Vec<String> = Vec::new();
            for p in summary
                .pullrequest
                .providers
                .into_iter()
                .chain(summary.branch.providers)
                .chain(summary.repository.providers)
            {
                if !providers.contains(&p.instance_type) {
                    providers.push(p.instance_type);
                }
            }
            if providers.is_empty() {
                providers.push("GitHub".to_string());
            }
            providers
        };

        let data_types: Vec<&str> = match data_type {
            Some(dt) => vec![dt],
            None => vec!["pullrequest", "branch", "repository"],
        };

        let mut status = JiraDevStatus {
            pull_requests: Vec::new(),
            branches: Vec::new(),
            repositories: Vec::new(),
        };

        for app in &app_types {
            for dt in &data_types {
                let url = format!(
                    "{}/rest/dev-status/1.0/issue/detail?issueId={}&applicationType={}&dataType={}",
                    self.instance_url,
                    query_value(&issue_id),
                    query_value(app),
                    query_value(dt)
                );
                let response = self.get_json(&url).await?;
                let resp: DevStatusResponse = Self::parse_json(
                    Self::ensure_success(response).await?,
                    "Failed to parse DevStatus response",
                )
                .await?;

                for detail in resp.detail {
                    for pr in detail.pull_requests {
                        status.pull_requests.push(JiraDevPullRequest {
                            id: pr.id,
                            name: pr.name,
                            status: pr.status,
                            url: pr.url,
                            repository_name: pr.repository_name,
                            source_branch: pr.source.map(|s| s.branch).unwrap_or_default(),
                            destination_branch: pr
                                .destination
                                .map(|d| d.branch)
                                .unwrap_or_default(),
                            author: pr.author.map(|a| a.name),
                            reviewers: pr.reviewers.into_iter().map(|r| r.name).collect(),
                            comment_count: pr.comment_count,
                            last_update: pr.last_update,
                        });
                    }
                    for branch in detail.branches {
                        status.branches.push(JiraDevBranch {
                            name: branch.name,
                            url: branch.url,
                            repository_name: branch.repository_name,
                            create_pr_url: branch.create_pr_url,
                            last_commit: branch.last_commit.map(Self::convert_commit),
                        });
                    }
                    for repo in detail.repositories {
                        status.repositories.push(JiraDevRepository {
                            name: repo.name,
                            url: repo.url,
                            commits: repo.commits.into_iter().map(Self::convert_commit).collect(),
                        });
                    }
                }
            }
        }

        Ok(status)
    }

    /// Converts an internal `DevStatusCommit` to a public `JiraDevCommit`.
    fn convert_commit(c: DevStatusCommit) -> JiraDevCommit {
        JiraDevCommit {
            id: c.id,
            display_id: c.display_id,
            message: c.message,
            author: c.author.map(|a| a.name),
            timestamp: c.author_timestamp,
            url: c.url,
            file_count: c.file_count,
            merge: c.merge,
        }
    }

    /// Gets attachment metadata for a JIRA issue.
    pub async fn get_attachments(&self, key: &str) -> Result<Vec<JiraAttachment>> {
        let url = format!("{}?fields=attachment", self.issue_url(key)?);

        let response = self.get_json(&url).await?;

        let resp: JiraAttachmentIssueResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse attachment response",
        )
        .await?;

        Ok(resp
            .fields
            .attachment
            .into_iter()
            .map(JiraAttachment::from)
            .collect())
    }

    /// Uploads one or more files as attachments to a JIRA issue.
    ///
    /// Streams each file body — files are never fully buffered in memory. All
    /// files ride a single multipart POST (JIRA accepts repeated `file` parts),
    /// and the endpoint returns metadata for every created attachment.
    ///
    /// Sends `X-Atlassian-Token: no-check` (Atlassian's XSRF opt-out required
    /// on this endpoint).
    pub async fn upload_attachments(
        &self,
        key: &str,
        files: &[PathBuf],
    ) -> Result<Vec<JiraAttachment>> {
        let files: Vec<_> = files
            .iter()
            .map(|file| (UploadSource::on_disk(file), None))
            .collect();
        self.upload_attachment_files(key, &files).await
    }

    /// [`Self::upload_attachments`], sending what was read from each file
    /// when it was checked.
    pub(crate) async fn upload_checked_attachments(
        &self,
        key: &str,
        files: &[CheckedFile],
    ) -> Result<Vec<JiraAttachment>> {
        let files: Vec<_> = files
            .iter()
            .map(|file| (UploadSource::checked(file), None))
            .collect();
        self.upload_attachment_files(key, &files).await
    }

    /// [`Self::upload_attachments`], attaching each file under the name given
    /// with it, which need not be one a local file can have.
    pub(crate) async fn upload_attachments_named(
        &self,
        key: &str,
        files: &[(PathBuf, String)],
    ) -> Result<Vec<JiraAttachment>> {
        let files: Vec<_> = files
            .iter()
            .map(|(file, name)| (UploadSource::on_disk(file), Some(name.clone())))
            .collect();
        self.upload_attachment_files(key, &files).await
    }

    /// Posts `files` as attachments of the issue `key`.
    async fn upload_attachment_files(
        &self,
        key: &str,
        files: &[(UploadSource<'_>, Option<String>)],
    ) -> Result<Vec<JiraAttachment>> {
        let url = format!("{}/attachments", self.issue_url(key)?);

        let names: Vec<String> = files
            .iter()
            .map(|(file, name)| match name {
                Some(name) => format!("{name:?}"),
                None => format!(
                    "{:?}",
                    file.path
                        .file_name()
                        .unwrap_or(file.path.as_os_str())
                        .to_string_lossy()
                ),
            })
            .collect();
        let create = Create::new(
            format!(
                "The attachment(s) {} may have been added to {key}",
                names.join(", ")
            ),
            format!("with `jira attachment list {key}` (MCP: `jira_attachment_list`)"),
        );
        let response = self
            .post_multipart(
                &url,
                || attachments_form(files),
                &[("X-Atlassian-Token", "no-check")],
            )
            .await
            .map_err(|error| create.send_failed(error))?;

        let entries: Vec<JiraAttachmentEntry> = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse attachment upload response",
            &create,
        )
        .await?;

        Ok(entries.into_iter().map(JiraAttachment::from).collect())
    }

    /// Reads the Media Services reference of Jira attachment `attachment_id`:
    /// the `id` (and empty `collection`) an ADF `media` node embeds it with.
    ///
    /// Jira's REST API names it only in the redirect that
    /// `GET /rest/api/3/attachment/content/{id}` answers with, so this sends
    /// that request without following the redirect and reads its `Location`
    /// ([`parse_media_location`]). The file itself is never downloaded, and
    /// the `Location` (whose query carries a short-lived media token) is never
    /// shown. Jira Cloud only: Server and Data Center have no media IDs.
    pub async fn get_attachment_media_ref(&self, attachment_id: &str) -> Result<MediaRef> {
        self.require_jira_cloud("Reading an attachment's media ID", ServerDcGap::CloudOnly)?;
        let url = self.jira_api_url(&format!(
            "attachment/content/{}",
            path_segment("attachment ID", attachment_id)?
        ));
        let response = self
            .send_via_with(
                Method::GET,
                &url,
                "GET",
                Redirects::Keep,
                || Ok(()),
                |request| std::future::ready(Ok(request)),
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            anyhow::bail!(
                "Jira served attachment {attachment_id} directly instead of redirecting to \
                 its media file, so it names no media ID"
            );
        }
        if !status.is_redirection() {
            Self::ensure_success(response).await?;
            anyhow::bail!("Jira answered {status} for the content of attachment {attachment_id}");
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Jira redirected the content of attachment {attachment_id} without a \
                     `Location`"
                )
            })?;
        parse_media_location(location)
            .with_context(|| format!("Failed to read the media ID of attachment {attachment_id}"))
    }

    /// Deletes a JIRA attachment by ID.
    ///
    /// `DELETE /rest/api/3/attachment/{id}` — permanent (JIRA has no trash).
    pub async fn delete_attachment(&self, attachment_id: &str) -> Result<()> {
        let url = self.attachment_delete_url(attachment_id)?;
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// The URL [`Self::delete_attachment`] sends its `DELETE` to.
    pub(crate) fn attachment_delete_url(&self, attachment_id: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!(
            "attachment/{}",
            path_segment("attachment ID", attachment_id)?
        )))
    }

    /// Gets the changelog of a JIRA issue, oldest first, at most `limit`
    /// entries (`0` for all).
    ///
    /// On Jira Cloud this pages `GET /rest/api/3/issue/{key}/changelog`.
    /// Server and Data Center have no changelog endpoint: they read the whole
    /// history from `GET /rest/api/2/issue/{key}?expand=changelog` and cut it
    /// to `limit`. Their authors have no account ID.
    pub async fn get_changelog(&self, key: &str, limit: u32) -> Result<Vec<JiraChangelogEntry>> {
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let issue_url = self.issue_url(key)?;
        if self.auth_mode == AuthMode::Bearer {
            let url = format!("{issue_url}?fields=summary&expand=changelog");
            let response = self.get_json(&url).await?;
            let issue: JiraExpandedChangelogIssue = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse changelog response",
            )
            .await?;
            let Some(changelog) = issue.changelog else {
                return Ok(Vec::new());
            };
            let returned = changelog.histories.len();
            if let Some(total) = changelog.total {
                if total as usize > returned && effective_limit as usize > returned {
                    tracing::warn!(
                        "Jira returned {returned} of the {total} changelog entries of {key}, and \
                         Server and Data Center cannot page them; the rest are not shown"
                    );
                }
            }
            return Ok(changelog
                .histories
                .into_iter()
                .take(effective_limit as usize)
                .map(changelog_entry)
                .collect());
        }
        let mut all_entries = Vec::new();
        let mut start_at: u32 = 0;

        loop {
            let remaining = effective_limit.saturating_sub(all_entries.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let url = format!("{issue_url}/changelog?maxResults={page_size}&startAt={start_at}");

            let response = self.get_json(&url).await?;

            let resp: JiraChangelogResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse changelog response",
            )
            .await?;

            let page_count = resp.values.len() as u32;
            all_entries.extend(resp.values.into_iter().map(changelog_entry));

            if resp.is_last || page_count == 0 {
                break;
            }
            start_at += page_count;
        }

        Ok(all_entries)
    }

    /// Lists all JIRA field definitions.
    pub async fn get_fields(&self) -> Result<Vec<JiraField>> {
        let url = self.jira_api_url("field");

        let response = self.get_json(&url).await?;

        let entries: Vec<JiraFieldEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse field list response",
        )
        .await?;

        Ok(entries
            .into_iter()
            .map(|f| {
                let (raw_type, raw_custom) = match f.schema {
                    Some(s) => (s.schema_type, s.custom),
                    None => (None, None),
                };
                JiraField {
                    id: f.id,
                    name: f.name,
                    custom: f.custom,
                    schema_type: map_schema_type(raw_type, raw_custom.as_deref()),
                    schema_custom: raw_custom,
                    project_id: f.scope.and_then(|scope| scope.project?.id),
                }
            })
            .collect())
    }

    /// Lists the IDs of every context of a JIRA custom field.
    pub async fn get_field_contexts(&self, field_id: &str) -> Result<Vec<String>> {
        Ok(self
            .field_contexts(field_id)
            .await?
            .into_iter()
            .map(|c| c.id)
            .collect())
    }

    /// Every context of a custom field, following `startAt` through all pages.
    async fn field_contexts(&self, field_id: &str) -> Result<Vec<JiraFieldContextEntry>> {
        self.require_jira_cloud(
            "Reading a Jira field's contexts and options",
            ServerDcGap::CloudOnly,
        )?;
        let url = format!(
            "{}/rest/api/3/field/{}/context",
            self.instance_url,
            path_segment("field ID", field_id)?
        );
        self.offset_pages(&url, "field contexts").await
    }

    /// Every value of a `startAt`-paged listing whose pages are
    /// `{"values": [...], "isLast": ..., "total": ...}`.
    async fn offset_pages<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        what: &str,
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        for _ in 0..MAX_OFFSET_PAGES {
            let page_url = format!("{url}?startAt={}&maxResults={PAGE_SIZE}", all.len());
            let response = self.get_json(&page_url).await?;
            let page: JiraOffsetPage<T> = Self::ensure_success(response)
                .await?
                .json()
                .await
                .with_context(|| format!("Failed to parse {what} response"))?;
            let count = page.values.len();
            all.extend(page.values);
            // A page that says neither whether it is the last nor how many
            // there are is taken to be the only one.
            let reached_total = page.total.is_none_or(|total| all.len() as u64 >= total);
            if count == 0 || page.is_last.unwrap_or(reached_total) {
                return Ok(all);
            }
        }
        anyhow::bail!(
            "Incomplete listing of {what}: Jira still reported more after {MAX_OFFSET_PAGES} pages"
        )
    }

    /// Lists every option of a JIRA custom field in one of its contexts.
    ///
    /// When `context_id` is `None`, a field with a single context uses it; a
    /// field with several is an error that lists them, since their options
    /// can differ.
    pub async fn get_field_options(
        &self,
        field_id: &str,
        context_id: Option<&str>,
    ) -> Result<Vec<JiraFieldOption>> {
        self.require_jira_cloud(
            "Reading a Jira field's contexts and options",
            ServerDcGap::CloudOnly,
        )?;
        let ctx = if let Some(id) = context_id {
            id.to_string()
        } else {
            let contexts = self.field_contexts(field_id).await?;
            match contexts.as_slice() {
                [] => anyhow::bail!(
                    "No contexts found for field \"{field_id}\". \
                     Use --context-id to specify one explicitly."
                ),
                [only] => only.id.clone(),
                several => {
                    let listed = several
                        .iter()
                        .map(|c| match &c.name {
                            Some(name) => format!("  {}  {name}", c.id),
                            None => format!("  {}", c.id),
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    anyhow::bail!(
                        "Field \"{field_id}\" has {} contexts, whose options can differ; \
                         choose one with --context-id (MCP: `context_id`):\n{listed}",
                        several.len()
                    );
                }
            }
        };

        let url = format!(
            "{}/rest/api/3/field/{}/context/{}/option",
            self.instance_url,
            path_segment("field ID", field_id)?,
            path_segment("context ID", &ctx)?
        );
        let options: Vec<JiraFieldOptionEntry> = self.offset_pages(&url, "field options").await?;
        Ok(field_options(options))
    }

    /// Lists JIRA projects: [`Self::search_projects`] without a query.
    pub async fn get_projects(&self, limit: u32) -> Result<JiraProjectList> {
        self.search_projects(None, limit).await
    }

    /// Lists the JIRA projects whose key or name matches `query`; a blank or
    /// absent one lists every project.
    ///
    /// Jira Cloud pages `GET /rest/api/3/project/search` and does the
    /// matching (`query`: a literal string, case-insensitive). Server and
    /// Data Center answer `GET /rest/api/2/project` with every project at
    /// once and take no query, so the projects whose key or name contains it,
    /// in any case, are picked here, then the limit is applied; `total` is the
    /// number that match.
    pub async fn search_projects(
        &self,
        query: Option<&str>,
        limit: u32,
    ) -> Result<JiraProjectList> {
        let query = text_filter(query);
        if self.auth_mode == AuthMode::Bearer {
            return self.get_projects_unpaged(query, limit).await;
        }
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all_projects = Vec::new();
        let mut start_at: u32 = 0;
        let mut reported = None;
        let mut reached_limit = false;

        loop {
            let remaining = effective_limit.saturating_sub(all_projects.len() as u32);
            if remaining == 0 {
                reached_limit = true;
                break;
            }
            let page_size = remaining.min(PAGE_SIZE);

            let mut url = format!(
                "{}/rest/api/3/project/search?maxResults={}&startAt={}&expand=lead",
                self.instance_url, page_size, start_at
            );
            if let Some(query) = query {
                url.push_str(&format!("&query={}", query_value(query)));
            }

            let response = self.get_json(&url).await?;

            let resp: JiraProjectSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse project search response",
            )
            .await?;

            let page_count = resp.values.len() as u32;
            reported = resp.total.or(reported);
            all_projects.extend(resp.values.into_iter().map(listed_project));

            if resp.is_last || page_count == 0 {
                break;
            }
            start_at += page_count;
        }

        let (total, has_more) = listing_count(all_projects.len(), reached_limit, reported);
        Ok(JiraProjectList {
            projects: all_projects,
            total,
            has_more,
        })
    }

    /// [`Self::search_projects`] on Server and Data Center:
    /// `GET /rest/api/2/project?expand=lead`, which is not paged and takes no
    /// query.
    async fn get_projects_unpaged(
        &self,
        query: Option<&str>,
        limit: u32,
    ) -> Result<JiraProjectList> {
        let response = self
            .get_json(&self.jira_api_url("project?expand=lead"))
            .await?;
        let mut entries: Vec<JiraProjectEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse project list response",
        )
        .await?;
        if let Some(query) = query.map(fold_case) {
            entries.retain(|p| {
                [&p.key, &p.name]
                    .iter()
                    .any(|text| fold_case(text).contains(&query))
            });
        }
        let total = u32::try_from(entries.len()).unwrap_or(u32::MAX);
        let effective_limit = if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        };
        Ok(JiraProjectList {
            has_more: entries.len() > effective_limit,
            projects: entries
                .into_iter()
                .take(effective_limit)
                .map(listed_project)
                .collect(),
            total,
        })
    }

    /// The URL [`Self::delete_issue`] sends its `DELETE` to.
    pub(crate) fn issue_delete_url(&self, key: &str, delete_subtasks: bool) -> Result<String> {
        let mut url = self.issue_url(key)?;
        if delete_subtasks {
            url.push_str("?deleteSubtasks=true");
        }
        Ok(url)
    }

    /// Deletes a JIRA issue.
    ///
    /// Jira refuses (HTTP 400) to delete an issue that has sub-tasks unless
    /// `delete_subtasks` is set, which sends `deleteSubtasks=true` and deletes
    /// the sub-tasks with it. Without it no query string is sent.
    pub async fn delete_issue(&self, key: &str, delete_subtasks: bool) -> Result<()> {
        let url = self.issue_delete_url(key, delete_subtasks)?;

        let response = self.delete(&url).await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// Lists watchers on a JIRA issue. On Server and Data Center they have a
    /// user `name` and `key` rather than an account ID.
    pub async fn get_watchers(&self, key: &str) -> Result<JiraWatcherList> {
        let url = format!("{}/watchers", self.issue_url(key)?);

        let response = self.get_json(&url).await?;

        let json: serde_json::Value = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse watchers response",
        )
        .await?;

        let watch_count = json["watchCount"].as_u64().unwrap_or(0) as u32;

        let watchers = json["watchers"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| serde_json::from_value::<JiraUser>(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();

        Ok(JiraWatcherList {
            watchers,
            watch_count,
        })
    }

    /// Adds a user as a watcher on a JIRA issue: an account ID on Jira Cloud,
    /// a user name on Server and Data Center, sent as a JSON string either
    /// way.
    pub async fn add_watcher(&self, key: &str, account_id: &str) -> Result<()> {
        let url = format!("{}/watchers", self.issue_url(key)?);

        let body = serde_json::json!(account_id);

        let response = self.post_json(&url, &body).await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// Removes a user from watchers on a JIRA issue: `accountId=` on Jira
    /// Cloud, `username=` on Server and Data Center.
    pub async fn remove_watcher(&self, key: &str, account_id: &str) -> Result<()> {
        let url = format!(
            "{}/watchers?{}={}",
            self.issue_url(key)?,
            self.jira_user_id().param(),
            query_value(account_id)
        );

        let response = self.delete(&url).await?;

        Self::ensure_success(response).await?;

        Ok(())
    }

    /// Adds a watcher unless the account already watches the issue, and
    /// returns whether the watchers changed.
    ///
    /// Jira answers an add for an account it already lists with success, and
    /// one for an account it does not know with a bare 404, so the watchers are
    /// read first and a failed add is explained by looking the account up.
    /// When the list does not show every watcher (the caller may not be
    /// allowed to see them all), the add is sent and the watcher count read
    /// again to tell whether it changed anything.
    pub async fn add_watcher_if_absent(&self, key: &str, account_id: &str) -> Result<bool> {
        let kind = self.jira_user_id();
        self.require_account_id("The watcher", account_id)?;
        let before = self.get_watchers(key).await?;
        if before
            .watchers
            .iter()
            .any(|w| kind.matches(w.id(), account_id))
        {
            return Ok(false);
        }
        if let Err(err) = self.add_watcher(key, account_id).await {
            return Err(self.explain_watcher_failure(err, key, account_id).await);
        }
        if watcher_list_complete(&before) {
            return Ok(true);
        }
        Ok(self.get_watchers(key).await?.watch_count > before.watch_count)
    }

    /// Removes a watcher if the account watches the issue, and returns
    /// whether the watchers changed.
    ///
    /// Jira answers the removal of an account that is not watching with
    /// success, and that of an account it does not know with a 401 that reads
    /// like rejected credentials. So the watchers are read first, and an
    /// account missing from them is looked up instead of removed. When the
    /// list does not show every watcher (the caller may not be allowed to see
    /// them all), the removal is sent and the watcher count read again to tell
    /// whether it changed anything.
    pub async fn remove_watcher_if_present(&self, key: &str, account_id: &str) -> Result<bool> {
        self.require_account_id("The watcher", account_id)?;
        let before = self.get_watchers(key).await?;
        let listed = match self.watching_in(&before, key, account_id).await? {
            Some(false) => return Ok(false),
            Some(true) => true,
            None => false,
        };
        if let Err(err) = self.remove_watcher(key, account_id).await {
            return Err(self.explain_watcher_failure(err, key, account_id).await);
        }
        if listed {
            return Ok(true);
        }
        Ok(self.get_watchers(key).await?.watch_count < before.watch_count)
    }

    /// Whether `account_id` is among the watchers `list` of issue `key`:
    /// `Some(true)` when listed, `Some(false)` when the list is complete and
    /// does not have it, and `None` when the list shows only some of the
    /// watchers (the caller may not be allowed to see them all), so it cannot
    /// say. An account Jira does not know is an error, as a removal of it is,
    /// so a dry run agrees with the removal it previews.
    pub(crate) async fn watching_in(
        &self,
        list: &JiraWatcherList,
        key: &str,
        account_id: &str,
    ) -> Result<Option<bool>> {
        let kind = self.jira_user_id();
        if list
            .watchers
            .iter()
            .any(|w| kind.matches(w.id(), account_id))
        {
            return Ok(Some(true));
        }
        if !watcher_list_complete(list) {
            return Ok(None);
        }
        // The list settles that nothing is to be removed; the lookup only
        // tells a mistyped account ID apart, so its own failure is moot.
        if matches!(self.jira_account_exists(account_id).await, Ok(Some(false))) {
            return Err(unknown_watcher_account(key, account_id, kind));
        }
        Ok(Some(false))
    }

    /// Replaces the 400, 401 or 404 of a failed watcher change with an
    /// unknown-account error when Jira does not know the account; keeps
    /// Jira's error otherwise.
    async fn explain_watcher_failure(
        &self,
        err: anyhow::Error,
        key: &str,
        account_id: &str,
    ) -> anyhow::Error {
        let account_suspect = matches!(
            err.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::ApiRequestFailed {
                status: 400 | 401 | 404,
                ..
            })
        );
        if account_suspect && matches!(self.jira_account_exists(account_id).await, Ok(Some(false)))
        {
            return unknown_watcher_account(key, account_id, self.jira_user_id());
        }
        err
    }

    /// Reads the votes on a JIRA issue: the count, whether the current user
    /// has voted, and the voters the caller may see.
    pub async fn get_votes(&self, key: &str) -> Result<JiraVotes> {
        let url = format!("{}/votes", self.issue_url(key)?);
        let response = Self::ensure_success(self.get_json(&url).await?)
            .await
            .map_err(|err| {
                with_vote_hint(
                    err,
                    format!(
                        "Jira could not read the votes on {key}: the issue does not exist or \
                         you may not see it, or voting is turned off for the site ({VOTING_OPTION})"
                    ),
                )
            })?;
        let json: serde_json::Value =
            Self::parse_json(response, "Failed to parse votes response").await?;

        // Every voter Jira lists is kept, even one without a name, so a list
        // shorter than the count means Jira hid voters, not that one was
        // dropped here.
        let text = |voter: &serde_json::Value, field: &str| {
            voter[field].as_str().unwrap_or_default().to_string()
        };
        let voters = json["voters"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|v| JiraUser {
                        display_name: text(v, "displayName"),
                        email_address: v["emailAddress"].as_str().map(str::to_string),
                        account_id: text(v, "accountId"),
                        name: v["name"].as_str().map(str::to_string),
                        key: v["key"].as_str().map(str::to_string),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(JiraVotes {
            votes: json["votes"].as_u64().unwrap_or(0) as u32,
            has_voted: json["hasVoted"].as_bool().unwrap_or(false),
            voters,
        })
    }

    /// Adds the current user's vote to a JIRA issue. Jira answers success
    /// when the user has already voted.
    pub async fn add_vote(&self, key: &str) -> Result<()> {
        let url = format!("{}/votes", self.issue_url(key)?);
        let response = self.post_json(&url, &serde_json::json!({})).await?;
        Self::ensure_success(response)
            .await
            .map_err(|err| with_vote_hint(err, vote_refused(key, "add")))?;
        Ok(())
    }

    /// Withdraws the current user's vote from a JIRA issue. Jira answers
    /// success when the user has not voted.
    pub async fn remove_vote(&self, key: &str) -> Result<()> {
        let url = format!("{}/votes", self.issue_url(key)?);
        let response = self.delete(&url).await?;
        Self::ensure_success(response)
            .await
            .map_err(|err| with_vote_hint(err, vote_refused(key, "withdraw")))?;
        Ok(())
    }

    /// Adds the current user's vote unless it is already there, and returns
    /// whether the votes changed.
    ///
    /// Jira answers a repeated vote with success, so `hasVoted` is read first
    /// and nothing is sent when it is already set.
    pub async fn add_vote_if_absent(&self, key: &str) -> Result<bool> {
        if self.get_votes(key).await?.has_voted {
            return Ok(false);
        }
        self.add_vote(key).await?;
        Ok(true)
    }

    /// Withdraws the current user's vote if there is one, and returns whether
    /// the votes changed.
    ///
    /// Jira answers the withdrawal of a vote that is not there with success,
    /// so `hasVoted` is read first and nothing is sent when it is not set.
    pub async fn remove_vote_if_present(&self, key: &str) -> Result<bool> {
        if !self.get_votes(key).await?.has_voted {
            return Ok(false);
        }
        self.remove_vote(key).await?;
        Ok(true)
    }

    /// Whether Jira knows an account ID (`GET /rest/api/3/user?accountId=`),
    /// or on Server and Data Center a user name (`GET
    /// /rest/api/2/user?username=`): `Some(false)` when it answers 404 or
    /// 400, `None` when the answer says neither (for example, no permission
    /// to see users).
    pub(crate) async fn jira_account_exists(&self, account_id: &str) -> Result<Option<bool>> {
        let url = reqwest::Url::parse_with_params(
            &self.jira_api_url("user"),
            &[(self.jira_user_id().param(), account_id)],
        )
        .context("Failed to build JIRA user get URL")?;
        let response = self.get_json(url.as_str()).await?;
        Self::ensure_credentials_accepted(&response)?;
        let status = response.status();
        Ok(if status.is_success() {
            Some(true)
        } else if matches!(status.as_u16(), 400 | 404) {
            Some(false)
        } else {
            None
        })
    }

    /// Verifies credentials against the selected service's current-user API.
    pub async fn auth_identity(&self, service: AuthService) -> Result<AuthIdentity> {
        let path = match (self.auth_mode, service) {
            (AuthMode::Basic | AuthMode::OAuth, AuthService::Jira) => "/rest/api/3/myself",
            (AuthMode::Bearer, AuthService::Jira) => "/rest/api/2/myself",
            (AuthMode::Basic | AuthMode::OAuth, AuthService::Confluence) => {
                "/wiki/rest/api/user/current"
            }
            (AuthMode::Bearer, AuthService::Confluence) => "/rest/api/user/current",
        };
        let url = format!("{}{path}", self.instance_url);
        let response = self.get_json(&url).await?;
        // Auth diagnostics must not echo a remote body containing credentials.
        Self::ensure_credentials_accepted(&response)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("{}", auth_check_failure(service, status, &body));
        }
        let identity: AuthIdentity = response.json().await.context(
            "Failed to parse authenticated user: check that the instance URL is an Atlassian site",
        )?;
        let has_id = [&identity.account_id, &identity.username, &identity.key]
            .iter()
            .any(|id| id.as_ref().is_some_and(|value| !value.trim().is_empty()));
        if identity.user_type.as_deref() == Some("anonymous") || !has_id {
            anyhow::bail!("Atlassian did not return an authenticated user");
        }
        Ok(identity)
    }

    /// Verifies authentication by fetching the current user
    /// (`GET /rest/api/3/myself`, or `/rest/api/2/myself` on Server and Data
    /// Center, where the user has a `name` and `key` and no account ID).
    pub async fn get_myself(&self) -> Result<JiraUser> {
        let url = self.jira_api_url("myself");

        let response = self
            .get_json(&url)
            .await
            .context("Failed to send request to JIRA API")?;

        let response = Self::ensure_success(response).await?;

        response
            .json()
            .await
            .context("Failed to parse user response")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod pat_tests {
    use super::*;
    use wiremock::{
        matchers::{header, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    fn bearer(base: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            base,
            &AtlassianAuth::Bearer {
                token: "private-pat".into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn bearer_header_is_exact_sensitive_and_rejects_control_characters() {
        let client = bearer("https://self.example");
        assert_eq!(client.auth_header.to_str().unwrap(), "Bearer private-pat");
        assert!(client.auth_header.is_sensitive());
        assert!(!format!("{:?}", client.auth_header).contains("private-pat"));
        let err = AtlassianClient::with_auth(
            "https://self.example",
            &AtlassianAuth::Bearer {
                token: "private-pat\r\nInjected: yes".into(),
            },
        )
        .err()
        .unwrap();
        assert!(!format!("{err:#}").contains("private-pat"));
    }

    #[tokio::test]
    async fn bearer_authenticates_shared_transports_and_multipart() {
        let server = MockServer::start().await;
        for verb in ["GET", "POST", "PUT", "DELETE"] {
            Mock::given(method(verb))
                .and(header("Authorization", "Bearer private-pat"))
                .respond_with(ResponseTemplate::new(200))
                .expect(if verb == "POST" { 2 } else { 1 })
                .mount(&server)
                .await;
        }
        let client = bearer(&server.uri());
        assert!(client
            .get_json(&server.uri())
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(client
            .post_json(&server.uri(), &serde_json::json!({}))
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(client
            .put_json(&server.uri(), &serde_json::json!({}))
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(client
            .delete(&server.uri())
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(client
            .post_multipart(
                &server.uri(),
                || async { Ok(reqwest::multipart::Form::new()) },
                &[]
            )
            .await
            .unwrap()
            .status()
            .is_success());
    }

    #[tokio::test]
    async fn self_hosted_probes_preserve_context_and_identity() {
        for (service, endpoint, identity) in [
            (
                AuthService::Jira,
                "/context/rest/api/2/myself",
                serde_json::json!({"displayName":"Alice", "name":"alice", "key":"JIRAUSER1"}),
            ),
            (
                AuthService::Confluence,
                "/context/rest/api/user/current",
                serde_json::json!({"displayName":"Alice", "username":"alice", "userKey":"user1", "type":"known"}),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(endpoint))
                .and(header("Authorization", "Bearer private-pat"))
                .respond_with(ResponseTemplate::new(200).set_body_json(identity))
                .expect(1)
                .mount(&server)
                .await;
            let client = bearer(&format!("{}/context/", server.uri()));
            let user = client.auth_identity(service).await.unwrap();
            assert_eq!(user.username.as_deref(), Some("alice"));
            assert!(user.account_id.is_none());
            assert!(user.key.is_some());
        }
    }

    #[tokio::test]
    async fn cloud_confluence_probe_uses_basic_and_wiki_path() {
        let server = MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "alice@example.com", "token").unwrap();
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/user/current"))
            .and(header(
                "Authorization",
                client.auth_header.to_str().unwrap(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"displayName":"Alice", "accountId":"cloud-id", "type":"known"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            client
                .auth_identity(AuthService::Confluence)
                .await
                .unwrap()
                .account_id
                .as_deref(),
            Some("cloud-id")
        );
    }

    #[tokio::test]
    async fn probe_failures_say_whether_credentials_or_the_address_are_wrong() {
        for (status, wanted) in [
            (
                401,
                "the credentials were rejected, or the account cannot access Confluence",
            ),
            (
                403,
                "the credentials were rejected, or the account cannot access Confluence",
            ),
            (
                404,
                "the Confluence site was not found or is not accessible",
            ),
            (
                503,
                "Confluence is temporarily unavailable. Try again later",
            ),
            (
                502,
                "Confluence is temporarily unavailable. Try again later",
            ),
            (500, "Confluence returned a server error. Try again later"),
            (418, "Atlassian authentication failed: HTTP 418"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/api/user/current"))
                .respond_with(ResponseTemplate::new(status).set_body_string("<html>x</html>"))
                .mount(&server)
                .await;
            let err = bearer(&server.uri())
                .auth_identity(AuthService::Confluence)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(wanted), "{status}: {err}");
            assert!(err.contains(&format!("HTTP {status}")), "{err}");
            assert!(!err.contains("<html>"), "{err}");
            assert_eq!(
                err.contains("authentication failed"),
                matches!(status, 401 | 403 | 418),
                "{err}"
            );
        }
    }

    /// Atlassian Cloud answers an address that serves no site with a 503
    /// page, which still points at the instance URL.
    #[tokio::test]
    async fn a_503_site_unavailable_page_points_at_the_instance_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/user/current"))
            .respond_with(
                ResponseTemplate::new(503)
                    .set_body_string("<html><title>Site temporarily unavailable</title></html>"),
            )
            .mount(&server)
            .await;
        let err = bearer(&server.uri())
            .auth_identity(AuthService::Confluence)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Could not check authentication: HTTP 503: the Confluence site was not found or is \
             not available. Check the instance URL, or try again later"
        );
    }

    /// A 503 that says when to retry is waited out before it is reported.
    #[tokio::test]
    async fn the_probe_retries_a_503_with_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/user/current"))
            .respond_with(ResponseTemplate::new(503).append_header("Retry-After", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/user/current"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"displayName": "Alice", "username": "alice"}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        let identity = bearer(&server.uri())
            .auth_identity(AuthService::Confluence)
            .await
            .unwrap();
        assert_eq!(identity.username.as_deref(), Some("alice"));
    }

    /// Jira answers rejected credentials as it would an anonymous user, so a
    /// success is no more to be trusted than a "does not exist".
    #[tokio::test]
    async fn rejected_credentials_are_reported_whatever_the_status() {
        for (status, reason) in [
            (200, "AUTHENTICATED_FAILED"),
            (404, "AUTHENTICATED_FAILED"),
            (401, "OUT, AUTHENTICATION_DENIED"),
        ] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("X-Seraph-LoginReason", reason)
                        .set_body_json(serde_json::json!({"values": [], "isLast": true})),
                )
                .mount(&server)
                .await;
            let client = bearer(&server.uri());
            let failures = [
                client.get_fields().await.unwrap_err(),
                client.get_project("PROJ").await.unwrap_err(),
                client
                    .create_component("PROJ", "C", None)
                    .await
                    .unwrap_err(),
                client
                    .update_component("10000", Some("C"), None)
                    .await
                    .unwrap_err(),
                client.auth_identity(AuthService::Jira).await.unwrap_err(),
            ];
            let wanted = reason.rsplit(", ").next().unwrap();
            for err in failures {
                let message = format!("{err:#}");
                assert!(
                    message.contains(&format!(
                        "the credentials were rejected (HTTP {status}, {wanted})"
                    )),
                    "{message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn other_login_reasons_do_not_fail_a_request() {
        for reason in ["OK", "OUT"] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("X-Seraph-LoginReason", reason)
                        .set_body_json(serde_json::json!([])),
                )
                .mount(&server)
                .await;
            let fields = bearer(&server.uri()).get_fields().await.unwrap();
            assert!(fields.is_empty(), "{reason}");
        }
    }

    #[tokio::test]
    async fn probes_reject_anonymous_malformed_and_auth_errors_without_fallback() {
        for (status, body) in [
            (200, r#"{"displayName":"Anonymous","type":"anonymous"}"#),
            (
                200,
                r#"{"displayName":"Anonymous","username":"anonymous","type":"anonymous"}"#,
            ),
            (200, r#"{"displayName":"Alice"}"#),
            (200, "malformed"),
            (401, "private-pat"),
            (403, "private-pat"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/api/user/current"))
                .and(header("Authorization", "Bearer private-pat"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let err = bearer(&server.uri())
                .auth_identity(AuthService::Confluence)
                .await
                .unwrap_err();
            assert!(!format!("{err:#}").contains("private-pat"));
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }
}

/// The Server and Data Center forms of search, count and the priority,
/// resolution and project lists. Each mock answers only the v2 request the
/// Jira 9.12 REST reference documents, with a body in its shape: users
/// without `accountId`, rich text as wiki markup, bare arrays for the lists.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod server_dc_tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// An issue as `GET /rest/api/2/search` lists it on Server/Data Center.
    fn issue(key: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "10001",
            "key": key,
            "fields": {
                "summary": format!("{key} summary"),
                "status": {"name": "Open"},
                "issuetype": {"name": "Bug"},
                "assignee": {"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred F. User"},
                "priority": {"name": "Major"},
                "labels": ["triage"]
            }
        })
    }

    /// The standard listing fields, as a search asks for them.
    const LISTED: [&str; 6] = [
        "summary",
        "status",
        "issuetype",
        "assignee",
        "priority",
        "labels",
    ];

    /// `POST /rest/api/2/search` with exactly `body`.
    fn search(body: serde_json::Value) -> wiremock::MockBuilder {
        Mock::given(method("POST"))
            .and(path("/rest/api/2/search"))
            .and(header("authorization", "Bearer pat"))
            .and(body_json(body))
    }

    /// A search page request for `project = PROJ`.
    fn search_page(start_at: u32, max_results: u32) -> wiremock::MockBuilder {
        search(serde_json::json!({
            "jql": "project = PROJ",
            "startAt": start_at,
            "maxResults": max_results,
            "fields": LISTED
        }))
    }

    fn page(total: u32, issues: &[&str]) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "expand": "schema,names",
            "startAt": 0,
            "maxResults": issues.len(),
            "total": total,
            "issues": issues.iter().map(|k| issue(k)).collect::<Vec<_>>()
        }))
    }

    #[tokio::test]
    async fn search_pages_the_v2_search_by_offset() {
        let server = MockServer::start().await;
        // The server returns fewer than asked (its `maxResults` cap), so the
        // second page starts after what came back.
        search_page(0, 100)
            .respond_with(page(3, &["PROJ-3", "PROJ-2"]))
            .expect(1)
            .mount(&server)
            .await;
        search_page(2, 100)
            .respond_with(page(3, &["PROJ-1"]))
            .expect(1)
            .mount(&server)
            .await;

        let result = pat(&server)
            .search_issues("project = PROJ", 0, &[])
            .await
            .unwrap();
        let keys: Vec<&str> = result.issues.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["PROJ-3", "PROJ-2", "PROJ-1"]);
        assert_eq!(result.total, 3);
        assert!(!result.has_more);
        let first = &result.issues[0];
        assert_eq!(first.summary, "PROJ-3 summary");
        assert_eq!(first.status.as_deref(), Some("Open"));
        assert_eq!(first.assignee.as_deref(), Some("Fred F. User"));
        assert_eq!(first.assignee_account_id, None);
        assert_eq!(first.labels, ["triage"]);
    }

    #[tokio::test]
    async fn search_cut_short_by_the_limit_reports_jiras_total() {
        let server = MockServer::start().await;
        search_page(0, 2)
            .respond_with(page(5, &["PROJ-5", "PROJ-4"]))
            .expect(1)
            .mount(&server)
            .await;

        let result = pat(&server)
            .search_issues("project = PROJ", 2, &[])
            .await
            .unwrap();
        assert_eq!(result.issues.len(), 2);
        assert_eq!(result.total, 5);
        assert!(result.has_more);
    }

    #[tokio::test]
    async fn search_never_returns_more_than_the_limit() {
        let server = MockServer::start().await;
        search_page(0, 1)
            .respond_with(page(1, &["PROJ-2", "PROJ-1"]))
            .expect(1)
            .mount(&server)
            .await;

        let result = pat(&server)
            .search_issues("project = PROJ", 1, &[])
            .await
            .unwrap();
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.total, 1);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn search_with_no_match_sends_one_request() {
        let server = MockServer::start().await;
        search_page(0, 100)
            .respond_with(page(0, &[]))
            .expect(1)
            .mount(&server)
            .await;

        let result = pat(&server)
            .search_issues("project = PROJ", 0, &[])
            .await
            .unwrap();
        assert!(result.issues.is_empty());
        assert_eq!(result.total, 0);
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn search_stops_at_an_empty_page_without_a_total() {
        let server = MockServer::start().await;
        search_page(0, 100)
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = pat(&server)
            .search_issues("project = PROJ", 0, &[])
            .await
            .unwrap();
        assert!(result.issues.is_empty());
        assert!(!result.has_more);
    }

    #[tokio::test]
    async fn search_with_fields_gets_with_names_and_keeps_wiki_markup() {
        let server = MockServer::start().await;
        // The documented POST body takes no `expand`, so this one is a GET.
        Mock::given(method("GET"))
            .and(path("/rest/api/2/search"))
            .and(header("authorization", "Bearer pat"))
            .and(query_param("jql", "project = PROJ"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "100"))
            .and(query_param(
                "fields",
                "summary,status,issuetype,assignee,priority,labels,description,customfield_10010",
            ))
            .and(query_param("expand", "names"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 100,
                "total": 1,
                "issues": [{
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "One",
                        "description": "h1. Wiki *markup*",
                        "customfield_10010": 5
                    }
                }],
                "names": {"description": "Description", "customfield_10010": "Story Points"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let fields = ["description".to_string(), "customfield_10010".to_string()];
        let result = pat(&server)
            .search_issues("project = PROJ", 0, &fields)
            .await
            .unwrap();
        let issue = &result.issues[0];
        assert_eq!(issue.description_adf, None);
        let custom: Vec<(&str, &str, &serde_json::Value)> = issue
            .custom_fields
            .iter()
            .map(|f| (f.id.as_str(), f.name.as_str(), &f.value))
            .collect();
        assert_eq!(
            custom,
            [
                (
                    "description",
                    "Description",
                    &serde_json::json!("h1. Wiki *markup*")
                ),
                ("customfield_10010", "Story Points", &serde_json::json!(5)),
            ]
        );
    }

    #[tokio::test]
    async fn search_reports_jiras_refusal() {
        let server = MockServer::start().await;
        search_page(0, 100)
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": ["The value 'NOPE' does not exist for the field 'project'."]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = pat(&server)
            .search_issues("project = PROJ", 0, &[])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("does not exist"), "{err:#}");
    }

    #[tokio::test]
    async fn count_reads_the_total_of_an_empty_page() {
        let server = MockServer::start().await;
        search(serde_json::json!({"jql": "project = PROJ", "maxResults": 0}))
            .respond_with(page(42, &[]))
            .expect(1)
            .mount(&server)
            .await;

        let count = pat(&server).count_issues("project = PROJ").await.unwrap();
        assert_eq!(count.count, 42);
    }

    #[tokio::test]
    async fn count_without_a_total_is_an_error() {
        let server = MockServer::start().await;
        search(serde_json::json!({"jql": "project = PROJ", "maxResults": 0}))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = pat(&server)
            .count_issues("project = PROJ")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no total"), "{err:#}");
    }

    #[tokio::test]
    async fn priorities_read_the_unpaged_v2_list() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "self": "https://jira.example.com/rest/api/2/priority/3",
                    "statusColor": "#009900",
                    "description": "Major loss of function.",
                    "iconUrl": "https://jira.example.com/images/icons/priorities/major.png",
                    "name": "Major",
                    "id": "3"
                },
                {"name": "Trivial", "id": "5", "description": " "}
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let priorities = pat(&server).get_priorities(None).await.unwrap();
        let got: Vec<(&str, &str, Option<&str>, Option<bool>)> = priorities
            .iter()
            .map(|p| {
                (
                    p.id.as_str(),
                    p.name.as_str(),
                    p.description.as_deref(),
                    p.is_default,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("3", "Major", Some("Major loss of function."), None),
                ("5", "Trivial", None, None),
            ]
        );
    }

    #[tokio::test]
    async fn resolutions_read_the_unpaged_v2_list() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/resolution"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "self": "https://jira.example.com/rest/api/2/resolution/1",
                    "description": "A fix for this issue is checked into the tree and tested.",
                    "name": "Fixed",
                    "id": "1"
                },
                {"name": "Works as designed", "id": "3"}
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let resolutions = pat(&server).get_resolutions().await.unwrap();
        let got: Vec<(&str, &str, Option<bool>)> = resolutions
            .iter()
            .map(|r| (r.id.as_str(), r.name.as_str(), r.is_default))
            .collect();
        assert_eq!(
            got,
            [("1", "Fixed", None), ("3", "Works as designed", None)]
        );
        assert!(resolutions[0].description.is_some());
    }

    #[tokio::test]
    async fn a_list_that_does_not_parse_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/resolution"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = pat(&server).get_resolutions().await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to parse JIRA resolutions response"),
            "{err:#}"
        );
    }

    async fn projects_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/project"))
            .and(query_param("expand", "lead"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "self": "https://jira.example.com/rest/api/2/project/EX",
                    "id": "10000",
                    "key": "EX",
                    "name": "Example",
                    "projectTypeKey": "software",
                    "lead": {"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred F. User"}
                },
                {"id": "10001", "key": "ABC", "name": "Alphabetical"},
                {"id": "10002", "key": "OPS", "name": "Operations", "projectTypeKey": "business"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn projects_read_the_unpaged_v2_list() {
        let server = projects_server().await;
        let list = pat(&server).get_projects(0).await.unwrap();
        let got: Vec<(&str, &str, Option<&str>, Option<&str>)> = list
            .projects
            .iter()
            .map(|p| {
                (
                    p.key.as_str(),
                    p.name.as_str(),
                    p.project_type.as_deref(),
                    p.lead.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("EX", "Example", Some("software"), Some("Fred F. User")),
                ("ABC", "Alphabetical", None, None),
                ("OPS", "Operations", Some("business"), None),
            ]
        );
        assert_eq!(list.total, 3);
        assert!(!list.has_more);
    }

    #[tokio::test]
    async fn projects_apply_the_limit_to_the_whole_list() {
        let server = projects_server().await;
        let list = pat(&server).get_projects(2).await.unwrap();
        let keys: Vec<&str> = list.projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["EX", "ABC"]);
        assert_eq!(list.total, 3);
        assert!(list.has_more);
        assert_eq!(
            list.truncation_note().as_deref(),
            Some("Showing 2 of 3 projects. Raise --limit, or pass 0 for all, to see more.")
        );
    }

    #[tokio::test]
    async fn projects_query_matches_the_key_or_the_name_of_the_v2_list() {
        for (query, expected) in [
            // A key, in another case.
            ("abc", &["ABC"][..]),
            // The middle of a name.
            ("RATION", &["OPS"]),
            // A key and a name of the same project.
            ("ex", &["EX"]),
            ("a", &["EX", "ABC", "OPS"]),
            ("nothing", &[]),
            // The lead is not searched.
            ("fred", &[]),
            ("  ", &["EX", "ABC", "OPS"]),
        ] {
            let server = projects_server().await;
            let list = pat(&server).search_projects(Some(query), 0).await.unwrap();
            let keys: Vec<&str> = list.projects.iter().map(|p| p.key.as_str()).collect();
            assert_eq!(keys, expected, "{query:?}");
            assert_eq!(list.total as usize, expected.len(), "{query:?}");
            assert!(!list.has_more, "{query:?}");
        }
    }

    #[test]
    fn fold_case_finds_a_part_of_a_word_whatever_its_sigma() {
        // `to_lowercase` would end the shorter text with a final sigma that
        // the longer one does not have.
        let name = fold_case("ΟΔΟΣΗΜΑ ΟΔΟΣ");
        for query in ["ΟΔΟΣ", "οδος", "οδοσ", "ΣΗΜΑ"] {
            assert!(name.contains(&fold_case(query)), "{query}");
        }
        assert_eq!(fold_case("ABC-Ärger"), "abc-ärger");
    }

    #[tokio::test]
    async fn projects_query_picks_before_the_limit_cuts() {
        // `p` is in the names of `Example`, `Alphabetical` and `Operations`;
        // `al` only in the second.
        let server = projects_server().await;
        let list = pat(&server).search_projects(Some("al"), 1).await.unwrap();
        let keys: Vec<&str> = list.projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["ABC"]);
        assert_eq!(list.total, 1);
        assert!(!list.has_more);

        let server = projects_server().await;
        let list = pat(&server).search_projects(Some("p"), 2).await.unwrap();
        let keys: Vec<&str> = list.projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["EX", "ABC"]);
        assert_eq!(list.total, 3);
        assert!(list.has_more);
    }

    /// A user as Server/Data Center name them: by user name and key, with no
    /// account ID.
    fn server_user(name: &str, display: &str) -> serde_json::Value {
        serde_json::json!({
            "self": format!("https://jira.example.com/rest/api/2/user?username={name}"),
            "name": name,
            "key": format!("JIRAUSER-{name}"),
            "displayName": display,
            "active": true
        })
    }

    /// `GET /rest/api/2/issue/PROJ-1?fields=summary&expand=changelog`.
    fn changelog_request() -> wiremock::MockBuilder {
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(query_param("fields", "summary"))
            .and(query_param("expand", "changelog"))
            .and(header("authorization", "Bearer pat"))
    }

    /// An issue with three history entries, as the 9.12 reference shapes it.
    fn changelog_issue() -> serde_json::Value {
        serde_json::json!({
            "expand": "renderedFields,names,schema,operations,editmeta,changelog",
            "id": "10002",
            "key": "PROJ-1",
            "fields": {"summary": "A test issue"},
            "changelog": {
                "startAt": 0,
                "maxResults": 3,
                "total": 3,
                "histories": [
                    {
                        "id": "10000",
                        "author": server_user("fred", "Fred F. User"),
                        "created": "2023-11-29T10:17:53.136+0000",
                        "items": [{
                            "field": "status",
                            "fieldtype": "jira",
                            "from": "1",
                            "fromString": "Open",
                            "to": "3",
                            "toString": "In Progress"
                        }]
                    },
                    {
                        "id": "10001",
                        "created": "2023-11-30T08:00:00.000+0000",
                        "items": [{"field": "labels", "fieldtype": "jira", "toString": "triage"}]
                    },
                    {
                        "id": "10002",
                        "author": server_user("jane", "Jane Doe"),
                        "created": "2023-12-01T09:30:00.000+0000",
                        "items": [
                            {"field": "assignee", "fromString": "Fred F. User", "toString": "Jane Doe"},
                            {"field": "priority", "fromString": "Major", "toString": "Minor"}
                        ]
                    }
                ]
            }
        })
    }

    #[tokio::test]
    async fn changelog_reads_the_expanded_history() {
        let server = MockServer::start().await;
        changelog_request()
            .respond_with(ResponseTemplate::new(200).set_body_json(changelog_issue()))
            .expect(1)
            .mount(&server)
            .await;

        let entries = pat(&server).get_changelog("PROJ-1", 0).await.unwrap();
        let got: Vec<(&str, &str, Option<&str>, &str, usize)> = entries
            .iter()
            .map(|e| {
                (
                    e.id.as_str(),
                    e.author.as_str(),
                    e.author_account_id.as_deref(),
                    e.created.as_str(),
                    e.items.len(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    "10000",
                    "Fred F. User",
                    None,
                    "2023-11-29T10:17:53.136+0000",
                    1
                ),
                ("10001", "", None, "2023-11-30T08:00:00.000+0000", 1),
                ("10002", "Jane Doe", None, "2023-12-01T09:30:00.000+0000", 2),
            ]
        );
        // An entry without an author has no user name either.
        let names: Vec<Option<&str>> = entries.iter().map(|e| e.author_name.as_deref()).collect();
        assert_eq!(names, [Some("fred"), None, Some("jane")]);
        let status = &entries[0].items[0];
        assert_eq!(status.field, "status");
        assert_eq!(status.from_string.as_deref(), Some("Open"));
        assert_eq!(status.to_string.as_deref(), Some("In Progress"));
        assert_eq!(entries[1].items[0].from_string, None);
    }

    #[tokio::test]
    async fn changelog_keeps_the_oldest_entries_up_to_the_limit() {
        let server = MockServer::start().await;
        // Without a total there is nothing to warn about.
        let mut issue = changelog_issue();
        issue["changelog"].as_object_mut().unwrap().remove("total");
        changelog_request()
            .respond_with(ResponseTemplate::new(200).set_body_json(issue))
            .expect(1)
            .mount(&server)
            .await;

        let entries = pat(&server).get_changelog("PROJ-1", 2).await.unwrap();
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["10000", "10001"]);
    }

    /// A history cut short by the site is shown with a warning. The test is
    /// synchronous so the warning can be captured on this thread.
    #[test]
    fn changelog_warns_when_jira_returns_part_of_the_history() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(async {
            let server = MockServer::start().await;
            let mut issue = changelog_issue();
            issue["changelog"]["total"] = serde_json::json!(5);
            changelog_request()
                .respond_with(ResponseTemplate::new(200).set_body_json(issue))
                .expect(3)
                .mount(&server)
                .await;
            server
        });
        let client = pat(&server);
        let read = |limit: u32| {
            let mut count = 0;
            let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
                count = runtime
                    .block_on(client.get_changelog("PROJ-1", limit))
                    .unwrap()
                    .len();
            });
            (count, logs)
        };

        let (count, logs) = read(0);
        assert_eq!(count, 3);
        assert!(
            logs.contains("Jira returned 3 of the 5 changelog entries of PROJ-1"),
            "{logs}"
        );
        let (count, logs) = read(4);
        assert_eq!(count, 3);
        assert!(logs.contains("3 of the 5"), "{logs}");
        // A limit the returned entries already meet loses nothing.
        let (count, logs) = read(3);
        assert_eq!(count, 3);
        assert!(logs.is_empty(), "{logs}");
    }

    #[tokio::test]
    async fn changelog_of_an_issue_without_history_is_empty() {
        let server = MockServer::start().await;
        changelog_request()
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10002",
                "key": "PROJ-1",
                "fields": {"summary": "A test issue"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(pat(&server)
            .get_changelog("PROJ-1", 50)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn changelog_reports_a_missing_issue() {
        let server = MockServer::start().await;
        changelog_request()
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["Issue Does Not Exist"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = pat(&server).get_changelog("PROJ-1", 50).await.unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    /// `GET /rest/api/2/issue/createmeta/PROJ/issuetypes{suffix}` from
    /// `start_at`.
    fn createmeta_request(suffix: &str, start_at: &str) -> wiremock::MockBuilder {
        Mock::given(method("GET"))
            .and(path(format!(
                "/rest/api/2/issue/createmeta/PROJ/issuetypes{suffix}"
            )))
            .and(query_param("startAt", start_at))
            .and(query_param("maxResults", "100"))
            .and(header("authorization", "Bearer pat"))
    }

    /// A page of the v2 createmeta endpoints: the items under `values`.
    fn values_page(
        start_at: u32,
        total: u32,
        is_last: bool,
        values: serde_json::Value,
    ) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "maxResults": 50,
            "startAt": start_at,
            "total": total,
            "isLast": is_last,
            "values": values
        }))
    }

    fn server_issue_type(id: &str, name: &str, subtask: bool) -> serde_json::Value {
        serde_json::json!({
            "self": format!("https://jira.example.com/rest/api/2/issuetype/{id}"),
            "id": id,
            "description": format!("A {name}"),
            "iconUrl": "https://jira.example.com/images/icons/issuetypes/task.png",
            "name": name,
            "subtask": subtask
        })
    }

    #[tokio::test]
    async fn issue_types_page_the_values_list() {
        let server = MockServer::start().await;
        createmeta_request("", "0")
            .respond_with(values_page(
                0,
                3,
                false,
                serde_json::json!([
                    server_issue_type("1", "Bug", false),
                    server_issue_type("3", "Task", false)
                ]),
            ))
            .expect(1)
            .mount(&server)
            .await;
        createmeta_request("", "2")
            .respond_with(values_page(
                2,
                3,
                true,
                serde_json::json!([server_issue_type("5", "Sub-task", true)]),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let types = pat(&server).get_project_issue_types("PROJ").await.unwrap();
        let got: Vec<(&str, &str, bool, Option<&str>)> = types
            .iter()
            .map(|t| {
                (
                    t.id.as_str(),
                    t.name.as_str(),
                    t.subtask,
                    t.description.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("1", "Bug", false, Some("A Bug")),
                ("3", "Task", false, Some("A Task")),
                ("5", "Sub-task", true, Some("A Sub-task")),
            ]
        );
        assert!(types.iter().all(|t| t.hierarchy_level.is_none()));
    }

    #[tokio::test]
    async fn issue_types_stop_at_the_last_page() {
        // `isLast` ends the paging even with no total and a full page.
        let server = MockServer::start().await;
        createmeta_request("", "0")
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "maxResults": 1,
                "startAt": 0,
                "last": true,
                "values": [server_issue_type("3", "Task", false)]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let types = pat(&server).get_project_issue_types("PROJ").await.unwrap();
        assert_eq!(types.len(), 1);
    }

    /// The create screen of Task (ID 3) in PROJ, over two pages.
    async fn create_screen_server() -> MockServer {
        let server = MockServer::start().await;
        createmeta_request("", "0")
            .respond_with(values_page(
                0,
                2,
                true,
                serde_json::json!([
                    server_issue_type("1", "Bug", false),
                    server_issue_type("3", "Task", false)
                ]),
            ))
            .mount(&server)
            .await;
        createmeta_request("/3", "0")
            .respond_with(values_page(
                0,
                3,
                false,
                serde_json::json!([
                    {
                        "required": true,
                        "schema": {"type": "string", "system": "summary"},
                        "name": "Summary",
                        "fieldId": "summary",
                        "hasDefaultValue": false,
                        "operations": ["set"]
                    },
                    {
                        "required": false,
                        "schema": {"type": "priority", "system": "priority"},
                        "name": "Priority",
                        "fieldId": "priority",
                        "hasDefaultValue": true,
                        "operations": ["set"],
                        "allowedValues": [
                            {"self": "https://jira.example.com/rest/api/2/priority/3", "name": "Major", "id": "3"},
                            {"self": "https://jira.example.com/rest/api/2/priority/4", "name": "Minor", "id": "4"}
                        ],
                        "defaultValue": {"name": "Major", "id": "3"}
                    }
                ]),
            ))
            .expect(1)
            .mount(&server)
            .await;
        createmeta_request("/3", "2")
            .respond_with(values_page(
                2,
                3,
                true,
                serde_json::json!([{
                    "required": false,
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select",
                        "customId": 10100
                    },
                    "name": "Team",
                    "fieldId": "customfield_10100",
                    "hasDefaultValue": false,
                    "operations": ["set"],
                    "allowedValues": [{"value": "Red", "id": "10200"}, {"value": "Blue", "id": "10201"}]
                }]),
            ))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn create_meta_reads_the_fields_under_values() {
        let server = create_screen_server().await;
        let meta = pat(&server)
            .get_project_create_meta("PROJ", "Task")
            .await
            .unwrap();
        let got: Vec<(&str, &str, bool, &str, usize)> = meta
            .fields
            .iter()
            .map(|f| {
                (
                    f.field_id.as_str(),
                    f.name.as_str(),
                    f.required,
                    f.schema_type.as_str(),
                    f.allowed_values.len(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("summary", "Summary", true, "string", 0),
                ("priority", "Priority", false, "priority", 2),
                ("customfield_10100", "Team", false, "option", 2),
            ]
        );
        assert_eq!(
            meta.fields[1].default_value,
            Some(serde_json::json!({"name": "Major", "id": "3"}))
        );
    }

    #[tokio::test]
    async fn createmeta_reads_the_same_screen_for_field_resolution() {
        let server = create_screen_server().await;
        let meta = pat(&server).get_createmeta("PROJ", "Task").await.unwrap();
        let ids: Vec<&str> = meta.fields.keys().map(String::as_str).collect();
        assert_eq!(ids, ["customfield_10100", "priority", "summary"]);
        assert_eq!(
            meta.fields["customfield_10100"].allowed_values,
            ["Red", "Blue"]
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod server_dc_user_tests {
    //! Users, watchers and one project's priorities on Server and Data Center
    //! (a personal access token): the v2 requests and the user model without
    //! account IDs, in the shapes of Atlassian's Jira 9.12 REST reference.
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// A user as the 9.12 reference shows one: a user name and key, no
    /// account ID.
    fn user(name: &str) -> serde_json::Value {
        serde_json::json!({
            "self": format!("https://jira.example.com/rest/api/2/user?username={name}"),
            "key": format!("JIRAUSER-{name}"),
            "name": name,
            "emailAddress": format!("{name}@example.com"),
            "displayName": format!("{name} User"),
            "active": true,
            "deleted": false,
            "timeZone": "Australia/Sydney",
            "locale": "en_AU"
        })
    }

    fn users(prefix: &str, count: usize) -> serde_json::Value {
        serde_json::Value::Array((0..count).map(|i| user(&format!("{prefix}{i}"))).collect())
    }

    /// Every request `server` received, as `METHOD /path?query`.
    async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    async fn assert_only_v2(server: &MockServer) {
        let sent = sent(server).await;
        assert!(sent.iter().all(|r| r.contains(" /rest/api/2/")), "{sent:?}");
    }

    #[tokio::test]
    async fn myself_reads_v2_and_keeps_the_user_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(user("fred")))
            .expect(1)
            .mount(&server)
            .await;

        let me = pat(&server).get_myself().await.unwrap();
        assert_eq!(me.display_name, "fred User");
        assert_eq!(me.account_id, "");
        assert_eq!(me.name.as_deref(), Some("fred"));
        assert_eq!(me.key.as_deref(), Some("JIRAUSER-fred"));
        assert_eq!(me.id(), "fred");
        let json = serde_json::to_value(&me).unwrap();
        assert!(json.get("accountId").is_none(), "{json}");
        assert_eq!(json["name"], "fred");
        assert_eq!(json["key"], "JIRAUSER-fred");
    }

    #[tokio::test]
    async fn user_search_sends_username_and_asks_for_inactive_users() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .and(query_param("username", "fr"))
            .and(query_param("includeInactive", "true"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "25"))
            .and(query_param_is_missing("query"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([user("fred"), user("frank")])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let found = pat(&server).search_jira_users("fr", 25).await.unwrap();
        assert_eq!(found.count, 2);
        assert_eq!(found.users[0].name.as_deref(), Some("fred"));
        assert_eq!(found.users[0].key.as_deref(), Some("JIRAUSER-fred"));
        assert_eq!(found.users[0].id(), "fred");
        assert!(found.users[0].account_id.is_empty());
        let json = serde_json::to_value(&found).unwrap();
        assert!(json["users"][0].get("account_id").is_none(), "{json}");
        assert_eq!(json["users"][1]["name"], "frank");
    }

    #[tokio::test]
    async fn user_search_pages_by_start_at() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("a", 100)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .and(query_param("startAt", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("b", 1)))
            .expect(1)
            .mount(&server)
            .await;

        let found = pat(&server).search_jira_users("x", 0).await.unwrap();
        assert_eq!(found.count, 101);
        assert_eq!(found.users[100].id(), "b0");
    }

    #[tokio::test]
    async fn user_get_reads_by_username_and_stubs_an_unknown_one() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .and(query_param("username", "fred"))
            .and(query_param_is_missing("accountId"))
            .respond_with(ResponseTemplate::new(200).set_body_json(user("fred")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .and(query_param("username", "ghost"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["The user named 'ghost' does not exist"],
                "errors": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = pat(&server);
        let found = client
            .get_jira_users(&["fred".to_string(), "ghost".to_string()])
            .await
            .unwrap();
        assert_eq!(found.users.len(), 2, "{found:?}");
        let (fred, ghost) = (&found.users[0], &found.users[1]);
        assert_eq!(fred.id(), "fred");
        assert_eq!(fred.key.as_deref(), Some("JIRAUSER-fred"));
        assert_eq!(fred.active, Some(true));
        assert!(fred.error.is_none());
        assert_eq!(ghost.account_id, "");
        assert_eq!(ghost.name.as_deref(), Some("ghost"));
        assert_eq!(ghost.id(), "ghost");
        assert!(ghost.error.is_some());
        let json = serde_json::to_value(ghost).unwrap();
        assert!(json.get("account_id").is_none(), "{json}");
        assert_eq!(json["name"], "ghost");
    }

    /// Rejected credentials fail the whole batch, as on Cloud.
    #[tokio::test]
    async fn user_get_fails_the_batch_on_rejected_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let err = pat(&server)
            .get_jira_users(&["fred".to_string()])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("401"), "{err:#}");
    }

    /// The query of each assignable-user request, with `startAt`.
    async fn assignable_starts(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().starts_with("/rest/api/2/user/assignable/"))
            .map(|r| {
                r.url
                    .query_pairs()
                    .find(|(k, _)| k == "startAt")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[tokio::test]
    async fn assignable_users_of_an_issue_send_the_query_as_username() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("username", "fr"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "100"))
            .and(query_param_is_missing("query"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([user("fred"), user("frank")])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let found = pat(&server)
            .search_assignable_jira_users(
                &AssignableScope::Issue("PROJ-1".to_string()),
                Some("fr"),
                None,
                25,
            )
            .await
            .unwrap();
        assert_eq!(found.count, 2);
        assert_eq!(found.users[1].id(), "frank");
        assert_only_v2(&server).await;
    }

    #[tokio::test]
    async fn assignable_users_of_several_projects_list_everyone_without_a_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/multiProjectSearch"))
            .and(query_param("projectKeys", "ALPHA,BETA"))
            .and(query_param_is_missing("username"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("u", 3)))
            .expect(1)
            .mount(&server)
            .await;

        let found = pat(&server)
            .search_assignable_jira_users(
                &AssignableScope::Projects(vec!["ALPHA".to_string(), "BETA".to_string()]),
                Some("  "),
                None,
                0,
            )
            .await
            .unwrap();
        assert_eq!(found.count, 3);
    }

    /// `username` matches the start of a name there, so a check of one user
    /// keeps only the user whose name it is, in any case.
    #[tokio::test]
    async fn an_assignable_check_keeps_only_the_named_user() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("project", "PROJ"))
            .and(query_param("username", "Fred"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([user("freddie"), user("fred")])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = pat(&server);
        let scope = AssignableScope::Projects(vec!["PROJ".to_string()]);
        let found = client
            .search_assignable_jira_users(&scope, Some("ignored"), Some(" Fred "), 25)
            .await
            .unwrap();
        assert_eq!(found.count, 1);
        assert_eq!(found.users[0].id(), "fred");
    }

    #[tokio::test]
    async fn an_assignable_check_reads_on_until_the_user_or_the_end() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("fred", 100)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("startAt", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut page = users("zed", 99);
                page.as_array_mut().unwrap().push(user("fred"));
                page
            }))
            .expect(1)
            .mount(&server)
            .await;
        // The full page that has the user ends the check.
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("startAt", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("x", 1)))
            .expect(0)
            .mount(&server)
            .await;

        let found = pat(&server)
            .search_assignable_jira_users(
                &AssignableScope::Issue("PROJ-1".to_string()),
                None,
                Some("fred"),
                25,
            )
            .await
            .unwrap();
        assert_eq!(found.count, 1);
        assert_eq!(found.users[0].id(), "fred");
    }

    #[tokio::test]
    async fn assignable_users_page_by_start_at_until_a_short_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("a", 100)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("startAt", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("b", 50)))
            .mount(&server)
            .await;

        let client = pat(&server);
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let found = client
            .search_assignable_jira_users(&scope, None, None, 0)
            .await
            .unwrap();
        assert_eq!(found.count, 150);
        assert_eq!(assignable_starts(&server).await, ["0", "100"]);

        // A limit the first page fills reads nothing more.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("a", 100)))
            .mount(&server)
            .await;
        let found = client
            .search_assignable_jira_users(&scope, None, None, 2)
            .await
            .unwrap();
        assert_eq!(found.count, 2);
        assert_eq!(assignable_starts(&server).await, ["0"]);
    }

    /// Data Center 9 documents no `startAt` for this search, so a server
    /// that ignores it sends the first page again, which ends the listing.
    #[tokio::test]
    async fn assignable_users_stop_at_a_page_with_no_new_user() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users("a", 100)))
            .mount(&server)
            .await;

        let found = pat(&server)
            .search_assignable_jira_users(
                &AssignableScope::Issue("PROJ-1".to_string()),
                None,
                None,
                0,
            )
            .await
            .unwrap();
        assert_eq!(found.count, 100);
        assert_eq!(assignable_starts(&server).await, ["0", "100"]);
    }

    /// The watchers of `PROJ-1` as the 9.12 reference shows them.
    async fn mount_watchers(server: &MockServer, names: &[&str]) {
        let watchers: Vec<serde_json::Value> = names
            .iter()
            .map(|name| {
                serde_json::json!({
                    "self": format!("https://jira.example.com/rest/api/2/user?username={name}"),
                    "name": name,
                    "displayName": format!("{name} User"),
                    "active": true
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "self": "https://jira.example.com/rest/api/2/issue/PROJ-1/watchers",
                "isWatching": false,
                "watchCount": names.len(),
                "watchers": watchers
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn watchers_are_listed_by_user_name() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["fred", "alice"]).await;

        let list = pat(&server).get_watchers("PROJ-1").await.unwrap();
        assert_eq!(list.watch_count, 2);
        let ids: Vec<&str> = list.watchers.iter().map(JiraUser::id).collect();
        assert_eq!(ids, ["fred", "alice"]);
        assert_only_v2(&server).await;
    }

    #[tokio::test]
    async fn a_watcher_is_added_by_user_name_unless_already_watching() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["fred"]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/watchers"))
            .and(body_json(serde_json::json!("alice")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = pat(&server);
        assert!(client
            .add_watcher_if_absent("PROJ-1", "alice")
            .await
            .unwrap());
        // User names are compared ignoring case, as Jira compares them.
        assert!(!client
            .add_watcher_if_absent("PROJ-1", "FRED")
            .await
            .unwrap());
        assert_only_v2(&server).await;
    }

    #[tokio::test]
    async fn a_watcher_is_removed_by_user_name() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["fred"]).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/2/issue/PROJ-1/watchers"))
            .and(query_param("username", "fred"))
            .and(query_param_is_missing("accountId"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        assert!(pat(&server)
            .remove_watcher_if_present("PROJ-1", "fred")
            .await
            .unwrap());
    }

    /// A user Jira does not know is named as a user name, not an account ID.
    #[tokio::test]
    async fn an_unknown_watcher_is_explained_by_user_name() {
        let server = MockServer::start().await;
        mount_watchers(&server, &["fred"]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .and(query_param("username", "ghost"))
            .respond_with(ResponseTemplate::new(404))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/watchers"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let client = pat(&server);
        for err in [
            client
                .remove_watcher_if_present("PROJ-1", "ghost")
                .await
                .unwrap_err(),
            client
                .add_watcher_if_absent("PROJ-1", "ghost")
                .await
                .unwrap_err(),
        ] {
            let message = err.to_string();
            assert!(
                message.starts_with("Jira found no user with the user name `ghost`"),
                "{message}"
            );
            assert!(
                message.contains("A user name is not a display name"),
                "{message}"
            );
        }
        assert_only_v2(&server).await;
    }

    async fn mount_project(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/2/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "key": "PROJ",
                "name": "Project"
            })))
            .mount(server)
            .await;
    }

    fn priority(id: &str) -> serde_json::Value {
        serde_json::json!({
            "self": format!("https://jira.example.com/rest/api/2/priority/{id}"),
            "statusColor": "#009900",
            "description": "Major loss of function.",
            "iconUrl": "https://jira.example.com/images/icons/priorities/major.png",
            "name": format!("P{id}"),
            "id": id
        })
    }

    fn priorities(count: usize) -> serde_json::Value {
        serde_json::Value::Array((0..count).map(|i| priority(&i.to_string())).collect())
    }

    /// The `startAt` of each `priority/page` request.
    async fn priority_starts(server: &MockServer) -> Vec<String> {
        let requests: Vec<Request> = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.url.path() == "/rest/api/2/priority/page")
            .map(|r| {
                r.url
                    .query_pairs()
                    .find(|(k, _)| k == "startAt")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[tokio::test]
    async fn one_projects_priorities_read_priority_page_by_project_id() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .and(query_param("projectIds", "10000"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "100"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([priority("1"), priority("3")])),
            )
            .expect(1)
            .mount(&server)
            .await;
        // A bare array does not say it is the last, so the next is read.
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .and(query_param("startAt", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let list = pat(&server).get_priorities(Some("PROJ")).await.unwrap();
        let names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["P1", "P3"]);
        assert_eq!(list[0].is_default, None);
        assert_only_v2(&server).await;
    }

    #[tokio::test]
    async fn one_projects_priorities_read_a_page_object_to_its_last_page() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 1, "total": 2, "isLast": false,
                "values": [priority("1")]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .and(query_param("startAt", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 1, "maxResults": 1, "total": 2,
                "values": [priority("2")]
            })))
            .mount(&server)
            .await;

        let list = pat(&server).get_priorities(Some("PROJ")).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(priority_starts(&server).await, ["0", "1"]);

        // A page object that says it is the last ends the listing.
        server.reset().await;
        mount_project(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [priority("1")]
            })))
            .mount(&server)
            .await;
        let list = pat(&server).get_priorities(Some("PROJ")).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(priority_starts(&server).await, ["0"]);
    }

    /// A server that caps `maxResults` sends short bare arrays; the next
    /// page starts after every entry received, and an empty one ends it.
    #[tokio::test]
    async fn one_projects_priorities_read_short_pages_to_an_empty_one() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let ids = |range: std::ops::Range<usize>| {
            serde_json::Value::Array(range.map(|i| priority(&i.to_string())).collect())
        };
        for (start, body) in [
            ("0", ids(0..50)),
            ("50", ids(50..60)),
            ("60", serde_json::json!([])),
        ] {
            Mock::given(method("GET"))
                .and(path("/rest/api/2/priority/page"))
                .and(query_param("startAt", start))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }

        let list = pat(&server).get_priorities(Some("PROJ")).await.unwrap();
        assert_eq!(list.len(), 60);
        assert_eq!(priority_starts(&server).await, ["0", "50", "60"]);
    }

    #[tokio::test]
    async fn one_projects_priorities_stop_at_a_page_with_nothing_new() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .respond_with(ResponseTemplate::new(200).set_body_json(priorities(100)))
            .mount(&server)
            .await;

        let list = pat(&server).get_priorities(Some("PROJ")).await.unwrap();
        assert_eq!(list.len(), 100);
        assert_eq!(priority_starts(&server).await, ["0", "100"]);
    }

    #[tokio::test]
    async fn one_projects_priorities_on_an_older_jira_say_what_is_needed() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let err = pat(&server)
            .get_priorities(Some("PROJ"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Jira Data Center 9 or later"), "{err}");
        assert!(err.contains("without a project"), "{err}");

        // Any other failure keeps Jira's answer.
        server.reset().await;
        mount_project(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/priority/page"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = pat(&server).get_priorities(Some("PROJ")).await.unwrap_err();
        assert!(format!("{err:#}").contains("500"), "{err:#}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod transport_tests {
    use super::*;
    use crate::utils::secret_env::tests::production_sources;
    use std::collections::BTreeMap;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Where the one send of the REST client is.
    const RETRY_LOOP: &str = "utils/http.rs";
    /// Reads the npm registry from a development tool, not an Atlassian site.
    const SCHEMA_DRIFT: &str = "atlassian/adf_schema/drift.rs";
    /// Where the HTTP client is built and requests are made.
    const CLIENT: &str = "atlassian/client.rs";

    /// The ways `code`, the production source of `rel`, makes or sends an HTTP
    /// request outside the shared transport.
    fn bypasses(rel: &str, code: &str) -> Vec<String> {
        if rel == SCHEMA_DRIFT {
            return Vec::new();
        }
        let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        let sends = code.matches(".send()").count();
        // `reqwest::Client::execute` takes the request; a command's `execute`
        // takes nothing.
        let executes = code
            .match_indices(".execute(")
            .filter(|(at, found)| !code[at + found.len()..].starts_with(')'))
            .count();
        let mut found = Vec::new();
        let mut limit = |what: &str, count: usize, allowed: usize| {
            if count > allowed {
                found.push(format!("{rel}: {count} of `{what}`, {allowed} allowed"));
            }
        };
        limit(".send()", sends, usize::from(rel == RETRY_LOOP));
        limit(".execute(request)", executes, 0);
        limit("reqwest::get(", code.matches("reqwest::get(").count(), 0);
        limit(
            "reqwest::Client::",
            code.matches("reqwest::Client::").count(),
            0,
        );
        limit(
            "Client::builder()",
            code.matches("Client::builder()").count(),
            usize::from(rel == CLIENT),
        );
        if rel == CLIENT {
            // `AtlassianClient::request` is the only user of the HTTP client.
            limit("self.client", code.matches("self.client").count(), 1);
        }
        found
    }

    #[test]
    fn requests_are_sent_only_through_the_shared_transport() {
        let sources = production_sources();
        for known in [RETRY_LOOP, SCHEMA_DRIFT, CLIENT] {
            assert!(sources.iter().any(|s| s.rel == known), "{known} has moved");
        }
        let found: Vec<String> = sources
            .iter()
            .flat_map(|source| bypasses(&source.rel, &source.code))
            .collect();
        assert!(
            found.is_empty(),
            "send requests with the transport methods of `AtlassianClient`, which log each \
             attempt and retry on 429: {found:#?}"
        );
    }

    #[test]
    fn the_guard_recognises_a_bypass() {
        for (rel, code) in [
            (CLIENT, "self.client.get(url).send().await"),
            (CLIENT, "self\n .client\n .get(a); self.client.put(b)"),
            ("atlassian/jira_api.rs", "request\n.send()\n.await"),
            ("atlassian/jira_api.rs", "http.execute(request).await"),
            ("cli/atlassian/auth.rs", "reqwest::get(url).await"),
            ("mcp/jira_tools.rs", "reqwest::Client::new()"),
            ("mcp/jira_tools.rs", "Client::builder().build()"),
            (RETRY_LOOP, "a.send(); b.send()"),
        ] {
            assert!(!bypasses(rel, code).is_empty(), "{rel}: {code}");
        }
        for (rel, code) in [
            (CLIENT, "self.client.request(method, url)"),
            ("cli.rs", "command.execute().await; channel.send(1)"),
            (RETRY_LOOP, "request.send().await"),
        ] {
            assert_eq!(bypasses(rel, code), Vec::<String>::new(), "{code}");
        }
    }

    /// Answers the first request to `route` with a 429 and the next with
    /// `response`, expecting both.
    async fn rate_limited_once(verb: &str, route: &str, response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn json(body: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    #[tokio::test]
    async fn issue_reads_and_writes_retry_a_429() {
        let server = rate_limited_once(
            "GET",
            "/rest/api/3/issue/P-1",
            json(serde_json::json!({"key": "P-1", "fields": {"summary": "S"}})),
        )
        .await;
        assert_eq!(client(&server).get_issue("P-1").await.unwrap().summary, "S");

        let server =
            rate_limited_once("PUT", "/rest/api/3/issue/P-1", ResponseTemplate::new(204)).await;
        client(&server)
            .update_issue_with_custom_fields("P-1", None, Some("S"), &BTreeMap::new())
            .await
            .unwrap();
        let bodies: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.body_json::<serde_json::Value>().unwrap())
            .collect();
        assert_eq!(bodies[0], bodies[1]);
        assert_eq!(bodies[1], serde_json::json!({"fields": {"summary": "S"}}));
    }

    #[tokio::test]
    async fn screen_and_identity_reads_retry_a_429() {
        let server = rate_limited_once(
            "GET",
            "/rest/api/3/issue/P-1/editmeta",
            json(serde_json::json!({"fields": {}})),
        )
        .await;
        client(&server).get_editmeta("P-1").await.unwrap();

        let types =
            json(serde_json::json!({"total": 1, "issueTypes": [{"id": "1", "name": "Task"}]}));
        let screen = json(serde_json::json!({"total": 0, "fields": []}));
        let server = rate_limited_once(
            "GET",
            "/rest/api/3/issue/createmeta/P/issuetypes",
            types.clone(),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/P/issuetypes/1"))
            .respond_with(screen.clone())
            .mount(&server)
            .await;
        client(&server).get_createmeta("P", "Task").await.unwrap();

        let server =
            rate_limited_once("GET", "/rest/api/3/issue/createmeta/P/issuetypes/1", screen).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/P/issuetypes"))
            .respond_with(types)
            .mount(&server)
            .await;
        client(&server)
            .get_project_create_meta("P", "Task")
            .await
            .unwrap();

        let server = rate_limited_once(
            "GET",
            "/rest/api/3/myself",
            json(serde_json::json!({"displayName": "A", "accountId": "a"})),
        )
        .await;
        client(&server).get_myself().await.unwrap();
    }

    /// A server asking for a longer wait than the limit gets an error naming
    /// the wait, not a hang, whichever transport method sent the request.
    /// The limit can be overridden in `settings.json`, so the server asks for
    /// one second more than whatever it is.
    #[tokio::test]
    async fn a_wait_beyond_the_limit_is_an_error_naming_it() {
        let limit = crate::utils::http::max_retry_wait().as_secs();
        let asked = limit + 1;
        let server = MockServer::start().await;
        Mock::given(path("/x"))
            .respond_with(
                ResponseTemplate::new(429).append_header("Retry-After", asked.to_string()),
            )
            .mount(&server)
            .await;
        let url = format!("{}/x", server.uri());
        let client = client(&server);
        let errors = [
            client.get_json(&url).await.unwrap_err(),
            client.post_json(&url, &1).await.unwrap_err(),
            client.put_json(&url, &1).await.unwrap_err(),
            client.delete(&url).await.unwrap_err(),
            client.get_bytes(&url).await.unwrap_err(),
            client
                .post_multipart(&url, || async { Ok(reqwest::multipart::Form::new()) }, &[])
                .await
                .unwrap_err(),
        ];
        for error in errors {
            assert_eq!(
                error.to_string(),
                format!(
                    "HTTP 429: the server asked to wait {asked}s before retrying, longer than the \
                     {limit}s limit. Try again later, or raise JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS"
                )
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn an_upload_retries_a_429_with_the_whole_file() {
        let server = rate_limited_once(
            "POST",
            "/rest/api/3/issue/P-1/attachments",
            json(serde_json::json!([])),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "the content").unwrap();

        client(&server)
            .upload_attachments("P-1", &[file])
            .await
            .unwrap();

        for request in server.received_requests().await.unwrap() {
            assert_eq!(request.headers["x-atlassian-token"], "no-check");
            assert!(request.headers.contains_key("authorization"));
            let body = String::from_utf8_lossy(&request.body);
            assert!(body.contains("the content"), "{body}");
        }
    }
}

/// What the client gives the request log (rust-works/jiraiya#150).
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod request_log_tests {
    use super::*;
    use crate::request_log::{test_sink, RequestLogContext, CTX};
    use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    /// The records `client` writes for one POST to a mock server.
    async fn records_of_a_post(client_for: impl Fn(&str) -> AtlassianClient) -> Vec<String> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 1})))
            .mount(&server)
            .await;
        let client = client_for(&server.uri());
        let ctx = RequestLogContext::mcp("client-log-test");
        let id = ctx.invocation_id.clone();
        let url = format!("{}/rest/api/3/issue", server.uri());
        CTX.scope(ctx, async {
            client
                .post_json(&url, &serde_json::json!({"fields": {}}))
                .await
                .unwrap();
        })
        .await;
        test_sink::records_for(&id)
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn every_request_names_the_principal_and_never_the_secret() {
        let basic = records_of_a_post(|uri| {
            AtlassianClient::new(uri, "user@test.com", "token-secret").unwrap()
        })
        .await;
        assert_eq!(basic.len(), 1, "{basic:?}");
        let record: serde_json::Value = serde_json::from_str(&basic[0]).unwrap();
        assert_eq!(record["auth_principal"], "user@test.com");
        assert_eq!(record["status_code"], 201);
        assert_eq!(record["service"], "jira");
        assert!(!basic[0].contains("token-secret"), "{}", basic[0]);

        let bearer = records_of_a_post(|uri| {
            AtlassianClient::with_auth(
                uri,
                &AtlassianAuth::Bearer {
                    token: "private-pat".into(),
                },
            )
            .unwrap()
        })
        .await;
        assert_eq!(bearer.len(), 1, "{bearer:?}");
        let record: serde_json::Value = serde_json::from_str(&bearer[0]).unwrap();
        assert_eq!(record["auth_principal"], "pat");
        assert!(!bearer[0].contains("private-pat"), "{}", bearer[0]);
    }

    /// An upload whose file cannot be read is never sent, but still leaves an
    /// `http` record naming the request and why it failed
    /// (rust-works/jiraiya#239).
    #[tokio::test]
    async fn an_upload_whose_file_cannot_be_read_is_recorded_with_its_error() {
        let server = MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "secret").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.txt");
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();

        let error = CTX
            .scope(
                ctx,
                client.upload_attachments("P-1", std::slice::from_ref(&missing)),
            )
            .await
            .unwrap_err();

        let reason = format!("Failed to read file metadata for {}", missing.display());
        assert!(format!("{error:#}").starts_with(&reason), "{error:#}");
        assert!(server.received_requests().await.unwrap().is_empty());
        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.kind, request_log::RecordKind::Http);
        assert_eq!(record.method.as_deref(), Some("POST"));
        assert_eq!(
            record.url.as_deref(),
            Some(format!("{}/rest/api/3/issue/P-1/attachments", server.uri()).as_str())
        );
        assert_eq!(record.status_code, None);
        assert_eq!(record.auth_principal.as_deref(), Some("user@test.com"));
        let logged = record.error.as_deref().unwrap();
        assert!(logged.starts_with(&format!("{reason}: ")), "{logged}");
    }

    /// A request that cannot be sent leaves an `http` record whose error,
    /// reqwest's own text naming the request URL, has the URL's secret query
    /// value redacted, as its `url` does (rust-works/jiraiya#272).
    #[tokio::test]
    async fn a_send_error_is_recorded_with_its_url_redacted() {
        // Port 0 can never be connected to, so the request is never sent, with
        // no race for a freed port another test could bind meanwhile.
        let instance = "http://127.0.0.1:0";
        let client = AtlassianClient::new(instance, "user@test.com", "secret").unwrap();
        let url = format!("{instance}/rest/api/3/myself?access_token=s3cret");
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();

        let error = CTX.scope(ctx, client.get_json(&url)).await.unwrap_err();

        assert!(format!("{error:#}").contains("s3cret"), "{error:#}");
        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.status_code, None);
        let redacted = format!("{instance}/rest/api/3/myself?access_token=REDACTED");
        assert_eq!(record.url.as_deref(), Some(redacted.as_str()));
        let logged = record.error.as_deref().unwrap();
        assert!(
            logged.starts_with(&format!("error sending request for url ({redacted})")),
            "{logged}"
        );
        let line = serde_json::to_string(record).unwrap();
        assert!(!line.contains("s3cret"), "{line}");
    }

    #[test]
    fn the_extras_hide_the_credentials_and_read_bodies_by_their_type() {
        let client = AtlassianClient::new("https://h.example", "user@test.com", "secret").unwrap();
        let mut sent = HeaderMap::new();
        sent.insert(AUTHORIZATION, client.auth_header.clone());
        sent.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let mut answer = HeaderMap::new();
        answer.insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
        let attempt = Attempt {
            started: std::time::Instant::now(),
            status: Some(200),
            error: None,
            request_headers: Some(&sent),
            request_body: Some(SentBody::Bytes(br#"{"a":1}"#)),
            response_headers: Some(&answer),
            response_body: Some(b"\x89PNG"),
        };
        let extra = client.log_extra(&attempt);
        assert_eq!(extra.auth_principal.as_deref(), Some("user@test.com"));
        assert_eq!(extra.request_headers["authorization"], "REDACTED");
        assert_eq!(extra.request_headers["content-type"], "application/json");
        assert_eq!(extra.response_headers["content-type"], "image/png");
        assert_eq!(extra.request_body.as_deref(), Some(r#"{"a":1}"#));
        assert_eq!(
            extra.response_body.as_deref(),
            Some("<4 bytes of image/png, not recorded>")
        );

        let streamed = client.log_extra(&Attempt {
            request_body: Some(SentBody::Streamed),
            response_headers: None,
            response_body: None,
            ..attempt
        });
        assert_eq!(
            streamed.request_body.as_deref(),
            Some(request_log::STREAMED_BODY)
        );
        assert!(streamed.response_headers.is_empty());
        assert!(streamed.response_body.is_none());
    }
}

/// A client for an OAuth login (rust-works/jiraiya#606): what is sent where.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod oauth_tests {
    use std::sync::Arc;

    use super::*;
    use crate::atlassian::confluence_api::ConfluenceApi;
    use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus};
    use crate::atlassian::oauth::{now_unix, Endpoints, OAuthCredentials, OAuthRuntime, TokenHome};
    use crate::request_log::{test_sink, RequestLogContext, CTX};
    use crate::test_support::env::MapEnv;
    use crate::utils::secret::Secret;
    use wiremock::matchers::{header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CLOUD: &str = "cloud-1";
    const ACCESS: &str = "oauth-access-secret";

    struct Fixture {
        dir: tempfile::TempDir,
        gateway: MockServer,
        other: MockServer,
    }

    impl Fixture {
        async fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                gateway: MockServer::start().await,
                other: MockServer::start().await,
            }
        }

        /// The site, which is the gateway's own address under another name.
        fn site(&self) -> String {
            format!("http://localhost:{}", self.gateway.address().port())
        }

        fn credentials(&self, scopes: &[&str]) -> AtlassianAuth {
            AtlassianAuth::OAuth(Box::new(OAuthCredentials {
                access_token: Some(Secret::new(ACCESS)),
                refresh_token: None,
                expires_at: Some(now_unix() + 3600),
                cloud_id: CLOUD.to_string(),
                scopes: scopes.iter().map(ToString::to_string).collect(),
                home: TokenHome {
                    settings_path: Some(self.dir.path().join("settings.json")),
                    profile: None,
                    read_only: None,
                },
                runtime: OAuthRuntime {
                    endpoints: Endpoints {
                        auth_base: self.gateway.uri(),
                        api_base: self.gateway.uri(),
                    },
                    env: Arc::new(MapEnv::new()),
                },
            }))
        }

        fn client(&self) -> AtlassianClient {
            AtlassianClient::with_auth(&self.site(), &self.credentials(&[])).unwrap()
        }
    }

    /// The mismatch answer of the gateway, for `path` under Confluence.
    async fn mount_scope_mismatch(fx: &Fixture, wiki_path: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/ex/confluence/{CLOUD}{wiki_path}")))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "code": 401,
                "message": "Unauthorized; scope does not match",
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
    }

    async fn mount_json(fx: &Fixture, wiki_path: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!("/ex/confluence/{CLOUD}{wiki_path}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&fx.gateway)
            .await;
    }

    /// The reason a blog post's title was left unchecked: short, naming the
    /// scope that would allow it and none the token has.
    fn assert_short_note(note: &str) {
        for part in [
            "the title was not checked against the blog posts of space",
            "the site's time zone could not be read",
            "`manage:confluence-configuration`",
        ] {
            assert!(note.contains(part), "{part}: {note}");
        }
        assert!(!note.contains("read:page:confluence"), "{note}");
        assert!(!note.contains("systemInfo"), "{note}");
        assert!(note.len() < 350, "{} bytes: {note}", note.len());
    }

    #[tokio::test]
    async fn a_blog_post_is_created_unchecked_when_the_site_settings_are_refused() {
        let fx = Fixture::new().await;
        mount_json(
            &fx,
            "/wiki/api/v2/spaces",
            serde_json::json!({"results": [{"id": "98765", "key": "ENG"}]}),
        )
        .await;
        mount_scope_mismatch(&fx, "/wiki/rest/api/settings/systemInfo").await;
        let auth = fx.credentials(&["read:page:confluence", "write:page:confluence"]);
        let client = AtlassianClient::with_auth(&fx.site(), &auth).unwrap();
        let check = ConfluenceApi::new(client)
            .check_new_content(
                ConfluenceContentType::BlogPost,
                "ENG",
                "Title",
                None,
                PageStatus::Current,
            )
            .await
            .unwrap();
        assert_eq!(check.space_id, "98765");
        assert_short_note(&check.unchecked.unwrap());
    }

    #[tokio::test]
    async fn a_blog_draft_is_published_unchecked_when_the_site_settings_are_refused() {
        let fx = Fixture::new().await;
        mount_json(
            &fx,
            "/wiki/api/v2/blogposts/777",
            serde_json::json!({
                "id": "777", "title": "Plan", "status": "draft", "spaceId": "98765",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {
                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                }},
            }),
        )
        .await;
        mount_json(
            &fx,
            "/wiki/api/v2/spaces/98765",
            serde_json::json!({"id": "98765", "key": "ENG"}),
        )
        .await;
        mount_scope_mismatch(&fx, "/wiki/rest/api/settings/systemInfo").await;
        let auth = fx.credentials(&["read:page:confluence", "write:page:confluence"]);
        let client = AtlassianClient::with_auth(&fx.site(), &auth).unwrap();
        let update = ConfluenceApi::new(client)
            .plan_publish_of(ConfluenceContentType::BlogPost, "777", None)
            .await
            .unwrap();
        assert_short_note(&update.unchecked.unwrap());
    }

    #[tokio::test]
    async fn an_oauth_client_is_a_cloud_client_and_logs_oauth_as_the_principal() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/myself")))
            .and(header("authorization", format!("Bearer {ACCESS}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "displayName": "Me",
                "accountId": "acc-1",
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let client = fx.client();
        assert!(matches!(client.auth_mode(), AuthMode::Basic));
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();
        let me = CTX.scope(ctx, client.get_myself()).await.unwrap();
        assert_eq!(me.display_name, "Me");

        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].auth_principal.as_deref(), Some("oauth"));
        assert_eq!(records[0].status_code, Some(200));
        let line = serde_json::to_string(&records[0]).unwrap();
        assert!(!line.contains(ACCESS), "{line}");
        assert!(
            line.contains(&format!("/ex/jira/{CLOUD}/rest/api/3/myself")),
            "{line}"
        );
    }

    #[tokio::test]
    async fn every_kind_of_request_goes_to_the_gateway_with_the_token() {
        let fx = Fixture::new().await;
        let jira = format!("/ex/jira/{CLOUD}/rest/api/3");
        Mock::given(header("authorization", format!("Bearer {ACCESS}").as_str()))
            .and(path(format!("{jira}/issue/P-1")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&fx.gateway)
            .await;
        Mock::given(header("authorization", format!("Bearer {ACCESS}").as_str()))
            .and(path(format!("{jira}/issue/P-1/watchers")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&fx.gateway)
            .await;
        Mock::given(header("authorization", format!("Bearer {ACCESS}").as_str()))
            .and(path(format!("{jira}/issue/P-1/attachments")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&fx.gateway)
            .await;
        let client = fx.client();
        let site = fx.site();
        let url = |tail: &str| format!("{site}/rest/api/3/{tail}");

        assert_eq!(
            client
                .put_json(&url("issue/P-1"), &serde_json::json!({}))
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(
            client
                .post_json(&url("issue/P-1/watchers"), &serde_json::json!("a"))
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(
            client.delete(&url("issue/P-1")).await.unwrap().status(),
            204
        );
        assert_eq!(
            client
                .put_or_delete_no_check(true, &url("issue/P-1"))
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(
            client
                .put_or_delete_no_check(false, &url("issue/P-1"))
                .await
                .unwrap()
                .status(),
            204
        );
        let file = fx.dir.path().join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        client.upload_attachments("P-1", &[file]).await.unwrap();

        let seen = fx.gateway.received_requests().await.unwrap();
        assert_eq!(seen.len(), 6);
        assert!(seen.iter().all(
            |r| r.headers.get("authorization").unwrap().to_str().unwrap()
                == format!("Bearer {ACCESS}")
        ));
        assert!(seen
            .iter()
            .all(|r| r.url.path().starts_with(&format!("/ex/jira/{CLOUD}/"))));
    }

    #[tokio::test]
    async fn confluence_goes_to_its_own_gateway_path_and_keeps_wiki() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/ex/confluence/{CLOUD}/wiki/rest/api/user/current"
            )))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "displayName": "Me",
                "accountId": "acc-1",
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let identity = fx
            .client()
            .auth_identity(AuthService::Confluence)
            .await
            .unwrap();
        assert_eq!(identity.display_name, "Me");
    }

    #[tokio::test]
    async fn a_download_redirected_to_a_media_host_arrives_without_the_token() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path("/media/file"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bytes".to_vec()))
            .mount(&fx.other)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/ex/jira/{CLOUD}/rest/api/3/attachment/content/1"
            )))
            .respond_with(ResponseTemplate::new(303).insert_header(
                "location",
                format!("{}/media/file", fx.other.uri()).as_str(),
            ))
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/attachment/content/1", fx.site());
        let bytes = fx.client().get_bytes(&url).await.unwrap();
        assert_eq!(bytes, b"bytes");
        for request in fx.other.received_requests().await.unwrap() {
            assert!(!request.headers.contains_key("authorization"));
        }
    }

    #[tokio::test]
    async fn a_confluence_download_link_says_oauth_cannot_fetch_it() {
        let fx = Fixture::new().await;
        let url = format!("{}/wiki/download/attachments/1/x.txt", fx.site());
        let error = fx.client().get_bytes(&url).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("does not accept an OAuth token"),
            "{error:#}"
        );
        assert!(fx.gateway.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_token_that_lacks_a_scope_gets_an_error_naming_it() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "code": 401,
                "message": "Unauthorized; scope does not match",
            })))
            .mount(&fx.gateway)
            .await;
        let client =
            AtlassianClient::with_auth(&fx.site(), &fx.credentials(&["read:jira-work"])).unwrap();
        let error = client.get_myself().await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("read:jira-user"), "{text}");
        assert!(text.contains("jiraiya login"), "{text}");
    }

    #[tokio::test]
    async fn any_other_401_is_a_rejected_credential_as_before() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401).set_body_string("nope"))
            .mount(&fx.gateway)
            .await;
        let error = fx
            .client()
            .auth_identity(AuthService::Jira)
            .await
            .unwrap_err();
        assert!(
            error.downcast_ref::<AtlassianError>().is_some()
                || format!("{error:#}").contains("401"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn rejected_oauth_credentials_say_to_log_in_again_not_to_check_the_api_token() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("x-seraph-loginreason", "AUTHENTICATED_FAILED"),
            )
            .mount(&fx.gateway)
            .await;
        let error = fx.client().get_myself().await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("the credentials were rejected"), "{text}");
        assert!(text.contains("`jiraiya login` again"), "{text}");
        assert!(!text.contains("ATLASSIAN_API_TOKEN"), "{text}");
    }

    #[tokio::test]
    async fn an_api_token_client_still_talks_to_the_site_itself() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "displayName": "Me",
                "accountId": "a",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "me@example.com", "t").unwrap();
        client.get_myself().await.unwrap();
        let seen = server.received_requests().await.unwrap();
        assert!(seen[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Basic "));
    }

    #[tokio::test]
    async fn a_login_with_a_bad_cloud_id_builds_no_client() {
        let fx = Fixture::new().await;
        let AtlassianAuth::OAuth(mut credentials) = fx.credentials(&[]) else {
            unreachable!()
        };
        credentials.cloud_id = "a/b".to_string();
        assert!(AtlassianClient::with_auth(
            "https://example.atlassian.net",
            &AtlassianAuth::OAuth(credentials)
        )
        .is_err());
    }
}
