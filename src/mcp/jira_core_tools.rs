//! MCP tool handlers for JIRA operations.
//!
//! Each handler constructs an [`AtlassianClient`] via the shared
//! `create_client()` helper, dispatches to the underlying client method, and
//! serializes the result as YAML (the AI-friendly default per ADR-0001 /
//! ADR-0002). Errors from the client — including missing credentials — are
//! surfaced via [`super::error::tool_error`] rather than panicking.

use std::collections::BTreeSet;

use super::truncate::{
    build_truncated_result, confirmation_result, newest_entries_result, opening_record_result,
    shorten_reason, warned_write_result, whole_document_result, write_result,
};
use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_patch::SectionSelector;
use crate::atlassian::adf_validated::{
    body_to_validated_adf, fill_value_local_ids, ValidatedAdfDocument,
};
use crate::atlassian::api::AtlassianApi;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::comment_body::{check_comment_body, render_comment_body_jfm};
use crate::atlassian::convert::adf_to_markdown;
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::create::{
    create_planned_jira_issue, plan_create_fields, resolve_create_custom_fields,
    resolve_jira_create, summary_field,
};
use crate::atlassian::custom_fields::{
    apply_user_field_overrides, check_user_overrides, convert_textarea_string_values,
    ids_to_key_by, on_edit_screen, resolve_custom_fields, resolve_rich_text_read_field,
};
use crate::atlassian::document::{issue_to_jfm_document_keyed, opens_frontmatter, strip_bom};
use crate::atlassian::jira_api::{jira_content_item, JiraApi};
use crate::atlassian::jira_bulk::{check_bulk_descriptions, run_bulk_create};
pub use crate::atlassian::jira_bulk::{BulkIssueSpec, BulkLinkSpec};
use crate::atlassian::jira_bulk_read::{BulkEntry, BulkOutcome};
use crate::atlassian::jira_create_check::{check_create, NewIssue};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_digest::check_read_digest;
use crate::atlassian::jira_hierarchy::{
    check_changed_parent, check_explicit_parent, check_explicit_type, removes_parent,
};
use crate::atlassian::jira_marks::{check_field_marks, check_marks};
use crate::atlassian::jira_named_ids::{check_unlisted_ids, resolve_naming_held, WriteTarget};
use crate::atlassian::jira_team::offer_teams;
use crate::atlassian::jira_types::{
    AssignableScope, FieldSelection, JiraComment, JiraReportedVisibility, JiraTransition,
    JiraVisibility, JiraVisibilityChange, JiraVisibilityType,
};
use crate::atlassian::jira_write::{
    check_field_values, compare_description_field, plan_document_fields, unwritten_parts,
    DescriptionEffect, FieldPlan, JiraDocument,
};
use crate::atlassian::media_embed::{
    embed_body_over, has_embeddable_images, JiraAttachmentStore, LeftAsIs,
};
use crate::atlassian::section_view::{section_document, section_document_for, JiraSectionTarget};
use crate::atlassian::transition_fields::{
    resolve_transition_fields_for, ResolvedTransitionFields,
};
use crate::cli::atlassian::helpers::{create_client, issue_fields_json};
use crate::cli::atlassian::jira::comment::{check_comment_editable, check_comment_edited};
use crate::cli::atlassian::jira::comment_audience::NewComment;
use crate::cli::atlassian::jira::read::{dedupe_keys, issue_adf_value, render_jfm};
use crate::cli::atlassian::jira::transition::{TransitionComment, TransitionPreview};
use crate::cli::atlassian::jira::visibility::Caller;
use crate::mcp::jira_tools::default_notify_users;

use super::cancel::TaskCall;
use super::catalogue_cache::CatalogueCache;
use super::content_input::{name_blank_comment_file, require_content_input, resolve_content_input};
use super::dry_run::{
    dry_run_delete_yaml, dry_run_outcome_yaml, dry_run_request_yaml, dry_run_sequence_yaml,
};
use super::error::tool_error;
use super::jira_wiki::{self, is_wiki};
use super::local_path::resolve_local_path;
use super::output_file::{prepare_output_file, OutputFile};
use super::patch_tools::{SectionReadParams, SECTION_NOT_ADF};
use super::server::JiraiyaServer;
use super::warnings_yaml::prepend_warnings_key;

// ── parameter types ────────────────────────────────────────────────────────

/// Parameters for the `jira_read` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraReadParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Output format — `jfm` (default) returns JFM markdown with YAML
    /// frontmatter; `adf` returns the raw ADF description payload as JSON;
    /// `wiki` (Jira Server and Data Center) returns the description's wiki
    /// markup and nothing else, as Jira holds it, empty when there is none.
    #[serde(default)]
    pub format: Option<String>,
    /// Fields to include beyond the standard ones, each a field ID (e.g.
    /// `customfield_10088`, `duedate`) or name (e.g. `Acceptance Criteria`).
    /// They appear under `custom_fields:` in the frontmatter (rich-text ones
    /// as body sections); with `format = "adf"` the result is a JSON object of
    /// the description and each field, keyed by field ID. Mirrors
    /// `jiraiya jira read --fields`.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// Include every field that has a value on the issue. Cannot be combined
    /// with `fields`. Mirrors `jiraiya jira read --all-fields`.
    #[serde(default)]
    pub all_fields: Option<bool>,
    /// Rich-text field whose `section` to read instead of the description, by
    /// field ID (e.g. `customfield_10088`) or display name (e.g.
    /// `"Acceptance Criteria"`, `"Environment"`). Requires `section`; cannot
    /// be combined with `fields` or `all_fields`. Omit to read a section of
    /// the description. Mirrors `jiraiya jira read --field`.
    #[serde(default)]
    pub field: Option<String>,
    /// `section`, `level` and `occurrence`: return one section of the
    /// description (or of `field`). Not with `fields` or `all_fields`.
    #[serde(flatten)]
    pub section: SectionReadParams,
}

/// Parameters for the `jira_read_many` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraReadManyParams {
    /// JIRA issue keys or IDs (e.g. `["PROJ-1", "PROJ-2"]`). Repeats are read
    /// once. Any number; they are fetched up to 100 per request.
    pub keys: Vec<String>,
    /// Output format of each issue's `content`, as for `jira_read`: `jfm`
    /// (default) or `adf`.
    #[serde(default)]
    pub format: Option<String>,
    /// Fields to include beyond the standard ones, by ID or name, as for
    /// `jira_read`.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// Include every field that has a value, as for `jira_read`. Cannot be
    /// combined with `fields`.
    #[serde(default)]
    pub all_fields: Option<bool>,
}

/// Parameters for the `jira_read_to_file` tool: those of `jira_read`, plus
/// where to write the result.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraReadToFileParams {
    /// The issue to read and how, as for `jira_read`.
    #[serde(flatten)]
    pub read: JiraReadParams,
    /// The file to write the rendered content to (e.g. `~/PROJ-123.md`). A
    /// relative path resolves against the MCP server's working directory and
    /// a leading `~` against the home directory; the summary's `path` is the
    /// absolute path written. Fails, before fetching, if a file is already
    /// there, unless `overwrite` is true.
    pub output_file: String,
    /// Replaces a file already at `output_file`. Defaults to false.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Parameters for the `jira_search` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraSearchParams {
    /// Raw JQL query string (e.g., `project = PROJ AND status = Open`). When
    /// provided it is used verbatim, and the convenience filters below must
    /// be left out. Optional — supply either `jql` or at least one filter.
    #[serde(default)]
    pub jql: Option<String>,
    /// Convenience filter: project key. ANDed with the other filters when
    /// `jql` is not provided.
    #[serde(default)]
    pub project: Option<String>,
    /// Convenience filter: assignee (display name or email). ANDed with the
    /// other filters when `jql` is not provided.
    #[serde(default)]
    pub assignee: Option<String>,
    /// Convenience filter: status name. ANDed with the other filters when
    /// `jql` is not provided.
    #[serde(default)]
    pub status: Option<String>,
    /// Runs the JQL of this saved filter (from `jira_filter_list`). Cannot be
    /// combined with `jql`, `project`, `assignee` or `status`.
    #[serde(default)]
    pub filter_id: Option<String>,
    /// Maximum number of results. Defaults to 20; `0` means unlimited.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Fields to return for each issue on top of the standard ones (key,
    /// summary, status, issue type, assignee, priority, labels), each a field
    /// ID (e.g. `duedate`, `customfield_10016`) or name (e.g. `Story Points`).
    /// They come back under each issue's `custom_fields` with their ID, name
    /// and raw value.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// When true, returns only `count:`, how many issues match, without
    /// fetching them; `limit` and `fields` are ignored. Jira Cloud gives an
    /// estimate and rejects a query with no restriction (e.g. a bare
    /// `ORDER BY`) here; Server and Data Center give the exact count.
    #[serde(default)]
    pub count: Option<bool>,
}

/// Parameters for the `jira_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraCreateParams {
    /// Full JFM document (YAML frontmatter + markdown body), e.g. the output
    /// of `jira_read` with the frontmatter edited. When provided, `project`,
    /// `summary`, `issue_type`, `parent`, `assignee`, `priority`, labels and
    /// custom fields are taken from the frontmatter (the project derives from `key:`
    /// when no `project:` is set) and the body becomes the description — so the
    /// read → edit → create round-trip works without re-specifying fields.
    /// `key`, `status` and custom fields the create cannot set are skipped
    /// with a warning in the result; an unknown frontmatter key or custom field
    /// name is an error. The `project`/`summary`/
    /// `issue_type` parameters below still override their frontmatter
    /// counterparts (a warning is returned when they do); passing `description`
    /// or `custom_fields` together with `document` is an error (put custom fields
    /// in the document's `custom_fields:` frontmatter). See resource
    /// `jiraiya://specs/jfm`.
    #[serde(default)]
    pub document: Option<String>,
    /// Filesystem path the server reads the JFM `document` from, instead of
    /// `document`. Prefer this when the document is already on disk — it avoids
    /// re-emitting the whole document inline. Mutually exclusive with `document`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub document_path: Option<String>,
    /// Project key (e.g., `PROJ`). Required unless `document` carries a
    /// `project:` (or a `key:` it can be derived from). Overrides frontmatter.
    #[serde(default)]
    pub project: Option<String>,
    /// Issue summary / title. Required unless `document` carries one, or a
    /// `Summary` entry in `custom_fields` gives it (not both). Overrides
    /// frontmatter.
    #[serde(default)]
    pub summary: Option<String>,
    /// Optional description in JFM markdown — see resource
    /// `jiraiya://specs/jfm` for syntax. JFM is GitHub-style markdown,
    /// NOT JIRA wiki markup (use `##` not `h2.`, triple-backtick fences not
    /// `{code}`, backtick inline code not `{{...}}`). Rejected when `document`
    /// is provided (the document body is the description).
    #[serde(default)]
    pub description: Option<String>,
    /// Filesystem path the server reads the description from, instead of
    /// `description`. Prefer this when the description is already on disk — it
    /// avoids re-emitting a large body inline. Mutually exclusive with
    /// `description` (and, like `description`, rejected when
    /// `document`/`document_path` is given).
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub description_path: Option<String>,
    /// Issue type (defaults to `Task`). Overrides frontmatter.
    #[serde(default)]
    pub issue_type: Option<String>,
    /// Custom fields to set at create time, as a map of field name *or*
    /// canonical id (e.g. `"Story Points"` or `"customfield_10016"`) to its
    /// value. Names are resolved against the project/issue-type create screen
    /// (`createmeta`), so pass the name back from a `400`
    /// "`<Field> is required`" error directly. Values are natural JSON (text
    /// and names as strings: a decimal such as `2.10`, which JSON reads as
    /// `2.1`, is refused where one is expected): a
    /// string or number for scalar/number/date fields, a string for
    /// select/option fields (sent as `{"value": ...}`), an array of strings
    /// for multi-selects and labels, an issue key string for issue-link
    /// fields such as `Parent` (sent as `{"key": ...}`), and an account ID
    /// (or `{name, account_id}` as `jira_read` gives it; a list of them for a
    /// multi-user field) for user-valued custom fields (sent as
    /// `{"accountId": ...}`; a display name is refused, never looked up), and a
    /// version's name or ID for a version picker, and a list of them for a
    /// components or versions field (sent as `{"id": ...}`, one per value; a
    /// name the screen does not list is refused), `{originalEstimate,
    /// remainingEstimate}` (or snake_case) for time tracking, a parent string
    /// or `{value, child}` (or `{id, child: {id}}`) for cascading selects, and
    /// a positive numeric sprint ID for the Sprint field, and a team's ID or
    /// whole name for the Team field (a name is refused when Jira may have cut
    /// off its list of teams for it, and a just-created team may not be listed yet; a
    /// sub-task has its parent's team whatever is given). `null` or `""` gives
    /// a field no value, as in `jira_edit`. Use this for fields
    /// a project requires at create time — without them JIRA rejects the
    /// create with HTTP 400. To change fields after creation use `jira_edit`.
    /// The description belongs in `description`: a `Description` entry here
    /// together with `description` (or `description_path`) is rejected. A
    /// `Summary` entry may give the summary instead of `summary`, not with it.
    /// Give each field once: a name and its ID together are rejected.
    #[serde(default)]
    pub custom_fields: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    /// Format of the description: `jfm` (default), or `wiki` to send
    /// `description` (or `description_path`) as it is, as the wiki markup of
    /// an issue of Jira Server or Data Center. With `wiki`, `project` and
    /// `summary` are required, `document` and `custom_fields` are not taken,
    /// and a dry run reads nothing from the site.
    #[serde(default)]
    pub format: Option<String>,
    /// When true, validate and return the would-be request (method, path,
    /// body) without creating the issue. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_bulk_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraBulkCreateParams {
    /// Issues to create, in order. May be empty to only create `links` between
    /// existing issues.
    pub issues: Vec<BulkIssueSpec>,
    /// Dependency links to create after the issues. Each endpoint is resolved
    /// alias-first (to the freshly-minted key), else treated as an existing
    /// issue key.
    #[serde(default)]
    pub links: Option<Vec<BulkLinkSpec>>,
    /// When true, stop at the first failed create or link instead of
    /// continuing. The partial report is still returned. Defaults to false
    /// (continue-on-error).
    #[serde(default)]
    pub fail_fast: Option<bool>,
}

/// Parameters for the `jira_write` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWriteParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// New description body. Interpreted per `format`. Omit to leave the
    /// existing description unchanged (useful when only updating
    /// `assignee`/`reporter`/`fields`).
    ///
    /// For `format = "jfm"` (the default), this is GitHub-style markdown,
    /// NOT JIRA wiki markup. Use `##` not `h2.`, triple-backtick fences not
    /// `{code}`, backtick inline code not `{{...}}`. Full reference:
    /// MCP resource `jiraiya://specs/jfm`.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the description body from, instead of
    /// `content`. Prefer this when the body is already on disk — it avoids
    /// re-emitting a large body inline. Mutually exclusive with `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Content format — `jfm` (default) parses Markdown/JFM; `adf` accepts
    /// a raw ADF JSON document; `wiki` (Jira Server and Data Center) sends
    /// `content` as it is, as the description and nothing else (no
    /// frontmatter, `assignee`, `reporter` or `fields`; a blank one does not
    /// clear the description).
    #[serde(default)]
    pub format: Option<String>,
    /// Assignee `accountId`. The empty string `""` clears the assignee;
    /// `"-1"` triggers JIRA automatic assignment. Use `jira_user_assignable`
    /// (or `jira_user_search`) to resolve a name or email to an `accountId`.
    #[serde(default)]
    pub assignee: Option<String>,
    /// Reporter `accountId`. The empty string `""` clears it where the project
    /// allows an issue without one; there is no automatic reporter.
    #[serde(default)]
    pub reporter: Option<String>,
    /// Additional `fields` keys merged into the issue update payload.
    /// Keys must already be canonical JIRA field ids (e.g. `priority`,
    /// `labels`, `customfield_10010`). Values must already be in the API's
    /// JSON shape (e.g. `{"name": "High"}` for priority,
    /// `["a", "b"]` for labels) — with one ergonomic exception: a string
    /// value targeting a rich-text textarea custom field (e.g.
    /// `{"customfield_10088": "- bullet\n- bullet"}`) is auto-converted
    /// from JFM markdown to ADF, and the empty string `""` clears such a
    /// field. Pass a JSON object instead of a string to bypass conversion
    /// (raw ADF); one that breaks the ADF schema is refused, unless the
    /// field holds it already or breaks it the same way. Setting `assignee` or `reporter` here collides with the
    /// typed parameters and is rejected — pass the typed parameter instead.
    /// Likewise the description belongs in `content`: `description` here
    /// together with `content` (or `content_path`) is rejected.
    #[serde(default)]
    pub fields: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    /// Whether Jira emails the issue's watchers about the edit (default
    /// `true`). `false` sends `notifyUsers=false`, which does not guarantee
    /// silence: Jira may email them all the same, or refuse the edit. For an
    /// issue edit Atlassian documents that withholding the email needs Jira
    /// or project administration.
    /// Attachments that `upload_images` adds are separate changes it does
    /// not cover.
    #[serde(default = "default_notify_users")]
    pub notify_users: bool,
    /// When true, validate and return the would-be request (method, path,
    /// body) without updating the issue. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the issue and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`. A dry run
    /// uploads nothing.
    #[serde(default)]
    pub upload_images: bool,
    /// Writes a JFM document's fields over changes made in the issue since it
    /// was read. Without it such a write is refused, and so is its dry run:
    /// the document's `digest:` says what each field held when read, and only
    /// the fields the write would send are compared. Set it only when the user
    /// has seen what changed and wants it replaced. Defaults to `false`.
    #[serde(default)]
    pub overwrite_changed_fields: bool,
}

/// Parameters for the `jira_edit` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraEditParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Map of field display name or canonical id (e.g. `"Labels"`, `"labels"`,
    /// `"Story Points"`, `"customfield_10088"`) to its new value. Names are
    /// resolved against the issue's edit screen (editmeta) and values are
    /// coerced to the API shape: select/option fields take the option string
    /// (becomes `{"value": ...}`), multi-selects an array of option strings,
    /// labels a plain string array, number/date fields the bare scalar,
    /// issue-link fields (e.g. Parent) an issue key string (becomes
    /// `{"key": ...}`), user-valued custom fields (user pickers) an account
    /// ID or `{name, account_id}` as `jira_read` gives it (becomes
    /// `{"accountId": ...}`; a list of them for a multi-user field; a display
    /// name is refused, never looked up), version pickers a version's name or
    /// ID, and components and versions fields a list of names or IDs (each
    /// becomes `{"id": ...}`; a name the screen does not list is refused,
    /// unless it is an archived version the issue holds in Fix versions or
    /// Affects versions), time tracking `{originalEstimate,
    /// remainingEstimate}` (or snake_case), cascading selects a parent value
    /// or `{value, child}` (or `{id, child: {id}}`), and the Sprint field a
    /// positive numeric sprint ID (sent as an integer, cleared with `null`),
    /// and the Team field a team's ID or whole name (sent as the ID; a name is
    /// refused when Jira may have cut off its list of teams for it, and a just-created
    /// team, a second of the same name included, may not be listed yet).
    /// Rich-text fields (e.g. Acceptance Criteria) take JFM
    /// markdown (auto-converted to ADF) or a raw ADF document object
    /// (`{"type": "doc", ...}`) which is validated and forwarded as-is.
    /// `null` or the empty string `""` clears a field: it is sent as `null`,
    /// or `[]` for a list field.
    pub fields: std::collections::BTreeMap<String, serde_json::Value>,
    /// Whether Jira emails the issue's watchers about the edit (default
    /// `true`). `false` sends `notifyUsers=false`, which does not guarantee
    /// silence: Jira may email them all the same, or refuse the edit. For an
    /// issue edit Atlassian documents that withholding the email needs Jira
    /// or project administration.
    #[serde(default = "default_notify_users")]
    pub notify_users: bool,
    /// When true, resolve and return the would-be request (method, path,
    /// body) without updating the issue. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_edit_meta` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraEditMetaParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Optional case-insensitive substring filter matched against each field's
    /// display name or field ID (e.g., `priority` or `customfield_10042`).
    /// Omitting or passing a blank string returns all editable fields.
    #[serde(default)]
    pub search: Option<String>,
}

/// Parameters for the `jira_permissions` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraPermissionsParams {
    /// Project key or numeric ID to scope the check to (e.g., `PROJ`).
    /// Mutually exclusive with `issue`; omit both for a global check.
    #[serde(default)]
    pub project: Option<String>,
    /// Issue key or numeric ID to scope the check to (e.g., `PROJ-123`).
    /// Mutually exclusive with `project`; omit both for a global check.
    #[serde(default)]
    pub issue: Option<String>,
    /// Optional list of Jira permission keys to check (e.g.,
    /// `["EDIT_ISSUES", "DELETE_ISSUES"]`). Omit to check the curated standard
    /// set for the chosen scope.
    #[serde(default)]
    pub permissions: Option<Vec<String>>,
}

/// Parameters for the `jira_transition` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraTransitionParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Transition name (case-insensitive) or numeric id, e.g. `"In Progress"`
    /// or `"31"`. Required unless `list` is true.
    #[serde(default)]
    pub transition: Option<String>,
    /// Optional comment (JFM markdown). Sent in the transition request when
    /// the transition has a screen, so both apply or neither does; otherwise
    /// posted as a separate comment after the transition succeeds (before it
    /// when restricted). `""` adds no comment; one that is otherwise blank,
    /// such as spaces alone, is refused before anything is sent. On an issue
    /// of a Jira Service Management project the comment is public (customers
    /// can see it); for a note to the team, leave it out and use
    /// `jira_comment` with `internal: true`.
    #[serde(default)]
    pub comment: Option<String>,
    /// Restricts the `comment` to a group or project role, on either path.
    /// Unrestricted when omitted; needs a `comment`.
    #[serde(default)]
    pub visibility: Option<JiraVisibilityParam>,
    /// Optional resolution to set on the transition, e.g. `"Fixed"`. Sent as
    /// `{"name": ...}`; the transition screen must accept a resolution.
    #[serde(default)]
    pub resolution: Option<String>,
    /// Optional transition-screen fields, as a map of field name (or canonical
    /// id) → value. Values are coerced to the API shape the same way
    /// `jira_edit`'s `fields` are (select/option → option string, arrays a
    /// string array, number/date the bare scalar, a user-valued custom field
    /// an account ID (on Jira Server/Data Center a user name, or `{name}`; a
    /// list of them for a multi-user field, where a user name holding a comma
    /// goes in a list, quoted), a version picker a version's
    /// name or ID, a components
    /// or versions field a list of them, time tracking `{originalEstimate,
    /// remainingEstimate}`, a cascading select a parent value or `{value,
    /// child}`, a sprint a positive numeric sprint ID, and a team its ID or
    /// whole name, refused when Jira may have cut off its list). Names resolve
    /// against the transition's screen fields. `null` or `""` clears a field,
    /// as in `jira_edit`.
    #[serde(default)]
    pub custom_fields: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    /// If true, returns the available transitions without applying one.
    #[serde(default)]
    pub list: Option<bool>,
    /// Returns the requests that would transition the issue, without sending
    /// them (needs a `transition`, and not `list: true`). It reads Jira as the
    /// call does, and warns as it would of a `comment` that customers may see.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_transition_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraTransitionListParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// If true, include each transition's screen fields (`field_id`, `name`,
    /// `required`, `schema_type`, `operations`, `allowed_values`,
    /// `default_value`) via `expand=transitions.fields`. Defaults to `false`.
    #[serde(default)]
    pub include_fields: bool,
}

/// Parameters for the `jira_comment` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraCommentParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// `list` to fetch comments; `add` to post a new one.
    pub action: String,
    /// Comment body (JFM markdown — see resource `jiraiya://specs/jfm`).
    /// Required for `action = "add"`. Mutually exclusive with `body_path`.
    #[serde(default)]
    pub body: Option<String>,
    /// Filesystem path the server reads the comment body from, instead of
    /// `body`. Prefer this when the body is already on disk. Mutually exclusive
    /// with `body`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub body_path: Option<String>,
    /// Maximum number of comments to return, the newest kept and listed oldest
    /// first. `0` means unlimited.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Restricts the new comment to a group or project role (`action = "add"`
    /// only). Unrestricted when omitted.
    #[serde(default)]
    pub visibility: Option<JiraVisibilityParam>,
    /// Adds an internal comment, not shown to customers, to a Jira Service
    /// Management request, through the Service Management API (`action =
    /// "add"` only). The body must be plain text, and `visibility` is not
    /// taken. When it cannot be posted, nothing is: it is never posted as an
    /// ordinary comment. Defaults to `false`.
    #[serde(default)]
    pub internal: bool,
    /// Returns the request that would add the comment, without sending it
    /// (`action = "add"` only). It reads the issue's project type and warns
    /// as the call would. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
    /// Body format — `"jfm"` (default) renders each listed comment's `body` as
    /// JFM markdown; `"adf"` returns the raw ADF JSON as `body_adf`; `"wiki"`
    /// (Jira Server and Data Center) returns wiki markup as `body_wiki`, or
    /// with `action = "add"` sends `body` as it is. `"jfm"` and `"adf"` apply
    /// to `action = "list"` only.
    #[serde(default)]
    pub format: Option<String>,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `body_path` file's directory)
    /// as attachments of the issue and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`. `action = "add"` only;
    /// a dry run uploads nothing.
    #[serde(default)]
    pub upload_images: bool,
}

/// A visibility restriction, as the `jira_comment` (add),
/// `jira_comment_edit`, `jira_worklog_add` and `jira_worklog_update` tools take
/// it.
///
/// `{type, value}` takes a group or role name, `{type: group, identifier}` a
/// group ID. Exactly one of `value` and `identifier`; a role is given by name
/// only.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JiraVisibilityParam {
    /// Restriction kind: `group` or `role`, in any case.
    #[serde(rename = "type")]
    #[schemars(with = "String")]
    pub ty: JiraVisibilityKind,
    /// Group name or project role name.
    #[serde(default)]
    pub value: Option<String>,
    /// Group ID, instead of a name (Atlassian prefers IDs for groups).
    #[serde(default)]
    pub identifier: Option<String>,
}

impl JiraVisibilityParam {
    /// The restriction to send on `item` (`"comment"`, `"worklog"`, named in
    /// errors), validated.
    pub(crate) fn to_visibility(&self, item: &str) -> Result<JiraVisibility> {
        JiraVisibility::from_parts(
            item,
            self.ty.into(),
            self.value.clone(),
            self.identifier.clone(),
        )
    }
}

/// Whether a restriction targets a group or a project role.
///
/// Read in any case (`"Group"`, `"ROLE"`), as `jira_comment` always has, so
/// its schema is a plain string: an `enum` would have a validating client
/// refuse the capitalised forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JiraVisibilityKind {
    /// A Jira group.
    Group,
    /// A project role.
    Role,
}

impl<'de> Deserialize<'de> for JiraVisibilityKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        match text.to_ascii_lowercase().as_str() {
            "group" => Ok(Self::Group),
            "role" => Ok(Self::Role),
            _ => Err(serde::de::Error::custom(format!(
                "unknown visibility type {text:?} (expected \"group\" or \"role\")"
            ))),
        }
    }
}

impl From<JiraVisibilityKind> for JiraVisibilityType {
    fn from(value: JiraVisibilityKind) -> Self {
        match value {
            JiraVisibilityKind::Group => Self::Group,
            JiraVisibilityKind::Role => Self::Role,
        }
    }
}

/// The change an edit's `visibility` and `clear_visibility` ask for on
/// `item`: a new restriction, its removal, or `None` to keep the current one.
/// Refuses both at once.
pub(crate) fn visibility_change(
    item: &str,
    visibility: Option<&JiraVisibilityParam>,
    clear_visibility: bool,
) -> Result<Option<JiraVisibilityChange>> {
    match (visibility, clear_visibility) {
        (Some(_), true) => anyhow::bail!(
            "give `visibility` to restrict the {item} or `clear_visibility: true` to remove its \
             restriction, not both"
        ),
        (None, true) => Ok(Some(JiraVisibilityChange::Remove)),
        (visibility, false) => Ok(visibility
            .map(|v| v.to_visibility(item))
            .transpose()?
            .map(JiraVisibilityChange::Restrict)),
    }
}

/// Parameters for the `jira_comment_read` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraCommentReadParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Comment ID to read (e.g., `"10010"`, from `jira_comment` with
    /// `action = "list"`).
    pub comment_id: String,
    /// Output format — `"jfm"` (default) returns JFM markdown; `"adf"` returns
    /// the raw ADF comment body as JSON; `"wiki"` (Jira Server and Data
    /// Center) returns the body's wiki markup as Jira holds it. Only `"jfm"`
    /// when `section` is set.
    #[serde(default)]
    pub format: Option<String>,
    /// `section`, `level` and `occurrence`: return one section of the comment's
    /// body as a marked `jira-section` document.
    #[serde(flatten)]
    pub section: SectionReadParams,
}

/// Parameters for the `jira_comment_edit` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraCommentEditParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Comment ID to update.
    pub comment_id: String,
    /// Format of the body: `jfm` (default), or `wiki` to send it as it is, as
    /// the wiki markup of a comment on Jira Server or Data Center.
    #[serde(default)]
    pub format: Option<String>,
    /// New comment body (JFM markdown — see resource `jiraiya://specs/jfm`).
    /// Mutually exclusive with `body_path`; exactly one is required.
    #[serde(default)]
    pub body: Option<String>,
    /// Filesystem path the server reads the comment body from, instead of
    /// `body`. Prefer this when the body is already on disk. Mutually exclusive
    /// with `body`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub body_path: Option<String>,
    /// Optional visibility restriction to set; the comment's current one is
    /// kept when omitted. Many JIRA configurations only allow the comment
    /// author to change visibility — JIRA's response is surfaced as-is when
    /// permission is denied.
    #[serde(default)]
    pub visibility: Option<JiraVisibilityParam>,
    /// `true` removes the comment's restriction, so everyone who can see the
    /// issue can read it. Not with `visibility`.
    #[serde(default)]
    pub clear_visibility: bool,
    /// Whether Jira emails the issue's watchers about the edit (default
    /// `true`). `false` sends `notifyUsers=false`, which does not guarantee
    /// silence: Jira may email them all the same, or refuse the edit. For an
    /// issue edit Atlassian documents that withholding the email needs Jira
    /// or project administration.
    /// Attachments that `upload_images` adds are separate changes it does
    /// not cover.
    #[serde(default = "default_notify_users")]
    pub notify_users: bool,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `body_path` file's directory)
    /// as attachments of the issue and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`.
    #[serde(default)]
    pub upload_images: bool,
}

/// Parameters for the `jira_comment_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraCommentDeleteParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Comment ID to delete (from `jira_comment` with `action = "list"`).
    pub comment_id: String,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the comment and return the would-be request (`outcome`
    /// naming it, method, path) without deleting it (and without requiring
    /// `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_dev` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraDevParams {
    /// JIRA issue key (e.g., `PROJ-123`).
    pub key: String,
}

/// Parameters for the `jira_user_search` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraUserSearchParams {
    /// Search text. Jira matches it against the start of each word of a display
    /// name (`al` finds "Alice Smith", `lic` does not); a full email address
    /// also finds its user. It is not a general substring search.
    pub query: String,
    /// Maximum number of results (`0` = unlimited). Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `jira_user_assignable` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraUserAssignableParams {
    /// The issue to assign (e.g. `PROJ-123`). Give this or `projects`, not both.
    #[serde(default)]
    pub key: Option<String>,
    /// The project of a new issue, by key (case-sensitive). Several keys list
    /// the users who can be assigned issues in those projects. Give this or
    /// `key`, not both.
    #[serde(default)]
    pub projects: Option<Vec<String>>,
    /// Search text, matched like `jira_user_search`'s. Without it (and without
    /// `account_id`), every assignable user is listed.
    #[serde(default)]
    pub query: Option<String>,
    /// Checks one account: it is listed only if it can be assigned. This is
    /// how to check an app account, which Jira leaves out of the list. Not
    /// with `query`. On Jira Server/Data Center, a user name.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Maximum number of results (`0` = unlimited). Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `jira_user_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraUserGetParams {
    /// One or more Atlassian account IDs to resolve
    /// (e.g. `557058:00ce7e71-9edc-47da-a0c6-f796533ae2cd`), or on Jira
    /// Server/Data Center user names.
    pub account_ids: Vec<String>,
}

// ── image embedding ───────────────────────────────────────────────────────

/// Embeds the `attachment:` references (and, with `upload_images`, the local
/// images) of the JFM `body` bound for issue `key` ([`embed_body_over`]).
///
/// `body_path` is the value of the `param` parameter the body was read from,
/// if any: relative image paths resolve against its directory. `check` makes
/// the checks of the write before anything is uploaded ([`embed_body_over`]).
#[allow(clippy::too_many_arguments)]
async fn embed_issue_images<F, Fut>(
    client: &AtlassianClient,
    key: &str,
    body: Option<String>,
    (param, body_path): (&str, Option<&str>),
    upload_images: bool,
    dry_run: bool,
    left: &LeftAsIs,
    check: F,
) -> Result<Option<String>>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let Some(body) = body else {
        return Ok(None);
    };
    if !has_embeddable_images(&body, upload_images) {
        return Ok(Some(body));
    }
    let body_path = body_path
        .map(|path| resolve_local_path(path, param))
        .transpose()?;
    let store = JiraAttachmentStore::new(client, key);
    embed_body_over(
        &store,
        body,
        body_path.as_deref(),
        upload_images,
        dry_run,
        None,
        left,
        check,
    )
    .await
    .map(|embedded| Some(embedded.markdown))
}

/// What a `jira_write` of `content` leaves as it is: the sections of a
/// document it sends nothing from, so that nothing is uploaded for them.
async fn unwritten_in_write(
    client: &AtlassianClient,
    params: &JiraWriteParams,
    content: Option<&str>,
) -> Result<LeftAsIs> {
    let Some(content) = content.filter(|content| opens_frontmatter(content)) else {
        return Ok(LeftAsIs::default());
    };
    let explicit = || async {
        let fields = params.fields.iter().flatten();
        Ok(fields.map(|(k, v)| (k.clone(), v.clone())).collect())
    };
    let unwritten =
        unwritten_parts(client, &params.key, content, explicit, params.upload_images).await?;
    Ok(LeftAsIs {
        unwritten,
        ..LeftAsIs::default()
    })
}

// ── format helpers ─────────────────────────────────────────────────────────

/// Output format for JIRA read/write operations.
#[derive(Debug)]
enum ReadFormat {
    Jfm,
    Adf,
    /// Server and Data Center wiki markup, which is not converted.
    Wiki,
}

impl ReadFormat {
    fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::to_ascii_lowercase).as_deref() {
            None | Some("jfm") => Ok(Self::Jfm),
            Some("adf") => Ok(Self::Adf),
            Some("wiki") => Ok(Self::Wiki),
            Some(other) => {
                anyhow::bail!("unknown format {other:?} (expected 'jfm', 'adf' or 'wiki')")
            }
        }
    }

    /// String label used in [`super::output_file::WriteFileSummary`].
    fn label(&self) -> &'static str {
        match self {
            Self::Jfm => "jfm",
            Self::Adf => "adf",
            Self::Wiki => "wiki",
        }
    }
}

/// Wiki markup is passed through, so no converting path takes it.
const WIKI_NOT_CONVERTED: &str = "format \"wiki\" is not converted";

fn yaml_result<T: serde::Serialize>(data: &T) -> Result<String> {
    serde_norway::to_string(data).context("Failed to serialize result as YAML")
}

fn ok_text(text: String) -> Result<CallToolResult, McpError> {
    Ok(build_truncated_result(text))
}

// ── internal `run_*` implementations ───────────────────────────────────────
//
// Split out from the tool handlers so they can be tested against a
// wiremock-backed [`AtlassianClient`] without needing real credentials.

/// `jira_write` with `format: "wiki"`: `content` is the description, and
/// nothing else is written.
async fn run_jira_write_wiki(
    client: &AtlassianClient,
    params: &JiraWriteParams,
    content: Option<&str>,
) -> Result<String> {
    if params.assignee.is_some()
        || params.reporter.is_some()
        || params.fields.is_some()
        || params.upload_images
        || params.overwrite_changed_fields
    {
        anyhow::bail!(
            "`format: \"wiki\"` writes the description and nothing else: leave out `assignee`, \
             `reporter`, `fields`, `upload_images` and \
             `overwrite_changed_fields`"
        );
    }
    let content = content.ok_or_else(|| {
        anyhow::anyhow!("`content` (or `content_path`) is required with `format: \"wiki\"`")
    })?;
    jira_wiki::write_description(client, &params.key, content, params.dry_run).await
}

/// `jira_create` with `format: "wiki"`: the description is sent as it is, and
/// the rest comes from the parameters.
async fn run_jira_create_wiki(
    client: &AtlassianClient,
    params: &JiraCreateParams,
    document: Option<&str>,
    description: Option<&str>,
) -> Result<String> {
    if document.is_some() || params.custom_fields.is_some() {
        anyhow::bail!(
            "`format: \"wiki\"` takes `project`, `summary`, `issue_type` and `description`: \
             leave out `document` and `custom_fields`"
        );
    }
    let project = params
        .project
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("`project` is required with `format: \"wiki\"`"))?;
    let summary = params
        .summary
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("`summary` is required with `format: \"wiki\"`"))?;
    let issue = jira_wiki::NewIssue {
        project,
        issue_type: params.issue_type.as_deref().unwrap_or("Task"),
        summary,
        description: description.unwrap_or_default(),
    };
    jira_wiki::create_issue(client, &issue, params.dry_run).await
}

/// Fetches a JIRA issue and renders it in `format`. When `output_file` is
/// set, writes the rendered content to disk and returns a YAML summary
/// instead of the body.
async fn run_jira_read(
    client: &AtlassianClient,
    instance_url: &str,
    key: &str,
    format: ReadFormat,
    output_file: Option<&OutputFile>,
    selection: FieldSelection,
) -> Result<String> {
    if matches!(format, ReadFormat::Wiki) {
        let text = jira_wiki::read_description(client, key).await?;
        return match output_file {
            Some(output) => output.write_yaml(&text, format.label()),
            None => Ok(text),
        };
    }
    let standard = matches!(selection, FieldSelection::Standard);
    let all_fields = matches!(selection, FieldSelection::All);
    let issue = client.get_issue_with_fields(key, selection).await?;
    let rendered = if standard || !matches!(format, ReadFormat::Adf) {
        let by_id = match format {
            ReadFormat::Jfm => ids_to_key_by(client, [&issue]).await,
            ReadFormat::Adf | ReadFormat::Wiki => BTreeSet::new(),
        };
        render_jira_issue(&issue, instance_url, &format, &by_id, all_fields)?
    } else {
        issue_fields_json(&issue)?
    };
    match output_file {
        Some(output) => output.write_yaml(&rendered, format.label()),
        None => Ok(rendered),
    }
}

/// Fetches a JIRA issue and returns the section `selector` names of its
/// description (or of `field`), or, when `output_file` is set, writes it there
/// and returns a YAML summary.
async fn run_jira_read_section(
    client: AtlassianClient,
    instance_url: &str,
    key: &str,
    selector: &SectionSelector,
    field: Option<&str>,
    output_file: Option<&OutputFile>,
) -> Result<String> {
    let rendered = if let Some(field_arg) = field {
        client.require_jira_cloud(
            "Reading one section of a Jira rich-text field",
            ServerDcGap::RichText,
        )?;
        let resolved = resolve_rich_text_read_field(&client, key, field_arg, "`field`").await?;
        let item = jira_content_item(resolved.issue_key, resolved.value);
        let target = JiraSectionTarget::Field {
            id: resolved.field_id,
            name: Some(resolved.field_name),
        };
        section_document_for(&item, instance_url, selector, &target)?
    } else {
        client.require_jira_cloud(
            "Reading one section of a Jira issue's description",
            ServerDcGap::RichText,
        )?;
        let item = JiraApi::new(client).get_content(key).await?;
        section_document(&item, instance_url, selector)?
    };
    match output_file {
        Some(output) => output.write_yaml(&rendered, ReadFormat::Jfm.label()),
        None => Ok(rendered),
    }
}

/// One issue of a `jira_read_many` result.
#[derive(Serialize)]
struct ReadManyItem {
    /// The issue's key, or the key asked for when it could not be read.
    key: String,
    /// The issue as `jira_read` returns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    /// Why the issue could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Reads several issues with [`AtlassianClient::bulk_fetch_issues`] and returns
/// a YAML list in the order asked: `{key, content}` for each issue read, `content`
/// being what `jira_read` returns for it, and `{key, error}` for each key
/// that could not be read.
async fn run_jira_read_many(
    client: &AtlassianClient,
    instance_url: &str,
    keys: &[String],
    format: &ReadFormat,
    selection: FieldSelection,
) -> Result<String> {
    let keys = dedupe_keys(keys);
    if keys.is_empty() {
        anyhow::bail!("Give at least one issue key in `keys`");
    }
    let selected = !matches!(selection, FieldSelection::Standard);
    let all_fields = matches!(selection, FieldSelection::All);
    let entries = client.bulk_fetch_issues(&keys, selection).await?;
    let rendered: Vec<BulkEntry<String>> = match format {
        ReadFormat::Jfm => render_jfm(client, entries, instance_url, all_fields).await,
        ReadFormat::Adf => entries
            .into_iter()
            .map(|entry| BulkEntry {
                outcome: match entry.outcome {
                    BulkOutcome::Read(issue) => {
                        BulkOutcome::Read(pretty_json(&issue_adf_value(&issue, selected)))
                    }
                    BulkOutcome::Failed(error) => BulkOutcome::Failed(error),
                },
                key: entry.key,
            })
            .collect(),
        ReadFormat::Wiki => anyhow::bail!(WIKI_NOT_CONVERTED),
    };
    let items: Vec<ReadManyItem> = rendered
        .into_iter()
        .map(|entry| {
            let (content, error) = match entry.outcome {
                BulkOutcome::Read(content) => (Some(content), None),
                BulkOutcome::Failed(error) => (None, Some(error)),
            };
            ReadManyItem {
                key: entry.key,
                content,
                error,
            }
        })
        .collect();
    yaml_result(&items)
}

/// `value` as indented JSON. Serializing a JSON value cannot fail, so the
/// compact form is only a formality.
fn pretty_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Renders a fetched [`crate::atlassian::jira_types::JiraIssue`] in the requested
/// format. Split out from [`run_jira_read`] so the rendering branch can be
/// unit-tested without going through the HTTP client.
fn render_jira_issue(
    issue: &crate::atlassian::jira_types::JiraIssue,
    instance_url: &str,
    format: &ReadFormat,
    by_id: &BTreeSet<String>,
    all_fields: bool,
) -> Result<String> {
    match format {
        ReadFormat::Jfm => {
            issue_to_jfm_document_keyed(issue, instance_url, by_id, all_fields)?.render()
        }
        ReadFormat::Adf => {
            let adf = issue
                .description_adf
                .clone()
                .unwrap_or(serde_json::Value::Null);
            serde_json::to_string_pretty(&adf).context("Failed to serialize ADF JSON")
        }
        ReadFormat::Wiki => anyhow::bail!(WIKI_NOT_CONVERTED),
    }
}

/// The field selection of a `jira_read` call: `fields` and `all_fields`
/// exclude each other, and neither means the standard fields.
fn read_selection(fields: Option<&[String]>, all_fields: bool) -> Result<FieldSelection> {
    let fields = fields.filter(|f| f.iter().any(|e| !e.trim().is_empty()));
    match (fields, all_fields) {
        (Some(_), true) => anyhow::bail!("Pass either `fields` or `all_fields`, not both"),
        (Some(fields), false) => Ok(FieldSelection::Named(fields.to_vec())),
        (None, true) => Ok(FieldSelection::All),
        (None, false) => Ok(FieldSelection::Standard),
    }
}

/// Searches JIRA issues and returns the result as YAML. `fields` (IDs or
/// names) are resolved to IDs and returned in each issue's `custom_fields`.
async fn run_jira_search(
    client: &AtlassianClient,
    jql: &str,
    limit: u32,
    fields: &[String],
) -> Result<String> {
    let fields = client.resolve_field_ids(fields).await?;
    let result = client.search_issues(jql, limit, &fields).await?;
    yaml_result(&result)
}

/// Estimates how many issues match `jql` and returns `count:` as YAML.
async fn run_jira_count(client: &AtlassianClient, jql: &str) -> Result<String> {
    let count = client.count_issues(jql).await?;
    yaml_result(&count)
}

/// What `jira_search` runs.
#[derive(Debug, PartialEq, Eq)]
enum SearchQuery {
    /// JQL, raw or built from the convenience filters.
    Jql(String),
    /// The JQL of the saved filter with this ID.
    SavedFilter(String),
}

/// Reads the query from `jira_search`'s parameters, before any request.
fn jira_search_query(params: &JiraSearchParams) -> Result<SearchQuery> {
    if let Some(filter_id) = &params.filter_id {
        if params.jql.is_some()
            || params.project.is_some()
            || params.assignee.is_some()
            || params.status.is_some()
        {
            anyhow::bail!(
                "`filter_id` cannot be combined with `jql`, `project`, `assignee` or `status`"
            );
        }
        return Ok(SearchQuery::SavedFilter(filter_id.clone()));
    }
    // Reuse the CLI's JQL builder so both surfaces assemble identical
    // queries from a raw `jql` or the project/assignee/status filters.
    crate::cli::atlassian::jira::search::build_jql_from_filters(
        params.jql.as_deref(),
        params.project.as_deref(),
        params.assignee.as_deref(),
        params.status.as_deref(),
    )?
    .map(SearchQuery::Jql)
    .ok_or_else(|| {
        anyhow::anyhow!(
            "Provide a raw `jql` query, a saved `filter_id`, or at least one filter (`project`, `assignee`, `status`)"
        )
    })
}

/// Runs `query`, reading a saved filter's JQL first: lists the matching
/// issues with `fields`, or with `count` only estimates how many match.
async fn run_jira_search_query(
    client: &AtlassianClient,
    query: SearchQuery,
    limit: u32,
    fields: &[String],
    count: bool,
) -> Result<String> {
    let jql = match query {
        SearchQuery::Jql(jql) => jql,
        SearchQuery::SavedFilter(filter_id) => {
            crate::cli::atlassian::jira::search::saved_filter_jql(client, &filter_id).await?
        }
    };
    if count {
        run_jira_count(client, &jql).await
    } else {
        run_jira_search(client, &jql, limit, fields).await
    }
}

/// Creates a JIRA issue and returns the new issue key as YAML.
///
/// Two modes: from a full JFM `document` (frontmatter resolved like the CLI,
/// with full label/custom-field parity via the shared create path), or from
/// explicit `project`/`summary` fields plus an optional `custom_fields` map.
/// What the document path does not apply, such as a frontmatter value an
/// explicit parameter shadows, is listed under a first `warnings` key of the
/// returned YAML (and logged) so the assistant has a signal. When `dry_run` is set, the input is fully
/// resolved (custom fields included — a `createmeta` read) and the would-be
/// request is returned without creating anything.
async fn run_jira_create(client: &AtlassianClient, params: &JiraCreateParams) -> Result<String> {
    // Resolve the inline-or-path pairs before any mode branching so a bad path
    // fails fast and the `document` vs `description` exclusivity check sees the
    // effective values.
    let document = resolve_content_input(
        params.document.as_deref(),
        params.document_path.as_deref(),
        "document",
    )?;
    let description = resolve_content_input(
        params.description.as_deref(),
        params.description_path.as_deref(),
        "description",
    )?;

    match params
        .format
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("jfm") => {}
        Some("wiki") => {
            return run_jira_create_wiki(
                client,
                params,
                document.as_deref(),
                description.as_deref(),
            )
            .await;
        }
        Some(other) => anyhow::bail!("unknown format {other:?} (expected 'jfm' or 'wiki')"),
    }

    if let Some(document) = document.as_deref() {
        if description.is_some() {
            anyhow::bail!(
                "Provide either `document` or `description`, not both — the document body \
                 becomes the description"
            );
        }
        if params.custom_fields.is_some() {
            anyhow::bail!(
                "Provide either `document` or `custom_fields`, not both — put custom fields in \
                 the document's `custom_fields:` frontmatter"
            );
        }

        let resolved = resolve_jira_create(
            document,
            params.project.as_deref(),
            params.summary.as_deref(),
            params.issue_type.as_deref(),
            vec![],
        )?;
        resolved.site.check(client.instance_url())?;
        // Refused before the create screen is read, so a dry run refuses as
        // the create would and nothing is sent.
        client.require_jira_cloud("Creating a Jira issue", ServerDcGap::RichText)?;
        let plan = plan_create_fields(client, &resolved).await?;
        let issue_type = if params.dry_run {
            let issue = resolved.new_issue(&plan.fields, plan.screen.as_ref());
            check_create(client, &issue).await?
        } else {
            plan.issue_type(&resolved.issue_type).to_string()
        };
        let mut warnings = resolved.warnings();
        warnings.extend(plan.warnings);
        for warning in &warnings {
            tracing::warn!("{warning}");
        }

        let body = if params.dry_run {
            jira_create_dry_run_preview(
                &resolved.project,
                &issue_type,
                resolved.summary_for(&plan.fields),
                resolved.description_adf(&plan.fields),
                &resolved.labels,
                &plan.fields,
            )?
        } else {
            let created =
                create_planned_jira_issue(client, &resolved, &issue_type, &plan.fields).await?;
            yaml_result(&created)?
        };
        return Ok(prepend_warnings_key(&warnings, body));
    }

    let project = params.project.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "`project` is required (or provide a `document` whose frontmatter carries \
             `project:`/`key:`)"
        )
    })?;
    let summary = params.summary.as_deref();
    let issue_type = params.issue_type.as_deref().unwrap_or("Task");

    let adf = match description.as_deref() {
        Some(md) if !md.is_empty() => Some(body_to_validated_adf(md)?),
        _ => None,
    };
    if let Some(adf) = &adf {
        check_marks(adf)?;
    }

    let custom_scalars = match params.custom_fields.as_ref() {
        Some(fields) => json_fields_to_yaml_scalars(fields),
        None => std::collections::BTreeMap::new(),
    };
    // Issue #200: one of the two would be silently lost. The plain name is
    // caught before anything is read, a localized one once it is resolved.
    let description_twice = |names: Vec<&String>| {
        if adf.is_some() && names.iter().any(|n| n.eq_ignore_ascii_case("description")) {
            anyhow::bail!(
                "`custom_fields` sets the description, which `description` (or \
                 `description_path`) already supplies; supply the description once"
            );
        }
        Ok(())
    };
    // Issue #219: the summary may be a custom field instead, but not as well.
    let summary_once = |field: bool| match (summary.is_some(), field) {
        (true, true) => anyhow::bail!(
            "`custom_fields` sets the summary, which `summary` already supplies; supply the \
                 summary once"
        ),
        (false, false) => anyhow::bail!(
            "`summary` is required (or a `Summary` entry in `custom_fields`, or a `document` \
                 whose frontmatter carries `summary:`)"
        ),
        _ => Ok(()),
    };
    description_twice(custom_scalars.keys().collect())?;
    if summary.is_some() || custom_scalars.is_empty() {
        summary_once(
            custom_scalars
                .keys()
                .any(|n| n.eq_ignore_ascii_case("summary")),
        )?;
    }

    client.require_jira_cloud("Creating a Jira issue", ServerDcGap::RichText)?;
    let plan =
        resolve_create_custom_fields(client, project, issue_type, &custom_scalars, &[]).await?;
    let resolved = &plan.fields;
    description_twice(resolved.keys().collect())?;
    summary_once(resolved.contains_key("summary"))?;
    summary_field(resolved)?;

    if params.dry_run {
        let issue = NewIssue {
            project,
            issue_type,
            fields: resolved,
            summary: summary.is_some_and(|summary| !summary.trim().is_empty()),
            description: adf.as_ref().is_some_and(|adf| !adf.content.is_empty()),
            labels: false,
            screen: plan.screen.as_ref(),
        };
        let issue_type = check_create(client, &issue).await?;
        return jira_create_dry_run_preview(
            project,
            &issue_type,
            summary,
            adf.as_ref(),
            &[],
            resolved,
        );
    }

    let issue_type = plan.issue_type(issue_type);
    let created = client
        .create_issue_with_custom_fields(project, issue_type, summary, adf.as_ref(), &[], resolved)
        .await?;
    yaml_result(&created)
}

/// Creates a batch of JIRA issues and (optionally) dependency links between
/// them in a single call, returning the YAML report of
/// [`run_bulk_create`].
async fn run_jira_bulk_create(
    client: &AtlassianClient,
    issues: &[BulkIssueSpec],
    links: &[BulkLinkSpec],
    fail_fast: bool,
) -> Result<String> {
    check_bulk_descriptions(issues)?;
    let mut report = run_bulk_create(client, issues, links, fail_fast).await;
    TaskCall::current().record(report.progress(issues.len(), links.len()));
    // The response cap leaves the report whole, so each reason is bounded.
    let issue_errors = report.issues.iter_mut().map(|issue| &mut issue.error);
    let link_errors = report.links.iter_mut().map(|link| &mut link.error);
    issue_errors
        .chain(link_errors)
        .flatten()
        .for_each(shorten_reason);
    yaml_result(&report)
}

/// Builds the would-be `POST /rest/api/3/issue` request for a create dry-run,
/// resolving custom fields against `createmeta` exactly as the real create path
/// (`create_resolved_jira_issue` / `create_issue_with_custom_fields`) would, but
/// returning the payload as YAML instead of sending it.
#[allow(clippy::too_many_arguments)]
fn jira_create_dry_run_preview(
    project: &str,
    issue_type: &str,
    summary: Option<&str>,
    adf: Option<&ValidatedAdfDocument>,
    labels: &[String],
    custom_fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<String> {
    let mut fields = serde_json::Map::new();
    fields.insert("project".to_string(), serde_json::json!({ "key": project }));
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
    if let Some(adf) = adf {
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

    dry_run_request_yaml(
        "POST",
        "/rest/api/3/issue".to_string(),
        Some(serde_json::json!({ "fields": fields })),
    )
}

/// Bridges a JSON `fields`/`custom_fields` map into the shared resolver's
/// YAML-scalar shape (a `serde_json::Value` always serialises into a
/// `serde_norway::Value`, so `.ok()` never drops a field).
fn json_fields_to_yaml_scalars(
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, serde_norway::Value> {
    fields
        .iter()
        .filter_map(|(name, value)| {
            serde_norway::to_value(value)
                .ok()
                .map(|y| (name.clone(), y))
        })
        .collect()
}

/// Success report returned by `jira_edit` as YAML.
#[derive(Debug, Serialize)]
struct JiraEditReport {
    /// Always `"ok"` — present so callers can assert on a stable marker.
    status: &'static str,
    /// The issue that was updated.
    key: String,
    /// Canonical ids of the fields sent in the update, in wire order. Empty
    /// when nothing was sent.
    updated_fields: Vec<String>,
    /// Fields left out because the issue already holds what was asked: only
    /// the description is compared.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unchanged_fields: Vec<String>,
}

/// Sets arbitrary fields on an existing issue: resolves display names or
/// canonical ids against the issue's editmeta, coerces values to the API
/// shape via the shared resolver, and PUTs the update.
///
/// Unlike `run_jira_write`'s `fields` escape hatch, an editmeta failure here
/// is fatal — name resolution is this tool's whole contract, so there is no
/// pass-through fallback.
///
/// A description that says what the issue's does is not sent
/// ([`compare_description_field`]); when it was the only field, nothing is
/// sent, on a dry run too, and the report says so.
async fn run_jira_edit(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    key: &str,
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
    dry_run: bool,
) -> Result<String> {
    if fields.is_empty() {
        anyhow::bail!("no fields supplied for {key}: pass at least one `fields` entry");
    }
    client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
    let scalars = json_fields_to_yaml_scalars(fields);
    let mut resolved = resolve_on_edit_screen(client, cache, key, &scalars).await?;
    check_parent_override(client, cache, key, &resolved).await?;
    let unchanged_fields: Vec<String> = compare_description_field(client, key, &mut resolved)
        .await?
        .filter(|effect| !effect.sends())
        .map(|_| "description".to_string())
        .into_iter()
        .collect();
    let report = |updated_fields, unchanged_fields| {
        yaml_result(&JiraEditReport {
            status: "ok",
            key: key.to_string(),
            updated_fields,
            unchanged_fields,
        })
    };
    // Something was supplied, so nothing left means it is all unchanged.
    if resolved.is_empty() {
        return report(Vec::new(), unchanged_fields);
    }
    check_field_values(client, key, &resolved).await?;

    if dry_run {
        check_new_parent(client, key, &resolved).await?;
        // Mirror the wire body built by `update_issue_with_custom_fields`.
        let body: serde_json::Map<String, serde_json::Value> = resolved
            .iter()
            .map(|(id, value)| (id.clone(), value.clone()))
            .collect();
        let url = client.path_of(&client.issue_edit_url(key)?);
        let body = Some(serde_json::json!({ "fields": body }));
        return dry_run_request_yaml("PUT", url, body)
            .and_then(|preview| list_unchanged(preview, unchanged_fields));
    }

    client
        .update_issue_with_custom_fields(key, None, None, &resolved)
        .await?;
    report(resolved.keys().cloned().collect(), unchanged_fields)
}

/// `preview`, the request a `jira_edit` dry run would send, with the fields
/// it leaves out of it listed under `unchanged_fields`, when there are any.
fn list_unchanged(preview: String, unchanged_fields: Vec<String>) -> Result<String> {
    if unchanged_fields.is_empty() {
        return Ok(preview);
    }
    let left_out = std::collections::BTreeMap::from([("unchanged_fields", unchanged_fields)]);
    yaml_result(&left_out).map(|left_out| preview + &left_out)
}

/// Checks a new parent among the `fields` a call would send to edit `key`, as a
/// dry run does: the edit itself leaves it to Jira.
async fn check_new_parent(
    client: &AtlassianClient,
    key: &str,
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    match fields.get("parent") {
        Some(parent) => check_changed_parent(client, key, parent, fields.get("issuetype")).await,
        None => Ok(()),
    }
}

/// Checks a `parent` among the `fields` of a call that edits `key`
/// ([`check_explicit_parent`]), reading the edit screen only for a removal. A
/// cached screen may be that of the sub-task the issue no longer is, so a
/// removal it refuses is tried once more against the screen as it is now.
async fn check_parent_override(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    key: &str,
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    if !removes_parent(fields) {
        return check_explicit_parent(key, fields, None);
    }
    let cached = cache.editmeta(client, key).await?;
    if check_explicit_parent(key, fields, Some(&cached)).is_ok() {
        return Ok(());
    }
    cache.forget_editmeta(key).await;
    let current = cache.editmeta(client, key).await?;
    check_explicit_parent(key, fields, Some(&current))
}

/// Resolves `scalars` against the edit screen of `key`. The screen may be a
/// cached one, which lacks a component or version created or renamed since it
/// was read, so values it refuses are tried once more against the screen as it
/// is now.
async fn resolve_on_edit_screen(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    key: &str,
    scalars: &std::collections::BTreeMap<String, serde_norway::Value>,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
    let target = WriteTarget::Issue(key);
    let cached = cache.editmeta(client, key).await?;
    let teams = offer_teams(client, scalars, &cached).await?;
    if let Ok(resolved) = resolve_custom_fields(scalars, &[], &teams) {
        // A name of digits the cached screen lacks was taken for an ID.
        if check_unlisted_ids(client, target, &cached, &resolved)
            .await
            .is_ok()
        {
            return Ok(resolved);
        }
    }
    cache.forget_editmeta(key).await;
    let current = cache.editmeta(client, key).await?;
    let resolved = resolve_naming_held(client, key, scalars, &current)
        .await
        .map_err(on_edit_screen)?;
    check_unlisted_ids(client, target, &current, &resolved).await?;
    Ok(resolved)
}

/// `markdown`, converted to the description of issue `key`: an `attachment:`
/// reference the description holds already may be kept.
async fn description_over(
    client: &AtlassianClient,
    key: &str,
    markdown: &str,
) -> Result<ValidatedAdfDocument> {
    let adf = markdown_to_adf(markdown)?;
    let stored = AttachmentRefs::of_description(client, key, &adf).await?;
    Ok(ValidatedAdfDocument::try_new_over(
        adf,
        Some(markdown),
        &stored,
    )?)
}

/// Updates a JIRA issue. Any combination of description (`content`),
/// `assignee`, `reporter`, and arbitrary `fields` may be supplied; absent
/// inputs leave the corresponding JIRA values untouched. At least one of
/// these must be supplied.
///
/// A JFM `content` carrying frontmatter is applied as a whole document: its
/// body becomes the description and each writable frontmatter field that
/// differs from the issue is sent too. The typed parameters take precedence.
/// A `description` in `extra_fields` alongside `content` is rejected.
///
/// Content is sent as the description only when it differs from the issue's,
/// whether or not it is a document, and so is a `description` in
/// `extra_fields`. Without a document, an issue that cannot be read gets it
/// uncompared, with a warning.
#[allow(clippy::too_many_arguments)]
async fn run_jira_write(
    client: &AtlassianClient,
    cache: &CatalogueCache,
    key: &str,
    content: Option<&str>,
    format: ReadFormat,
    assignee: Option<&str>,
    reporter: Option<&str>,
    extra_fields: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    dry_run: bool,
    overwrite_changed_fields: bool,
) -> Result<String> {
    // Before any request, such as the edit screen read below.
    check_user_overrides(assignee, reporter)?;
    let mut document: Option<JiraDocument> = None;
    let mut adf: Option<ValidatedAdfDocument> = match content {
        Some(c) => {
            let validated: ValidatedAdfDocument = match format {
                ReadFormat::Jfm => {
                    if opens_frontmatter(c) {
                        let doc = JiraDocument::parse(c)?;
                        let adf = description_over(client, key, &doc.body).await?;
                        document = Some(doc);
                        adf
                    } else {
                        description_over(client, key, strip_bom(c)).await?
                    }
                }
                // `null`, which an ADF read gives for no description, is an
                // empty one, and a rendered read is refused.
                ReadFormat::Adf => {
                    let adf = AdfDocument::from_json_str(c)?;
                    let stored = AttachmentRefs::of_description(client, key, &adf).await?;
                    ValidatedAdfDocument::try_new_over(adf, None, &stored)?
                }
                ReadFormat::Wiki => anyhow::bail!(WIKI_NOT_CONVERTED),
            };
            check_marks(&validated)?;
            Some(validated)
        }
        None => None,
    };

    let mut merged: std::collections::BTreeMap<String, serde_json::Value> =
        std::collections::BTreeMap::new();
    if let Some(extras) = extra_fields {
        for (k, v) in extras {
            merged.insert(k.clone(), v.clone());
        }
    }

    // Issue #187: one of the two would be silently lost.
    if adf.is_some() && merged.contains_key("description") {
        anyhow::bail!(
            "`description` inside `fields` collides with `content` (or `content_path`), which \
             is the description; supply the description once, in `content` or `content_path`"
        );
    }

    // Issue #866: when callers supply string values for rich-text custom
    // fields, treat them as JFM and convert to ADF before sending. The
    // editmeta lookup is skipped entirely when no string values are present,
    // so the existing object-payload path takes zero extra HTTP calls.
    if merged
        .values()
        .any(|v| matches!(v, serde_json::Value::String(_)))
    {
        match cache.editmeta(client, key).await {
            Ok(editmeta) => {
                convert_textarea_string_values(&mut merged, &editmeta)?;
            }
            Err(err) => {
                tracing::debug!(
                    "editmeta lookup for {key} failed; passing `fields` through unchanged: {err:#}"
                );
            }
        }
    }

    apply_user_field_overrides(
        &mut merged,
        assignee,
        reporter,
        "the same key inside `fields`",
    )?;
    // An ADF document given as an object in `fields` was passed through: it is
    // given the `localId`s Jira requires, as a body is.
    merged.values_mut().for_each(fill_value_local_ids);
    check_field_marks(&merged)?;

    if adf.is_none() && merged.is_empty() {
        anyhow::bail!(
            "no changes supplied for {key}: provide `content`, `assignee`, `reporter`, or `fields`"
        );
    }

    // `fields` are passed through, so what Jira is sure to refuse is checked
    // here.
    check_parent_override(client, cache, key, &merged).await?;
    check_explicit_type(client, key, &merged).await?;

    // With a document, the fields to send are its differences from the issue
    // plus the explicit values gathered above. A document always has a body.
    let plan = if let (Some(document), Some(body)) = (&document, &adf) {
        let current = client
            .get_issue_with_fields(key, document.field_selection())
            .await?;
        let mut planned =
            plan_document_fields(client, key, document, &current, &merged, &mut None).await?;
        planned.set_description(DescriptionEffect::of(&current, body)?, &current);
        check_read_digest(
            document,
            &current,
            client.instance_url(),
            &mut planned,
            &merged,
            overwrite_changed_fields,
        )?;
        merged = planned.fields.clone();
        Some(planned)
    } else {
        None
    };
    // Issues #486, rust-works/jiraiya#544 and #650: an unchanged description
    // is not sent, so the issue's history records no description change, and a
    // `null` one stays `null`.
    let effect = match (&plan, &adf) {
        (Some(plan), _) => Some(plan.description),
        (None, Some(body)) => {
            // Refused here as the write would be, rather than by the read.
            client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
            DescriptionEffect::read(client, key, body).await
        }
        // Without a body, `fields` may set the description; it is taken out
        // of them when unchanged.
        (None, None) => compare_description_field(client, key, &mut merged).await?,
    };
    if effect.is_some_and(|effect| !effect.sends()) {
        adf = None;
    }
    check_field_values(client, key, &merged).await?;

    // Something was supplied, so nothing left means it is all unchanged.
    if adf.is_none() && merged.is_empty() {
        // As the write itself would, so that "nothing to send" never hides
        // that the site cannot be written this way.
        client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
        let would = if dry_run { "would be" } else { "was" };
        let mut report = format!("No writable changes for {key}; nothing {would} sent.\n");
        let preview = plan
            .as_ref()
            .map_or_else(Default::default, JiraWritePreview::from);
        report.push_str(&yaml_result(&preview)?);
        return Ok(report);
    }

    if dry_run {
        client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
        check_new_parent(client, key, &merged).await?;
        // Mirror the wire body built by `update_issue_with_custom_fields`.
        let mut fields = serde_json::Map::new();
        if let Some(adf) = &adf {
            fields.insert(
                "description".to_string(),
                serde_json::to_value(adf).context("Failed to serialize ADF document")?,
            );
        }
        for (id, value) in &merged {
            fields.insert(id.clone(), value.clone());
        }
        let mut preview = dry_run_request_yaml(
            "PUT",
            client.path_of(&client.issue_edit_url(key)?),
            Some(serde_json::json!({ "fields": fields })),
        )?;
        if let Some(plan) = &plan {
            preview.push_str(&yaml_result(&JiraWritePreview::from(plan))?);
        }
        return Ok(preview);
    }

    client
        .update_issue_with_custom_fields(key, adf.as_ref(), None, &merged)
        .await?;
    let mut report = format!("Updated {key}.\n");
    if let Some(plan) = &plan {
        report.push_str(&yaml_result(&JiraWritePreview::from(plan))?);
    }
    Ok(report)
}

/// What a document write changes and what it leaves out, appended to the
/// `jira_write` result.
#[derive(Debug, Default, Serialize)]
struct JiraWritePreview {
    /// Requested changes that were not applied. Before `changes`, so that the
    /// response cap cuts those first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// One line per changed field, the description included when it is
    /// sent.
    changes: Vec<String>,
}

impl From<&FieldPlan> for JiraWritePreview {
    fn from(plan: &FieldPlan) -> Self {
        Self {
            warnings: plan.warnings.clone(),
            changes: plan.changes.values().map(ToString::to_string).collect(),
        }
    }
}

/// The transition `target` names among those of `key`, with `custom_fields`
/// and `resolution` resolved against its screen. Only reads.
async fn resolve_mcp_transition(
    client: &AtlassianClient,
    key: &str,
    target: &str,
    resolution: Option<&str>,
    custom_fields: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
) -> Result<(JiraTransition, ResolvedTransitionFields)> {
    let (transitions, metas) = client.get_transitions_with_fields(key).await?;
    let matched = resolve_transition(target, &transitions)?.clone();

    // Resolve `custom_fields` / `resolution` against this transition's screen.
    let scalars = custom_fields
        .map(json_fields_to_yaml_scalars)
        .unwrap_or_default();
    let screen = match metas.get(&matched.id) {
        Some(screen) => Some(offer_teams(client, &scalars, screen).await?),
        None => None,
    };
    let resolved = resolve_transition_fields_for(
        &scalars,
        resolution,
        &matched,
        screen.as_deref(),
        "the `jira_edit` tool",
        client.jira_user_id(),
    )?;
    if let Some(screen) = metas.get(&matched.id) {
        let target = WriteTarget::Transition(key);
        check_unlisted_ids(client, target, screen, &resolved.fields).await?;
    }
    Ok((matched, resolved))
}

/// The dry run of [`run_jira_transition`]: the requests it would send, after
/// the reads and checks it makes first, as YAML. Sends no write.
#[allow(clippy::too_many_arguments)]
async fn run_jira_transition_dry_run(
    client: &AtlassianClient,
    key: &str,
    transition: Option<&str>,
    comment: Option<&str>,
    visibility: Option<&JiraVisibilityParam>,
    resolution: Option<&str>,
    custom_fields: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    list: bool,
) -> Result<String> {
    let Some(target) = transition.filter(|_| !list) else {
        anyhow::bail!(
            "`dry_run` previews a transition being executed: give `transition` (and not \
             `list: true`)"
        );
    };
    let visibility = visibility.map(|v| v.to_visibility("comment")).transpose()?;
    let comment = TransitionComment::new(comment, visibility, Caller::Mcp)?;
    let (matched, resolved) =
        resolve_mcp_transition(client, key, target, resolution, custom_fields).await?;
    let preview =
        TransitionPreview::new(client, key, &matched, &resolved, comment.as_ref()).await?;
    dry_run_sequence_yaml(preview.outcome, preview.requests, preview.not_checked)
}

/// Lists or executes a transition on an issue. When `list` is true (or
/// `transition` is absent), returns the available transitions as YAML.
#[allow(clippy::too_many_arguments)]
async fn run_jira_transition(
    client: &AtlassianClient,
    key: &str,
    transition: Option<&str>,
    comment: Option<&str>,
    visibility: Option<&JiraVisibilityParam>,
    resolution: Option<&str>,
    custom_fields: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    list: bool,
) -> Result<String> {
    // The list path stays lean; only the execute path needs screen fields.
    if list || transition.is_none() {
        if visibility.is_some() {
            anyhow::bail!(
                "`visibility` restricts the comment of a transition being executed: give \
                 `transition` (and not `list: true`)"
            );
        }
        let transitions = client.get_transitions(key).await?;
        return yaml_result(&transitions);
    }
    let visibility = visibility.map(|v| v.to_visibility("comment")).transpose()?;
    let comment = TransitionComment::new(comment, visibility, Caller::Mcp)?;

    let target = transition.unwrap_or_default();
    let (matched, resolved) =
        resolve_mcp_transition(client, key, target, resolution, custom_fields).await?;

    // The comment rides in the transition when it has a screen, else it is
    // posted separately (a restricted one before the transition).
    let comment = comment.as_ref();
    let on_screen = resolved.comment_on_screen;
    let before = TransitionComment::before(comment, client, key, on_screen).await?;
    let (in_body, in_body_visibility) = TransitionComment::in_transition(comment, on_screen);

    client
        .do_transition_with_fields(
            key,
            &matched.id,
            &resolved.fields,
            in_body,
            in_body_visibility,
        )
        .await
        .with_context(|| {
            format!(
                "failed to transition {key} to \"{name}\" (id: {id}); the workflow may require \
                 additional fields (assignee, resolution, screen-driven field) or this transition \
                 may not be valid from the current status — try `list = true` to confirm availability",
                name = matched.name,
                id = matched.id,
            )
        })
        .map_err(|err| {
            TransitionComment::transition_failed(comment, on_screen, &before, key, err)
        })?;

    let report = TransitionComment::finish(comment, client, key, on_screen, before)
        .await
        .with_context(|| {
            format!(
                "Transitioned {key} to \"{name}\" (id: {id}), but its comment needs attention",
                name = matched.name,
                id = matched.id
            )
        })?;

    let mut text = format!(
        "Transitioned {key} to \"{name}\" (id: {id}).\n",
        name = matched.name,
        id = matched.id
    );
    if let Some(report) = report {
        text.push_str(&report);
        text.push('\n');
    }
    Ok(text)
}

/// Introspects the edit screen for an issue and returns YAML.
async fn run_jira_edit_meta(
    client: &AtlassianClient,
    key: &str,
    search: Option<&str>,
) -> Result<String> {
    let meta = client.get_issue_edit_meta(key).await?.filter_search(search);
    yaml_result(&meta)
}

/// Checks the authenticated user's Jira permissions and returns YAML.
async fn run_jira_permissions(
    client: &AtlassianClient,
    project: Option<&str>,
    issue: Option<&str>,
    permissions: &[String],
) -> Result<String> {
    use crate::atlassian::jira_permissions::JiraPermissionTarget;

    let project = project.map(str::trim).filter(|s| !s.is_empty());
    let issue = issue.map(str::trim).filter(|s| !s.is_empty());
    let target = JiraPermissionTarget::from_options(project, issue)?;
    let check = client.get_my_permissions(&target, permissions).await?;
    yaml_result(&check)
}

/// Lists available transitions for an issue and returns them as YAML.
async fn run_jira_transition_list(
    client: &AtlassianClient,
    key: &str,
    include_fields: bool,
) -> Result<String> {
    let transitions = if include_fields {
        client.get_transitions_with_screen_fields(key).await?
    } else {
        client.get_transitions(key).await?
    };
    yaml_result(&transitions)
}

/// Resolves a transition by exact id or case-insensitive name match.
///
/// Replicated here rather than imported from the CLI module because the
/// CLI's `resolve_transition` is private to its module.
fn resolve_transition<'a>(
    target: &str,
    transitions: &'a [JiraTransition],
) -> Result<&'a JiraTransition> {
    if let Some(t) = transitions.iter().find(|t| t.id == target) {
        return Ok(t);
    }
    let target_lower = target.to_lowercase();
    let matches: Vec<_> = transitions
        .iter()
        .filter(|t| t.name.to_lowercase() == target_lower)
        .collect();
    match matches.len() {
        0 => {
            let names: Vec<_> = transitions
                .iter()
                .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
                .collect();
            anyhow::bail!(
                "No transition matching \"{target}\" found. Available: {}",
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            );
        }
        1 => Ok(matches[0]),
        _ => {
            let dupes: Vec<_> = matches
                .iter()
                .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
                .collect();
            anyhow::bail!(
                "Ambiguous transition \"{target}\": {}. Use the id instead.",
                dupes.join(", ")
            );
        }
    }
}

/// Options for `jira_comment`: `internal` and `dry_run` for `add`, and
/// `format` for `list`.
#[derive(Debug, Default, Clone, Copy)]
struct CommentMode<'a> {
    internal: bool,
    dry_run: bool,
    format: Option<&'a str>,
}

/// A listed JIRA comment with its body rendered as JFM markdown instead of raw
/// ADF. Returned by `jira_comment` (`action = "list"`) when `format` is `"jfm"`
/// (the default).
#[derive(Serialize)]
struct JiraCommentJfmView<'a> {
    id: &'a str,
    author: &'a str,
    author_account_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_unrendered: Option<String>,
    created: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    visibility: Option<&'a JiraReportedVisibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jsd_public: Option<bool>,
}

/// Serializes listed JIRA comments as YAML in `format`: JFM markdown (`body`)
/// by default, or raw ADF (`body_adf`) when `format` is [`ReadFormat::Adf`].
///
/// Under JFM, a comment whose body cannot be parsed or converted omits `body`,
/// sets `body_unrendered`, and reports a warning through
/// [`crate::atlassian::warnings`].
fn render_jira_comments_yaml(
    key: &str,
    comments: &[JiraComment],
    format: ReadFormat,
) -> Result<String> {
    match format {
        ReadFormat::Adf => yaml_result(&comments),
        ReadFormat::Wiki => anyhow::bail!(WIKI_NOT_CONVERTED),
        ReadFormat::Jfm => {
            let views: Vec<JiraCommentJfmView<'_>> = comments
                .iter()
                .map(|comment| {
                    let (body, body_unrendered) =
                        match render_comment_body_jfm(comment.body_adf.as_ref()) {
                            Ok(body) => (body, None),
                            Err(err) => {
                                crate::atlassian::warnings::report(format!(
                                    "comment {} on {key} has a body that could not be rendered as \
                                     JFM ({err}); pass `format: \"adf\"` for the raw ADF",
                                    comment.id
                                ));
                                (
                                    None,
                                    Some(format!(
                                        "the comment body could not be rendered as JFM (pass \
                                         `format: \"adf\"` for the raw ADF): {err}"
                                    )),
                                )
                            }
                        };
                    JiraCommentJfmView {
                        id: &comment.id,
                        author: &comment.author,
                        author_account_id: comment.author_account_id.as_deref(),
                        body,
                        body_unrendered,
                        created: &comment.created,
                        updated: comment.updated.as_deref(),
                        visibility: comment.visibility.as_ref(),
                        jsd_public: comment.jsd_public,
                    }
                })
                .collect();
            yaml_result(&views)
        }
    }
}

/// List or add a comment on an issue; an added comment is restricted when
/// `visibility` is given, or internal. Adding one, or its dry run, warns when
/// customers may see it.
async fn run_jira_comment(
    client: &AtlassianClient,
    key: &str,
    action: &str,
    body: Option<&str>,
    limit: u32,
    visibility: Option<&JiraVisibilityParam>,
    mode: CommentMode<'_>,
) -> Result<String> {
    match action {
        "list" => {
            if visibility.is_some() {
                anyhow::bail!("`visibility` applies only when action is \"add\"");
            }
            if mode.internal || mode.dry_run {
                anyhow::bail!("`internal` and `dry_run` apply only when action is \"add\"");
            }
            let format = ReadFormat::parse(mode.format)?;
            if matches!(format, ReadFormat::Wiki) {
                return jira_wiki::list_comments(client, key, limit).await;
            }
            let comments = client.get_comments(key, limit).await?;
            render_jira_comments_yaml(key, &comments, format)
        }
        "add" if is_wiki(mode.format) => {
            if mode.internal {
                anyhow::bail!("`format: \"wiki\"` adds an ordinary comment: leave out `internal`");
            }
            let text =
                body.ok_or_else(|| anyhow::anyhow!("`body` is required when action is \"add\""))?;
            let visibility = visibility.map(|v| v.to_visibility("comment")).transpose()?;
            jira_wiki::add_comment(client, key, text, visibility.as_ref(), mode.dry_run).await
        }
        "add" => {
            if mode.format.is_some() {
                anyhow::bail!("`format` applies only when action is \"list\"");
            }
            let text =
                body.ok_or_else(|| anyhow::anyhow!("`body` is required when action is \"add\""))?;
            let adf = body_to_validated_adf(text)?;
            check_comment_body(&adf, "`body`")?;
            check_marks(&adf)?;
            let visibility = visibility.map(|v| v.to_visibility("comment")).transpose()?;
            let comment = NewComment::new(&adf, visibility.as_ref(), mode.internal, Caller::Mcp)?;
            if mode.dry_run {
                let preview = comment.preview(client, key, Caller::Mcp).await?;
                return dry_run_outcome_yaml(
                    preview.outcome,
                    "POST",
                    preview.path,
                    Some(preview.body),
                );
            }
            let message = comment.add(client, key, Caller::Mcp).await?;
            Ok(format!("{message}\n"))
        }
        other => {
            anyhow::bail!("unknown comment action {other:?} (expected \"list\" or \"add\")")
        }
    }
}

/// Reads a single comment on an issue as JFM markdown, raw ADF JSON, or a
/// marked `jira-section` document when `selector` is set.
async fn run_jira_comment_read(
    client: &AtlassianClient,
    instance_url: &str,
    key: &str,
    comment_id: &str,
    format: ReadFormat,
    selector: Option<&SectionSelector>,
) -> Result<String> {
    if matches!(format, ReadFormat::Wiki) {
        return Ok(client.get_wiki_comment(key, comment_id).await?.body_wiki);
    }
    let comment = client.get_comment(key, comment_id).await?;
    if let Some(selector) = selector {
        let item = jira_content_item(key.to_string(), comment.body_adf);
        let target = JiraSectionTarget::Comment {
            comment_id: comment.id,
        };
        return section_document_for(&item, instance_url, selector, &target);
    }
    match format {
        ReadFormat::Jfm => {
            let mut text = match &comment.body_adf {
                Some(value) if !value.is_null() => {
                    let adf: AdfDocument =
                        serde_json::from_value(value.clone()).with_context(|| {
                            format!(
                                "Failed to parse ADF body of comment {} on {key}",
                                comment.id
                            )
                        })?;
                    adf_to_markdown(&adf)?
                }
                _ => String::new(),
            };
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            Ok(text)
        }
        ReadFormat::Adf => {
            let adf = comment.body_adf.unwrap_or(serde_json::Value::Null);
            serde_json::to_string_pretty(&adf).context("Failed to serialize ADF JSON")
        }
        ReadFormat::Wiki => anyhow::bail!(WIKI_NOT_CONVERTED),
    }
}

/// Edits an existing comment on an issue, setting its restriction when
/// `visibility` is given and removing it when `clear_visibility` is set.
async fn run_jira_comment_edit(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    body: &str,
    visibility: Option<&JiraVisibilityParam>,
    clear_visibility: bool,
) -> Result<String> {
    let visibility = visibility_change("comment", visibility, clear_visibility)?;
    let adf = body_to_validated_adf(body)?;
    check_comment_body(&adf, "`body`")?;
    check_marks(&adf)?;
    let updated = client
        .update_comment(key, comment_id, &adf, visibility.as_ref())
        .await?;
    check_comment_edited(key, &updated, visibility.as_ref(), Caller::Mcp)?;
    yaml_result(&updated)
}

/// `jira_comment_edit` with `format: "wiki"`.
async fn run_jira_comment_edit_wiki(
    client: &AtlassianClient,
    params: &JiraCommentEditParams,
    body: &str,
) -> Result<String> {
    if params.upload_images {
        anyhow::bail!("`format: \"wiki\"` sends the body as it is: leave out `upload_images`");
    }
    let visibility = visibility_change(
        "comment",
        params.visibility.as_ref(),
        params.clear_visibility,
    )?;
    jira_wiki::edit_comment(
        client,
        &params.key,
        &params.comment_id,
        body,
        visibility.as_ref(),
    )
    .await
}

/// Deletes a comment from an issue. Refuses without an explicit `confirm`. A
/// dry run needs none: it reads the comment and previews the delete.
async fn run_jira_comment_delete(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.issue_comment_url(key, comment_id)?;
        let target = client.comment_delete_target(key, comment_id).await?;
        return dry_run_delete_yaml(&target.name, client.path_of(&url));
    }
    if !confirm {
        anyhow::bail!(
            "Refusing to delete comment {comment_id} on {key}: pass `confirm: true` to authorise this irreversible operation."
        );
    }
    client.delete_comment(key, comment_id).await?;
    Ok(format!("Deleted comment {comment_id} on {key}.\n"))
}

/// Returns development status (PRs, branches, repositories) for an issue.
async fn run_jira_dev(client: &AtlassianClient, key: &str) -> Result<String> {
    let status = client.get_dev_status(key, None, None).await?;
    yaml_result(&status)
}

/// Searches JIRA users by display-name word prefix or email and returns the
/// result as YAML.
async fn run_jira_user_search(client: &AtlassianClient, query: &str, limit: u32) -> Result<String> {
    let result = client.search_jira_users(query, limit).await?;
    yaml_result(&result)
}

/// Lists the JIRA users who can be assigned an issue, or issues in one or more
/// projects, and returns the result as YAML.
async fn run_jira_user_assignable(
    client: &AtlassianClient,
    params: &JiraUserAssignableParams,
) -> Result<String> {
    let scope = match (&params.key, &params.projects) {
        (Some(_), Some(_)) => anyhow::bail!("Give `key` or `projects`, not both"),
        (Some(key), None) => AssignableScope::Issue(key.clone()),
        (None, Some(projects)) => AssignableScope::Projects(projects.clone()),
        (None, None) => {
            anyhow::bail!("Give `key` (an issue to assign) or `projects` (for a new issue)")
        }
    };
    let given = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
    if given(&params.query) && given(&params.account_id) {
        anyhow::bail!("Give `query` or `account_id`, not both");
    }
    if let Some(id) = params.account_id.as_deref().map(str::trim) {
        if !id.is_empty() {
            client.require_account_id("`account_id`", id)?;
        }
    }
    let result = client
        .search_assignable_jira_users(
            &scope,
            params.query.as_deref(),
            params.account_id.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await?;
    yaml_result(&result)
}

/// Resolves JIRA account IDs to user records and returns the result as YAML.
async fn run_jira_user_get(client: &AtlassianClient, account_ids: &[String]) -> Result<String> {
    let result = client.get_jira_users(account_ids).await?;
    yaml_result(&result)
}

/// The body of `jira_read` and `jira_read_to_file`: checks the arguments,
/// then fetches the issue, writing it to `output_file` when one is given.
async fn read_issue(params: &JiraReadParams, output_file: Option<&OutputFile>) -> Result<String> {
    let format = ReadFormat::parse(params.format.as_deref())?;
    let selection = read_selection(params.fields.as_deref(), params.all_fields.unwrap_or(false))?;
    let section = params.section.selector()?;
    if params.field.is_some() && section.is_none() {
        anyhow::bail!(
            "`field` selects the rich-text field whose `section` to read: pass `section` with it, \
             or use `fields` to include fields on an issue read"
        );
    }
    if section.is_some() {
        if matches!(format, ReadFormat::Adf) {
            anyhow::bail!(SECTION_NOT_ADF);
        }
        if !matches!(selection, FieldSelection::Standard) {
            anyhow::bail!(
                "`section` reads one section of the description (or of `field`): it cannot be \
                 combined with `fields` or `all_fields`"
            );
        }
    }
    if matches!(format, ReadFormat::Wiki)
        && (section.is_some() || !matches!(selection, FieldSelection::Standard))
    {
        anyhow::bail!(
            "`format: \"wiki\"` reads the description alone: leave out `fields`, `all_fields`, \
             `field` and `section`"
        );
    }
    let (client, instance_url) = create_client()?;
    if let Some(selector) = section {
        return run_jira_read_section(
            client,
            &instance_url,
            &params.key,
            &selector,
            params.field.as_deref(),
            output_file,
        )
        .await;
    }
    run_jira_read(
        &client,
        &instance_url,
        &params.key,
        format,
        output_file,
        selection,
    )
    .await
}

// ── tool router ────────────────────────────────────────────────────────────

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_core_tool_router` fn.
#[tool_router(router = jira_core_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: fetch a JIRA issue as JFM markdown or raw ADF JSON.
    #[tool(
        description = "Fetch a JIRA issue by key (e.g. `PROJ-123`). Returns JFM markdown \
                       (default, AI-friendly GitHub-style markdown — see resource \
                       `jiraiya://specs/jfm`) or the raw ADF description JSON when \
                       `format = \"adf\"`. The whole document is returned inline; for an issue \
                       too large for that, `jira_read_to_file` writes it to a file instead. In \
                       JFM output, `assignee` and `reporter` are display names, each followed \
                       by the person's account ID (`assignee_account_id`, \
                       `reporter_account_id`), which `jira_write`'s `assignee`, the watcher \
                       tools and `jira_user_get` take; editing `assignee_account_id` reassigns \
                       the issue on write, and editing `reporter_account_id` changes its \
                       reporter. A user-valued field in `fields` is `{name, account_id}` in \
                       JFM (a list of them for a multi-user field); with `format = \"adf\"` it \
                       is Jira's raw user object. `fields` adds fields by ID or name (e.g. \
                       `[\"Acceptance Criteria\", \"duedate\"]`) and `all_fields: true` \
                       adds every field with a value; with `format = \"adf\"` either returns a \
                       JSON object of the description and each field, keyed by field ID. \
                       Pass `section` (a heading of the description, or of `field` when `field` \
                       names a rich-text field such as `\"Acceptance Criteria\"` or \
                       `\"Environment\"`, with `level`/`occurrence` to choose among headings of \
                       the same text) to read only that section, which costs far fewer tokens: \
                       `jira_patch` with the same `section` (and `field`) takes it back, edited, \
                       as `content` (keep its frontmatter, whose `digest` has it refused if the \
                       section has changed since), and `jira_write` refuses it, since it is not \
                       the whole body. \
                       Before implementing a ticket, pass `all_fields: true` (custom fields are \
                       not in a default read) and check `jira_changelog`. \
                       To read several issues in one call, use `jira_read_many`. \
                       Mirrors `jiraiya jira read`. \
                       On Jira Server and Data Center (a personal access token) only \
                       `format = \"wiki\"` reads a description: it returns the wiki markup as \
                       Jira holds it, with nothing added.",
        annotations(
            title = "Read Jira issue",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_read(
        &self,
        Parameters(params): Parameters<JiraReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = read_issue(&params, None).await.map_err(tool_error)?;
        Ok(whole_document_result(text))
    }

    /// Tool: fetch several JIRA issues in bulk.
    #[tool(
        description = "Fetch several JIRA issues by key or ID in one call (Jira Cloud's bulk \
                       read, up to 100 issues per request; any number of `keys`). Returns a \
                       YAML list in the order asked: `{key, content}` for each issue read, \
                       `content` being what `jira_read` returns for it (a JFM document whose \
                       frontmatter has the `key`, or with `format = \"adf\"` the ADF JSON), and \
                       `{key, error}` for a key that does not exist or that you cannot see, \
                       which does not fail the others. A key in another case, an issue ID or \
                       a moved issue's old key comes back under the issue's current key, \
                       and two such keys for one issue each get an entry. \
                       `format`, `fields` and `all_fields` are as for `jira_read` and apply \
                       to every issue. The whole result is returned inline. Not available \
                       on Jira Server or Data Center: call `jira_read` per issue there. \
                       Mirrors `jiraiya jira read KEY1 KEY2`.",
        annotations(
            title = "Read Jira issues in bulk",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_read_many(
        &self,
        Parameters(params): Parameters<JiraReadManyParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            let format = ReadFormat::parse(params.format.as_deref())?;
            if matches!(format, ReadFormat::Wiki) {
                anyhow::bail!(
                    "`format: \"wiki\"` is read one issue at a time: call `jira_read` for each"
                );
            }
            let selection =
                read_selection(params.fields.as_deref(), params.all_fields.unwrap_or(false))?;
            let (client, instance_url) = create_client()?;
            run_jira_read_many(&client, &instance_url, &params.keys, &format, selection).await
        })
        .await
        .map_err(tool_error)?;
        Ok(whole_document_result(text))
    }

    /// Tool: fetch a JIRA issue into a local file.
    #[tool(
        description = "Fetch a JIRA issue as `jira_read` does (same `key`, `format`, `fields`, \
                       `all_fields`, `field`, `section`, `level` and `occurrence`) and write \
                       it to the local file `output_file` instead of returning it, for an issue too large to return inline. Returns a \
                       short YAML summary (path/bytes/format, with the absolute path written); \
                       the assistant can then read the file with offset/limit. A leading `~` \
                       in `output_file` names the home directory and a relative path resolves \
                       against the server's working directory. An existing file is refused, \
                       before fetching, unless `overwrite` is true. Mirrors `jiraiya jira \
                       read` with its output redirected to a file.",
        annotations(
            title = "Read Jira issue to a file",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_read_to_file(
        &self,
        Parameters(params): Parameters<JiraReadToFileParams>,
    ) -> Result<CallToolResult, McpError> {
        let output_file =
            prepare_output_file(&params.output_file, params.overwrite).map_err(tool_error)?;
        let summary = read_issue(&params.read, Some(&output_file))
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(summary))
    }

    /// Tool: search JIRA issues by JQL.
    #[tool(
        description = "Search JIRA issues using a JQL query (e.g. \
                       `project = PROJ AND status = Open ORDER BY created DESC`; dates are \
                       `YYYY-MM-DD`). Returns matching issues as YAML. Provide a raw `jql` \
                       string, the convenience filters `project` / `assignee` / `status` (ANDed \
                       together, and not combinable with `jql`), or on its own the `filter_id` of \
                       a saved filter (from `jira_filter_list`) to run its JQL — one of them is \
                       required. `limit` defaults to 20; pass `0` for unlimited. `fields` adds \
                       fields to each issue by ID or name (e.g. `[\"duedate\", \"parent\", \
                       \"Story Points\"]`), returned under its `custom_fields`. `count: true` \
                       returns only the number of matches (`count:`): on Jira Cloud an estimate, \
                       which needs a restricted query. On Jira Cloud the query is checked first: an \
                       unknown field, project or value is an error naming it, not an empty result. \
                       To list issues on a board or sprint instead, use \
                       `jira_board_issues` / `jira_sprint_issues`. Mirrors `jiraiya jira search`.",
        annotations(
            title = "Search Jira issues",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_search(
        &self,
        Parameters(params): Parameters<JiraSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = params.limit.unwrap_or(20);
        let query = jira_search_query(&params).map_err(tool_error)?;
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let fields = params.fields.unwrap_or_default();
        let count = params.count.unwrap_or(false);
        let text = run_jira_search_query(&client, query, limit, &fields, count)
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: create a new JIRA issue.
    #[tool(
        description = "Create a new JIRA issue, from explicit fields or from a full JFM `document` \
                       (frontmatter + body, e.g. the output of `jira_read`). With a `document`, \
                       `project`/`summary`/`issue_type`, labels and custom fields come from the \
                       frontmatter (project is derived from `key:` when no `project:` is set) and \
                       the body becomes the description — enabling the read → edit → create \
                       round-trip. Explicit `project`/`summary`/`issue_type` override frontmatter \
                       and a warning is returned when they do. A `document` whose `instance` names \
                       another site is refused when it gives a `parent`, and otherwise created with \
                       a warning. Without a `document`, `custom_fields` \
                       is an optional map of field name or canonical id (e.g. `{\"Story Points\": 8}` \
                       or `{\"Planned / Unplanned Work\": \"Unplanned\"}`) to value, resolved against \
                       the create screen and shaped for the API — use it to satisfy fields a project \
                       requires at create time (otherwise JIRA returns HTTP 400). The \
                       `document`/`description` bodies each also accept a filesystem-path form \
                       (`document_path`/`description_path`) the server reads from disk — prefer it \
                       when the body is already on disk, to avoid emitting a large body inline. \
                       Set `dry_run: true` \
                       first when uncertain about required fields or formatting — validates and \
                       resolves the input and returns the request that would be sent (method, path, \
                       body) without creating the issue (mirrors the CLI's \
                       `jiraiya jira create --dry-run`); it fails for a type the project does not \
                       have, a sub-task without a parent, a parent Jira would refuse, or a field \
                       the create screen requires that is left empty. A parent \
                       is an issue key, not a URL or an issue ID. Returns the new issue key and \
                       self URL as YAML. Creates a single issue; to create several issues at once \
                       (and optionally link them, e.g. epic decomposition) use `jira_bulk_create`. \
                       On Jira Server and Data Center use `format = \"wiki\"`, with \
                       `project`, `summary` and `description` as wiki markup.",
        annotations(
            title = "Create Jira issue",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_create(
        &self,
        Parameters(params): Parameters<JiraCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_create(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(warned_write_result(params.dry_run, text))
    }

    /// Tool: create a batch of JIRA issues and (optionally) link them in one
    /// call — built for epic decomposition.
    #[tool(
        description = "Bulk-create JIRA issues and (optionally) wire dependency links between \
                       them in one call — built for epic decomposition. `issues` are created in \
                       order and each may carry a local `alias`. `links` are created afterward; \
                       each `inward`/`outward` is resolved alias-first (to the freshly-minted \
                       key) else treated as an existing issue key, so you can link issues this \
                       same call just created. Default is continue-on-error: every record is \
                       attempted and a YAML report lists per-issue {alias, ok, key, self_url | \
                       error, may_exist}, per-link {ok | error}, and a summary. Set `fail_fast` to stop at \
                       the first failure. NOTE: JIRA has no transaction — nothing is rolled \
                       back; the report shows what succeeded so you can retry only the \
                       remainder. An issue with `may_exist: true` may have been created although \
                       its response was lost or was a server or gateway error: look for it \
                       before creating it again. To link existing issues only, pass an empty \
                       `issues` array and reference real keys in `links`.",
        annotations(
            title = "Bulk-create Jira issues",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_create(
        &self,
        Parameters(params): Parameters<JiraBulkCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let links = params.links.unwrap_or_default();
        let text = run_jira_bulk_create(
            &client,
            &params.issues,
            &links,
            params.fail_fast.unwrap_or(false),
        )
        .await
        .map_err(tool_error)?;
        Ok(confirmation_result(text))
    }

    /// Tool: update a JIRA issue's description, assignee, reporter, or
    /// arbitrary fields.
    #[tool(
        description = "Update a JIRA issue by key (e.g. `PROJ-123`). `content` updates the \
                       description (JFM markdown by \
                       default, or raw ADF JSON when `format = \"adf\"`); omit it to leave the \
                       description unchanged. Supply the description as `content` (inline) OR \
                       `content_path` (a filesystem path the server reads) — not both; prefer the \
                       path form when the body is already on disk. In JFM content, \
                       `![alt](attachment:<id or filename>)` embeds an attachment of the issue as \
                       an image, and `upload_images: true` uploads and embeds images given by a \
                       local path (relative to `content_path`'s directory; not in a dry run), as \
                       for `jira_comment`. JFM is GitHub-style markdown — \
                       see resource `jiraiya://specs/jfm` for syntax. Put no wiki markup in it: that \
                       is for `format = \"wiki\"`, on Server and Data Center. To edit, \
                       change what `jira_read` returns, keeping its `localId`s and `digest:` \
                       lines. A write, dry run included, is refused when a field it would send \
                       has changed since the read: read again and redo the edit, or, only if the \
                       user agrees, pass `overwrite_changed_fields: true`. Comments and \
                       transitions do not count. Whatever its form, `content` is \
                       compared with the issue's description and sent only when it differs in \
                       content, as is a `description` in `fields`; when that leaves nothing to \
                       send, nothing is. A description that is not a document is sent anyway, \
                       with a warning, if the issue cannot be read. JFM content that opens with \
                       a `---` line is a document with YAML frontmatter (e.g. edited `jira_read` \
                       output), and the writable fields that differ from the issue are applied too: `summary`, `labels`, `priority`, \
                       `issue_type`, `parent` (an issue key), `assignee` (a display name matching exactly one active user), \
                       `custom_fields` and custom field body sections. The result lists the \
                       `changes`, the description among them when sent, with `warnings` for requested changes that were not applied \
                       (e.g. `status`); unknown frontmatter keys, or a `key` naming another \
                       issue, are rejected, as is an `issue_type` that would make a sub-task a \
                       standard issue or the reverse (use `jira_move`). To set the parent for hierarchy \
                       (Epic → Story, Story → Sub-task) use the `jira_link_parent` tool — \
                       the canonical hierarchy surface. `assignee`/`reporter` \
                       accept an `accountId` (use the empty string `\"\"` to clear, where the \
                       project allows it; `\"-1\"` assigns automatically, for `assignee` only); \
                       call `jira_user_assignable` (the users this issue can be assigned) or \
                       `jira_user_search` first if you only have a name or email, or use \
                       `jira_assign` to change only the assignee by name or email. `fields` is an escape hatch — a map of canonical \
                       JIRA field id to its API JSON value (e.g. `{\"priority\": {\"name\": \
                       \"High\"}}`) — for fields without a typed parameter. String values \
                       targeting rich-text custom fields (e.g. Acceptance Criteria) are \
                       auto-converted from JFM to ADF; pass the empty string `\"\"` to clear \
                       such a field. Pass a JSON object value to bypass conversion (raw ADF). \
                       The description belongs in `content`: `description` inside `fields` \
                       together with `content` is rejected. \
                       To set fields by display name with automatic value coercion, prefer \
                       the `jira_edit` tool. \
                       At least one of `content`, `assignee`, `reporter`, or `fields` must be \
                       supplied. Set `dry_run: true` first when uncertain about required fields \
                       or formatting — validates the input and returns the request that would be \
                       sent (method, path, body) without updating the issue; it fails for a new \
                       `parent` that does not exist or cannot hold the issue. `notify_users: false` \
                       asks Jira not to email watchers about the edit, which it need not honour \
                       (see the parameter). Mirrors the CLI's `jiraiya jira write --dry-run` (and \
                       `--no-notify`). \
                       On Jira Server and Data Center use `format = \"wiki\"`, which sends \
                       `content` as it is, as the description and nothing else.",
        annotations(
            title = "Update Jira issue",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_write(
        &self,
        Parameters(params): Parameters<JiraWriteParams>,
    ) -> Result<CallToolResult, McpError> {
        let format = ReadFormat::parse(params.format.as_deref()).map_err(tool_error)?;
        let content = resolve_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let client = client.with_edit_notifications(params.notify_users);
        if matches!(format, ReadFormat::Wiki) {
            let text = run_jira_write_wiki(&client, &params, content.as_deref())
                .await
                .map_err(tool_error)?;
            return Ok(opening_record_result(params.dry_run, 1, text));
        }
        let content = match format {
            ReadFormat::Jfm => {
                let left = unwritten_in_write(&client, &params, content.as_deref())
                    .await
                    .map_err(tool_error)?;
                let (client, cache, params_ref) = (&client, &self.catalogue_cache, &params);
                embed_issue_images(
                    client,
                    &params.key,
                    content,
                    ("content_path", params.content_path.as_deref()),
                    params.upload_images,
                    params.dry_run,
                    &left,
                    // The dry run of the write makes every check of it.
                    |preview| async move {
                        run_jira_write(
                            client,
                            cache,
                            &params_ref.key,
                            Some(&preview),
                            ReadFormat::Jfm,
                            params_ref.assignee.as_deref(),
                            params_ref.reporter.as_deref(),
                            params_ref.fields.as_ref(),
                            true,
                            params_ref.overwrite_changed_fields,
                        )
                        .await
                        .map(drop)
                    },
                )
                .await
                .map_err(tool_error)?
            }
            ReadFormat::Adf | ReadFormat::Wiki => content,
        };
        let text = run_jira_write(
            &client,
            &self.catalogue_cache,
            &params.key,
            content.as_deref(),
            format,
            params.assignee.as_deref(),
            params.reporter.as_deref(),
            params.fields.as_ref(),
            params.dry_run,
            params.overwrite_changed_fields,
        )
        .await
        .map_err(tool_error)?;
        // The first line says what was done; what follows echoes the document.
        Ok(opening_record_result(params.dry_run, 1, text))
    }

    /// Tool: set arbitrary fields on an existing JIRA issue by name or id.
    #[tool(
        description = "Set arbitrary fields on an existing JIRA issue by field display name or \
                       canonical id — labels, selects, story points, dates, rich-text custom \
                       fields (e.g. Acceptance Criteria), parent, user-valued custom fields (by \
                       account ID, never a display name), version pickers (by name or ID), and \
                       other editable fields. \
                       Names are resolved against the issue's edit screen and values coerced to \
                       the API shape, so pass natural values: `{\"Labels\": [\"a\", \"b\"], \
                       \"Story Points\": 8, \"Acceptance Criteria\": \"- one\\n- two\"}`. \
                       Give text and names as strings: a decimal such as 2.10, which JSON \
                       reads as 2.1, is refused where one is expected. Give each \
                       field once: its name and its ID together are refused. String \
                       values for rich-text fields are JFM markdown auto-converted to ADF; \
                       pass a raw ADF object (`{\"type\": \"doc\", ...}`) to bypass \
                       conversion. `null` or `\"\"` clears a field (a list field is sent as \
                       `[]`). A description that says what the issue's does is not sent, and \
                       is listed under `unchanged_fields`. Complements `jira_write` (description \
                       body, assignee/reporter, raw-id fields); to change workflow status use \
                       `jira_transition`; for the issue type, `jira_write` a document or \
                       `jira_move`; for hierarchy `jira_link_parent` remains the \
                       canonical surface. Set `dry_run: true` to preview the request (method, \
                       path, body) without updating; it fails for a new parent that does not \
                       exist or cannot hold the issue. `notify_users: false` asks Jira not to \
                       email watchers about the edit, which it need not honour (see the \
                       parameter). Returns `{status: ok, key, \
                       updated_fields}` as YAML, with an empty `updated_fields` when there is \
                       nothing to send, on a dry run too. Mirrors the CLI's `jiraiya jira \
                       write --set-field`.",
        annotations(
            title = "Edit Jira issue fields",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_edit(
        &self,
        Parameters(params): Parameters<JiraEditParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let client = client.with_edit_notifications(params.notify_users);
        let text = run_jira_edit(
            &client,
            &self.catalogue_cache,
            &params.key,
            &params.fields,
            params.dry_run,
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: show the editable fields and allowed values of a JIRA issue.
    #[tool(
        description = "List the fields a JIRA issue's edit screen accepts (e.g. `key: \"PROJ-123\"`), \
                       sorted required-first then by name. For each field, returns YAML with \
                       `field_id`, `name`, `required`, `schema_type`, `items`, `custom`, \
                       `operations` (`set`, `add`, `remove`), `allowed_values` (with option IDs \
                       and cascading `children`), and any `default_value`. Pass `search` to filter \
                       by display name or field ID. Use this before `jira_edit` or `jira_write` \
                       on an existing issue; use `jira_project_create_meta` before `jira_create`, \
                       `jira_field_options` for a custom field's global context options, and \
                       `jira_bulk_fields` before `jira_bulk_edit`. Mirrors `jiraiya jira edit-meta`.",
        annotations(
            title = "Show Jira edit fields",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_edit_meta(
        &self,
        Parameters(params): Parameters<JiraEditMetaParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_edit_meta(&client, &params.key, params.search.as_deref())
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: check the authenticated user's JIRA permissions.
    #[tool(
        description = "Check whether the authenticated user holds specific JIRA permissions \
                       globally, on a project (`project`), or on an issue (`issue`). Pass \
                       either `project` or `issue` (keys, numeric IDs, or URLs), or omit both \
                       for a global check. Pass `permissions` (e.g. `[\"EDIT_ISSUES\", \
                       \"DELETE_ISSUES\"]`) to test specific keys; omit it to check a curated \
                       set of standard Jira Cloud permissions for the chosen scope. Returns \
                       YAML with `all_allowed` and `permissions` (each with `key`, `name`, \
                       `type`, optional `description`, and `have_permission`). Jira Cloud \
                       only. Mirrors `jiraiya jira permissions`.",
        annotations(
            title = "Check Jira permissions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_permissions(
        &self,
        Parameters(params): Parameters<JiraPermissionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let perms = params.permissions.unwrap_or_default();
        let text = run_jira_permissions(
            &client,
            params.project.as_deref(),
            params.issue.as_deref(),
            &perms,
        )
        .await
        .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: list or execute a transition on a JIRA issue.
    #[tool(
        description = "Transition a JIRA issue to a new workflow status. Most common usage: \
                       pass the transition name in `transition`, e.g. `transition: \"In Progress\"`. \
                       The numeric id also works, e.g. `transition: \"31\"`. Names are matched \
                       case-insensitively. If unsure which transitions are valid from the issue's \
                       current status, call this tool first with `list = true` (or omit `transition`) \
                       to get the available `{id, name}` pairs as YAML, then call again with one of \
                       those names. For transitions whose screen requires input, pass `resolution` \
                       (e.g. \"Fixed\") and/or `custom_fields` (a name→value map); both are checked \
                       against the screen first, and a transition without a screen takes neither \
                       (set fields with `jira_edit` before or after it). Optionally pass \
                       `comment` (JFM markdown): it is sent in the transition request when the \
                       transition has a screen (`has_screen`), so both apply or neither does; \
                       otherwise it is posted separately after the transition succeeds (before \
                       it when restricted). `visibility` restricts that \
                       comment to a group or project role on either path, and the result reports \
                       the restriction Jira applied. On an issue of a Jira Service Management \
                       project the comment is public (customers can see it), which is warned of; \
                       for a note to the team, transition without it and use `jira_comment` with \
                       `internal: true`. \
                       `dry_run: true` returns the requests without sending them (`outcome`, \
                       `requests`, `not_checked`), with the same warning.",
        annotations(
            title = "Transition Jira issue",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_transition(
        &self,
        Parameters(params): Parameters<JiraTransitionParams>,
    ) -> Result<CallToolResult, McpError> {
        let list = params.list.unwrap_or(false);
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        if params.dry_run {
            let text = run_jira_transition_dry_run(
                &client,
                &params.key,
                params.transition.as_deref(),
                params.comment.as_deref(),
                params.visibility.as_ref(),
                params.resolution.as_deref(),
                params.custom_fields.as_ref(),
                list,
            )
            .await
            .map_err(tool_error)?;
            // A dry run is a read.
            return Ok(write_result(true, text));
        }
        let text = run_jira_transition(
            &client,
            &params.key,
            params.transition.as_deref(),
            params.comment.as_deref(),
            params.visibility.as_ref(),
            params.resolution.as_deref(),
            params.custom_fields.as_ref(),
            list,
        )
        .await
        .map_err(tool_error)?;
        // A listing is a read.
        Ok(write_result(list || params.transition.is_none(), text))
    }

    /// Tool: list workflow transitions available from the issue's current status.
    #[tool(
        description = "List the workflow transitions available from a JIRA issue's current status. \
                       Returns YAML with `{id, name, to_status, has_screen}` for each transition. \
                       Pass `include_fields = true` to expand each transition's screen fields \
                       (`field_id`, `name`, `required`, `schema_type`, `operations`, \
                       `allowed_values`, `default_value`) sorted required-first. \
                       Faster and lighter than `jira_read` when you only need the transition ids \
                       and names to feed into `jira_transition`. Equivalent to `jira_transition` \
                       with `list = true`, but exposed as a single-purpose tool for discoverability.",
        annotations(
            title = "List Jira issue transitions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_transition_list(
        &self,
        Parameters(params): Parameters<JiraTransitionListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_transition_list(&client, &params.key, params.include_fields)
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: list or add comments on a JIRA issue.
    #[tool(
        description = "Manage JIRA issue comments on `key` (e.g. `PROJ-123`). \
                       `action = \"list\"` returns comments as YAML, with each comment's `body` \
                       rendered as JFM markdown by default (`format = \"jfm\"`), or the raw ADF \
                       JSON as `body_adf` when `format = \"adf\"`. A comment whose body cannot be \
                       rendered as JFM omits `body`, sets `body_unrendered` (why), and adds a \
                       warning. `action = \"add\"` posts the \
                       given `body` (JFM markdown — GitHub-style, see resource \
                       `jiraiya://specs/jfm`). Supply the body as `body` (inline) OR `body_path` \
                       (a filesystem path the server reads) — not both. A blank body (no \
                       content, or only empty paragraphs and whitespace) is refused before anything is sent. \
                       `![alt](attachment:<id or filename>)` in the body embeds an attachment of \
                       the issue as an image (the newest when a filename matches several; an \
                       unknown one fails before anything is sent); with `upload_images: true` an \
                       image given by a local path (relative to `body_path`'s directory) is \
                       uploaded and embedded, reusing an attachment of the same name and size. \
                       With `add`, optional \
                       `visibility = {type: \"group\"|\"role\", value: <name>}` (or \
                       `identifier: <group id>` instead of `value`) restricts the new comment to \
                       that group or project role; listed comments carry their `visibility`. \
                       On an issue of a Jira Service Management project an ordinary comment is \
                       public: the request's customers can see it, and adding one warns of that \
                       (it is not added when the issue's project type cannot be read). \
                       `internal: true` adds an internal comment through the Service Management \
                       API instead, as plain text without `visibility`, in which Jira formats any \
                       wiki markup; it is never posted as an ordinary comment when that fails, \
                       and an issue that is not a customer request takes none. \
                       `dry_run: true` returns the request without sending it, with the same \
                       warning. \
                       Each listed comment has its author's display name (`author`) and \
                       account ID (`author_account_id`), and Jira's `jsdPublic` as \
                       `jsd_public` where Jira gives it: `false` on an internal comment, but \
                       `true` does not mean that a customer can see it (Jira also gives `true` \
                       for a restricted comment, for an issue that is not a customer request \
                       and in other kinds of project). Comments are listed oldest first; a \
                       `limit`, or a reply over the response cap, keeps the newest and says \
                       that older ones are left out. To read one comment or a `section` of it \
                       use `jira_comment_read`; to edit one section in place use \
                       `jira_comment_patch`, or `jira_comment_edit` to replace the whole comment. \
                       On Jira Server and Data Center pass `format = \"wiki\"` to `list` or \
                       `add`: bodies are wiki markup, as it is.",
        annotations(
            title = "List or add Jira comments",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_comment(
        &self,
        Parameters(params): Parameters<JiraCommentParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = params.limit.unwrap_or(0);
        let body =
            resolve_content_input(params.body.as_deref(), params.body_path.as_deref(), "body")
                .map_err(tool_error)?;
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        // An internal comment is plain text, so it embeds nothing.
        let wiki = params.action == "add" && is_wiki(params.format.as_deref());
        if wiki && params.upload_images {
            return Err(tool_error(anyhow::anyhow!(
                "`format: \"wiki\"` sends the body as it is: leave out `upload_images`"
            )));
        }
        let body = if params.action == "add" && !params.internal && !wiki {
            let (client, params_ref) = (&client, &params);
            embed_issue_images(
                client,
                &params.key,
                body,
                ("body_path", params.body_path.as_deref()),
                params.upload_images,
                params.dry_run,
                &LeftAsIs::default(),
                // The dry run of the comment makes every check of it.
                |preview| async move {
                    run_jira_comment(
                        client,
                        &params_ref.key,
                        &params_ref.action,
                        Some(&preview),
                        limit,
                        params_ref.visibility.as_ref(),
                        CommentMode {
                            internal: params_ref.internal,
                            dry_run: true,
                            format: params_ref.format.as_deref(),
                        },
                    )
                    .await
                    .map(drop)
                },
            )
            .await
            .map_err(tool_error)?
        } else {
            body
        };
        let text = run_jira_comment(
            &client,
            &params.key,
            &params.action,
            body.as_deref(),
            limit,
            params.visibility.as_ref(),
            CommentMode {
                internal: params.internal,
                dry_run: params.dry_run,
                format: params.format.as_deref(),
            },
        )
        .await
        .map_err(|err| name_blank_comment_file(err, params.body_path.as_deref(), "body"))
        .map_err(tool_error)?;
        // Comments are listed oldest first, and the newest are kept.
        if params.action == "list" {
            return Ok(newest_entries_result(text));
        }
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: read one JIRA comment (or one section of it) as JFM or ADF.
    #[tool(
        description = "Read a single JIRA issue comment (`key` + `comment_id`, e.g. `PROJ-123` \
                       and `\"10010\"` from `jira_comment` with `action = \"list\"`). Returns \
                       JFM markdown (default — see resource `jiraiya://specs/jfm`) or the raw \
                       ADF comment body JSON when `format = \"adf\"`. Pass `section` (a heading \
                       in the comment, with `level`/`occurrence` to choose among equal headings) \
                       to return only that section as a marked `jira-section` document with a \
                       `digest`: `jira_comment_patch` with the same `section` takes it back, \
                       edited, as `content`, while `jira_comment_edit` refuses it so a single \
                       section cannot overwrite the whole comment. To list all comments on an \
                       issue or add a new one, use `jira_comment`. Mirrors `jiraiya jira \
                       comment read`. \
                       On Jira Server and Data Center use `format = \"wiki\"`, which returns \
                       the wiki markup as Jira holds it.",
        annotations(
            title = "Read Jira comment",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_comment_read(
        &self,
        Parameters(params): Parameters<JiraCommentReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            let format = ReadFormat::parse(params.format.as_deref())?;
            let selector = params.section.selector()?;
            if selector.is_some() && matches!(format, ReadFormat::Adf) {
                anyhow::bail!(SECTION_NOT_ADF);
            }
            if selector.is_some() && matches!(format, ReadFormat::Wiki) {
                anyhow::bail!("`format: \"wiki\"` reads the whole body: leave out `section`");
            }
            let (client, instance_url) = create_client()?;
            run_jira_comment_read(
                &client,
                &instance_url,
                &params.key,
                &params.comment_id,
                format,
                selector.as_ref(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(whole_document_result(text))
    }

    /// Tool: edit an existing JIRA comment.
    #[tool(
        description = "Edit an existing JIRA comment (identified by `key` + `comment_id`; get \
                       the id from `jira_comment` with `action = \"list\"`). To add a new comment \
                       or list comments use `jira_comment` instead; to edit one section or \
                       find/replace text in place without sending the whole comment, use \
                       `jira_comment_patch`. `body` is JFM markdown (see \
                       resource `jiraiya://specs/jfm`) and replaces the current comment text; \
                       supply it as `body` (inline) OR `body_path` (a filesystem path the server \
                       reads) — not both. `![alt](attachment:<id or filename>)` embeds an \
                       attachment of the issue as an image, and `upload_images: true` uploads and \
                       embeds images given by a local path, as for `jira_comment`. \
                       A blank body (no content, or only empty \
                       paragraphs and whitespace) is refused before anything is sent. \
                       Optional \
                       `visibility = {type: \"group\"|\"role\", value: <name>}` (or \
                       `identifier: <group id>` instead of `value`) sets the restriction, and \
                       `clear_visibility: true` removes it; without either the current one is \
                       kept. JIRA enforces stricter permissions on edit than on add (often \
                       only the original author can edit) — when JIRA refuses, its error message \
                       is surfaced verbatim. Returns the updated comment metadata as YAML; \
                       fails, naming the comment, when Jira's answer does not show the \
                       restriction change asked for (none, a different group or role, or one \
                       asked to be removed still there), although the edit was saved. \
                       The metadata has Jira's `jsdPublic` as `jsd_public` where Jira gives \
                       it: `true` does not mean that a customer can see the comment (see \
                       `jira_comment`). \
                       `notify_users: false` asks Jira not to email watchers about the edit, \
                       which it need not honour (see the parameter). \
                       On Jira Server and Data Center use `format = \"wiki\"`, which sends the \
                       body as it is.",
        annotations(
            title = "Edit Jira comment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_comment_edit(
        &self,
        Parameters(params): Parameters<JiraCommentEditParams>,
    ) -> Result<CallToolResult, McpError> {
        let body =
            require_content_input(params.body.as_deref(), params.body_path.as_deref(), "body")
                .map_err(tool_error)?;
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let client = client.with_edit_notifications(params.notify_users);
        match params
            .format
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("jfm") => {}
            Some("wiki") => {
                let text = run_jira_comment_edit_wiki(&client, &params, &body)
                    .await
                    .map_err(tool_error)?;
                return Ok(opening_record_result(false, 1, text));
            }
            Some(other) => {
                return Err(tool_error(anyhow::anyhow!(
                    "unknown format {other:?} (expected 'jfm' or 'wiki')"
                )));
            }
        }
        let body = {
            let (client, params_ref) = (&client, &params);
            embed_issue_images(
                client,
                &params.key,
                Some(body),
                ("body_path", params.body_path.as_deref()),
                params.upload_images,
                false,
                &LeftAsIs::default(),
                |preview| async move {
                    visibility_change(
                        "comment",
                        params_ref.visibility.as_ref(),
                        params_ref.clear_visibility,
                    )?;
                    let adf = body_to_validated_adf(&preview)?;
                    check_marks(&adf)?;
                    check_comment_editable(client, &params_ref.key, &params_ref.comment_id).await
                },
            )
            .await
            .map_err(tool_error)?
            .unwrap_or_default()
        };
        let text = run_jira_comment_edit(
            &client,
            &params.key,
            &params.comment_id,
            &body,
            params.visibility.as_ref(),
            params.clear_visibility,
        )
        .await
        .map_err(|err| name_blank_comment_file(err, params.body_path.as_deref(), "body"))
        .map_err(tool_error)?;
        // The comment's `id`; what follows echoes the comment.
        Ok(opening_record_result(false, 1, text))
    }

    /// Tool: delete a JIRA comment.
    #[tool(
        description = "Delete a JIRA comment (identified by `key` + `comment_id`; get the id \
                       from `jira_comment` with `action = \"list\"`). Irreversible: pass \
                       `confirm: true` to authorise — without it the tool refuses and makes no \
                       API call. To change a comment's text instead of removing it use \
                       `jira_comment_edit`. Returns a short status line. Set `dry_run: true` (no \
                       `confirm` needed) to read the comment and preview the request \
                       (`outcome` naming it, method, path) as YAML without deleting it; one \
                       that does not exist fails the dry run. Mirrors \
                       `jiraiya jira comment delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira comment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_comment_delete(
        &self,
        Parameters(params): Parameters<JiraCommentDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_comment_delete(
            &client,
            &params.key,
            &params.comment_id,
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: fetch development status (PRs, branches, repositories) for an issue.
    #[tool(
        description = "Fetch development status for a JIRA issue by key (e.g. `PROJ-123`): \
                       linked pull requests, branches, and repositories as YAML. Read-only.",
        annotations(
            title = "Show Jira development status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_dev(
        &self,
        Parameters(params): Parameters<JiraDevParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_dev(&client, &params.key)
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: search JIRA users by display-name word prefix or email.
    #[tool(
        description = "Search JIRA users by display name or email. Returns matches as \
                       YAML — each entry includes `account_id`, `display_name`, `email_address` \
                       (often redacted by GDPR), `active`, and `account_type`. Use the returned \
                       `account_id` as input to `jira_write`'s `assignee` or `reporter` \
                       parameter. `limit` defaults to 25; pass `0` for unlimited. Jira matches \
                       `query` against the start of each word of a display name (`al` finds \
                       \"Alice Smith\", `lic` does not), and a full email address also finds its \
                       user — it is not a substring search, so give the start of a first or last \
                       name, a full email address, or another spelling if the first attempt \
                       returns nothing. On Jira Server/Data Center, users have `name` (the user \
                       name to pass where Cloud takes an account ID) and `key` instead of \
                       `account_id`, and `query` matches the start of a user name, display name \
                       or email.",
        annotations(
            title = "Search Jira users",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_user_search(
        &self,
        Parameters(params): Parameters<JiraUserSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = params.limit.unwrap_or(25);
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_user_search(&client, &params.query, limit)
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: list the JIRA users who can be assigned an issue or project.
    #[tool(
        description = "List the JIRA users who can be assigned an issue (`key`), or a new \
                       issue in a project (`projects: [KEY]`; several keys list the users who \
                       can be assigned issues in those projects). Unlike `jira_user_search`, \
                       it leaves out the accounts Jira would refuse, such as users without \
                       permission to be assigned there and deactivated accounts. Jira also \
                       leaves out app accounts, even ones that can be assigned; check one by \
                       `account_id`. Returns YAML like \
                       `jira_user_search`: each entry has `account_id`, `display_name`, \
                       `email_address` (often redacted), `active` and `account_type`; pass an \
                       `account_id` to `jira_write`'s `assignee`. `query` narrows the list \
                       (matched against the start of each word of a display name, or a full \
                       email address); without it every assignable user is listed. \
                       `account_id` checks one account, which comes back only if it can be \
                       assigned. On Jira Server/Data Center, users have `name` instead of \
                       `account_id`, and `account_id` takes a user name. `limit` defaults to \
                       25; pass `0` for unlimited. Mirrors `jiraiya jira user assignable`.",
        annotations(
            title = "List assignable Jira users",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_user_assignable(
        &self,
        Parameters(params): Parameters<JiraUserAssignableParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_user_assignable(&client, &params)
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }

    /// Tool: resolve JIRA account IDs to user records.
    #[tool(
        description = "Resolve one or more Atlassian `account_id`s (for example an \
                       `assignee_account_id` from `jira_read`, an `author_account_id` from \
                       `jira_comment`, `jira_changelog` or `jira_worklog_list`, or \
                       `jira_watcher_list`) to user \
                       records — the reverse of `jira_user_search`. Returns YAML with one entry \
                       per requested ID: `account_id`, `display_name`, `email_address` (often \
                       redacted by GDPR), `active`, and `account_type`. Pass every ID you need \
                       in one call. Unknown, anonymised, or \
                       permission-denied IDs come back as a stub record with an `error` field \
                       (the batch never fails); deactivated accounts resolve normally with \
                       `active: false`. On Jira Server/Data Center, give user names in \
                       `account_ids`; records have `name` and `key` instead of `account_id`. \
                       Mirrors `jiraiya jira user get`.",
        annotations(
            title = "Get Jira users",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_user_get(
        &self,
        Parameters(params): Parameters<JiraUserGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let text = run_jira_user_get(&client, &params.account_ids)
            .await
            .map_err(tool_error)?;
        ok_text(text)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::await_holding_lock // env lock intentionally held across await on a single-thread runtime
)]
mod tests {
    use super::*;
    use crate::atlassian::auth::{ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL};
    use crate::atlassian::jira_comment_audience::mount_project_type;
    use crate::atlassian::jira_types::JiraVisibilityTarget;
    use crate::mcp::warnings_yaml::parse_with_warnings;
    use wiremock::matchers::{body_json, body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // ── helpers ────────────────────────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    /// Fresh cache per test — keeps editmeta call counts deterministic and
    /// avoids cross-test bleed.
    fn mock_cache() -> CatalogueCache {
        CatalogueCache::new(std::time::Duration::from_secs(60))
    }

    fn make_server() -> JiraiyaServer {
        JiraiyaServer::new()
    }

    /// Serialize env-backed tests — `create_client()` reads process-wide env
    /// vars, so concurrent tests would race without the crate-wide lock.
    fn env_lock() -> crate::test_support::EnvLock {
        crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    struct EnvGuard;

    impl EnvGuard {
        fn set(instance_url: &str) -> Self {
            std::env::set_var(ATLASSIAN_INSTANCE_URL, instance_url);
            std::env::set_var(ATLASSIAN_EMAIL, "user@test.com");
            crate::test_support::redirect_home();
            std::env::set_var(ATLASSIAN_API_TOKEN, "fake-token");
            Self
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(ATLASSIAN_INSTANCE_URL);
            std::env::remove_var(ATLASSIAN_EMAIL);
            crate::test_support::restore_home();
            std::env::remove_var(ATLASSIAN_API_TOKEN);
        }
    }

    // ── ReadFormat::parse ──────────────────────────────────────────────────

    #[test]
    fn read_format_defaults_to_jfm() {
        assert!(matches!(ReadFormat::parse(None).unwrap(), ReadFormat::Jfm));
    }

    #[test]
    fn read_format_parses_case_insensitively() {
        assert!(matches!(
            ReadFormat::parse(Some("JFM")).unwrap(),
            ReadFormat::Jfm
        ));
        assert!(matches!(
            ReadFormat::parse(Some("Adf")).unwrap(),
            ReadFormat::Adf
        ));
    }

    #[test]
    fn read_format_rejects_unknown() {
        let err = ReadFormat::parse(Some("xml")).unwrap_err();
        assert!(err.to_string().contains("unknown format"));
    }

    // ── run_jira_read ──────────────────────────────────────────────────────

    async fn mount_issue_response(server: &MockServer, key: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn sample_issue_body() -> serde_json::Value {
        serde_json::json!({
            "key": "PROJ-1",
            "fields": {
                "summary": "Sample",
                "description": {
                    "version": 1,
                    "type": "doc",
                    "content": [{
                        "type": "paragraph",
                        "content": [{"type": "text", "text": "Hello from JIRA"}]
                    }]
                },
                "status": {"name": "Open"},
                "issuetype": {"name": "Task"},
                "assignee": {
                    "displayName": "Alice",
                    "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                },
                "reporter": {
                    "displayName": "Bob",
                    "accountId": "123456:00000000-0000-0000-0000-00000000000b"
                },
                "priority": null,
                "labels": ["backend"]
            }
        })
    }

    #[tokio::test]
    async fn run_jira_read_jfm_emits_frontmatter_and_body() {
        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let client = mock_client(&server.uri());

        let rendered = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        assert!(rendered.contains("key: PROJ-1"));
        assert!(rendered.contains("summary: Sample"));
        assert!(rendered.contains("Hello from JIRA"));
        // Issue #321: each person comes with their account ID.
        assert!(
            rendered.contains(
                "assignee: Alice\nassignee_account_id: 123456:00000000-0000-0000-0000-00000000000a\n\
                 reporter: Bob\nreporter_account_id: 123456:00000000-0000-0000-0000-00000000000b\n"
            ),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn run_jira_read_names_the_parent() {
        // Issue #182: `jira_read` has no field selection, so the parent has to
        // be part of every read.
        let server = MockServer::start().await;
        let mut body = sample_issue_body();
        body["fields"]["parent"] = serde_json::json!({
            "id": "10048", "key": "PROJ-48", "fields": {"summary": "The story"}
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param(
                "fields",
                "summary,description,status,issuetype,assignee,reporter,priority,labels,parent",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let rendered = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        assert!(rendered.contains("\nparent: PROJ-48\n"), "{rendered}");
        assert!(!rendered.contains("custom_fields"), "{rendered}");
    }

    #[tokio::test]
    async fn run_jira_read_adf_returns_raw_json() {
        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let client = mock_client(&server.uri());

        let json = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Adf,
            None,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["type"], "doc");
    }

    #[tokio::test]
    async fn run_jira_read_adf_null_description_emits_null_json() {
        let server = MockServer::start().await;
        mount_issue_response(
            &server,
            "PROJ-2",
            serde_json::json!({
                "key": "PROJ-2",
                "fields": {"summary": "No body"}
            }),
        )
        .await;
        let client = mock_client(&server.uri());

        let json = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-2",
            ReadFormat::Adf,
            None,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        assert_eq!(json.trim(), "null");
    }

    #[tokio::test]
    async fn run_jira_read_propagates_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let err = run_jira_read(
            &client,
            &server.uri(),
            "NOPE-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::Standard,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_jira_read_jfm_writes_to_output_file() {
        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let client = mock_client(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("issue.md");
        let output = OutputFile::prepare(out_path.to_str().unwrap(), false).unwrap();

        let summary = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            Some(&output),
            FieldSelection::Standard,
        )
        .await
        .unwrap();

        let written_path = std::fs::canonicalize(&out_path).unwrap();
        let written_path = crate::utils::path::display_path(&written_path);
        assert!(summary.contains(&format!("path: {written_path}")));
        assert!(summary.contains("format: jfm"));
        assert!(summary.contains("bytes:"));
        // Inline content must NOT leak into the summary.
        assert!(!summary.contains("Hello from JIRA"));

        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("key: PROJ-1"));
        assert!(written.contains("Hello from JIRA"));
    }

    #[tokio::test]
    async fn run_jira_read_adf_writes_to_output_file() {
        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let client = mock_client(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("issue.json");
        let output = OutputFile::prepare(out_path.to_str().unwrap(), false).unwrap();

        let summary = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Adf,
            Some(&output),
            FieldSelection::Standard,
        )
        .await
        .unwrap();

        assert!(summary.contains("format: adf"));
        let written = std::fs::read_to_string(&out_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(parsed["type"], "doc");
    }

    #[tokio::test]
    async fn run_jira_read_output_file_invalid_path_errors() {
        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let client = mock_client(&server.uri());

        let output = OutputFile::prepare("/nonexistent_dir_zxq/out.md", false).unwrap();
        let err = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            Some(&output),
            FieldSelection::Standard,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Failed to write"));
    }

    #[tokio::test]
    async fn run_jira_read_replaces_output_file_only_with_overwrite() {
        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let client = mock_client(&server.uri());
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("notes.md");
        std::fs::write(&out_path, "keep me").unwrap();
        let path_str = out_path.to_str().unwrap();

        let error = prepare_output_file(path_str, None).unwrap_err();
        assert!(error.to_string().contains("overwrite: true"), "{error}");
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "keep me");

        let output = prepare_output_file(path_str, Some(true)).unwrap();
        run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            Some(&output),
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("Hello from JIRA"), "{written}");
    }

    /// The refusal comes before the issue is fetched: the server sees no request.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn jira_read_to_file_handler_refuses_existing_output_file_before_fetching() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use rmcp::handler::server::wrapper::Parameters;

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("notes.md");
        std::fs::write(&out_path, "keep me").unwrap();

        let error = JiraiyaServer::new()
            .jira_read_to_file(Parameters(JiraReadToFileParams {
                read: JiraReadParams {
                    key: "PROJ-1".to_string(),
                    format: None,
                    fields: None,
                    all_fields: None,
                    field: None,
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

    /// `jira_read_to_file` writes the issue `jira_read` would return and
    /// answers with the summary, not the document (#177).
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn jira_read_to_file_handler_writes_the_issue_and_returns_a_summary() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use rmcp::handler::server::wrapper::Parameters;

        let server = MockServer::start().await;
        mount_issue_response(&server, "PROJ-1", sample_issue_body()).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("issue.md");
        let read = || JiraReadParams {
            key: "PROJ-1".to_string(),
            format: None,
            fields: None,
            all_fields: None,
            field: None,
            section: SectionReadParams::default(),
        };

        let result = JiraiyaServer::new()
            .jira_read_to_file(Parameters(JiraReadToFileParams {
                read: read(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();
        let inline = JiraiyaServer::new()
            .jira_read(Parameters(read()))
            .await
            .unwrap();

        let summary = &result.content[0].as_text().unwrap().text;
        assert!(summary.contains("format: jfm"), "{summary}");
        assert!(!summary.contains("Hello from JIRA"), "{summary}");
        let written = std::fs::read_to_string(&out_path).unwrap();
        assert_eq!(written, inline.content[0].as_text().unwrap().text);
    }

    // ── jira_read_many ─────────────────────────────────────────────────────

    async fn mount_bulk_issues(server: &MockServer) {
        let mut issue = sample_issue_body();
        issue["id"] = serde_json::json!("10001");
        issue["fields"]["customfield_10001"] = serde_json::json!(5);
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [issue],
                "issueErrors": [],
                "names": {"customfield_10001": "Story Points"}
            })))
            .mount(server)
            .await;
        // A key not found, asked for again.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issueIdsOrKeys": ["PROJ-404"],
                "fields": ["summary"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_read_many_lists_each_issue_or_its_error_in_order() {
        let server = MockServer::start().await;
        mount_bulk_issues(&server).await;
        let client = mock_client(&server.uri());

        let yaml = run_jira_read_many(
            &client,
            "https://example.atlassian.net",
            &[
                "PROJ-404".to_string(),
                "PROJ-1".to_string(),
                "PROJ-1".to_string(),
            ],
            &ReadFormat::Jfm,
            FieldSelection::Standard,
        )
        .await
        .unwrap();

        let items: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(items.as_array().unwrap().len(), 2, "{yaml}");
        assert_eq!(items[0]["key"], "PROJ-404");
        assert_eq!(
            items[0]["error"],
            crate::atlassian::jira_bulk_read::NOT_RETURNED
        );
        assert!(items[0].get("content").is_none(), "{yaml}");
        assert_eq!(items[1]["key"], "PROJ-1");
        let content = items[1]["content"].as_str().unwrap();
        assert!(content.starts_with("---\n"), "{content}");
        assert!(content.contains("key: PROJ-1"), "{content}");
        assert!(content.contains("Hello from JIRA"), "{content}");
        assert!(items[1].get("error").is_none(), "{yaml}");
        let sent: serde_json::Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(
            sent["issueIdsOrKeys"],
            serde_json::json!(["PROJ-404", "PROJ-1"])
        );
    }

    #[tokio::test]
    async fn run_jira_read_many_gives_adf_and_selected_fields() {
        let server = MockServer::start().await;
        mount_bulk_issues(&server).await;
        let client = mock_client(&server.uri());
        let keys = ["PROJ-1".to_string()];

        let yaml = run_jira_read_many(
            &client,
            "https://example.atlassian.net",
            &keys,
            &ReadFormat::Adf,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        let items: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        let adf: serde_json::Value =
            serde_json::from_str(items[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(adf["type"], "doc");

        // A key not found has its error in ADF output too.
        let yaml = run_jira_read_many(
            &client,
            "https://example.atlassian.net",
            &["PROJ-404".to_string(), "PROJ-1".to_string()],
            &ReadFormat::Adf,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        let items: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(
            items[0]["error"],
            crate::atlassian::jira_bulk_read::NOT_RETURNED
        );
        assert!(items[1]["content"].is_string(), "{yaml}");

        let yaml = run_jira_read_many(
            &client,
            "https://example.atlassian.net",
            &keys,
            &ReadFormat::Adf,
            FieldSelection::All,
        )
        .await
        .unwrap();
        let items: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        let fields: serde_json::Value =
            serde_json::from_str(items[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(fields["customfield_10001"], 5);
        assert_eq!(fields["description"]["type"], "doc");
    }

    #[tokio::test]
    async fn run_jira_read_many_fails_an_issue_it_cannot_render_alone() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {"summary": "Broken", "description": {"type": "doc", "content": "x"}}
                }]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let yaml = run_jira_read_many(
            &client,
            "https://example.atlassian.net",
            &["PROJ-1".to_string()],
            &ReadFormat::Jfm,
            FieldSelection::Standard,
        )
        .await
        .unwrap();
        let items: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        let error = items[0]["error"].as_str().unwrap();
        assert!(
            error.starts_with("the issue was read but could not be rendered as JFM"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn run_jira_read_many_needs_a_key() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_read_many(
            &client,
            "https://example.atlassian.net",
            &[" ".to_string()],
            &ReadFormat::Jfm,
            FieldSelection::Standard,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "Give at least one issue key in `keys`");
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn jira_read_many_handler_returns_the_whole_list() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use rmcp::handler::server::wrapper::Parameters;

        let server = MockServer::start().await;
        mount_bulk_issues(&server).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let result = JiraiyaServer::new()
            .jira_read_many(Parameters(JiraReadManyParams {
                keys: vec!["PROJ-1".to_string()],
                format: Some("jfm".to_string()),
                fields: Some(vec!["customfield_10001".to_string()]),
                all_fields: None,
            }))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.starts_with("- key: PROJ-1\n  content: "), "{text}");
        assert!(text.contains("Story Points: 5"), "{text}");

        let err = JiraiyaServer::new()
            .jira_read_many(Parameters(JiraReadManyParams {
                keys: vec!["PROJ-1".to_string()],
                format: Some("xml".to_string()),
                fields: None,
                all_fields: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("unknown format"), "{err:?}");
    }

    #[test]
    fn read_format_label_matches_expected_strings() {
        assert_eq!(ReadFormat::Jfm.label(), "jfm");
        assert_eq!(ReadFormat::Adf.label(), "adf");
    }

    // ── render_jira_issue ──────────────────────────────────────────────────

    fn issue_with_description(
        adf: Option<serde_json::Value>,
    ) -> crate::atlassian::jira_types::JiraIssue {
        crate::atlassian::jira_types::JiraIssue {
            parent: None,
            key: "PROJ-1".to_string(),
            summary: "S".to_string(),
            description_adf: adf,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![],
        }
    }

    #[test]
    fn render_jira_issue_jfm_propagates_adf_parse_error() {
        // A JSON string is valid JSON but cannot deserialize into AdfDocument,
        // so issue_to_jfm_document errors out — exercising the `?` partial.
        let issue = issue_with_description(Some(serde_json::Value::String("not adf".into())));
        let err = render_jira_issue(
            &issue,
            "https://org",
            &ReadFormat::Jfm,
            &BTreeSet::new(),
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("Failed to parse ADF"),
            "got: {err}"
        );
    }

    #[test]
    fn render_jira_issue_adf_serialises_null_when_description_absent() {
        let issue = issue_with_description(None);
        let json = render_jira_issue(
            &issue,
            "https://org",
            &ReadFormat::Adf,
            &BTreeSet::new(),
            false,
        )
        .unwrap();
        assert_eq!(json.trim(), "null");
    }

    #[tokio::test]
    async fn run_jira_read_propagates_render_error() {
        // Mock returns a JIRA description that's a JSON string (not an ADF
        // doc). render_jira_issue errors out, exercising the outer `?` on
        // `render_jira_issue(...)?` in run_jira_read.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Bad ADF",
                    "description": "this is not adf"
                }
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let err = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::Standard,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Failed to parse ADF"),
            "got: {err}"
        );
    }

    // ── run_jira_search ────────────────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_search_yaml_output_includes_keys() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"key": "PROJ-1", "fields": {"summary": "First"}},
                    {"key": "PROJ-2", "fields": {"summary": "Second"}}
                ],
                "total": 2
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_search(&client, "project = PROJ", 20, &[])
            .await
            .unwrap();
        assert!(yaml.contains("PROJ-1"));
        assert!(yaml.contains("PROJ-2"));
        assert!(yaml.contains("total: 2"));
    }

    #[tokio::test]
    async fn run_jira_search_propagates_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad jql"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_search(&client, "!bad!", 20, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn run_jira_search_requests_selected_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "duedate", "name": "Due date", "custom": false},
                {"id": "customfield_10016", "name": "Story Points", "custom": true}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(serde_json::json!({
                "fields": [
                    "summary", "status", "issuetype", "assignee", "priority", "labels",
                    "duedate", "customfield_10016"
                ],
                "expand": "names"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "key": "PROJ-1",
                    "fields": {"summary": "First", "customfield_10016": 8}
                }],
                "names": {"customfield_10016": "Story Points"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = ["duedate".to_string(), "Story Points".to_string()];
        let yaml = run_jira_search(&client, "project = PROJ", 20, &fields)
            .await
            .unwrap();
        assert!(yaml.contains("custom_fields:"), "{yaml}");
        assert!(yaml.contains("id: customfield_10016"), "{yaml}");
        assert!(yaml.contains("name: Story Points"), "{yaml}");
        assert!(yaml.contains("value: 8"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_count_returns_the_estimate() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .and(body_json(serde_json::json!({"jql": "project = PROJ"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 40})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_count(&client, "project = PROJ").await.unwrap();
        assert_eq!(yaml, "count: 40\n");
    }

    #[tokio::test]
    async fn run_jira_search_and_count_refuse_an_unknown_field_before_searching() {
        use crate::atlassian::jql_check::test_support::{mount_rejected_jql, refuse};
        const ERROR: &str =
            "Field 'bogus' does not exist or you do not have permission to view it.";
        for count in [false, true] {
            let server = MockServer::start().await;
            mount_rejected_jql(&server, ERROR).await;
            refuse(&server, "/rest/api/3/search/jql").await;
            refuse(&server, "/rest/api/3/search/approximate-count").await;
            let client = mock_client(&server.uri());
            let err = run_jira_search_query(
                &client,
                SearchQuery::Jql("project = PROJ AND bogus = 1".into()),
                20,
                &[],
                count,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Jira rejected the JQL query: {ERROR}")
            );
        }
    }

    #[tokio::test]
    async fn run_jira_search_and_count_use_the_v2_search_with_a_pat() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/search"))
            .and(body_partial_json(
                serde_json::json!({"jql": "project = PROJ", "startAt": 0, "maxResults": 20}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 20,
                "total": 1,
                "issues": [{"key": "PROJ-1", "fields": {"summary": "On Server"}}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/search"))
            .and(body_json(
                serde_json::json!({"jql": "project = PROJ", "maxResults": 0}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 0,
                "total": 12,
                "issues": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = pat_client(&server.uri());
        let yaml = run_jira_search(&client, "project = PROJ", 20, &[])
            .await
            .unwrap();
        assert!(yaml.contains("key: PROJ-1"), "{yaml}");
        assert!(yaml.contains("total: 1"), "{yaml}");
        assert!(yaml.contains("has_more: false"), "{yaml}");
        let yaml = run_jira_count(&client, "project = PROJ").await.unwrap();
        assert_eq!(yaml, "count: 12\n");
    }

    // ── jira_read field selection ──────────────────────────────────────────

    #[test]
    fn read_selection_maps_fields_and_all_fields() {
        let fields = ["Due date".to_string()];
        assert!(matches!(
            read_selection(None, false).unwrap(),
            FieldSelection::Standard
        ));
        assert!(matches!(
            read_selection(Some(&[]), false).unwrap(),
            FieldSelection::Standard
        ));
        assert!(matches!(
            read_selection(Some(&[" ".to_string()]), false).unwrap(),
            FieldSelection::Standard
        ));
        assert!(matches!(
            read_selection(None, true).unwrap(),
            FieldSelection::All
        ));
        match read_selection(Some(&fields), false).unwrap() {
            FieldSelection::Named(names) => assert_eq!(names, ["Due date"]),
            other => panic!("expected Named, got {other:?}"),
        }
        let err = read_selection(Some(&fields), true).unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
    }

    async fn mount_issue_with_fields(server: &MockServer, fields_param: &str) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", fields_param))
            .and(query_param("expand", "names,schema"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Sample",
                    "description": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "Body"}]
                        }]
                    },
                    "duedate": "2027-01-31"
                },
                "names": {"duedate": "Due date"}
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_read_named_fields_resolves_names_into_the_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "duedate", "name": "Due date", "custom": false}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        mount_issue_with_fields(
            &server,
            "summary,description,status,issuetype,assignee,reporter,priority,labels,parent,duedate",
        )
        .await;

        let client = mock_client(&server.uri());
        let rendered = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::Named(vec!["Due date".to_string()]),
        )
        .await
        .unwrap();
        assert!(rendered.contains("custom_fields:"), "{rendered}");
        assert!(rendered.contains("2027-01-31"), "{rendered}");
        assert!(rendered.contains("Body"), "{rendered}");
    }

    #[tokio::test]
    async fn run_jira_read_all_fields_adf_returns_the_field_map() {
        let server = MockServer::start().await;
        mount_issue_with_fields(&server, "*all").await;

        let client = mock_client(&server.uri());
        let json = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Adf,
            None,
            FieldSelection::All,
        )
        .await
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["description"]["type"], "doc");
        assert_eq!(value["duedate"], "2027-01-31");
    }

    // ── jira_search_query / filter_id ──────────────────────────────────────

    fn search_params(json: serde_json::Value) -> JiraSearchParams {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn jira_search_query_takes_a_filter_id_alone() {
        assert_eq!(
            jira_search_query(&search_params(serde_json::json!({"filter_id": "10000"}))).unwrap(),
            SearchQuery::SavedFilter("10000".to_string())
        );
        assert_eq!(
            jira_search_query(&search_params(serde_json::json!({"project": "PROJ"}))).unwrap(),
            SearchQuery::Jql("project = \"PROJ\"".to_string())
        );
    }

    #[test]
    fn jira_search_query_rejects_a_filter_id_with_other_criteria() {
        for other in ["jql", "project", "assignee", "status"] {
            let mut json = serde_json::json!({"filter_id": "10000"});
            json[other] = serde_json::Value::String("x".to_string());
            let err = jira_search_query(&search_params(json)).unwrap_err();
            assert!(
                err.to_string().contains("cannot be combined"),
                "{other}: {err}"
            );
        }
    }

    #[test]
    fn jira_search_query_requires_some_criterion() {
        let err = jira_search_query(&search_params(serde_json::json!({}))).unwrap_err();
        assert!(err.to_string().contains("a saved `filter_id`"), "{err}");
    }

    #[tokio::test]
    async fn run_jira_search_query_runs_the_saved_filter_jql() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000", "name": "Bugs", "jql": "type = Bug ORDER BY key"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"jql": "type = Bug ORDER BY key"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"key": "PROJ-7", "fields": {"summary": "A bug"}}],
                "total": 1
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = run_jira_search_query(
            &client,
            SearchQuery::SavedFilter("10000".into()),
            20,
            &[],
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("PROJ-7"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_search_query_counts_the_saved_filter_jql() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000", "name": "Bugs", "jql": "type = Bug ORDER BY key"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .and(body_json(
                serde_json::json!({"jql": "type = Bug ORDER BY key"}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 12})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = run_jira_search_query(
            &client,
            SearchQuery::SavedFilter("10000".into()),
            20,
            &[],
            true,
        )
        .await
        .unwrap();
        assert_eq!(yaml, "count: 12\n");
    }

    // ── run_jira_create ────────────────────────────────────────────────────

    /// Builds `JiraCreateParams` for the explicit-fields (non-document) path.
    fn jira_create_params(
        project: Option<&str>,
        summary: Option<&str>,
        description: Option<&str>,
        issue_type: Option<&str>,
    ) -> JiraCreateParams {
        JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: project.map(String::from),
            summary: summary.map(String::from),
            description: description.map(String::from),
            issue_type: issue_type.map(String::from),
            custom_fields: None,
            dry_run: false,
        }
    }

    /// Builds `JiraCreateParams` for the document path with an optional project override.
    fn jira_create_doc_params(document: &str, project: Option<&str>) -> JiraCreateParams {
        JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: Some(document.to_string()),
            project: project.map(String::from),
            summary: None,
            description: None,
            issue_type: None,
            custom_fields: None,
            dry_run: false,
        }
    }

    async fn mount_create_ok(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_create_returns_new_key() {
        let server = MockServer::start().await;
        mount_create_ok(&server).await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_create(
            &client,
            &jira_create_params(
                Some("PROJ"),
                Some("A task"),
                Some("Body text"),
                Some("Task"),
            ),
        )
        .await
        .unwrap();
        assert!(yaml.contains("PROJ-100"));
    }

    #[tokio::test]
    async fn run_jira_create_reads_description_from_path() {
        // Issue #1093: the description may come from `description_path` on disk.
        let server = MockServer::start().await;
        mount_create_ok(&server).await;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("desc.md");
        std::fs::write(&path, "Body from disk").unwrap();

        let client = mock_client(&server.uri());
        let params = JiraCreateParams {
            format: None,
            document: None,
            document_path: None,
            project: Some("PROJ".to_string()),
            summary: Some("A task".to_string()),
            description: None,
            description_path: Some(path.to_str().unwrap().to_string()),
            issue_type: Some("Task".to_string()),
            custom_fields: None,
            dry_run: false,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-100"));
    }

    #[tokio::test]
    async fn run_jira_create_description_and_path_conflict_errors() {
        // Both inline and path supplied → error before any HTTP.
        let client = mock_client("http://127.0.0.1:1");
        let params = JiraCreateParams {
            format: None,
            document: None,
            document_path: None,
            project: Some("PROJ".to_string()),
            summary: Some("A task".to_string()),
            description: Some("inline".to_string()),
            description_path: Some("/tmp/whatever.md".to_string()),
            issue_type: Some("Task".to_string()),
            custom_fields: None,
            dry_run: false,
        };
        let err = run_jira_create(&client, &params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `description` or `description_path`, not both"));
    }

    #[tokio::test]
    async fn run_jira_create_document_and_document_path_conflict_errors() {
        // Both document sources supplied → error from the `document` resolution
        // before any HTTP (covers the document-side path branch).
        let client = mock_client("http://127.0.0.1:1");
        let params = JiraCreateParams {
            format: None,
            document: Some("---\ntype: jira\n---\n\nB\n".to_string()),
            document_path: Some("/tmp/whatever.md".to_string()),
            project: None,
            summary: None,
            description: None,
            description_path: None,
            issue_type: None,
            custom_fields: None,
            dry_run: false,
        };
        let err = run_jira_create(&client, &params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `document` or `document_path`, not both"));
    }

    #[tokio::test]
    async fn run_jira_create_without_description_omits_body() {
        let server = MockServer::start().await;
        mount_create_ok(&server).await;

        let client = mock_client(&server.uri());
        run_jira_create(
            &client,
            &jira_create_params(Some("PROJ"), Some("Terse"), None, Some("Task")),
        )
        .await
        .unwrap();
    }

    /// Issue #714: a body whose ADF would violate Confluence's content
    /// model is rejected locally before any HTTP call. Uses an unreachable
    /// URL to assert the validation `?` short-circuits before the wire.
    const BAD_ADF_JFM: &str = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";

    #[tokio::test]
    async fn run_jira_create_rejects_invalid_adf_nesting() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_create(
            &client,
            &jira_create_params(Some("PROJ"), Some("Title"), Some(BAD_ADF_JFM), Some("Task")),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn run_jira_create_propagates_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_create(
            &client,
            &jira_create_params(Some("PROJ"), Some("Title"), None, Some("Task")),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn run_jira_create_requires_project_without_document() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_create(
            &client,
            &jira_create_params(None, Some("Title"), None, Some("Task")),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("`project` is required"));
    }

    #[tokio::test]
    async fn run_jira_create_requires_summary_without_document() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_create(
            &client,
            &jira_create_params(Some("PROJ"), None, None, Some("Task")),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("`summary` is required"));
    }

    // ── run_jira_create: #1058 document (frontmatter) round-trip ─────────────

    #[tokio::test]
    async fn run_jira_create_from_document_derives_project_from_key() {
        let server = MockServer::start().await;
        mount_create_ok(&server).await;

        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-7\nsummary: Round-tripped\n---\n\nBody from document\n";
        let client = mock_client(&server.uri());
        let yaml = run_jira_create(&client, &jira_create_doc_params(doc, None))
            .await
            .unwrap();
        // No override, so the only warning is that the document's key is not
        // the new issue's. It is listed in the created issue's YAML (#340).
        let (created, warnings) = parse_with_warnings(&yaml);
        assert_eq!(created["key"].as_str(), Some("PROJ-100"), "{yaml}");
        assert_eq!(warnings.len(), 1, "{yaml}");
        assert!(
            warnings[0].starts_with("`key: PROJ-7` is not applied"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn run_jira_create_lists_several_warnings_in_one_yaml_document() {
        // Issue #340: one `warning:` line each made the YAML invalid.
        let doc = "---\ntype: jira\nproject: 'OLD: #1'\nkey: PROJ-7\nsummary: S\n\
                   status: 'Done: \"#2\" isn''t it'\n---\n\nB\n";
        let server = MockServer::start().await;
        mount_create_ok(&server).await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        let mut params = jira_create_doc_params(doc, Some("PROJ"));
        for dry_run in [true, false] {
            params.dry_run = dry_run;
            let yaml = run_jira_create(&client, &params).await.unwrap();
            let (result, warnings) = parse_with_warnings(&yaml);
            assert_eq!(warnings.len(), 3, "{yaml}");
            assert_eq!(
                warnings[0],
                "frontmatter `project` (\"OLD: #1\") was overridden by an explicit `project` \
                 argument (\"PROJ\")"
            );
            assert!(
                warnings[1].starts_with("`key: PROJ-7` is not applied"),
                "{yaml}"
            );
            assert!(
                warnings[2].contains("\"Done: \\\"#2\\\" isn't it\""),
                "{yaml}"
            );
            if dry_run {
                assert_eq!(result["method"].as_str(), Some("POST"), "{yaml}");
                assert_eq!(
                    result["body"]["fields"]["project"]["key"].as_str(),
                    Some("PROJ"),
                    "{yaml}"
                );
            } else {
                assert_eq!(result["key"].as_str(), Some("PROJ-100"), "{yaml}");
            }
        }
    }

    #[tokio::test]
    async fn run_jira_create_document_dry_run_applies_priority_and_reports_skips() {
        let doc =
            "---\ntype: jira\nproject: PROJ\nsummary: S\npriority: major\nstatus: Done\n---\n\nB\n";
        let server = MockServer::start().await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &["Major"]).await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        let mut params = jira_create_doc_params(doc, None);
        params.dry_run = true;

        let yaml = run_jira_create(&client, &params).await.unwrap();

        let (preview, warnings) = parse_with_warnings(&yaml);
        let read_only = "`status` is read-only here: the new issue starts in its workflow's \
                         first status; use `jira transition` (MCP: `jira_transition`) to move \
                         it to \"Done\"";
        assert_eq!(warnings, [read_only], "{yaml}");
        assert_eq!(
            preview["body"]["fields"]["priority"]["name"].as_str(),
            Some("Major"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn run_jira_create_rejects_an_unknown_frontmatter_key() {
        let doc = "---\ntype: jira\nproject: PROJ\nsummary: S\ndue_date: 2026-01-01\n---\n";
        let client = mock_client("http://127.0.0.1:1");

        let error = run_jira_create(&client, &jira_create_doc_params(doc, None))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("due_date"), "{error}");
    }

    #[tokio::test]
    async fn run_jira_create_from_document_with_labels() {
        let server = MockServer::start().await;
        // Labels add no createmeta round-trip (single POST); assert the labels
        // reach the wire via a partial-body match.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "fields": { "labels": ["backend"] } }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .mount(&server)
            .await;

        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: Labelled\nlabels:\n  - backend\n---\n\nBody\n";
        let client = mock_client(&server.uri());
        let yaml = run_jira_create(&client, &jira_create_doc_params(doc, None))
            .await
            .unwrap();
        assert!(yaml.contains("PROJ-100"));
    }

    #[tokio::test]
    async fn run_jira_create_from_document_custom_fields_use_createmeta() {
        // Full parity: a `custom_fields:` map drives a createmeta GET to
        // resolve the human field name to an ID, then the create POST carries
        // the resolved `customfield_*`.
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_10010": {
                    "name": "Story Points",
                    "schema": { "type": "number" }
                }
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "fields": { "customfield_10010": 5 } }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .mount(&server)
            .await;

        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: With CF\ncustom_fields:\n  Story Points: 5\n---\n\nBody\n";
        let client = mock_client(&server.uri());
        let yaml = run_jira_create(&client, &jira_create_doc_params(doc, None))
            .await
            .unwrap();
        assert!(yaml.contains("PROJ-100"));
    }

    #[tokio::test]
    async fn run_jira_create_document_param_override_warns_in_text() {
        let server = MockServer::start().await;
        mount_create_ok(&server).await;

        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: OLD\nsummary: T\n---\n\nBody\n";
        let client = mock_client(&server.uri());
        let yaml = run_jira_create(&client, &jira_create_doc_params(doc, Some("NEW")))
            .await
            .unwrap();
        let (created, warnings) = parse_with_warnings(&yaml);
        assert_eq!(
            warnings,
            [
                "frontmatter `project` (\"OLD\") was overridden by an explicit `project` argument \
              (\"NEW\")"
            ],
            "{yaml}"
        );
        assert_eq!(created["key"].as_str(), Some("PROJ-100"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_create_summary_param_overrides_a_summary_in_custom_fields() {
        // Issue #507: the parameter replaces the document's summary wherever
        // it is given, with a warning, in a dry run as in the create.
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string"}}
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "fields": { "summary": "Mine" } }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let doc = "---\ntype: jira\nproject: PROJ\nsummary: Theirs\ncustom_fields:\n  \
                   Summary: Also theirs\n---\n\nBody\n";
        let client = mock_client(&server.uri());
        let mut params = jira_create_doc_params(doc, None);
        params.summary = Some("Mine".to_string());
        for dry_run in [true, false] {
            params.dry_run = dry_run;
            let yaml = run_jira_create(&client, &params).await.unwrap();
            let (result, warnings) = parse_with_warnings(&yaml);
            assert_eq!(
                warnings,
                [
                    "frontmatter `summary` (\"Theirs\") was overridden by an explicit `summary` \
                     argument (\"Mine\")",
                    "the document's `Summary` was not applied: an explicitly supplied value \
                     overrides it"
                ],
                "{yaml}"
            );
            if dry_run {
                assert_eq!(
                    result["body"]["fields"]["summary"].as_str(),
                    Some("Mine"),
                    "{yaml}"
                );
            } else {
                assert_eq!(result["key"].as_str(), Some("PROJ-100"), "{yaml}");
            }
        }
    }

    #[tokio::test]
    async fn run_jira_create_document_without_project_or_key_errors() {
        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nsummary: No project\n---\n\nBody\n";
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_create(&client, &jira_create_doc_params(doc, None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Project key is required"));
    }

    #[tokio::test]
    async fn run_jira_create_document_and_description_errors() {
        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: T\n---\n\nBody\n";
        let client = mock_client("http://127.0.0.1:1");
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: Some(doc.to_string()),
            project: None,
            summary: None,
            description: Some("conflicting body".to_string()),
            issue_type: None,
            custom_fields: None,
            dry_run: false,
        };
        let err = run_jira_create(&client, &params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `document` or `description`"));
    }

    #[tokio::test]
    async fn run_jira_create_document_and_custom_fields_errors() {
        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: T\n---\n\nBody\n";
        let client = mock_client("http://127.0.0.1:1");
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("Story Points".to_string(), serde_json::json!(5));
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: Some(doc.to_string()),
            project: None,
            summary: None,
            description: None,
            issue_type: None,
            custom_fields: Some(fields),
            dry_run: false,
        };
        let err = run_jira_create(&client, &params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `document` or `custom_fields`"));
    }

    #[tokio::test]
    async fn run_jira_create_document_rejects_confluence_frontmatter() {
        let doc = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: P\nspace_key: ENG\n---\n\nBody\n";
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_create(&client, &jira_create_doc_params(doc, None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Confluence"));
    }

    #[tokio::test]
    async fn run_jira_create_document_sets_the_reporter_by_account_id() {
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string"}},
                "reporter": {"name": "Reporter", "schema": {"type": "user"}}
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "A task",
                    "description": adf_paragraph("Body"),
                    "reporter": {"accountId": "123456:00000000-0000-0000-0000-00000000000b"}
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let document = "---\ntype: jira\nproject: PROJ\nsummary: A task\nreporter: Bob\n\
            reporter_account_id: 123456:00000000-0000-0000-0000-00000000000b\n---\n\nBody\n";
        let yaml = run_jira_create(
            &mock_client(&server.uri()),
            &jira_create_doc_params(document, None),
        )
        .await
        .unwrap();
        assert!(yaml.contains("PROJ-100"), "{yaml}");
        assert!(!yaml.contains("warning"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_create_with_custom_fields_resolves_via_createmeta() {
        // Issue #1052: a custom field passed by human name is resolved to its
        // id via createmeta and shaped for the API ({"value": ...} for an
        // option field) before the create POST.
        let server = MockServer::start().await;

        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Epic",
            serde_json::json!({
                "customfield_10001": {
                    "name": "Planned / Unplanned Work",
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                    }
                }
            }),
        )
        .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Epic"},
                    "summary": "An epic",
                    "customfield_10001": {"value": "Unplanned"}
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert(
            "Planned / Unplanned Work".to_string(),
            serde_json::Value::String("Unplanned".to_string()),
        );
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("An epic".to_string()),
            description: None,
            issue_type: Some("Epic".to_string()),
            custom_fields: Some(fields),
            dry_run: false,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-100"));
    }

    #[tokio::test]
    async fn run_jira_create_sends_null_for_an_empty_select() {
        // Issue #414.
        for empty in [serde_json::Value::Null, serde_json::json!("")] {
            let server = MockServer::start().await;
            crate::test_support::mount_create_screen(
                &server,
                "PROJ",
                "Task",
                serde_json::json!({
                    "customfield_10001": {
                        "name": "Team",
                        "schema": {
                            "type": "option",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                        },
                        "allowedValues": [{"value": "Red"}]
                    }
                }),
            )
            .await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue"))
                .and(body_json(serde_json::json!({
                    "fields": {
                        "project": {"key": "PROJ"},
                        "issuetype": {"name": "Task"},
                        "summary": "A task",
                        "customfield_10001": null
                    }
                })))
                .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "key": "PROJ-100",
                    "self": "https://example.atlassian.net/rest/api/3/issue/100"
                })))
                .expect(1)
                .mount(&server)
                .await;

            let client = mock_client(&server.uri());
            let params = JiraCreateParams {
                format: None,
                description_path: None,
                document_path: None,
                document: None,
                project: Some("PROJ".to_string()),
                summary: Some("A task".to_string()),
                description: None,
                issue_type: Some("Task".to_string()),
                custom_fields: Some(edit_fields(&[("Team", empty.clone())])),
                dry_run: false,
            };
            run_jira_create(&client, &params)
                .await
                .unwrap_or_else(|e| panic!("{empty}: {e:#}"));
        }
    }

    #[tokio::test]
    async fn run_jira_create_sets_a_version_picker_by_name() {
        // Issue #404: the name is resolved on the create screen and the
        // version sent by ID.
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({"customfield_30": version_picker_meta()}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "A task",
                    "customfield_30": {"id": "10200"}
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("A task".to_string()),
            description: None,
            issue_type: Some("Task".to_string()),
            custom_fields: Some(std::collections::BTreeMap::from([(
                "Target version".to_string(),
                serde_json::json!("1.0"),
            )])),
            dry_run: false,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-100"));
    }

    #[tokio::test]
    async fn run_jira_create_from_a_sub_task_document_sends_its_parent() {
        // Issue #182: a document read from a sub-task names its parent. It
        // is read from the site it is created on (issue #291: from another,
        // its parent would be refused).
        let server = MockServer::start().await;
        let doc = format!(
            "---\ntype: jira\ninstance: {}\nkey: PROJ-51\nsummary: A sub-task\n\
             issue_type: Sub-task\nparent: PROJ-48\n---\n\nBody\n",
            server.uri()
        );
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Sub-task",
            serde_json::json!({
                "parent": {"name": "Parent", "schema": {"type": "issuelink", "system": "parent"}}
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"issuetype": {"name": "Sub-task"}, "parent": {"key": "PROJ-48"}}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        crate::test_support::mount_issue_place(&server, "PROJ-48", "Task").await;
        let client = mock_client(&server.uri());

        let mut params = jira_create_doc_params(&doc, None);
        params.dry_run = true;
        let preview = run_jira_create(&client, &params).await.unwrap();
        assert!(preview.contains("key: PROJ-48"), "{preview}");

        params.dry_run = false;
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-100"), "{yaml}");
    }

    // ── a document from another site, a numeric summary (#291) ────────

    #[tokio::test]
    async fn run_jira_create_refuses_a_parent_from_another_site_before_any_request() {
        let doc = "---\ntype: jira\ninstance: https://other.example.net\nproject: PROJ\n\
                   summary: Moved\nparent: PROJ-48\n---\n\nBody\n";
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        for dry_run in [false, true] {
            let mut params = jira_create_doc_params(doc, None);
            params.dry_run = dry_run;
            let err = run_jira_create(&client, &params)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(
                    "Refusing to create the issue under parent PROJ-48: the document's \
                     `instance` is https://other.example.net, but the issue is being created on \
                     http://"
                ),
                "dry_run={dry_run}: {err}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_create_from_another_site_without_a_parent_warns() {
        let doc = "---\ntype: jira\ninstance: https://other.example.net\nproject: PROJ\n\
                   summary: Moved\n---\n\nBody\n";
        let server = MockServer::start().await;
        mount_create_ok(&server).await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        for dry_run in [true, false] {
            let mut params = jira_create_doc_params(doc, None);
            params.dry_run = dry_run;
            let (result, warnings) =
                crate::atlassian::warnings::collect(run_jira_create(&client, &params)).await;
            let text = result.unwrap();
            assert!(
                text.contains(if dry_run {
                    "/rest/api/3/issue"
                } else {
                    "PROJ-100"
                }),
                "{text}"
            );
            assert_eq!(warnings.len(), 1, "dry_run={dry_run}: {warnings:?}");
            assert!(
                warnings[0].starts_with(
                    "the document's `instance` is https://other.example.net, but it is being \
                     created on http://"
                ),
                "{warnings:?}"
            );
        }
    }

    #[tokio::test]
    async fn run_jira_create_from_the_same_site_does_not_warn() {
        // The site named with another scheme, letter case and a trailing
        // slash is the same site.
        let server = MockServer::start().await;
        mount_create_ok(&server).await;
        let client = mock_client(&server.uri());
        let instance = server.uri().replace("http://", "HTTPS://") + "/";
        let doc = format!(
            "---\ntype: jira\ninstance: {instance}\nproject: PROJ\nsummary: Same\n---\n\nBody\n"
        );
        let (result, warnings) = crate::atlassian::warnings::collect(run_jira_create(
            &client,
            &jira_create_doc_params(&doc, None),
        ))
        .await;
        assert!(result.unwrap().contains("PROJ-100"));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn run_jira_create_sends_numeric_text_fields_as_written() {
        // Issue #291: `summary: 0x10` failed with "invalid type: integer `16`",
        // and issue #299: so did the labels and the issue type.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(serde_json::json!({
                "fields": {
                    "summary": "0x10",
                    "issuetype": {"name": "10001"},
                    "labels": ["2024", "0x10"]
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        // For the dry run: a type the project names with digits.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issueTypes": [{"id": "1", "name": "10001"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 0, "fields": []
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let doc = "---\ntype: jira\nproject: PROJ\nsummary: 0x10\nissue_type: 10001\n\
                   labels: [2024, 0x10]\n---\n\nBody\n";
        let mut params = jira_create_doc_params(doc, None);
        params.dry_run = true;
        let preview = run_jira_create(&client, &params).await.unwrap();
        assert!(preview.contains("0x10"), "{preview}");
        assert!(preview.contains("10001"), "{preview}");
        params.dry_run = false;
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-100"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_create_rejects_description_and_a_description_custom_field() {
        // Issue #200: the field used to replace `description` silently.
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let params = |name: &str, dry_run: bool| JiraCreateParams {
            custom_fields: Some(std::collections::BTreeMap::from([(
                name.to_string(),
                serde_json::json!("From the field"),
            )])),
            dry_run,
            ..jira_create_params(Some("PROJ"), Some("S"), Some("The body"), None)
        };
        for name in ["Description", "description"] {
            for dry_run in [false, true] {
                let err = run_jira_create(&client, &params(name, dry_run))
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("supply the description once"),
                    "{name}, dry_run={dry_run}: {err}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());

        // A localized name is caught once the create screen resolves it.
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "description": {
                    "name": "Beschreibung",
                    "schema": {"type": "string", "system": "description"}
                }
            }),
        )
        .await;
        for dry_run in [false, true] {
            let err = run_jira_create(&client, &params("Beschreibung", dry_run))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("supply the description once"),
                "{err}"
            );
        }
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));

        // The field alone is the description.
        mount_create_ok(&server).await;
        let alone = JiraCreateParams {
            description: None,
            ..params("Beschreibung", false)
        };
        run_jira_create(&client, &alone).await.unwrap();
    }

    #[tokio::test]
    async fn run_jira_create_rejects_summary_and_a_summary_custom_field() {
        // Issue #219: the field used to replace `summary` silently.
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let params = |name: &str, dry_run: bool| JiraCreateParams {
            custom_fields: Some(std::collections::BTreeMap::from([(
                name.to_string(),
                serde_json::json!("From the field"),
            )])),
            dry_run,
            ..jira_create_params(Some("PROJ"), Some("Base"), None, None)
        };
        for name in ["Summary", "summary"] {
            for dry_run in [false, true] {
                let err = run_jira_create(&client, &params(name, dry_run))
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("supply the summary once"),
                    "{name}, dry_run={dry_run}: {err}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());

        // A localized name is caught once the create screen resolves it.
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {
                    "name": "Zusammenfassung",
                    "schema": {"type": "string", "system": "summary"}
                },
                "customfield_1": {"name": "Team", "schema": {"type": "string"}}
            }),
        )
        .await;
        for dry_run in [false, true] {
            let err = run_jira_create(&client, &params("Zusammenfassung", dry_run))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("supply the summary once"), "{err}");
        }
        // Without `summary`, a field that is not the summary is not enough.
        let err = run_jira_create(
            &client,
            &JiraCreateParams {
                summary: None,
                ..params("Team", false)
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("`summary` is required"), "{err}");
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn run_jira_create_takes_the_summary_from_a_custom_field_alone() {
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string", "system": "summary"}}
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "From the field"
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = |dry_run: bool| JiraCreateParams {
            custom_fields: Some(std::collections::BTreeMap::from([(
                "Summary".to_string(),
                serde_json::json!("From the field"),
            )])),
            dry_run,
            ..jira_create_params(Some("PROJ"), None, None, None)
        };

        let yaml = run_jira_create(&client, &params(true)).await.unwrap();
        let preview: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(
            preview["body"]["fields"],
            serde_json::json!({
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Task"},
                "summary": "From the field"
            })
        );

        let yaml = run_jira_create(&client, &params(false)).await.unwrap();
        assert!(yaml.contains("PROJ-100"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_create_rejects_an_empty_summary_custom_field() {
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string", "system": "summary"}}
            }),
        )
        .await;
        let client = mock_client(&server.uri());
        for empty in [serde_json::json!(""), serde_json::Value::Null] {
            let params = JiraCreateParams {
                custom_fields: Some(std::collections::BTreeMap::from([(
                    "Summary".to_string(),
                    empty,
                )])),
                ..jira_create_params(Some("PROJ"), None, None, None)
            };
            let err = run_jira_create(&client, &params).await.unwrap_err();
            assert!(err.to_string().contains("is empty"), "{err}");
        }
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn run_jira_create_parent_issuelink_wraps_key() {
        // Issue #1157: an issuelink-type field (Parent) is accepted in
        // `custom_fields` and shaped as `{"key": ...}` in the create POST.
        let server = MockServer::start().await;

        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Story",
            serde_json::json!({
                "parent": {
                    "name": "Parent",
                    "schema": {"type": "issuelink", "system": "parent"}
                }
            }),
        )
        .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Story"},
                    "summary": "Child story",
                    "parent": {"key": "PROJ-1"}
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "101",
                "key": "PROJ-101",
                "self": "https://example.atlassian.net/rest/api/3/issue/101"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert(
            "Parent".to_string(),
            serde_json::Value::String("PROJ-1".to_string()),
        );
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("Child story".to_string()),
            description: None,
            issue_type: Some("Story".to_string()),
            custom_fields: Some(fields),
            dry_run: false,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-101"));
    }

    #[tokio::test]
    async fn run_jira_create_without_custom_fields_skips_createmeta() {
        // The fast path must not hit createmeta when no custom fields are
        // requested — only the create POST. An empty map behaves like None.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        // No createmeta mock is mounted, so any GET to it surfaces a
        // wiremock unmatched-request panic and fails the test.

        let client = mock_client(&server.uri());
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("Terse".to_string()),
            description: None,
            issue_type: Some("Task".to_string()),
            custom_fields: Some(std::collections::BTreeMap::new()),
            dry_run: false,
        };
        run_jira_create(&client, &params).await.unwrap();
    }

    // ── run_jira_write ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn jira_tools_refuse_a_mark_jira_refuses_before_any_request() {
        // Issue rust-works/jiraiya#529. Nothing is mounted: a request would
        // fail with another error.
        const WIDE: &str = "***\n{breakout=wide}\n";
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let write = |content, fields, dry_run| {
            let client = &client;
            async move {
                run_jira_write(
                    client,
                    &mock_cache(),
                    "PROJ-1",
                    content,
                    ReadFormat::Jfm,
                    None,
                    None,
                    fields,
                    dry_run,
                    false,
                )
                .await
                .unwrap_err()
            }
        };
        let raw = std::collections::BTreeMap::from([(
            "description".to_string(),
            serde_json::json!({"version": 1, "type": "doc", "content": [
                {"type": "rule", "marks": [{"type": "breakout", "attrs": {"mode": "wide"}}]}
            ]}),
        )]);
        let create = jira_create_params(Some("PROJ"), Some("S"), Some(WIDE), None);
        let errors = [
            write(Some(WIDE), None, false).await,
            write(Some(WIDE), None, true).await,
            write(None, Some(&raw), true).await,
            write(None, Some(&raw), false).await,
            run_jira_create(&client, &create).await.unwrap_err(),
            run_jira_comment(
                &client,
                "PROJ-1",
                "add",
                Some(WIDE),
                0,
                None,
                CommentMode::default(),
            )
            .await
            .unwrap_err(),
            run_jira_comment_edit(&client, "PROJ-1", "1", WIDE, None, false)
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
    async fn run_jira_bulk_create_creates_nothing_with_a_mark_jira_refuses() {
        let server = MockServer::start().await;
        let issues: Vec<BulkIssueSpec> = serde_json::from_value(serde_json::json!([
            {"project": "PROJ", "summary": "A"},
            {"project": "PROJ", "summary": "B", "description": "***\n{breakout=wide}"}
        ]))
        .unwrap();
        let err = run_jira_bulk_create(&mock_client(&server.uri()), &issues, &[], false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("`breakout` on a `rule`"),
            "{err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_write_jfm_from_markdown_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some("New body\n"),
            ReadFormat::Jfm,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    }

    /// Mounts the issue a document write is compared against, and its
    /// editmeta.
    async fn mount_write_target(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "T",
                    "status": {"name": "To Do"},
                    "labels": ["old"],
                    "customfield_1": 3.0
                },
                "names": {"customfield_1": "Points"}
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_1": {"name": "Points", "schema": {"type": "number"}},
                    "customfield_2": {"name": "Notes", "schema": {
                        "type": "string",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                    }}
                }
            })))
            .mount(server)
            .await;
    }

    fn adf_paragraph(text: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
        })
    }

    const EDITED_DOCUMENT: &str = "---\ntype: jira\ninstance: ''\n\
        key: PROJ-1\nsummary: New\nstatus: Done\nlabels:\n- new\ncustom_fields:\n  Points: 5\n---\n\n\
        Body\n\n---\n<!-- field: Notes (customfield_2) -->\n\nA note\n";

    async fn write_content(server: &MockServer, content: &str, dry_run: bool) -> Result<String> {
        run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            Some(content),
            ReadFormat::Jfm,
            None,
            None,
            None,
            dry_run,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn run_jira_write_refuses_to_revert_a_change_unless_told_to() {
        // Issue rust-works/jiraiya#1008: the digest is of another summary than
        // the issue now holds.
        let server = MockServer::start().await;
        mount_write_target(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let site = server.uri();
        let document = format!(
            "---\ntype: jira\ninstance: '{site}'\nkey: PROJ-1\nsummary: Mine\ndigest:\n\
             - issue={site}/browse/PROJ-1\n- summary=sha256:0000000000000000\n---\n\nBody\n"
        );
        let write = |dry_run, overwrite| {
            let (client, document) = (&client, &document);
            async move {
                run_jira_write(
                    client,
                    &mock_cache(),
                    "PROJ-1",
                    Some(document),
                    ReadFormat::Jfm,
                    None,
                    None,
                    None,
                    dry_run,
                    overwrite,
                )
                .await
            }
        };
        for dry_run in [true, false] {
            let message = format!("{:#}", write(dry_run, false).await.unwrap_err());
            assert!(
                message.contains("has changed since it was read"),
                "{message}"
            );
            assert!(message.contains("overwrite_changed_fields"), "{message}");
        }
        let report = write(false, true).await.unwrap();
        assert!(report.contains("writing over what changed"), "{report}");
    }

    #[tokio::test]
    async fn run_jira_write_unchanged_frontmatter_sends_description_only() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"description": adf_paragraph("Body")}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let content = "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\nBody\n";
        let report = write_content(&server, content, false).await.unwrap();
        assert!(report.starts_with("Updated PROJ-1.\n"), "{report}");
    }

    /// A document for PROJ-1 that gives it a reporter by account ID.
    const REPORTER_DOCUMENT: &str = "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n\
        reporter: Bob\nreporter_account_id: 123456:00000000-0000-0000-0000-00000000000b\n---\n\n\
        Body\n";

    /// Gives PROJ-1's edit screen the Reporter field, as a user with the
    /// Modify Reporter permission sees it.
    async fn mount_reporter_on_edit_screen(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"reporter": {"name": "Reporter", "schema": {"type": "user"}}}
            })))
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_write_sets_the_reporter_from_reporter_account_id() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;
        mount_reporter_on_edit_screen(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "description": adf_paragraph("Body"),
                    "reporter": {"accountId": "123456:00000000-0000-0000-0000-00000000000b"}
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let preview = write_content(&server, REPORTER_DOCUMENT, true)
            .await
            .unwrap();
        assert!(
            preview.contains(
                r#"reporter_account_id: (none) -> "123456:00000000-0000-0000-0000-00000000000b""#
            ),
            "{preview}"
        );
        let report = write_content(&server, REPORTER_DOCUMENT, false)
            .await
            .unwrap();
        assert!(report.starts_with("Updated PROJ-1.\n"), "{report}");
    }

    #[tokio::test]
    async fn run_jira_write_names_the_permission_when_the_reporter_is_refused() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;

        // The edit screen does not offer the field: refused before the PUT,
        // in a dry run too.
        for dry_run in [true, false] {
            let err = write_content(&server, REPORTER_DOCUMENT, dry_run)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("needs the Modify Reporter project permission"),
                "{err:#}"
            );
        }

        // It does, and Jira still refuses.
        mount_reporter_on_edit_screen(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"reporter": "Field 'reporter' cannot be set. It is not on the \
                                        appropriate screen, or unknown."}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = write_content(&server, REPORTER_DOCUMENT, false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("needs the Modify Reporter project permission"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn run_jira_write_applies_frontmatter_fields_and_sections() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "summary": "New",
                    "labels": ["new"],
                    "customfield_1": 5,
                    "customfield_2": adf_paragraph("A note"),
                    "description": adf_paragraph("Body")
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let report = write_content(&server, EDITED_DOCUMENT, false)
            .await
            .unwrap();
        assert!(report.contains("changes:"), "{report}");
        assert!(report.contains("warnings:"), "{report}");
        assert!(
            report.contains(
                "`status` is read-only here and stays \"To Do\"; use `jira transition` (MCP: \
                 `jira_transition`) to move the issue to \"Done\""
            ),
            "{report}"
        );
    }

    #[tokio::test]
    async fn run_jira_write_reads_a_resaved_document_as_a_document() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "summary": "New",
                    "labels": ["new"],
                    "customfield_1": 5,
                    "customfield_2": adf_paragraph("A note"),
                    "description": adf_paragraph("Body")
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;

        for content in [
            format!("\u{feff}{EDITED_DOCUMENT}"),
            format!("\n{EDITED_DOCUMENT}"),
            EDITED_DOCUMENT.replace('\n', "\r\n"),
        ] {
            write_content(&server, &content, false).await.unwrap();
        }
    }

    #[tokio::test]
    async fn comment_and_create_bodies_drop_a_documents_frontmatter() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        for (verb, route) in [
            ("POST", "/rest/api/3/issue/PROJ-1/comment"),
            ("PUT", "/rest/api/3/issue/PROJ-1/comment/1"),
            ("POST", "/rest/api/3/issue"),
        ] {
            Mock::given(method(verb))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(201).set_body_json(
                        serde_json::json!({"id": "1", "key": "PROJ-2", "self": "u"}),
                    ),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let document = "---\ntype: jira\nkey: PROJ-1\n---\n\nBody\n";
        let client = mock_client(&server.uri());
        run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some(document),
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap();
        run_jira_comment_edit(&client, "PROJ-1", "1", document, None, false)
            .await
            .unwrap();
        let report = run_jira_bulk_create(
            &client,
            &[BulkIssueSpec {
                alias: None,
                project: "PROJ".to_string(),
                summary: "S".to_string(),
                issue_type: None,
                description: Some(document.to_string()),
            }],
            &[],
            true,
        )
        .await
        .unwrap();
        assert!(report.contains("issues_created: 1"), "{report}");

        let requests = server.received_requests().await.unwrap();
        let sent: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .collect();
        assert_eq!(sent.len(), 3);
        for request in sent {
            let sent: serde_json::Value = request.body_json().unwrap();
            let adf = sent.get("body").unwrap_or(&sent["fields"]["description"]);
            assert_eq!(*adf, adf_paragraph("Body"), "{sent}");
        }
    }

    #[tokio::test]
    async fn run_jira_write_dry_run_shows_field_changes() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;

        let preview = write_content(&server, EDITED_DOCUMENT, true).await.unwrap();
        let yaml: serde_norway::Value = serde_norway::from_str(&preview).unwrap();
        assert_eq!(yaml["body"]["fields"]["summary"].as_str(), Some("New"));
        assert!(preview.contains(r"Points: 3.0 -> 5"), "{preview}");
        assert!(yaml["warnings"].as_sequence().is_some(), "{preview}");
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET));
    }

    #[tokio::test]
    async fn run_jira_write_rejects_a_document_for_another_issue() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;

        let content = "---\ntype: jira\ninstance: ''\nkey: PROJ-2\nsummary: T\n---\n\nBody\n";
        for dry_run in [false, true] {
            let err = write_content(&server, content, dry_run).await.unwrap_err();
            assert!(err.to_string().contains("PROJ-2"), "{err}");
        }
    }

    #[tokio::test]
    async fn run_jira_write_typed_parameters_override_the_document() {
        let server = MockServer::start().await;
        mount_write_target(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"labels": ["param"], "assignee": {"accountId": "000000000000000000000abc"}}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let extras = std::collections::BTreeMap::from([(
            "labels".to_string(),
            serde_json::json!(["param"]),
        )]);
        let content = "---\ntype: jira\ninstance: ''\nsummary: T\nassignee: Someone\nlabels:\n- doc\n---\n\nBody\n";
        let report = run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            Some(content),
            ReadFormat::Jfm,
            Some("000000000000000000000abc"),
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(report.contains("`labels` was not applied"), "{report}");
        assert!(report.contains("`assignee` was not applied"), "{report}");
    }

    #[tokio::test]
    async fn run_jira_write_adf_parses_raw_json() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some(r#"{"version":1,"type":"doc","content":[]}"#),
            ReadFormat::Adf,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_adf_rejects_invalid_json() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some("not json"),
            ReadFormat::Adf,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Failed to parse ADF JSON"));
    }

    #[tokio::test]
    async fn run_jira_write_rejects_invalid_adf_nesting() {
        // Issue #714: validation runs before the network call.
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some(BAD_ADF_JFM),
            ReadFormat::Jfm,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn run_jira_write_propagates_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_string("Bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some("Body"),
            ReadFormat::Jfm,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn run_jira_write_enriches_adf_required_error() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "errorMessages": [],
            "errors": {
                "customfield_10088": "Operation value must be an Atlassian Document (see the Atlassian Document Format)"
            }
        });
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_json(body))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String("plain string, not ADF".to_string()),
        );

        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("Field `customfield_10088`"), "got: {msg}");
        assert!(
            msg.contains("rich-text content in ADF format"),
            "got: {msg}"
        );
        assert!(msg.contains("To fix:"), "got: {msg}");
        assert!(msg.contains("JFM markdown"), "got: {msg}");
        assert!(msg.contains("jiraiya://specs/jfm"), "got: {msg}");
        assert!(
            msg.contains("Operation value must be an Atlassian Document"),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn run_jira_write_falls_back_for_non_adf_400() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": ["Something else"],
                "errors": {"summary": "Summary is required."}
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some("Body"),
            ReadFormat::Jfm,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("400"), "got: {msg}");
        assert!(
            !msg.contains("rich-text content in ADF format"),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn run_jira_write_refuses_a_user_that_is_not_an_account_id_before_any_request() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        // A string field would otherwise read the edit screen first.
        let fields = std::collections::BTreeMap::from([(
            "customfield_10".to_string(),
            serde_json::json!("text"),
        )]);
        for (assignee, reporter, field) in [
            (Some("Alice Smith"), None, "assignee"),
            (None, Some("R2-D2"), "reporter"),
        ] {
            let err = run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                None,
                ReadFormat::Jfm,
                assignee,
                reporter,
                Some(&fields),
                false,
                false,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.starts_with(&format!("`{field}` ")), "{err}");
            assert!(err.contains("is not an account ID: "), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_write_with_assignee_emits_account_id_payload() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "description": {"version": 1, "type": "doc", "content": []},
                    "assignee": {"accountId": "000000000000000000abc123"}
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some(""),
            ReadFormat::Jfm,
            Some("000000000000000000abc123"),
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_with_assignee_dash_one_means_auto() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"assignee": {"accountId": "-1"}}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            Some("-1"),
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_with_empty_assignee_clears() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"assignee": null}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            Some(""),
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_with_reporter_emits_account_id_payload() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"reporter": {"accountId": "000000000000000000ae0123"}}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            Some("000000000000000000ae0123"),
            None,
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_extra_fields_merge_into_payload() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "priority": {"name": "High"},
                    "labels": ["a", "b"]
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("priority".to_string(), serde_json::json!({"name": "High"}));
        extra.insert("labels".to_string(), serde_json::json!(["a", "b"]));
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extra),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_assignee_collision_with_fields_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let mut extra = std::collections::BTreeMap::new();
        extra.insert(
            "assignee".to_string(),
            serde_json::json!({"accountId": "x"}),
        );
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            Some("0123456789abcdef01234567"),
            None,
            Some(&extra),
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("collides"));
    }

    #[tokio::test]
    async fn run_jira_write_reporter_collision_with_fields_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let mut extra = std::collections::BTreeMap::new();
        extra.insert(
            "reporter".to_string(),
            serde_json::json!({"accountId": "x"}),
        );
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            Some("0123456789abcdef01234567"),
            Some(&extra),
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("collides"));
    }

    /// Runs `jira_write` with `content` and a `description` in `fields`.
    async fn write_description_twice(
        server: &MockServer,
        content: &str,
        format: ReadFormat,
        dry_run: bool,
    ) -> anyhow::Error {
        let extra = std::collections::BTreeMap::from([(
            "description".to_string(),
            serde_json::json!("# from fields"),
        )]);
        run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            Some(content),
            format,
            None,
            None,
            Some(&extra),
            dry_run,
            false,
        )
        .await
        .unwrap_err()
    }

    #[tokio::test]
    async fn run_jira_write_rejects_description_in_content_and_fields() {
        // Issue #187: `fields.description` used to replace `content` silently.
        let server = MockServer::start().await;
        let adf = serde_json::to_string(&adf_paragraph("from content")).unwrap();
        for (content, is_adf) in [
            ("from content\n", false),
            (EDITED_DOCUMENT, false),
            (adf.as_str(), true),
        ] {
            for dry_run in [false, true] {
                let format = if is_adf {
                    ReadFormat::Adf
                } else {
                    ReadFormat::Jfm
                };
                let err = write_description_twice(&server, content, format, dry_run).await;
                assert!(
                    err.to_string()
                        .contains("supply the description once, in `content` or"),
                    "{err}"
                );
            }
        }
        // Rejected before the issue, its edit screen or the write is reached.
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_write_sets_description_from_fields_alone() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "description": {"name": "Description", "schema": {
                        "type": "string", "system": "description"
                    }}
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"description": adf_paragraph("from fields")}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let extra = std::collections::BTreeMap::from([(
            "description".to_string(),
            serde_json::json!("from fields"),
        )]);
        run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extra),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_no_changes_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no changes supplied"));
    }

    // ── run_jira_write: JFM→ADF for rich-text fields (issue #866) ─────────

    fn editmeta_textarea_body() -> serde_json::Value {
        serde_json::json!({
            "fields": {
                "customfield_10088": {
                    "name": "Acceptance Criteria",
                    "schema": {
                        "type": "string",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                    }
                },
                "customfield_10010": {
                    "name": "Plain String",
                    "schema": {"type": "string"}
                }
            }
        })
    }

    async fn mount_editmeta_textarea(server: &MockServer, key: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}/editmeta")))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta_textarea_body()))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_write_textarea_string_converts_to_adf() {
        let server = MockServer::start().await;
        mount_editmeta_textarea(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "customfield_10088": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "bulletList",
                            "content": [
                                {"type": "listItem", "content": [{
                                    "type": "paragraph",
                                    "content": [{"type": "text", "text": "one"}]
                                }]},
                                {"type": "listItem", "content": [{
                                    "type": "paragraph",
                                    "content": [{"type": "text", "text": "two"}]
                                }]}
                            ]
                        }]
                    }
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String("- one\n- two".to_string()),
        );
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_textarea_object_passes_through() {
        // Object value should not trigger editmeta lookup at all — the
        // prefilter only fires when at least one value is a string. We
        // intentionally do NOT mock editmeta; if the code regresses and
        // calls it, wiremock will surface an unmatched-request panic.
        let raw_adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "hi"}]}]
        });
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_10088": raw_adf.clone()}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert("customfield_10088".to_string(), raw_adf);
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_textarea_empty_string_clears_field() {
        let server = MockServer::start().await;
        mount_editmeta_textarea(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_10088": null}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String(String::new()),
        );
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_non_textarea_string_passes_through() {
        // String value targeting a non-textarea field: editmeta is consulted
        // (lazy prefilter sees a string), confirms it's not rich-text, and
        // the original payload is sent as-is.
        let server = MockServer::start().await;
        mount_editmeta_textarea(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_10010": "plain text"}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_10010".to_string(),
            serde_json::Value::String("plain text".to_string()),
        );
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_editmeta_fetch_failure_passes_through() {
        // editmeta returns 500 — code must fall back to passthrough and let
        // the API surface its own error from the PUT. The PUT mock here
        // succeeds (204), proving that the original string body reached the
        // wire even though editmeta was unavailable.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(500).set_body_string("editmeta down"))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_10088": "- one"}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String("- one".to_string()),
        );
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_write_textarea_invalid_adf_nesting_errors() {
        // Invalid ADF nesting (panel→expand) for a textarea field must
        // short-circuit before the PUT. No PUT mock is registered.
        let server = MockServer::start().await;
        mount_editmeta_textarea(&server, "PROJ-1").await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String(BAD_ADF_JFM.to_string()),
        );
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Acceptance Criteria"), "got: {msg}");
        assert!(msg.contains("ADF nesting validation"), "got: {msg}");
        assert!(
            msg.contains("`expand` cannot be a child of `panel`"),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn run_jira_write_unknown_field_id_passes_through() {
        // Field id missing from editmeta — pass the value through unchanged,
        // let the API tell the caller. Editmeta returns a non-matching
        // schema; PUT receives the raw string.
        let server = MockServer::start().await;
        mount_editmeta_textarea(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_99999": "some text"}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "customfield_99999".to_string(),
            serde_json::Value::String("some text".to_string()),
        );
        run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            false,
            false,
        )
        .await
        .unwrap();
    }

    // ── run_jira_edit ──────────────────────────────────────────────────────

    /// Editmeta covering the field shapes `jira_edit` dispatches on: labels,
    /// a number custom field, a select with allowed values, a rich-text
    /// textarea, and an issue-link parent.
    fn editmeta_edit_body() -> serde_json::Value {
        serde_json::json!({
            "fields": {
                "labels": {
                    "name": "Labels",
                    "schema": {"type": "array", "items": "string", "system": "labels"}
                },
                "customfield_10016": {
                    "name": "Story Points",
                    "schema": {
                        "type": "number",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:float"
                    }
                },
                "customfield_10001": {
                    "name": "Severity",
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                    },
                    "allowedValues": [{"value": "Low"}, {"value": "High"}]
                },
                "customfield_10088": {
                    "name": "Acceptance Criteria",
                    "schema": {
                        "type": "string",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                    }
                },
                "parent": {
                    "name": "Parent",
                    "schema": {"type": "issuelink", "system": "parent"}
                }
            }
        })
    }

    async fn mount_editmeta_edit(server: &MockServer, key: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}/editmeta")))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta_edit_body()))
            .mount(server)
            .await;
    }

    fn edit_fields(
        entries: &[(&str, serde_json::Value)],
    ) -> std::collections::BTreeMap<String, serde_json::Value> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    #[tokio::test]
    async fn run_jira_edit_labels_sent_as_plain_strings() {
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"labels": ["lock-state-v2", "phase-1"]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Labels", serde_json::json!(["lock-state-v2", "phase-1"]))]);
        let out = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();
        assert!(out.contains("status: ok"), "got: {out}");
        assert!(out.contains("key: PROJ-1"), "got: {out}");
        assert!(out.contains("- labels"), "got: {out}");
    }

    #[tokio::test]
    async fn run_jira_edit_resolves_display_names_to_ids() {
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "customfield_10016": 8,
                    "customfield_10001": {"value": "High"}
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[
            ("Story Points", serde_json::json!(8)),
            ("Severity", serde_json::json!("High")),
        ]);
        let out = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();
        assert!(out.contains("- customfield_10016"), "got: {out}");
    }

    /// A version picker as an edit or create screen gives it (issue #404).
    fn version_picker_meta() -> serde_json::Value {
        serde_json::json!({
            "name": "Target version",
            "schema": {
                "type": "version",
                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:version"
            },
            "allowedValues": [
                {"id": "10200", "name": "1.0"},
                {"id": "10201", "name": "2.0"}
            ]
        })
    }

    #[tokio::test]
    async fn run_jira_edit_sets_a_version_picker_by_name_or_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"customfield_30": version_picker_meta()}
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        for (value, id) in [
            (serde_json::json!("2.0"), "10201"),
            (serde_json::json!(10200), "10200"),
            (serde_json::json!({"id": "10201", "name": "2.0"}), "10201"),
        ] {
            let put = Mock::given(method("PUT"))
                .and(path("/rest/api/3/issue/PROJ-1"))
                .and(body_json(serde_json::json!({
                    "fields": {"customfield_30": {"id": id}}
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            let fields = edit_fields(&[("Target version", value)]);
            run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
                .await
                .unwrap();
            drop(put);
        }

        // A name the screen does not list is refused before the update.
        let fields = edit_fields(&[("Target version", serde_json::json!("3.0"))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"3.0\" is not one of its options"),
            "{err:#}"
        );
    }

    // ── lists of components and versions (issue #525) ─────────

    #[tokio::test]
    async fn a_read_with_components_and_versions_creates_and_writes_back() {
        let server = MockServer::start().await;
        crate::test_support::mount_issue_with_named_lists(&server).await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::named_lists_screen(),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {
                    "components": [{"id": "20"}, {"id": "21"}],
                    "fixVersions": [{"id": "11"}],
                    "versions": [{"id": "10"}]
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"fixVersions": [{"id": "11"}, {"id": "12"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let read = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::All,
        )
        .await
        .unwrap();
        assert!(read.contains("  - Backend\n"), "{read}");

        let created = run_jira_create(&client, &jira_create_doc_params(&read, None))
            .await
            .unwrap();
        assert!(created.contains("PROJ-100"), "{created}");

        // Written back unchanged, nothing is sent and the edit screen is not
        // read. A version added is then sent by ID, with the one held.
        let edited = read.replace("  - '1.0'\n", "  - '1.0'\n  - '2.0'\n");
        assert_ne!(edited, read);
        for content in [&read, &edited] {
            run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                Some(content),
                ReadFormat::Jfm,
                None,
                None,
                None,
                false,
                false,
            )
            .await
            .unwrap();
        }
    }

    // ── numbers given for names (issue #575) ──────────────────

    /// Mounts the number-like names as `PROJ-1`'s read, edit screen,
    /// transition screen, and the create screen of `PROJ` Task.
    async fn mount_number_like_screens(server: &MockServer) {
        let screen = crate::test_support::number_like_names_screen();
        mount_expanded_transitions(server, screen.clone()).await;
        crate::test_support::mount_issue_with_number_like_names(server).await;
        crate::test_support::mount_create_screen(server, "PROJ", "Task", screen.clone()).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "fields": screen })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_write_tools_refuse_a_json_or_yaml_decimal_before_writing() {
        let server = MockServer::start().await;
        mount_number_like_screens(&server).await;
        for verb in ["POST", "PUT"] {
            Mock::given(method(verb))
                .respond_with(ResponseTemplate::new(204))
                .expect(0)
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let assert_refused = |result: Result<String>, name: &str| {
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.contains(&format!(
                    "the number 2.1 for field '{name}' must be written in quotes"
                )),
                "{err}"
            );
        };

        for (name, value) in [
            ("Fix versions", serde_json::json!([2.10])),
            ("Components", serde_json::json!([{"name": 2.10}])),
            ("Target version", serde_json::json!(2.10)),
            ("Flags", serde_json::json!([2.10])),
            ("Code", serde_json::json!(2.10)),
            ("Tags", serde_json::json!([2.10])),
        ] {
            let fields = edit_fields(&[(name, value)]);
            for dry_run in [true, false] {
                assert_refused(
                    run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, dry_run).await,
                    name,
                );
            }
            let create = JiraCreateParams {
                document: None,
                project: Some("PROJ".to_string()),
                summary: Some("T".to_string()),
                custom_fields: Some(fields.clone()),
                ..jira_create_doc_params("", None)
            };
            assert_refused(run_jira_create(&client, &create).await, name);
            assert_refused(
                run_jira_transition(
                    &client,
                    "PROJ-1",
                    Some("Resolve"),
                    None,
                    None,
                    None,
                    Some(&fields),
                    false,
                )
                .await,
                name,
            );
        }

        let document = "---\ntype: jira\nproject: PROJ\nsummary: T\ncustom_fields:\n  \
                        Fix versions: [2.10]\n---\n\nBody\n";
        assert_refused(
            run_jira_create(&client, &jira_create_doc_params(document, None)).await,
            "Fix versions",
        );
        let document = format!(
            "---\ntype: jira\ninstance: {}\nkey: PROJ-1\nsummary: '2.10'\ncustom_fields:\n  \
             Fix versions: [2.10]\n---\n",
            server.uri()
        );
        assert_refused(
            run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                Some(&document),
                ReadFormat::Jfm,
                None,
                None,
                None,
                false,
                false,
            )
            .await,
            "Fix versions",
        );
    }

    #[tokio::test]
    async fn a_read_with_number_like_names_creates_and_writes_back() {
        let server = MockServer::start().await;
        mount_number_like_screens(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": crate::test_support::number_like_names_payload()
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        // Written back unchanged, nothing is sent; edited, the names written
        // are looked up.
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"fixVersions": [{"id": "210"}, {"id": "21"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let read = run_jira_read(
            &client,
            &server.uri(),
            "PROJ-1",
            ReadFormat::Jfm,
            None,
            FieldSelection::All,
        )
        .await
        .unwrap();

        let created = run_jira_create(&client, &jira_create_doc_params(&read, None))
            .await
            .unwrap();
        assert!(created.contains("PROJ-100"), "{created}");

        let edited = read.replace(
            "  Fix versions:\n  - '2.10'\n",
            "  Fix versions:\n  - '2.10'\n  - '2.1'\n",
        );
        assert_ne!(edited, read);
        for content in [&read, &edited] {
            run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                Some(content),
                ReadFormat::Jfm,
                None,
                None,
                None,
                false,
                false,
            )
            .await
            .unwrap();
        }
    }

    // ── values as written, and a field given twice (#593, #594, #599) ──

    /// Mounts the typed-values screen as `PROJ-1`'s read, edit screen,
    /// transition screen, and the create screen of `PROJ` Task.
    async fn mount_typed_values_screens(server: &MockServer) {
        let screen = crate::test_support::typed_values_screen();
        mount_expanded_transitions(server, screen.clone()).await;
        crate::test_support::mount_create_screen(server, "PROJ", "Task", screen.clone()).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "fields": screen })),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {"summary": "T", "customfield_1": 8},
                "names": {"customfield_1": "Points"}
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn jira_edit_sends_whole_numbers_and_flow_text_as_written() {
        let server = MockServer::start().await;
        mount_typed_values_screens(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({"fields": {
                "customfield_10": "2024",
                "customfield_11": ["0x10", "+5", "True", "true"]
            }})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let fields = edit_fields(&[
            ("Code", serde_json::json!(2024)),
            ("Tags", serde_json::json!("[0x10, +5, True, true]")),
        ]);
        run_jira_edit(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            &fields,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_write_tools_refuse_a_field_given_twice_before_writing() {
        let server = MockServer::start().await;
        mount_typed_values_screens(&server).await;
        for verb in ["POST", "PUT"] {
            Mock::given(method(verb))
                .respond_with(ResponseTemplate::new(204))
                .expect(0)
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let assert_refused = |result: Result<String>| {
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.contains(
                    "`Points` and `customfield_1` both set field 'Points' (customfield_1)"
                ),
                "{err}"
            );
        };

        let fields = edit_fields(&[
            ("Points", serde_json::json!(5)),
            ("customfield_1", serde_json::json!(8)),
        ]);
        for dry_run in [true, false] {
            assert_refused(run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, dry_run).await);
            let create = JiraCreateParams {
                document: None,
                project: Some("PROJ".to_string()),
                summary: Some("T".to_string()),
                custom_fields: Some(fields.clone()),
                dry_run,
                ..jira_create_doc_params("", None)
            };
            assert_refused(run_jira_create(&client, &create).await);
        }
        assert_refused(
            run_jira_transition(
                &client,
                "PROJ-1",
                Some("Resolve"),
                None,
                None,
                None,
                Some(&fields),
                false,
            )
            .await,
        );

        let entries = "custom_fields:\n  Points: 5\n  customfield_1: 8\n";
        let document = format!("---\ntype: jira\nproject: PROJ\nsummary: T\n{entries}---\n\nB\n");
        assert_refused(run_jira_create(&client, &jira_create_doc_params(&document, None)).await);
        let document = format!(
            "---\ntype: jira\ninstance: {}\nkey: PROJ-1\nsummary: T\n{entries}---\n",
            server.uri()
        );
        assert_refused(
            run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                Some(&document),
                ReadFormat::Jfm,
                None,
                None,
                None,
                false,
                false,
            )
            .await,
        );
    }

    #[tokio::test]
    async fn run_jira_edit_sets_components_by_name_and_refuses_an_unknown_one() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"components": [{"id": "22"}, {"id": "20"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        // The whole object, as an older read wrote it, beside a name.
        let fields = edit_fields(&[(
            "Components",
            serde_json::json!(["web", {"id": "20", "name": "Backend", "self": "u"}]),
        )]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();

        let fields = edit_fields(&[("Components", serde_json::json!(["Frontend"]))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"Frontend\" is not one of its options"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn run_jira_edit_reads_the_screen_again_for_a_version_created_since() {
        // The edit screen is cached, so a version created after it was read
        // would be refused.
        let server = MockServer::start().await;
        let screen = |versions: serde_json::Value| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"fixVersions": {"name": "Fix versions",
                    "schema": {"type": "array", "items": "version"},
                    "allowedValues": versions}}
            }))
        };
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(screen(serde_json::json!([{"id": "11", "name": "1.0"}])))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(screen(serde_json::json!([
                {"id": "11", "name": "1.0"},
                {"id": "13", "name": "3.0"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        for id in ["11", "13"] {
            Mock::given(method("PUT"))
                .and(path("/rest/api/3/issue/PROJ-1"))
                .and(body_json(serde_json::json!({
                    "fields": {"fixVersions": [{"id": id}]}
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let cache = mock_cache();
        // The first reads and caches the screen; the second reads it again.
        for name in ["1.0", "3.0"] {
            let fields = edit_fields(&[("Fix versions", serde_json::json!([name]))]);
            run_jira_edit(&client, &cache, "PROJ-1", &fields, false)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn run_jira_edit_textarea_string_converts_to_adf() {
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "customfield_10088": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "criteria"}]
                        }]
                    }
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Acceptance Criteria", serde_json::json!("criteria"))]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_jira_edit_explicit_adf_object_forwarded() {
        let raw_adf = serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "hand-built"}]}]
        });
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_10088": raw_adf.clone()}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Acceptance Criteria", raw_adf)]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_jira_edit_issuelink_field_wraps_key() {
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"parent": {"key": "PROJ-100"}}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Parent", serde_json::json!("PROJ-100"))]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_jira_edit_null_or_empty_value_clears_each_field() {
        // Issue #414: a select, list or issue-link field refused `null`, and a
        // select, number or issue-link field refused or mis-sent `""`.
        for empty in [serde_json::Value::Null, serde_json::json!("")] {
            let server = MockServer::start().await;
            mount_editmeta_edit(&server, "PROJ-1").await;
            Mock::given(method("PUT"))
                .and(path("/rest/api/3/issue/PROJ-1"))
                .and(body_json(serde_json::json!({
                    "fields": {
                        "labels": [],
                        "customfield_10016": null,
                        "customfield_10001": null,
                        "parent": null
                    }
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let client = mock_client(&server.uri());
            let fields = edit_fields(&[
                ("Labels", empty.clone()),
                ("Story Points", empty.clone()),
                ("Severity", empty.clone()),
                ("Parent", empty.clone()),
            ]);
            run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
                .await
                .unwrap_or_else(|e| panic!("{empty}: {e:#}"));
        }
    }

    #[tokio::test]
    async fn run_jira_edit_dry_run_previews_without_put() {
        // No PUT mock mounted — a PUT would panic as an unmatched request.
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Labels", serde_json::json!(["a"]))]);
        let out = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, true)
            .await
            .unwrap();
        assert!(out.contains("dry_run: true"), "got: {out}");
        assert!(out.contains("method: PUT"), "got: {out}");
        assert!(out.contains("path: /rest/api/3/issue/PROJ-1"), "got: {out}");
        assert!(out.contains("labels"), "got: {out}");
    }

    #[tokio::test]
    async fn run_jira_edit_empty_fields_errors_without_http() {
        // No mocks mounted — any HTTP call would panic as unmatched.
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let err = run_jira_edit(
            &client,
            &mock_cache(),
            "PROJ-1",
            &std::collections::BTreeMap::new(),
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("no fields supplied"),
            "got: {err:#}"
        );
    }

    #[tokio::test]
    async fn run_jira_edit_unknown_field_lists_candidates() {
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Nonexistent", serde_json::json!("x"))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Unknown custom field 'Nonexistent'. Fields on the edit screen:"),
            "got: {msg}"
        );
        assert!(msg.contains("Story Points"), "got: {msg}");
    }

    #[tokio::test]
    async fn run_jira_edit_editmeta_failure_is_fatal() {
        // Unlike `jira_write`'s escape hatch, there is no pass-through
        // fallback: resolution is the tool's contract.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Labels", serde_json::json!(["a"]))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "got: {err:#}");
    }

    #[tokio::test]
    async fn run_jira_edit_put_error_surfaces_detail() {
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"labels": "Field 'labels' cannot be set"}
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Labels", serde_json::json!(["a"]))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("400"), "got: {msg}");
        assert!(msg.contains("labels"), "got: {msg}");
    }

    // ── run_jira_transition ────────────────────────────────────────────────

    async fn mount_transitions(server: &MockServer, key: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}/transitions")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_transition_list_returns_yaml() {
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({
                "transitions": [
                    {"id": "11", "name": "In Progress"},
                    {"id": "21", "name": "Done"}
                ]
            }),
        )
        .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_transition(&client, "PROJ-1", None, None, None, None, None, true)
            .await
            .unwrap();
        assert!(yaml.contains("In Progress"));
        assert!(yaml.contains("Done"));
    }

    #[tokio::test]
    async fn run_jira_transition_missing_transition_lists_available() {
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{"id": "11", "name": "In Progress"}]}),
        )
        .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_transition(&client, "PROJ-1", None, None, None, None, None, false)
            .await
            .unwrap();
        assert!(yaml.contains("In Progress"));
    }

    #[tokio::test]
    async fn run_jira_transition_executes_by_name() {
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({
                "transitions": [
                    {"id": "11", "name": "In Progress"},
                    {"id": "21", "name": "Done"}
                ]
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(body_json(serde_json::json!({"transition": {"id": "21"}})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Done"),
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(result.contains("Transitioned"));
        assert!(result.contains("Done"));
    }

    #[tokio::test]
    async fn run_jira_transition_rejects_invalid_comment_adf_nesting() {
        // Issue #714: when transition succeeds but the optional comment body
        // produces invalid ADF, the validation `?` rejects it. The transition
        // POST has already happened; the comment POST does not (no mock).
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{"id": "21", "name": "Done"}]}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Done"),
            Some(BAD_ADF_JFM),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn run_jira_transition_posts_comment_when_provided() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{"id": "21", "name": "Done"}]}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "c1"})))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let text = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Done"),
            Some("nice"),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            text,
            "Transitioned PROJ-1 to \"Done\" (id: 21).\nComment c1 added to PROJ-1.\n"
        );
    }

    /// Issue rust-works/jiraiya#757: a transition comment on a Service
    /// Management project is warned of as public.
    #[tokio::test]
    async fn run_jira_transition_warns_that_a_service_project_comment_is_public() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "service_desk").await;
        mount_screenless_transitions(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "c1"})))
            .expect(1)
            .mount(&server)
            .await;
        mount_transition_post(&server, 204, 1).await;

        let client = mock_client(&server.uri());
        let (result, warned) = crate::atlassian::warnings::collect(run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            Some("note"),
            None,
            None,
            None,
            false,
        ))
        .await;
        result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        let warning = &warned[0];
        assert!(warning.contains("ordinary comment is public"), "{warning}");
        assert!(warning.contains("`internal: true`"), "{warning}");
    }

    #[tokio::test]
    async fn run_jira_transition_get_transitions_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_transition(&client, "PROJ-1", None, None, None, None, None, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_jira_transition_do_transition_api_error() {
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{"id": "21", "name": "Done"}]}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("Bad"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Done"),
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.contains("400"),
            "expected 400 in error chain, got: {chain}"
        );
        assert!(
            chain.contains("list = true"),
            "expected hint about `list = true` in error chain, got: {chain}",
        );
        assert!(
            chain.contains("workflow may require"),
            "expected hint about workflow requirements in error chain, got: {chain}",
        );
    }

    #[tokio::test]
    async fn run_jira_transition_add_comment_api_error() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{"id": "21", "name": "Done"}]}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Done"),
            Some("nice"),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.starts_with(
                "Transitioned PROJ-1 to \"Done\" (id: 21), but its comment needs attention"
            ),
            "{chain}"
        );
        assert!(chain.contains("403"), "{chain}");
    }

    #[tokio::test]
    async fn run_jira_transition_unknown_name_errors() {
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{"id": "11", "name": "In Progress"}]}),
        )
        .await;
        let client = mock_client(&server.uri());
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Nope"),
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("No transition matching"));
    }

    /// Mounts an expanded-transitions GET whose "Resolve" transition (id 21)
    /// has a screen with the given `fields`.
    async fn mount_expanded_transitions(server: &MockServer, fields: serde_json::Value) {
        mount_resolve_transition(server, true, fields).await;
    }

    /// Mounts an expanded-transitions GET whose "Resolve" transition (id 21)
    /// has no screen.
    async fn mount_screenless_transitions(server: &MockServer) {
        mount_resolve_transition(server, false, serde_json::json!({})).await;
    }

    async fn mount_resolve_transition(
        server: &MockServer,
        has_screen: bool,
        fields: serde_json::Value,
    ) {
        // A transition comment reads the issue's project type. A mock for
        // that read mounted first takes this one's place.
        mount_project_type(server, "PROJ-1", "software").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(query_param("expand", "transitions.fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [
                    {"id": "21", "name": "Resolve", "hasScreen": has_screen, "fields": fields}
                ]
            })))
            .mount(server)
            .await;
    }

    /// A screen field as Jira Cloud lists it. Cloud never lists `comment`.
    fn assignee_field() -> serde_json::Value {
        serde_json::json!({
            "assignee": {"name": "Assignee", "schema": {"type": "user", "system": "assignee"}}
        })
    }

    /// Mounts a comment POST that must not be sent.
    async fn refuse_comment_post(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(server)
            .await;
    }

    /// The `visibility` MCP parameter for the Administrators role.
    fn admins_param() -> JiraVisibilityParam {
        serde_json::from_value(serde_json::json!({"type": "role", "value": "Administrators"}))
            .unwrap()
    }

    fn admins_reported() -> serde_json::Value {
        serde_json::json!({"type": "role", "value": "Administrators", "identifier": "Administrators"})
    }

    #[tokio::test]
    async fn run_jira_transition_restricts_the_comment_on_the_screen() {
        let server = MockServer::start().await;
        mount_expanded_transitions(&server, assignee_field()).await;
        refuse_comment_post(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"displayName": "Me", "accountId": "me"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(query_param("maxResults", "1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"comments": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(body_partial_json(serde_json::json!({
                "transition": {"id": "21"},
                "update": {"comment": [{"add": {
                    "body": {"type": "doc"},
                    "visibility": {"type": "role", "value": "Administrators"}
                }}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(query_param("maxResults", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "comments": [{
                    "id": "10",
                    "author": {"displayName": "Me", "accountId": "me"},
                    "body": {"type": "doc", "version": 1, "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "done"}]}
                    ]},
                    "visibility": admins_reported()
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let text = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            Some("done"),
            Some(&admins_param()),
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            text,
            "Transitioned PROJ-1 to \"Resolve\" (id: 21).\n\
             Comment 10 added to PROJ-1 (restricted to role Administrators).\n"
        );
    }

    #[tokio::test]
    async fn run_jira_transition_restricts_the_separate_comment() {
        let server = MockServer::start().await;
        mount_screenless_transitions(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(body_json(serde_json::json!({"transition": {"id": "21"}})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(body_partial_json(serde_json::json!({
                "body": {"type": "doc"},
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(
                    serde_json::json!({"id": "c1", "visibility": admins_reported()}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let text = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            Some("done"),
            Some(&admins_param()),
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            text,
            "Transitioned PROJ-1 to \"Resolve\" (id: 21).\n\
             Comment c1 added to PROJ-1 (restricted to role Administrators).\n"
        );
    }

    /// Runs the "Resolve" transition with a comment restricted to the
    /// Administrators role, and returns the whole error chain.
    async fn restricted_transition_error(server: &MockServer) -> String {
        let err = run_jira_transition(
            &mock_client(&server.uri()),
            "PROJ-1",
            Some("Resolve"),
            Some("done"),
            Some(&admins_param()),
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(!chain.contains("`jira comment"), "{chain}");
        chain
    }

    /// Mounts the separate comment POST of a screenless transition, which
    /// must carry the restriction and answers with `created`.
    async fn mount_separate_comment(server: &MockServer, created: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(created))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mounts the transition POST, answered with `status` and expected
    /// `times`.
    async fn mount_transition_post(server: &MockServer, status: u16, times: u64) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(status))
            .expect(times)
            .mount(server)
            .await;
    }

    /// A restriction Jira dropped from a transition's comment names the
    /// MCP tools that fix it, not the CLI's commands (#335).
    #[tokio::test]
    async fn run_jira_transition_names_the_mcp_tools_for_a_dropped_restriction() {
        let server = MockServer::start().await;
        mount_screenless_transitions(&server).await;
        mount_separate_comment(&server, serde_json::json!({"id": "c1"})).await;
        mount_transition_post(&server, 204, 0).await;
        let chain = restricted_transition_error(&server).await;
        assert!(
            chain.ends_with(
                "Restrict it with `jira_comment_edit` (`visibility`) or remove it with \
                 `jira_comment_delete`"
            ),
            "{chain}"
        );
    }

    /// A transition that failed after its restricted comment was posted
    /// names `jira_comment_delete` (#335).
    #[tokio::test]
    async fn run_jira_transition_names_the_mcp_delete_tool_for_a_left_comment() {
        let server = MockServer::start().await;
        mount_screenless_transitions(&server).await;
        mount_separate_comment(
            &server,
            serde_json::json!({"id": "c1", "visibility": admins_reported()}),
        )
        .await;
        mount_transition_post(&server, 400, 1).await;
        let chain = restricted_transition_error(&server).await;
        assert!(
            chain.starts_with(
                "Comment c1 was added to PROJ-1 for the transition, but the transition failed; \
                 remove it with `jira_comment_delete` if it should not stay"
            ),
            "{chain}"
        );
    }

    /// A restricted comment that rode in the transition but cannot be found
    /// afterwards names the `jira_comment` listing (#335).
    #[tokio::test]
    async fn run_jira_transition_names_the_mcp_listing_for_a_lost_comment() {
        let server = MockServer::start().await;
        mount_expanded_transitions(&server, assignee_field()).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"displayName": "Me", "accountId": "me"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"comments": []})),
            )
            .expect(2)
            .mount(&server)
            .await;
        mount_transition_post(&server, 204, 1).await;
        let chain = restricted_transition_error(&server).await;
        assert!(
            chain.ends_with(
                "so its restriction to role Administrators could not be confirmed; check it with \
                 `jira_comment` (`action: list`)"
            ),
            "{chain}"
        );
    }

    /// A restriction without a comment, on a listing, or that Jira would
    /// refuse is an error before any request (no mock is mounted).
    #[tokio::test]
    async fn run_jira_transition_refuses_a_misplaced_or_invalid_visibility() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let role_by_id: JiraVisibilityParam =
            serde_json::from_value(serde_json::json!({"type": "role", "identifier": "10002"}))
                .unwrap();
        for (transition, comment, visibility, list, expected) in [
            (
                Some("Resolve"),
                None,
                admins_param(),
                false,
                "give the comment too (`comment`)",
            ),
            (
                Some("Resolve"),
                Some(""),
                admins_param(),
                false,
                "give the comment too (`comment`)",
            ),
            (None, None, admins_param(), true, "give `transition`"),
            (
                Some("Resolve"),
                Some("done"),
                role_by_id,
                false,
                "a project role is given by name",
            ),
        ] {
            let err = run_jira_transition(
                &client,
                "PROJ-1",
                transition,
                comment,
                Some(&visibility),
                None,
                None,
                list,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn run_jira_transition_sends_resolution_and_custom_fields() {
        let server = MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "resolution"}},
                "customfield_100": {
                    "name": "Severity",
                    "schema": {"type": "option"},
                    "allowedValues": [{"value": "High"}]
                }
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(body_partial_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {
                    "resolution": {"name": "Fixed"},
                    "customfield_100": {"value": "High"}
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut custom_fields = std::collections::BTreeMap::new();
        custom_fields.insert("Severity".to_string(), serde_json::json!("High"));
        let result = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            None,
            None,
            Some("Fixed"),
            Some(&custom_fields),
            false,
        )
        .await
        .unwrap();
        assert!(result.contains("Transitioned"));
    }

    #[tokio::test]
    async fn run_jira_transition_clears_a_select_with_null_or_empty_text() {
        // Issue #414.
        for empty in [serde_json::Value::Null, serde_json::json!("")] {
            let server = MockServer::start().await;
            mount_expanded_transitions(
                &server,
                serde_json::json!({
                    "customfield_100": {
                        "name": "Severity",
                        "schema": {"type": "option"},
                        "allowedValues": [{"value": "High"}]
                    }
                }),
            )
            .await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/PROJ-1/transitions"))
                .and(body_json(serde_json::json!({
                    "transition": {"id": "21"},
                    "fields": {"customfield_100": null}
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let client = mock_client(&server.uri());
            let custom_fields = edit_fields(&[("Severity", empty.clone())]);
            run_jira_transition(
                &client,
                "PROJ-1",
                Some("Resolve"),
                None,
                None,
                None,
                Some(&custom_fields),
                false,
            )
            .await
            .unwrap_or_else(|e| panic!("{empty}: {e:#}"));
        }
    }

    /// A comment on a transition with a screen rides in the transition, with
    /// no separate comment POST, whatever fields the screen lists: the
    /// screens Jira Cloud lists never include `comment`.
    #[tokio::test]
    async fn run_jira_transition_comment_rides_in_body_when_the_transition_has_a_screen() {
        for fields in [assignee_field(), serde_json::json!({})] {
            let server = MockServer::start().await;
            mount_expanded_transitions(&server, fields).await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/PROJ-1/transitions"))
                .and(body_json(serde_json::json!({
                    "transition": {"id": "21"},
                    "update": {"comment": [{"add": {"body": {
                        "type": "doc",
                        "version": 1,
                        "content": [{"type": "paragraph", "content": [
                            {"type": "text", "text": "done"}
                        ]}]
                    }}}]}
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            refuse_comment_post(&server).await;

            let client = mock_client(&server.uri());
            let text = run_jira_transition(
                &client,
                "PROJ-1",
                Some("Resolve"),
                Some("done"),
                None,
                None,
                None,
                false,
            )
            .await
            .unwrap();
            assert_eq!(text, "Transitioned PROJ-1 to \"Resolve\" (id: 21).\n");
        }
    }

    /// A transition refused with its comment in it leaves both undone, and
    /// says so.
    #[tokio::test]
    async fn run_jira_transition_refused_with_its_comment_says_neither_applied() {
        let server = MockServer::start().await;
        mount_expanded_transitions(&server, assignee_field()).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(body_partial_json(serde_json::json!({
                "update": {"comment": [{"add": {
                    "body": {"type": "doc"},
                    "visibility": {"type": "role", "value": "Administrators"}
                }}]}
            })))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"comment": "Invalid role level specified"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"displayName": "Me", "accountId": "me"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"comments": []})),
            )
            .mount(&server)
            .await;
        refuse_comment_post(&server).await;

        let client = mock_client(&server.uri());
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            Some("done"),
            Some(&admins_param()),
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.starts_with(
                "the transition carried its comment, so Jira refused both: PROJ-1 was not \
                 transitioned and the comment was not added: failed to transition PROJ-1"
            ),
            "{chain}"
        );
        assert!(chain.contains("Invalid role level specified"), "{chain}");
    }

    #[tokio::test]
    async fn run_jira_transition_screenless_refuses_fields_before_sending() {
        let server = MockServer::start().await;
        mount_screenless_transitions(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let custom_fields =
            std::collections::BTreeMap::from([("Severity".to_string(), serde_json::json!("High"))]);
        for (resolution, fields) in [(Some("Done"), None), (None, Some(&custom_fields))] {
            let err = run_jira_transition(
                &client,
                "PROJ-1",
                Some("Resolve"),
                None,
                None,
                resolution,
                fields,
                false,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("set them with the `jira_edit` tool before or after the transition"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn run_jira_transition_checks_the_resolution_against_the_screen() {
        let server = MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {
                    "name": "Resolution",
                    "schema": {"type": "resolution", "system": "resolution"},
                    "allowedValues": [{"id": "1", "name": "Done"}]
                }
            }),
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            None,
            None,
            Some("Fixed"),
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Allowed resolutions: Done"),
            "{err}"
        );
    }

    // ── run_jira_transition_list ───────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_transition_list_happy_path() {
        let server = MockServer::start().await;
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({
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
                        "hasScreen": false,
                        "to": {
                            "id": "10000",
                            "name": "Done",
                            "statusCategory": {"key": "done"}
                        }
                    }
                ]
            }),
        )
        .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_transition_list(&client, "PROJ-1", false)
            .await
            .unwrap();
        assert!(yaml.contains("In Progress"));
        assert!(yaml.contains("Done"));
        assert!(yaml.contains("to_status:"));
        assert!(yaml.contains("category: indeterminate"));
        assert!(yaml.contains("category: done"));
        assert!(yaml.contains("has_screen: false"));
        assert!(!yaml.contains("fields:"));
    }

    #[tokio::test]
    async fn run_jira_transition_list_include_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/transitions"))
            .and(query_param("expand", "transitions.fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [
                    {
                        "id": "11",
                        "name": "In Progress",
                        "hasScreen": false
                    },
                    {
                        "id": "21",
                        "name": "Done",
                        "hasScreen": true,
                        "fields": {
                            "resolution": {
                                "name": "Resolution",
                                "required": true,
                                "schema": {"type": "resolution"},
                                "operations": ["set"],
                                "allowedValues": [
                                    {"id": "10000", "name": "Done"},
                                    {"id": "10001", "name": "Won't Do"}
                                ]
                            }
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_transition_list(&client, "PROJ-1", true)
            .await
            .unwrap();
        assert!(yaml.contains("field_id: resolution"), "{yaml}");
        assert!(yaml.contains("required: true"), "{yaml}");
        assert!(yaml.contains("value: Done"), "{yaml}");
        assert!(yaml.contains("Won't Do"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_transition_list_issue_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1/transitions"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_transition_list(&client, "NOPE-1", false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_jira_transition_list_empty() {
        let server = MockServer::start().await;
        mount_transitions(&server, "PROJ-1", serde_json::json!({"transitions": []})).await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_transition_list(&client, "PROJ-1", false)
            .await
            .unwrap();
        assert_eq!(yaml, "[]\n");
    }

    // ── resolve_transition ─────────────────────────────────────────────────

    fn t(id: &str, name: &str) -> JiraTransition {
        JiraTransition {
            id: id.to_string(),
            name: name.to_string(),
            to_status: None,
            has_screen: None,
            fields: vec![],
        }
    }

    #[test]
    fn resolve_transition_exact_id_wins() {
        let ts = [t("Done", "Anything"), t("99", "Done")];
        assert_eq!(resolve_transition("Done", &ts).unwrap().name, "Anything");
    }

    #[test]
    fn resolve_transition_case_insensitive_name() {
        let ts = [t("11", "Done")];
        assert_eq!(resolve_transition("done", &ts).unwrap().id, "11");
    }

    #[test]
    fn resolve_transition_empty_list() {
        let err = resolve_transition("Done", &[]).unwrap_err();
        assert!(err.to_string().contains("none"));
    }

    #[test]
    fn resolve_transition_ambiguous_errors() {
        let ts = [t("11", "Done"), t("22", "done")];
        let err = resolve_transition("Done", &ts).unwrap_err();
        assert!(err.to_string().contains("Ambiguous"));
    }

    // ── run_jira_comment ───────────────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_comment_list_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 100,
                "total": 1,
                "comments": [{
                    "id": "1",
                    "author": {
                        "displayName": "Alice",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                    },
                    "created": "2026-04-01T10:00:00.000+0000",
                    "body": null
                }]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_comment(
            &client,
            "PROJ-1",
            "list",
            None,
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap();
        assert!(
            yaml.contains(
                "author: Alice\n  author_account_id: 123456:00000000-0000-0000-0000-00000000000a\n"
            ),
            "{yaml}"
        );
        assert!(!yaml.contains("body_adf"), "{yaml}");
        assert!(!yaml.contains("body:"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_comment_list_renders_jfm_by_default_and_adf_when_requested() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 100,
                "total": 1,
                "comments": [{
                    "id": "10",
                    "author": {
                        "displayName": "Alice",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                    },
                    "created": "2026-04-01T10:00:00.000+0000",
                    "updated": "2026-04-02T11:00:00.000+0000",
                    "visibility": {"type": "role", "value": "Developers"},
                    "body": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [
                                {"type": "text", "text": "Hello "},
                                {"type": "text", "text": "world", "marks": [{"type": "strong"}]}
                            ]
                        }]
                    }
                }]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        for format in [None, Some("jfm"), Some("JFM")] {
            let yaml = run_jira_comment(
                &client,
                "PROJ-1",
                "list",
                None,
                0,
                None,
                CommentMode {
                    format,
                    ..CommentMode::default()
                },
            )
            .await
            .unwrap();
            let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
            let item = &parsed.as_sequence().unwrap()[0];
            assert_eq!(item["id"].as_str(), Some("10"), "{yaml}");
            assert_eq!(item["body"].as_str(), Some("Hello **world**"), "{yaml}");
            assert!(item.get("body_adf").is_none(), "{yaml}");
            assert!(item.get("body_unrendered").is_none(), "{yaml}");
            assert_eq!(
                item["updated"].as_str(),
                Some("2026-04-02T11:00:00.000+0000"),
                "{yaml}"
            );
            assert_eq!(item["visibility"]["value"].as_str(), Some("Developers"));
        }

        let adf_yaml = run_jira_comment(
            &client,
            "PROJ-1",
            "list",
            None,
            0,
            None,
            CommentMode {
                format: Some("adf"),
                ..CommentMode::default()
            },
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&adf_yaml).unwrap();
        let item = &parsed.as_sequence().unwrap()[0];
        assert!(item.get("body").is_none(), "{adf_yaml}");
        assert_eq!(item["body_adf"]["type"].as_str(), Some("doc"), "{adf_yaml}");
    }

    #[tokio::test]
    async fn run_jira_comment_list_marks_unrenderable_body_and_warns() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 100,
                "total": 2,
                "comments": [
                    {
                        "id": "10",
                        "author": {"displayName": "Alice"},
                        "created": "2026-04-01T10:00:00.000+0000",
                        "body": {"version": 1, "type": "doc", "content": [{"content": []}]}
                    },
                    {
                        "id": "11",
                        "author": {"displayName": "Bob"},
                        "created": "2026-04-01T11:00:00.000+0000",
                        "body": {
                            "version": 1,
                            "type": "doc",
                            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "ok"}]}]
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let (result, warned) = crate::atlassian::warnings::collect(run_jira_comment(
            &client,
            "PROJ-1",
            "list",
            None,
            0,
            None,
            CommentMode::default(),
        ))
        .await;
        let yaml = result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("comment 10 on PROJ-1"), "{warned:?}");
        assert!(warned[0].contains("`format: \"adf\"`"), "{warned:?}");

        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let items = parsed.as_sequence().unwrap();
        assert!(items[0].get("body").is_none(), "{yaml}");
        assert!(
            items[0]["body_unrendered"]
                .as_str()
                .unwrap()
                .contains("format: \"adf\""),
            "{yaml}"
        );
        assert_eq!(items[1]["body"].as_str(), Some("ok"), "{yaml}");
        assert!(items[1].get("body_unrendered").is_none(), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_comment_rejects_invalid_format_and_format_on_add() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());

        let bad_list = run_jira_comment(
            &client,
            "PROJ-1",
            "list",
            None,
            0,
            None,
            CommentMode {
                format: Some("xml"),
                ..CommentMode::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            bad_list.to_string().contains("unknown format"),
            "{bad_list}"
        );

        let bad_add = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hello"),
            0,
            None,
            CommentMode {
                format: Some("adf"),
                ..CommentMode::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            bad_add.to_string().contains("only when action is \"list\""),
            "{bad_add}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_comment_list_forwards_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(query_param("maxResults", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 2, "total": 0, "comments": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_jira_comment(
            &client,
            "PROJ-1",
            "list",
            None,
            2,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_comment_add_posts_comment() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hello"),
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap();
    }

    /// Jira added the comment but its answer cannot be read: the error says to
    /// check before trying again, naming the MCP tool (#358).
    #[tokio::test]
    async fn run_jira_comment_add_unreadable_answer_names_the_mcp_list() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_string("created"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hello"),
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("(MCP: `jira_comment` with `action: list`)"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn run_jira_comment_add_without_body_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            None,
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("`body` is required"));
    }

    #[tokio::test]
    async fn run_jira_comment_add_rejects_invalid_adf_nesting() {
        // Issue #714: invalid body short-circuits before the network call.
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some(BAD_ADF_JFM),
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn run_jira_comment_unknown_action_errors() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "delete",
            None,
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unknown comment action"));
    }

    #[tokio::test]
    async fn run_jira_comment_list_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1/comment"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_comment(
            &client,
            "NOPE-1",
            "list",
            None,
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_jira_comment_add_api_error() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hi"),
            0,
            None,
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── run_jira_comment_delete ────────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_comment_delete_dry_run_names_the_comment_and_deletes_nothing() {
        let server = MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/issue/PROJ-1/comment/100",
            serde_json::json!({"author": {"displayName": "A User"}}),
        )
        .await;
        let client = mock_client(&server.uri());

        let yaml = run_jira_comment_delete(&client, "PROJ-1", "100", false, true)
            .await
            .unwrap();

        assert!(
            yaml.contains("outcome: Comment 100 on PROJ-1 (by A User) would be deleted."),
            "{yaml}"
        );
        assert!(
            yaml.contains("path: /rest/api/3/issue/PROJ-1/comment/100"),
            "{yaml}"
        );
        let err = run_jira_comment_delete(&client, "PROJ-1", "404", false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("404 on PROJ-1 does not exist"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn run_jira_comment_delete_without_confirm_refuses() {
        // No confirm → no API call (a live call to 127.0.0.1:1 would fail).
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_comment_delete(&client, "PROJ-1", "100", false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete comment 100 on PROJ-1"));
        assert!(msg.contains("confirm: true"));
    }

    #[tokio::test]
    async fn run_jira_comment_delete_with_confirm_deletes() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let out = run_jira_comment_delete(&client, "PROJ-1", "100", true, false)
            .await
            .unwrap();
        assert!(out.contains("Deleted comment 100 on PROJ-1."));
    }

    #[tokio::test]
    async fn run_jira_comment_delete_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/9999"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_comment_delete(&client, "PROJ-1", "9999", true, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── run_jira_comment_edit ──────────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_comment_edit_rejects_invalid_adf_nesting() {
        // Issue #714: invalid body short-circuits before the network call.
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_comment_edit(&client, "PROJ-1", "100", BAD_ADF_JFM, None, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn run_jira_comment_edit_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "author": {"displayName": "Me"},
                "created": "2026-04-01T10:00:00.000+0000",
                "updated": "2026-05-10T12:00:00.000+0000",
                "body": null
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_comment_edit(&client, "PROJ-1", "100", "hello", None, false)
            .await
            .unwrap();
        assert!(yaml.contains("id: '100'") || yaml.contains("id: \"100\""));
        assert!(yaml.contains("2026-05-10T12:00:00"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_comment_edit_handler_reads_body_from_path() {
        // Issue #1093: exercise the `jira_comment_edit` handler end-to-end with
        // the body supplied via `body_path` (read from disk), covering the
        // handler's `require_content_input` + `run_jira_comment_edit` call.
        let _lock = env_lock();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "author": {"displayName": "Me"},
                "created": "2026-04-01T10:00:00.000+0000",
                "updated": "2026-05-10T12:00:00.000+0000",
                "body": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("comment.md");
        std::fs::write(&path, "edited from disk").unwrap();

        let result = JiraiyaServer::new()
            .jira_comment_edit(Parameters(JiraCommentEditParams {
                format: None,
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                body: None,
                body_path: Some(path.to_str().unwrap().to_string()),
                visibility: None,
                clear_visibility: false,
                upload_images: false,
                notify_users: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// `notify_users: false` reaches the request of each tool that takes it,
    /// and the dry run shows it; without it the request says nothing
    /// (rust-works/jiraiya#761).
    #[tokio::test(flavor = "current_thread")]
    async fn edit_tools_ask_for_no_notification_only_when_told() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_editmeta_edit(&server, "PROJ-1").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "author": {"displayName": "Me"},
                "created": "2026-04-01T10:00:00.000+0000"
            })))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());
        let srv = JiraiyaServer::new();
        let account = "123456:00000000-0000-0000-0000-000000000001";

        for (notify, query) in [
            (serde_json::json!({}), None),
            (serde_json::json!({"notify_users": true}), None),
            (
                serde_json::json!({"notify_users": false}),
                Some("notifyUsers=false"),
            ),
        ] {
            fn params<T: serde::de::DeserializeOwned>(
                mut base: serde_json::Value,
                notify: &serde_json::Value,
            ) -> Parameters<T> {
                let base_map = base.as_object_mut().unwrap();
                base_map.extend(notify.as_object().unwrap().clone());
                Parameters(serde_json::from_value(base).unwrap())
            }
            let result_text = |r: &CallToolResult| r.content[0].as_text().unwrap().text.clone();
            let before = server.received_requests().await.unwrap().len();
            let write = |dry_run: bool| serde_json::json!({"key": "PROJ-1", "assignee": account, "dry_run": dry_run});
            let edit = |dry_run: bool| {
                serde_json::json!({
                    "key": "PROJ-1", "fields": {"Labels": ["a"]}, "dry_run": dry_run
                })
            };
            let path = match query {
                Some(query) => format!("path: /rest/api/3/issue/PROJ-1?{query}\n"),
                None => "path: /rest/api/3/issue/PROJ-1\n".to_string(),
            };
            let shown = srv.jira_write(params(write(true), &notify)).await.unwrap();
            assert!(
                result_text(&shown).contains(&path),
                "{}",
                result_text(&shown)
            );
            let shown = srv.jira_edit(params(edit(true), &notify)).await.unwrap();
            assert!(
                result_text(&shown).contains(&path),
                "{}",
                result_text(&shown)
            );

            srv.jira_write(params(write(false), &notify)).await.unwrap();
            srv.jira_edit(params(edit(false), &notify)).await.unwrap();
            let comment =
                serde_json::json!({"key": "PROJ-1", "comment_id": "100", "body": "hello"});
            srv.jira_comment_edit(params(comment, &notify))
                .await
                .unwrap();

            let puts: Vec<_> = server.received_requests().await.unwrap()[before..]
                .iter()
                .filter(|r| r.method.as_str() == "PUT")
                .map(|r| r.url.query().map(String::from))
                .collect();
            assert_eq!(puts, vec![query.map(String::from); 3], "{notify}");
        }
    }

    /// Drives the `jira_comment_delete` handler end-to-end through
    /// `create_client()` — the `run_jira_comment_delete` helper is unit-tested
    /// above, but the thin `#[tool]` wrapper was uncovered (#1117).
    #[tokio::test(flavor = "current_thread")]
    async fn jira_comment_delete_handler_success_via_mock() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = JiraiyaServer::new()
            .jira_comment_delete(Parameters(JiraCommentDeleteParams {
                dry_run: false,
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// A tool run with `JIRAIYA_PROFILE` and an incomplete profile names what
    /// is missing and the login for that profile (#159).
    #[tokio::test(flavor = "current_thread")]
    async fn jira_read_without_a_token_names_it_and_the_profile_login() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.clear_credentials();
        let jiraiya_dir = home.path().join(".jiraiya");
        std::fs::create_dir_all(&jiraiya_dir).unwrap();
        std::fs::write(
            jiraiya_dir.join("settings.json"),
            r#"{"profiles":{"work":{"env":{
                "ATLASSIAN_INSTANCE_URL":"https://example.atlassian.net",
                "ATLASSIAN_EMAIL":"me@example.com"}}}}"#,
        )
        .unwrap();
        std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, "work");

        let err = JiraiyaServer::new()
            .jira_read(Parameters(JiraReadParams {
                key: "PROJ-1".to_string(),
                format: None,
                fields: None,
                all_fields: None,
                field: None,
                section: SectionReadParams::default(),
            }))
            .await
            .unwrap_err();
        let msg = err.message.to_string();
        assert!(msg.contains("Missing: ATLASSIAN_API_TOKEN (or"), "{msg}");
        assert!(msg.contains("the profile 'work' env map"), "{msg}");
        assert!(msg.contains("`jiraiya --profile work auth login`"), "{msg}");
        assert!(!msg.contains("me@example.com"), "{msg}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_comment_edit_handler_requires_body_or_path() {
        // Neither body source supplied → tool error before any client/HTTP.
        let err = JiraiyaServer::new()
            .jira_comment_edit(Parameters(JiraCommentEditParams {
                format: None,
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                body: None,
                body_path: None,
                visibility: None,
                clear_visibility: false,
                upload_images: false,
                notify_users: true,
            }))
            .await
            .unwrap_err();
        assert!(err
            .message
            .contains("Provide either `body` or `body_path`."));
    }

    #[tokio::test]
    async fn run_jira_comment_edit_with_visibility() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "group", "value": "jira-administrators"}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "author": {"displayName": "Me"},
                "created": "2026-04-01T10:00:00.000+0000",
                "updated": "2026-05-10T12:00:00.000+0000",
                "body": null,
                "visibility": {"type": "group", "value": "jira-administrators"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let visibility = JiraVisibilityParam {
            ty: JiraVisibilityKind::Group,
            value: Some("jira-administrators".to_string()),
            identifier: None,
        };
        run_jira_comment_edit(&client, "PROJ-1", "100", "hello", Some(&visibility), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_jira_comment_add_with_visibility_sends_it() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "group", "identifier": "0000-group-id"}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "1",
                "visibility": {"type": "group", "value": "a-group", "identifier": "0000-group-id"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let visibility = JiraVisibilityParam {
            ty: JiraVisibilityKind::Group,
            value: None,
            identifier: Some("0000-group-id".to_string()),
        };
        let text = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hello"),
            0,
            Some(&visibility),
            CommentMode::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            text,
            "Comment 1 added to PROJ-1 (restricted to group a-group).\n"
        );
    }

    #[tokio::test]
    async fn run_jira_comment_list_refuses_visibility() {
        let client = mock_client("http://127.0.0.1:1");
        let visibility = JiraVisibilityParam {
            ty: JiraVisibilityKind::Role,
            value: Some("Administrators".to_string()),
            identifier: None,
        };
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "list",
            None,
            0,
            Some(&visibility),
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("only when action is \"add\""));
    }

    #[tokio::test]
    async fn run_jira_comment_add_with_bad_visibility_makes_no_call() {
        let client = mock_client("http://127.0.0.1:1");
        let visibility = JiraVisibilityParam {
            ty: JiraVisibilityKind::Role,
            value: None,
            identifier: None,
        };
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hi"),
            0,
            Some(&visibility),
            CommentMode::default(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("a comment restricted to a role needs exactly one of a name"),
            "{err}"
        );
    }

    /// Drives the `jira_comment` handler end-to-end, so the `visibility`
    /// parameter is seen to reach the request.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_comment_handler_adds_restricted_comment() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "1",
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params: JiraCommentParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "action": "add",
            "body": "internal note",
            "visibility": {"type": "role", "value": "Administrators"}
        }))
        .unwrap();
        let result = JiraiyaServer::new()
            .jira_comment(Parameters(params))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    const EMBED_MEDIA_ID: &str = "0f6c2a1e-1111-2222-3333-444455556666";

    /// Lists `shot.png` (attachment 246725) on PROJ-1 and redirects its
    /// content to [`EMBED_MEDIA_ID`].
    async fn mount_embeddable_attachment(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::query_param("fields", "attachment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"attachment": [
                    {"id": "246725", "filename": "shot.png", "mimeType": "image/png", "size": 3, "content": "https://x/246725"}
                ]}
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/246725"))
            .respond_with(ResponseTemplate::new(303).insert_header(
                "Location",
                format!(
                    "https://api.media.atlassian.com/file/{EMBED_MEDIA_ID}/binary?token=t&collection="
                )
                .as_str(),
            ))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn jira_comment_add_embeds_an_attachment_reference() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        mount_embeddable_attachment(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_string_contains(EMBED_MEDIA_ID))
            .and(wiremock::matchers::body_string_contains("mediaSingle"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params: JiraCommentParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "action": "add",
            "body": "![Step 1](attachment:shot.png)\n\nTest result above.\n"
        }))
        .unwrap();
        let result = JiraiyaServer::new()
            .jira_comment(Parameters(params))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test]
    async fn jira_comment_add_with_an_unknown_attachment_posts_nothing() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        mount_embeddable_attachment(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
            .expect(0)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params: JiraCommentParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "action": "add",
            "body": "![x](attachment:missing.png)"
        }))
        .unwrap();
        let error = JiraiyaServer::new()
            .jira_comment(Parameters(params))
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("Unknown attachment `attachment:missing.png`"),
            "{error:?}"
        );
        assert!(error.message.contains("shot.png"), "{error:?}");
    }

    #[tokio::test]
    async fn jira_comment_add_uploads_local_images_from_the_body_files_directory() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::query_param("fields", "attachment"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"attachment": []}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "300", "filename": "shot.png", "mimeType": "image/png", "size": 3, "content": "https://x/300"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/300"))
            .respond_with(
                ResponseTemplate::new(303).insert_header(
                    "Location",
                    format!("https://api.media.atlassian.com/file/{EMBED_MEDIA_ID}/binary?token=t")
                        .as_str(),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_string_contains(EMBED_MEDIA_ID))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("img")).unwrap();
        std::fs::write(dir.path().join("img").join("shot.png"), b"png").unwrap();
        let body_path = dir.path().join("comment.md");
        std::fs::write(
            &body_path,
            "![Step 1](img/shot.png)\n\nTest result above.\n",
        )
        .unwrap();

        let params: JiraCommentParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "action": "add",
            "body_path": body_path.to_str().unwrap(),
            "upload_images": true
        }))
        .unwrap();
        let result = JiraiyaServer::new()
            .jira_comment(Parameters(params))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test]
    async fn jira_comment_add_without_upload_images_uploads_nothing() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params: JiraCommentParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "action": "add",
            "body": "See ![shot](https://example.com/shot.png) here."
        }))
        .unwrap();
        let result = JiraiyaServer::new()
            .jira_comment(Parameters(params))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test]
    async fn jira_comment_edit_embeds_an_attachment_reference() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_embeddable_attachment(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .and(wiremock::matchers::body_string_contains(EMBED_MEDIA_ID))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "author": {"displayName": "Me"},
                "created": "2026-04-01T10:00:00.000+0000",
                "updated": "2026-05-10T12:00:00.000+0000",
                "body": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = JiraiyaServer::new()
            .jira_comment_edit(Parameters(JiraCommentEditParams {
                format: None,
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                body: Some("Now with ![shot](attachment:246725)".to_string()),
                body_path: None,
                visibility: None,
                clear_visibility: false,
                upload_images: false,
                notify_users: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// Issue rust-works/jiraiya#757: `internal` posts through the Service
    /// Management API alone, and `dry_run` sends nothing.
    #[tokio::test]
    async fn jira_comment_handler_adds_an_internal_comment_or_previews_it() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        Mock::given(method("POST"))
            .and(path("/rest/servicedeskapi/request/SD-1/comment"))
            .and(body_json(
                serde_json::json!({"body": "team note", "public": false}),
            ))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "9", "public": false})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/SD-1/comment"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        for (dry_run, expected) in [
            (true, "/rest/servicedeskapi/request/SD-1/comment"),
            (false, "Internal comment 9 added to SD-1."),
        ] {
            let params: JiraCommentParams = serde_json::from_value(serde_json::json!({
                "key": "SD-1",
                "action": "add",
                "body": "team note",
                "internal": true,
                "dry_run": dry_run
            }))
            .unwrap();
            let result = JiraiyaServer::new()
                .jira_comment(Parameters(params))
                .await
                .unwrap();
            assert!(!result.is_error.unwrap_or(false));
            let text = result
                .content
                .iter()
                .filter_map(|c| c.as_text())
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("warnings"), "{text}");
        }
    }

    /// A dry run of an ordinary comment on a Service Management project warns
    /// that it is public, and shows the platform request without sending it.
    #[tokio::test]
    async fn run_jira_comment_dry_run_warns_that_a_service_project_comment_is_public() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        let client = mock_client(&server.uri());
        let mode = CommentMode {
            internal: false,
            dry_run: true,
            format: None,
        };
        let (result, warned) = crate::atlassian::warnings::collect(run_jira_comment(
            &client,
            "SD-1",
            "add",
            Some("note"),
            0,
            None,
            mode,
        ))
        .await;
        let yaml = result.unwrap();
        assert!(yaml.contains("/rest/api/3/issue/SD-1/comment"), "{yaml}");
        assert_eq!(warned.len(), 1, "{warned:?}");
        let warning = &warned[0];
        assert!(warning.contains("ordinary comment is public"), "{warning}");
        assert!(warning.contains("`internal: true`"), "{warning}");
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.iter().all(|r| r.method.as_str() == "GET"),
            "{requests:?}"
        );
    }

    /// Listing comments adds none, so it takes neither `internal` nor
    /// `dry_run`.
    #[tokio::test]
    async fn run_jira_comment_list_refuses_internal_and_dry_run() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        for (mode, name) in [
            (
                CommentMode {
                    internal: true,
                    dry_run: false,
                    format: None,
                },
                "internal",
            ),
            (
                CommentMode {
                    internal: false,
                    dry_run: true,
                    format: None,
                },
                "dry_run",
            ),
        ] {
            let err = run_jira_comment(&client, "SD-1", "list", None, 0, None, mode)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(name), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_comment_edit_forbidden_surfaces_jira_message() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "errorMessages": ["You do not have permission to edit this comment"]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_comment_edit(&client, "PROJ-1", "100", "hello", None, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("403"));
        assert!(msg.contains("permission to edit"));
    }

    #[tokio::test]
    async fn run_jira_comment_edit_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/9999"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["Comment not found"]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_comment_edit(&client, "PROJ-1", "9999", "hello", None, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("404"));
        assert!(msg.contains("Comment not found"));
    }

    /// Removing a comment's restriction sends `"visibility": null`.
    #[tokio::test]
    async fn run_jira_comment_edit_clears_visibility() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .and(body_json(serde_json::json!({
                "body": serde_json::to_value(body_to_validated_adf("hello").unwrap()).unwrap(),
                "visibility": null
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "created": "2026-04-01T10:00:00.000+0000",
                "body": null
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_comment_edit(&client, "PROJ-1", "100", "hello", None, true)
            .await
            .unwrap();
        assert!(!yaml.contains("visibility"), "{yaml}");
    }

    /// A restriction Jira dropped from a new comment names the MCP tools
    /// that fix it, not the CLI's commands (#335).
    #[tokio::test]
    async fn run_jira_comment_add_names_the_mcp_tools_for_a_dropped_restriction() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let visibility = visibility_param("role", Some("Administrators"), None);
        let err = run_jira_comment(
            &client,
            "PROJ-1",
            "add",
            Some("hi"),
            0,
            Some(&visibility),
            CommentMode::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Jira added comment 1 to PROJ-1 but did not restrict it to role Administrators, so \
             everyone who can see the issue can read it. Restrict it with `jira_comment_edit` \
             (`visibility`) or remove it with `jira_comment_delete`"
        );
    }

    /// A removal Jira did not apply is an error, not a success.
    #[tokio::test]
    async fn run_jira_comment_edit_reports_a_kept_restriction() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "body": null,
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_jira_comment_edit(&client, "PROJ-1", "100", "hello", None, true)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira updated comment 100 on PROJ-1 but kept its restriction to role Administrators, \
             so only they can read it. Try clearing it again with `jira_comment_edit` \
             (`clear_visibility: true`) or delete the comment with `jira_comment_delete`"
        );
    }

    /// A restriction other than the one asked for is an error, not a
    /// success (#318).
    #[tokio::test]
    async fn run_jira_comment_edit_reports_a_different_restriction() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Developers"}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "body": null,
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let visibility = visibility_param("role", Some("Developers"), None);
        let err =
            run_jira_comment_edit(&client, "PROJ-1", "100", "hello", Some(&visibility), false)
                .await
                .unwrap_err()
                .to_string();
        assert!(
            err.starts_with(
                "Jira updated comment 100 on PROJ-1 but restricted it to role Administrators, \
                 not role Developers"
            ),
            "{err}"
        );
        assert!(
            err.ends_with(
                "Restrict it with `jira_comment_edit` (`visibility`) or remove it with \
                 `jira_comment_delete`"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_jira_comment_edit_refuses_a_restriction_and_its_removal() {
        let client = mock_client("http://127.0.0.1:1");
        let visibility = visibility_param("role", Some("Administrators"), None);
        let err = run_jira_comment_edit(&client, "PROJ-1", "100", "hello", Some(&visibility), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("`clear_visibility: true`"),
            "{err}"
        );
    }

    /// The `type` is read in any case, and an unknown one is refused while
    /// the parameters are read.
    #[test]
    fn visibility_type_is_read_in_any_case() {
        for (ty, kind) in [
            ("group", JiraVisibilityKind::Group),
            ("Role", JiraVisibilityKind::Role),
            ("ROLE", JiraVisibilityKind::Role),
        ] {
            let param: JiraVisibilityParam =
                serde_json::from_value(serde_json::json!({"type": ty, "value": "x"})).unwrap();
            assert_eq!(param.ty, kind);
        }
        let err = serde_json::from_value::<JiraVisibilityParam>(
            serde_json::json!({"type": "user", "value": "alice"}),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown visibility type \"user\" (expected \"group\" or \"role\")"),
            "{err}"
        );
        let err = serde_json::from_value::<JiraVisibilityParam>(
            serde_json::json!({"type": 1, "value": "alice"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("expected a string"), "{err}");
    }

    /// The schema takes `type` as a string, so a validating client lets
    /// through the capitalised forms the server reads.
    #[test]
    fn visibility_type_schema_is_a_string() {
        let schema = serde_json::to_value(schemars::schema_for!(JiraVisibilityParam)).unwrap();
        let ty = &schema["properties"]["type"];
        assert_eq!(ty["type"], "string", "{schema}");
        assert!(
            ty.get("enum").is_none() && ty.get("oneOf").is_none(),
            "{schema}"
        );
    }

    /// Builds a parameter as a client would send it.
    fn visibility_param(
        ty: &str,
        value: Option<&str>,
        identifier: Option<&str>,
    ) -> JiraVisibilityParam {
        serde_json::from_value(serde_json::json!({
            "type": ty,
            "value": value,
            "identifier": identifier,
        }))
        .unwrap()
    }

    fn to_visibility(param: &JiraVisibilityParam) -> Result<JiraVisibility> {
        param.to_visibility("comment")
    }

    #[test]
    fn to_visibility_group() {
        let v = to_visibility(&visibility_param("group", Some("jira-users"), None)).unwrap();
        assert!(matches!(v.ty, JiraVisibilityType::Group));
        assert_eq!(
            v.target,
            JiraVisibilityTarget::Name("jira-users".to_string())
        );
    }

    #[test]
    fn to_visibility_group_id() {
        let v = to_visibility(&visibility_param("group", None, Some("0000-group-id"))).unwrap();
        assert!(matches!(v.ty, JiraVisibilityType::Group));
        assert_eq!(
            v.target,
            JiraVisibilityTarget::Id("0000-group-id".to_string())
        );
    }

    #[test]
    fn to_visibility_role() {
        let v = to_visibility(&visibility_param("role", Some("Administrators"), None)).unwrap();
        assert!(matches!(v.ty, JiraVisibilityType::Role));
        assert_eq!(
            v.target,
            JiraVisibilityTarget::Name("Administrators".to_string())
        );
    }

    #[test]
    fn to_visibility_refuses_a_role_id_and_a_blank_name() {
        let role_id = to_visibility(&visibility_param("role", None, Some("10002"))).unwrap_err();
        assert!(role_id
            .to_string()
            .contains("only a group can be given by ID"));
        let blank = to_visibility(&visibility_param("role", Some(""), None)).unwrap_err();
        assert_eq!(
            blank.to_string(),
            "the role to restrict the comment to is blank"
        );
    }

    #[test]
    fn to_visibility_needs_exactly_one_target() {
        for (value, identifier) in [(Some("a"), Some("b")), (None, None)] {
            let err = to_visibility(&visibility_param("group", value, identifier)).unwrap_err();
            assert!(
                err.to_string()
                    .starts_with("a comment restricted to a group needs exactly one of a name"),
                "{err}"
            );
        }
    }

    #[test]
    fn visibility_change_keeps_sets_or_removes() {
        let role = visibility_param("role", Some("Administrators"), None);
        assert_eq!(visibility_change("worklog", None, false).unwrap(), None);
        assert_eq!(
            visibility_change("worklog", None, true).unwrap(),
            Some(JiraVisibilityChange::Remove)
        );
        assert_eq!(
            visibility_change("worklog", Some(&role), false).unwrap(),
            Some(JiraVisibilityChange::Restrict(JiraVisibility {
                ty: JiraVisibilityType::Role,
                target: JiraVisibilityTarget::Name("Administrators".to_string()),
            }))
        );
        let err = visibility_change("worklog", Some(&role), true).unwrap_err();
        assert_eq!(
            err.to_string(),
            "give `visibility` to restrict the worklog or `clear_visibility: true` to remove its \
             restriction, not both"
        );
        let blank = visibility_param("role", Some(" "), None);
        let err = visibility_change("worklog", Some(&blank), false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the role to restrict the worklog to is blank"
        );
    }

    // ── run_jira_bulk_create ───────────────────────────────────────────────

    fn issue_spec(alias: Option<&str>, summary: &str) -> BulkIssueSpec {
        BulkIssueSpec {
            alias: alias.map(str::to_string),
            project: "PROJ".to_string(),
            summary: summary.to_string(),
            description: None,
            issue_type: None,
        }
    }

    fn link_spec(inward: &str, outward: &str) -> BulkLinkSpec {
        BulkLinkSpec {
            link_type: "Blocks".to_string(),
            inward: inward.to_string(),
            outward: outward.to_string(),
        }
    }

    /// Mounts a create-issue mock matched on the exact summary, returning
    /// the given key. `expect` lets callers assert call counts (e.g. `0` to
    /// prove an issue was never attempted under `fail_fast`).
    async fn mount_create(server: &MockServer, summary: &str, key: &str, id: &str, expect: u64) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": summary,
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": id,
                "key": key,
                "self": format!("https://example.atlassian.net/rest/api/3/issue/{id}"),
            })))
            .expect(expect)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_bulk_create_all_succeed_and_links_use_minted_keys() {
        let server = MockServer::start().await;
        mount_create(&server, "Story A", "PROJ-101", "101", 1).await;
        mount_create(&server, "Story B", "PROJ-102", "102", 1).await;
        // The link must carry the freshly-minted keys, not the aliases.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .and(body_json(serde_json::json!({
                "type": {"name": "Blocks"},
                "inwardIssue": {"key": "PROJ-101"},
                "outwardIssue": {"key": "PROJ-102"},
            })))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let issues = vec![
            issue_spec(Some("a"), "Story A"),
            issue_spec(Some("b"), "Story B"),
        ];
        let links = vec![link_spec("a", "b")];
        let yaml = run_jira_bulk_create(&client, &issues, &links, false)
            .await
            .unwrap();
        assert!(yaml.contains("PROJ-101"), "{yaml}");
        assert!(yaml.contains("PROJ-102"), "{yaml}");
        assert!(yaml.contains("issues_created: 2"), "{yaml}");
        assert!(yaml.contains("links_created: 1"), "{yaml}");
        assert!(yaml.contains("stopped_early: false"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_bulk_create_partial_failure_skips_dependent_link() {
        let server = MockServer::start().await;
        mount_create(&server, "Story A", "PROJ-101", "101", 1).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "Story B",
                }
            })))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad summary"))
            .expect(1)
            .mount(&server)
            .await;
        // The link references alias `b`, whose create failed → never attempted.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let issues = vec![
            issue_spec(Some("a"), "Story A"),
            issue_spec(Some("b"), "Story B"),
        ];
        let links = vec![link_spec("a", "b")];
        let yaml = run_jira_bulk_create(&client, &issues, &links, false)
            .await
            .unwrap();
        assert!(yaml.contains("issues_created: 1"), "{yaml}");
        assert!(yaml.contains("issues_failed: 1"), "{yaml}");
        assert!(yaml.contains("links_failed: 1"), "{yaml}");
        assert!(yaml.contains("was not created"), "{yaml}");
        assert!(yaml.contains("stopped_early: false"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_bulk_create_links_existing_keys_with_empty_issues() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .and(body_json(serde_json::json!({
                "type": {"name": "Blocks"},
                "inwardIssue": {"key": "PROJ-1"},
                "outwardIssue": {"key": "PROJ-2"},
            })))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let links = vec![link_spec("PROJ-1", "PROJ-2")];
        let yaml = run_jira_bulk_create(&client, &[], &links, false)
            .await
            .unwrap();
        assert!(yaml.contains("issues_created: 0"), "{yaml}");
        assert!(yaml.contains("links_created: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_bulk_create_fail_fast_stops_after_first_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "Story A",
                }
            })))
            .respond_with(ResponseTemplate::new(400).set_body_string("nope"))
            .expect(1)
            .mount(&server)
            .await;
        // Second issue must never be attempted once the first fails.
        mount_create(&server, "Story B", "PROJ-102", "102", 0).await;

        let client = mock_client(&server.uri());
        let issues = vec![issue_spec(None, "Story A"), issue_spec(None, "Story B")];
        let yaml = run_jira_bulk_create(&client, &issues, &[], true)
            .await
            .unwrap();
        assert!(yaml.contains("issues_created: 0"), "{yaml}");
        assert!(yaml.contains("issues_failed: 1"), "{yaml}");
        assert!(yaml.contains("stopped_early: true"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_bulk_create_reports_link_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(400).set_body_string("no such link type"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let links = vec![BulkLinkSpec {
            link_type: "Nope".to_string(),
            inward: "PROJ-1".to_string(),
            outward: "PROJ-2".to_string(),
        }];
        let yaml = run_jira_bulk_create(&client, &[], &links, false)
            .await
            .unwrap();
        assert!(yaml.contains("links_failed: 1"), "{yaml}");
        assert!(yaml.contains("ok: false"), "{yaml}");
        assert!(yaml.contains("400"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_bulk_create_converts_jfm_description() {
        let server = MockServer::start().await;
        // Match on method+path only; we just need the description→ADF branch
        // in `create_one_issue` to run (the body carries the converted ADF).
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "101",
                "key": "PROJ-101",
                "self": "https://example.atlassian.net/rest/api/3/issue/101",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let issues = vec![BulkIssueSpec {
            alias: None,
            project: "PROJ".to_string(),
            summary: "With body".to_string(),
            description: Some("Hello **world**".to_string()),
            issue_type: None,
        }];
        let yaml = run_jira_bulk_create(&client, &issues, &[], false)
            .await
            .unwrap();
        assert!(yaml.contains("issues_created: 1"), "{yaml}");
        assert!(yaml.contains("PROJ-101"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_bulk_create_fail_fast_stops_after_link_failure() {
        let server = MockServer::start().await;
        // First link fails …
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .and(body_json(serde_json::json!({
                "type": {"name": "Blocks"},
                "inwardIssue": {"key": "PROJ-1"},
                "outwardIssue": {"key": "PROJ-2"},
            })))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .expect(1)
            .mount(&server)
            .await;
        // … so the second link must never be attempted under fail_fast.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .and(body_json(serde_json::json!({
                "type": {"name": "Blocks"},
                "inwardIssue": {"key": "PROJ-3"},
                "outwardIssue": {"key": "PROJ-4"},
            })))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let links = vec![link_spec("PROJ-1", "PROJ-2"), link_spec("PROJ-3", "PROJ-4")];
        let yaml = run_jira_bulk_create(&client, &[], &links, true)
            .await
            .unwrap();
        assert!(yaml.contains("links_created: 0"), "{yaml}");
        assert!(yaml.contains("links_failed: 1"), "{yaml}");
        assert!(yaml.contains("stopped_early: true"), "{yaml}");
    }

    // ── run_jira_dev ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_dev_returns_yaml_for_empty_status() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/1.0/issue/summary"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "summary": {
                    "pullrequest": {"overall": {"count": 0}, "byInstanceType": {}},
                    "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                    "repository": {"overall": {"count": 0}, "byInstanceType": {}}
                }
            })))
            .mount(&server)
            .await;
        // No providers in summary → get_dev_status falls back to "GitHub",
        // then queries the detail endpoint for each data type.
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/1.0/issue/detail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "detail": [{
                    "pullRequests": [],
                    "branches": [],
                    "repositories": []
                }]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_dev(&client, "PROJ-1").await.unwrap();
        // Empty vectors are skipped by `serde(skip_serializing_if)`, so the
        // result is an empty YAML mapping.
        assert_eq!(yaml.trim(), "{}");
    }

    #[tokio::test]
    async fn run_jira_dev_includes_populated_categories() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/1.0/issue/summary"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "summary": {
                    "pullrequest": {"overall": {"count": 0}, "byInstanceType": {}},
                    "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                    "repository": {"overall": {"count": 0}, "byInstanceType": {}}
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/1.0/issue/detail"))
            .and(query_param("dataType", "pullrequest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "detail": [{
                    "pullRequests": [{
                        "id": "#42",
                        "name": "Fix bug",
                        "status": "OPEN",
                        "url": "https://github.com/o/r/pull/42",
                        "repositoryName": "o/r",
                        "source": {"branch": "fix"},
                        "destination": {"branch": "main"}
                    }],
                    "branches": [],
                    "repositories": []
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/1.0/issue/detail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "detail": [{"pullRequests": [], "branches": [], "repositories": []}]
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_dev(&client, "PROJ-1").await.unwrap();
        assert!(yaml.contains("pull_requests"));
        assert!(yaml.contains("Fix bug"));
    }

    #[tokio::test]
    async fn run_jira_dev_propagates_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_dev(&client, "NOPE-1").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── tool_error wrapping ────────────────────────────────────────────────

    #[test]
    fn tool_error_wraps_anyhow_chain() {
        let err: anyhow::Error = anyhow::anyhow!("root").context("middle").context("top");
        let mcp = tool_error(err);
        assert!(mcp.message.contains("top"));
        assert!(mcp.message.contains("Caused by: middle"));
        assert!(mcp.message.contains("Caused by: root"));
    }

    // ── run_jira_user_search ───────────────────────────────────────────────

    #[tokio::test]
    async fn server_dc_user_search_and_get_yaml_name_users_by_user_name() {
        let server = MockServer::start().await;
        let fred = serde_json::json!({
            "name": "fred",
            "key": "JIRAUSER10100",
            "displayName": "Fred F. User",
            "active": true
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .and(query_param("username", "fr"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([fred])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .and(query_param("username", "fred"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fred.clone()))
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

        for yaml in [
            run_jira_user_search(&client, "fr", 25).await.unwrap(),
            run_jira_user_get(&client, &["fred".to_string()])
                .await
                .unwrap(),
        ] {
            assert!(yaml.contains("name: fred"), "{yaml}");
            assert!(yaml.contains("key: JIRAUSER10100"), "{yaml}");
            assert!(!yaml.contains("account_id"), "{yaml}");
        }
    }

    #[tokio::test]
    async fn run_jira_user_search_yaml_includes_account_id_and_active() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .and(query_param("query", "alice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "accountId": "abc123",
                    "displayName": "Alice Smith",
                    "emailAddress": "alice@example.com",
                    "active": true,
                    "accountType": "atlassian"
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let yaml = run_jira_user_search(&client, "alice", 25).await.unwrap();
        assert!(yaml.contains("account_id: abc123"));
        assert!(yaml.contains("display_name: Alice Smith"));
        assert!(yaml.contains("active: true"));
        assert!(yaml.contains("count: 1"));
    }

    #[tokio::test]
    async fn run_jira_user_search_no_matches_yields_empty_users() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = run_jira_user_search(&client, "nobody", 25).await.unwrap();
        assert!(yaml.contains("count: 0"));
    }

    #[tokio::test]
    async fn run_jira_user_search_propagates_403() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_jira_user_search(&client, "alice", 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── run_jira_user_assignable ───────────────────────────────────────────

    fn assignable_params() -> JiraUserAssignableParams {
        JiraUserAssignableParams {
            key: None,
            projects: None,
            query: None,
            account_id: None,
            limit: None,
        }
    }

    #[tokio::test]
    async fn run_jira_user_assignable_searches_an_issue() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", "alice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "accountId": "abc123",
                    "displayName": "Alice Smith",
                    "active": true,
                    "accountType": "atlassian"
                }
            ])))
            .expect(10)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = JiraUserAssignableParams {
            key: Some("PROJ-1".to_string()),
            query: Some("alice".to_string()),
            ..assignable_params()
        };

        let yaml = run_jira_user_assignable(&client, &params).await.unwrap();

        assert!(yaml.contains("account_id: abc123"), "{yaml}");
        assert!(yaml.contains("count: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_user_assignable_searches_several_projects_up_to_the_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/multiProjectSearch"))
            .and(query_param("projectKeys", "ONE,TWO"))
            .and(query_param("accountId", "000000000000000000abc123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "000000000000000000abc123", "displayName": "Alice", "active": true},
                {"accountId": "000000000000000000def456", "displayName": "Bob", "active": true}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        // A blank `query` is no query, so it does not clash with `account_id`.
        let params = JiraUserAssignableParams {
            projects: Some(vec!["ONE".to_string(), "TWO".to_string()]),
            query: Some(" ".to_string()),
            account_id: Some("000000000000000000abc123".to_string()),
            limit: Some(1),
            ..assignable_params()
        };

        let yaml = run_jira_user_assignable(&client, &params).await.unwrap();

        assert!(yaml.contains("count: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_user_assignable_refuses_an_account_id_that_is_not_one() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let params = JiraUserAssignableParams {
            key: Some("PROJ-1".to_string()),
            account_id: Some(" Alice Smith ".to_string()),
            ..assignable_params()
        };
        let err = run_jira_user_assignable(&client, &params)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("`account_id` \"Alice Smith\" is not an account ID: "),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        // A blank one checks no account, as before.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        let blank = JiraUserAssignableParams {
            account_id: Some(" ".to_string()),
            ..params
        };
        run_jira_user_assignable(&client, &blank).await.unwrap();
        let sent = server.received_requests().await.unwrap();
        assert!(
            !sent[0].url.query().unwrap_or("").contains("accountId"),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn run_jira_user_assignable_rejects_a_bad_combination_before_any_request() {
        let client = mock_client("http://127.0.0.1:1");
        let both_scopes = JiraUserAssignableParams {
            key: Some("PROJ-1".to_string()),
            projects: Some(vec!["PROJ".to_string()]),
            ..assignable_params()
        };
        let both_filters = JiraUserAssignableParams {
            key: Some("PROJ-1".to_string()),
            query: Some("al".to_string()),
            account_id: Some("abc123".to_string()),
            ..assignable_params()
        };
        for (params, message) in [
            (both_scopes, "Give `key` or `projects`, not both"),
            (
                assignable_params(),
                "Give `key` (an issue to assign) or `projects` (for a new issue)",
            ),
            (both_filters, "Give `query` or `account_id`, not both"),
        ] {
            let err = run_jira_user_assignable(&client, &params)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), message);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_user_assignable_handler_success_path_via_mock() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("project", "PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(10)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .jira_user_assignable(Parameters(JiraUserAssignableParams {
                projects: Some(vec!["PROJ".to_string()]),
                ..assignable_params()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    // ── run_jira_user_get ───────────────────────────────────────────────────

    #[tokio::test]
    async fn run_jira_user_get_resolves_record() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .and(query_param("accountId", "000000000000000000abc123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accountId": "000000000000000000abc123",
                "displayName": "Alice Smith",
                "active": true,
                "accountType": "atlassian"
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let ids = vec!["000000000000000000abc123".to_string()];
        let yaml = run_jira_user_get(&client, &ids).await.unwrap();
        assert!(yaml.contains("account_id: 000000000000000000abc123"));
        assert!(yaml.contains("display_name: Alice Smith"));
        assert!(yaml.contains("active: true"));
    }

    #[tokio::test]
    async fn run_jira_user_get_stubs_unknown_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let ids = vec!["00000000000000000000dead".to_string()];
        let yaml = run_jira_user_get(&client, &ids).await.unwrap();
        assert!(yaml.contains("account_id: 00000000000000000000dead"));
        assert!(yaml.contains("error:"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_user_get_handler_success_path_via_mock() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accountId": "000000000000000000abc123",
                "displayName": "Alice",
                "active": true,
                "accountType": "atlassian"
            })))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let srv = make_server();
        let result = srv
            .jira_user_get(Parameters(JiraUserGetParams {
                account_ids: vec!["000000000000000000abc123".to_string()],
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    // ── ok_text / yaml_result helpers ──────────────────────────────────────

    #[test]
    fn yaml_result_serializes_vec() {
        let v = vec![1_u32, 2, 3];
        let s = yaml_result(&v).unwrap();
        assert_eq!(s, "- 1\n- 2\n- 3\n");
    }

    #[test]
    fn ok_text_returns_success_result() {
        let result = ok_text("hello".to_string()).unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(result.content.len(), 1);
    }

    // ── dry_run (issue #1048) ───────────────────────────────────────────────
    //
    // The unreachable `http://127.0.0.1:1` client is the short-circuit proof:
    // if a branch made a network call, it would error instead of returning
    // the preview. Validation runs before the dry-run branch, so malformed ADF
    // still errors. A create dry run reads the project's issue types (issue
    // #657), so its tests mock them, and no POST.

    #[tokio::test]
    async fn run_jira_create_dry_run_returns_request_without_creating() {
        let server = MockServer::start().await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("A task".to_string()),
            description: Some("Body text".to_string()),
            issue_type: Some("Task".to_string()),
            custom_fields: None,
            dry_run: true,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("path: /rest/api/3/issue"));
        assert!(yaml.contains("summary: A task"));
        assert!(yaml.contains("PROJ"));
    }

    /// Mocks a `Sub-task` create screen that requires `Team`, and the create.
    async fn mount_team_screen(server: &MockServer) {
        crate::test_support::mount_create_screen(
            server,
            "PROJ",
            "Sub-task",
            serde_json::json!({
                "parent": {"name": "Parent", "schema": {"type": "issuelink", "system": "parent"}},
                "customfield_1": {"name": "Team", "required": true, "schema": {"type": "string"}},
                "summary": {"name": "Summary", "required": true, "schema": {"type": "string"}}
            }),
        )
        .await;
        crate::test_support::mount_issue_place(server, "PROJ-1", "Task").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(
                serde_json::json!({"fields": {"issuetype": {"name": "Sub-task"}}}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_jira_create_checks_required_fields_and_sends_the_sites_type_name() {
        // Issues rust-works/jiraiya#673 and #675.
        let server = MockServer::start().await;
        mount_team_screen(&server).await;
        let client = mock_client(&server.uri());
        let params = |custom_fields: serde_json::Value, dry_run| JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("S".to_string()),
            description: None,
            issue_type: Some("sub-task".to_string()),
            custom_fields: Some(serde_json::from_value(custom_fields).unwrap()),
            dry_run,
        };
        let parent = serde_json::json!({"parent": "PROJ-1"});
        let both = serde_json::json!({"parent": "PROJ-1", "Team": "Red"});

        let err = run_jira_create(&client, &params(parent.clone(), true))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("leaves empty: \"Team\" (customfield_1)"),
            "{err}"
        );
        let preview = run_jira_create(&client, &params(both.clone(), true))
            .await
            .unwrap();
        assert!(preview.contains("name: Sub-task"), "{preview}");
        let mut blank = params(both.clone(), true);
        blank.summary = Some("  ".to_string());
        let err = run_jira_create(&client, &blank).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("leaves empty: \"Summary\" (summary)"),
            "{err}"
        );
        let created = run_jira_create(&client, &params(both, false))
            .await
            .unwrap();
        assert!(created.contains("PROJ-100"), "{created}");

        let doc = "---\ntype: jira\nproject: PROJ\nsummary: S\nissue_type: SUB-TASK\n\
                   parent: PROJ-1\ncustom_fields:\n  Team: Red\n---\n";
        let mut document = jira_create_doc_params(doc, None);
        document.dry_run = true;
        let preview = run_jira_create(&client, &document).await.unwrap();
        assert!(preview.contains("name: Sub-task"), "{preview}");
        document.dry_run = false;
        let created = run_jira_create(&client, &document).await.unwrap();
        assert!(created.contains("PROJ-100"), "{created}");
    }

    #[tokio::test]
    async fn run_jira_create_dry_run_still_validates_adf() {
        let client = mock_client("http://127.0.0.1:1");
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("Title".to_string()),
            description: Some(BAD_ADF_JFM.to_string()),
            issue_type: Some("Task".to_string()),
            custom_fields: None,
            dry_run: true,
        };
        let err = run_jira_create(&client, &params).await.unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"));
    }

    #[tokio::test]
    async fn run_jira_create_dry_run_resolves_custom_fields_into_preview() {
        // A dry-run with custom fields still resolves them against createmeta
        // (a read) and includes the resolved id/value in the previewed payload,
        // but performs no create POST — only the GET mock is mounted, so a POST
        // would surface a wiremock unmatched-request panic.
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Epic",
            serde_json::json!({
                "customfield_10001": {
                    "name": "Planned / Unplanned Work",
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                    }
                }
            }),
        )
        .await;

        let client = mock_client(&server.uri());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert(
            "Planned / Unplanned Work".to_string(),
            serde_json::Value::String("Unplanned".to_string()),
        );
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("An epic".to_string()),
            description: None,
            issue_type: Some("Epic".to_string()),
            custom_fields: Some(fields),
            dry_run: true,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("customfield_10001"));
        assert!(yaml.contains("Unplanned"));
    }

    #[tokio::test]
    async fn run_jira_write_dry_run_returns_request_without_calling_api() {
        let client = mock_client("http://127.0.0.1:1");
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "priority".to_string(),
            serde_json::json!({ "name": "High" }),
        );
        let yaml = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some("New body\n"),
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            true,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: PUT"));
        assert!(yaml.contains("path: /rest/api/3/issue/PROJ-1"));
        assert!(yaml.contains("description"));
        assert!(yaml.contains("priority"));
        assert!(yaml.contains("High"));
    }

    #[tokio::test]
    async fn a_create_dry_run_refuses_a_subtask_without_a_parent() {
        // Issue #657, with typed parameters and with a document.
        let server = MockServer::start().await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        let doc = "---\ntype: jira\nproject: PROJ\nsummary: S\nissue_type: Sub-task\n---\n\nB\n";
        for params in [
            jira_create_params(Some("PROJ"), Some("S"), None, Some("Sub-task")),
            jira_create_doc_params(doc, None),
        ] {
            let params = JiraCreateParams {
                dry_run: true,
                ..params
            };
            let err = run_jira_create(&client, &params).await.unwrap_err();
            assert!(
                err.to_string().contains("a new Sub-task needs a parent"),
                "{err:#}"
            );
        }
    }

    /// Mocks sub-task `PROJ-2`: its edit screen, which requires the parent and
    /// offers a standard type, the issue and its project. No PUT is mocked.
    async fn mount_subtask(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "parent": {"name": "Parent", "required": true,
                        "schema": {"type": "issuelink", "system": "parent"}},
                    "issuetype": {"name": "Issue Type", "schema": {"type": "issuetype"},
                        "allowedValues": [{"name": "Task"}]}
                }
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-2",
                "fields": {"summary": "Sub", "issuetype": {"name": "Sub-task"}}
            })))
            .mount(server)
            .await;
        crate::test_support::mount_project_types(server, "PROJ").await;
    }

    #[tokio::test]
    async fn a_parent_removal_is_checked_against_the_screen_as_it_is_now() {
        // The cached screen is the sub-task's; the issue has since been made a
        // standard one, whose parent may be removed.
        let server = MockServer::start().await;
        let screen = |required| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"parent": {"name": "Parent", "required": required,
                    "schema": {"type": "issuelink", "system": "parent"}}}
            }))
        };
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2/editmeta"))
            .respond_with(screen(true))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2/editmeta"))
            .respond_with(screen(false))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cache = mock_cache();
        cache.editmeta(&client, "PROJ-2").await.unwrap();

        let fields = edit_fields(&[("Parent", serde_json::Value::Null)]);
        run_jira_edit(&client, &cache, "PROJ-2", &fields, true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_write_or_edit_of_what_a_subtask_cannot_take_is_refused() {
        // Issue #654: `fields` are passed through, and a dry run passed what
        // Jira refuses.
        let server = MockServer::start().await;
        mount_subtask(&server).await;
        let client = mock_client(&server.uri());
        let url = "https://example.atlassian.net/browse/PROJ-1";
        for (field, value, wanted) in [
            (
                "parent",
                serde_json::Value::Null,
                "`parent` is required on PROJ-2's edit screen",
            ),
            (
                "parent",
                serde_json::json!({"key": url}),
                "`parent` takes an issue key, not a URL",
            ),
            (
                "issuetype",
                serde_json::json!({"name": "Task"}),
                "jira move PROJ-2 --project PROJ --type Task",
            ),
        ] {
            let fields = edit_fields(&[(field, value)]);
            for dry_run in [true, false] {
                let err = run_jira_write(
                    &client,
                    &mock_cache(),
                    "PROJ-2",
                    None,
                    ReadFormat::Jfm,
                    None,
                    None,
                    Some(&fields),
                    dry_run,
                    false,
                )
                .await
                .unwrap_err();
                assert!(format!("{err:#}").contains(wanted), "{fields:?}: {err:#}");
            }
        }
        for (value, wanted) in [
            (
                serde_json::Value::Null,
                "`parent` is required on PROJ-2's edit screen",
            ),
            (
                serde_json::json!(url),
                "`parent` takes an issue key, not a URL",
            ),
        ] {
            let fields = edit_fields(&[("Parent", value)]);
            let err = run_jira_edit(&client, &mock_cache(), "PROJ-2", &fields, true)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(wanted), "{fields:?}: {err:#}");
        }
    }

    #[tokio::test]
    async fn write_and_edit_dry_runs_read_a_new_parent() {
        // Issue rust-works/jiraiya#674.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"parent": {
                    "name": "Parent", "schema": {"type": "issuelink", "system": "parent"}
                }}
            })))
            .mount(&server)
            .await;
        crate::test_support::mount_issue_place(&server, "PROJ-1", "Task").await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Epic").await;
        crate::test_support::mount_issue_place(&server, "PROJ-3", "Story").await;
        let client = mock_client(&server.uri());
        let write = |fields: std::collections::BTreeMap<String, serde_json::Value>, dry_run| {
            let client = &client;
            async move {
                run_jira_write(
                    client,
                    &mock_cache(),
                    "PROJ-1",
                    None,
                    ReadFormat::Jfm,
                    None,
                    None,
                    Some(&fields),
                    dry_run,
                    false,
                )
                .await
            }
        };
        let parent = |value: serde_json::Value| edit_fields(&[("parent", value)]);

        let preview = write(parent(serde_json::json!({"key": "PROJ-2"})), true)
            .await
            .unwrap();
        assert!(preview.contains("PROJ-2"), "{preview}");
        let err = write(parent(serde_json::json!({"key": "PROJ-3"})), true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("one level above"), "{err}");
        // Text is refused by the write too, as Jira refuses it.
        for dry_run in [true, false] {
            let err = write(parent(serde_json::json!("PROJ-2")), dry_run)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("takes an object"), "{err}");
        }

        let fields = edit_fields(&[("Parent", serde_json::json!("PROJ-2"))]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, true)
            .await
            .unwrap();
        let fields = edit_fields(&[("Parent", serde_json::json!("PROJ-3"))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("one level above"), "{err}");

        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn run_jira_write_dry_run_still_validates_adf() {
        let client = mock_client("http://127.0.0.1:1");
        let err = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            Some(BAD_ADF_JFM),
            ReadFormat::Jfm,
            None,
            None,
            None,
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"));
    }

    #[tokio::test]
    async fn run_jira_create_dry_run_without_description_omits_body() {
        // Exercises the `adf` is `None` path of the create dry-run branch
        // (no `description` key in the previewed payload).
        let server = MockServer::start().await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        let params = JiraCreateParams {
            format: None,
            description_path: None,
            document_path: None,
            document: None,
            project: Some("PROJ".to_string()),
            summary: Some("Terse".to_string()),
            description: None,
            issue_type: Some("Task".to_string()),
            custom_fields: None,
            dry_run: true,
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("summary: Terse"));
        assert!(!yaml.contains("description"));
    }

    #[tokio::test]
    async fn run_jira_create_dry_run_from_document_previews_without_creating() {
        // Document-mode dry-run resolves the JFM frontmatter (including labels)
        // and previews the create, reading only the issue types.
        let server = MockServer::start().await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        let client = mock_client(&server.uri());
        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-7\nsummary: Round-tripped\nlabels:\n  - backend\n---\n\nBody from document\n";
        let params = JiraCreateParams {
            dry_run: true,
            ..jira_create_doc_params(doc, None)
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("summary: Round-tripped"));
        // Project derives from the `key: PROJ-7` frontmatter; labels flow through.
        assert!(yaml.contains("PROJ"));
        assert!(yaml.contains("backend"));
    }

    #[tokio::test]
    async fn run_jira_write_dry_run_fields_only_omits_description() {
        // Exercises the `adf` is `None` path of the write dry-run branch:
        // a fields-only update previews without a `description` key.
        let client = mock_client("http://127.0.0.1:1");
        let mut extras = std::collections::BTreeMap::new();
        extras.insert(
            "priority".to_string(),
            serde_json::json!({ "name": "High" }),
        );
        let yaml = run_jira_write(
            &client,
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&extras),
            true,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("method: PUT"));
        assert!(yaml.contains("priority"));
        assert!(!yaml.contains("description"));
    }

    // ── Server/Data Center (#337) ──────────────────────────────────────────

    fn pat_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            base_url,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    fn assert_rich_text_refusal(err: &anyhow::Error) {
        use crate::atlassian::jira_deployment::ServerDcUnsupported;
        assert_eq!(
            err.downcast_ref::<ServerDcUnsupported>().map(|e| e.gap),
            Some(ServerDcGap::RichText),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn issue_writes_and_their_dry_runs_are_refused_with_a_pat() {
        let server = MockServer::start().await;
        let client = pat_client(&server.uri());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert(
            "priority".to_string(),
            serde_json::json!({ "name": "High" }),
        );
        for dry_run in [false, true] {
            let params = JiraCreateParams {
                dry_run,
                ..jira_create_params(Some("PROJ"), Some("A task"), None, Some("Task"))
            };
            assert_rich_text_refusal(&run_jira_create(&client, &params).await.unwrap_err());
            // A document whose custom fields need the create screen is
            // refused before that screen is read.
            let document = "---\ntype: jira\nproject: PROJ\nsummary: A task\nissue_type: Task\n\
                            custom_fields:\n  Team: Red\n---\n\nBody\n";
            let params = JiraCreateParams {
                dry_run,
                ..jira_create_doc_params(document, None)
            };
            assert_rich_text_refusal(&run_jira_create(&client, &params).await.unwrap_err());
            assert_rich_text_refusal(
                &run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, dry_run)
                    .await
                    .unwrap_err(),
            );
        }
        assert_rich_text_refusal(
            &run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                None,
                ReadFormat::Jfm,
                None,
                None,
                Some(&fields),
                true,
                false,
            )
            .await
            .unwrap_err(),
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The assignee does not change that (issue #986): a document with one
    /// is refused as a rich-text write or create, before the assignee is
    /// looked up.
    #[tokio::test]
    async fn a_document_with_an_assignee_is_refused_with_a_pat_before_any_request() {
        let server = MockServer::start().await;
        let client = pat_client(&server.uri());
        let created = "---\ntype: jira\nproject: PROJ\nsummary: A task\nissue_type: Task\n\
                       assignee: Alice Example\n---\n\nBody\n";
        let written = "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: A task\n\
                       assignee: Alice Example\n---\n\nBody\n";
        for dry_run in [false, true] {
            let params = JiraCreateParams {
                dry_run,
                ..jira_create_doc_params(created, None)
            };
            assert_rich_text_refusal(&run_jira_create(&client, &params).await.unwrap_err());
            let err = run_jira_write(
                &client,
                &mock_cache(),
                "PROJ-1",
                Some(written),
                ReadFormat::Jfm,
                None,
                None,
                None,
                dry_run,
                false,
            )
            .await
            .unwrap_err();
            assert_rich_text_refusal(&err);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── user-valued custom fields by account ID (issue #374) ──

    /// Invented account IDs.
    const CAROL_ID: &str = "123456:00000000-0000-0000-0000-00000000000d";
    const DAN_ID: &str = "123456:00000000-0000-0000-0000-00000000000e";

    /// The fields of a screen with the user picker `Reviewer` and the
    /// multi-user picker `Approvers`.
    fn user_screen() -> serde_json::Value {
        let types = "com.atlassian.jira.plugin.system.customfieldtypes";
        serde_json::json!({
            "customfield_20": {"name": "Reviewer",
                "schema": {"type": "user", "custom": format!("{types}:userpicker")}},
            "customfield_21": {"name": "Approvers",
                "schema": {"type": "array", "items": "user",
                    "custom": format!("{types}:multiuserpicker")}}
        })
    }

    #[tokio::test]
    async fn run_jira_write_sets_a_changed_user_field_by_account_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "T",
                    "customfield_20": {"accountId": CAROL_ID, "displayName": "Carol Example",
                        "accountType": "atlassian"}
                },
                "names": {"customfield_20": "Reviewer"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": user_screen()})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "customfield_20": {"accountId": DAN_ID},
                    "customfield_21": [{"accountId": CAROL_ID}, {"accountId": DAN_ID}],
                    "description": adf_paragraph("Body")
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let content = format!(
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\ncustom_fields:\n  \
             Reviewer:\n    name: Dan Example\n    account_id: {DAN_ID}\n  Approvers: \
             '{CAROL_ID}, {DAN_ID}'\n---\n\nBody\n"
        );
        write_content(&server, &content, false).await.unwrap();
    }

    #[tokio::test]
    async fn run_jira_edit_sets_a_user_field_by_account_id_and_refuses_a_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": user_screen()})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "customfield_20": {"accountId": CAROL_ID},
                    "customfield_21": [{"accountId": DAN_ID}]
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let fields = edit_fields(&[
            ("Reviewer", serde_json::json!(CAROL_ID)),
            (
                "Approvers",
                serde_json::json!([{"name": "Dan Example", "account_id": DAN_ID}]),
            ),
        ]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();

        let fields = edit_fields(&[("Reviewer", serde_json::json!("Carol Example"))]);
        let err = run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"Carol Example\" is not an account ID"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn run_jira_create_sets_a_user_field_by_account_id() {
        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", user_screen()).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(serde_json::json!({
                "fields": {
                    "customfield_20": {"accountId": CAROL_ID},
                    "customfield_21": [{"accountId": DAN_ID}]
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100", "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        // From a document, as a read writes the users.
        let doc = format!(
            "---\ntype: jira\nproject: PROJ\nsummary: S\nissue_type: Task\ncustom_fields:\n  \
             Reviewer:\n    name: Carol Example\n    account_id: {CAROL_ID}\n  \
             Approvers:\n  - name: Dan Example\n    account_id: {DAN_ID}\n---\n\nBody\n"
        );
        let yaml = run_jira_create(&client, &jira_create_doc_params(&doc, None))
            .await
            .unwrap();
        assert!(yaml.contains("PROJ-100"), "{yaml}");
        // From `custom_fields`, by the ID alone.
        let params = JiraCreateParams {
            custom_fields: Some(std::collections::BTreeMap::from([
                ("Reviewer".to_string(), serde_json::json!(CAROL_ID)),
                ("Approvers".to_string(), serde_json::json!([DAN_ID])),
            ])),
            ..jira_create_params(Some("PROJ"), Some("S"), Some("Body"), Some("Task"))
        };
        let yaml = run_jira_create(&client, &params).await.unwrap();
        assert!(yaml.contains("PROJ-100"), "{yaml}");
    }

    #[tokio::test]
    async fn run_jira_transition_sets_user_fields_by_user_name_with_a_pat() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [{"id": "21", "name": "Resolve", "hasScreen": true,
                    "fields": user_screen()}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .and(body_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {
                    "customfield_20": {"name": "jsmith"},
                    "customfield_21": [{"name": "ann"}, {"name": "12345"}]
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        let fields = edit_fields(&[
            ("Reviewer", serde_json::json!({"name": "jsmith"})),
            ("Approvers", serde_json::json!(["ann", 12345])),
        ]);
        let preview = run_jira_transition_dry_run(
            &client,
            "PROJ-1",
            Some("Resolve"),
            None,
            None,
            None,
            Some(&fields),
            false,
        )
        .await
        .unwrap();
        assert!(preview.contains("name: jsmith"), "{preview}");
        assert!(!preview.contains("accountId"), "{preview}");

        run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            None,
            None,
            None,
            Some(&fields),
            false,
        )
        .await
        .unwrap();
    }

    // ── an unchanged description (issue #486) ─────────────────────────

    /// Writes `content` to an issue labelled `old` whose description is
    /// `description`. Returns the result and the fields of each PUT sent.
    async fn write_over_description(
        description: Option<serde_json::Value>,
        content: &str,
        dry_run: bool,
    ) -> (String, Vec<serde_json::Value>) {
        let server = MockServer::start().await;
        let mut fields = serde_json::json!({"summary": "T", "labels": ["old"]});
        if let Some(description) = description {
            fields["description"] = description;
        }
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "PROJ-1", "fields": fields})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let report = write_content(&server, content, dry_run).await.unwrap();
        let puts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["fields"].clone())
            .collect();
        (report, puts)
    }

    /// A document for PROJ-1 with `labels` and `body`.
    fn labelled_document(labels: &str, body: &str) -> String {
        format!("---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\nlabels: [{labels}]\n---\n\n{body}")
    }

    /// `Body` as Jira stores it, with an attribute the server fills in.
    fn stored_body() -> serde_json::Value {
        serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "attrs": {"localId": ""},
             "content": [{"type": "text", "text": "Body"}]}
        ]})
    }

    #[tokio::test]
    async fn run_jira_write_of_an_unchanged_document_sends_nothing() {
        let (report, puts) = write_over_description(
            Some(stored_body()),
            &labelled_document("old", "Body\n"),
            false,
        )
        .await;
        assert!(puts.is_empty(), "{puts:?}");
        assert_eq!(
            report,
            "No writable changes for PROJ-1; nothing was sent.\nchanges: []\n"
        );

        let (report, puts) = write_over_description(
            Some(stored_body()),
            &labelled_document("old", "Body\n"),
            true,
        )
        .await;
        assert!(puts.is_empty(), "{puts:?}");
        assert!(
            report.starts_with("No writable changes for PROJ-1; nothing would be sent.\n"),
            "{report}"
        );
    }

    #[tokio::test]
    async fn run_jira_write_leaves_an_unchanged_description_out() {
        let (report, puts) = write_over_description(
            Some(stored_body()),
            &labelled_document("new", "Body\n"),
            false,
        )
        .await;
        assert_eq!(puts, [serde_json::json!({"labels": ["new"]})]);
        assert!(!report.contains("description"), "{report}");

        let (preview, puts) = write_over_description(
            Some(stored_body()),
            &labelled_document("new", "Body\n"),
            true,
        )
        .await;
        assert!(puts.is_empty());
        let yaml: serde_norway::Value = serde_norway::from_str(&preview).unwrap();
        assert!(
            yaml["body"]["fields"].get("description").is_none(),
            "{preview}"
        );
        assert!(yaml["body"]["fields"].get("labels").is_some(), "{preview}");
    }

    #[tokio::test]
    async fn run_jira_write_leaves_a_missing_description_missing() {
        let (_, puts) = write_over_description(None, &labelled_document("new", ""), false).await;
        assert_eq!(puts, [serde_json::json!({"labels": ["new"]})]);
    }

    #[tokio::test]
    async fn run_jira_write_lists_a_changed_description() {
        let (report, puts) =
            write_over_description(None, &labelled_document("old", "New\n"), false).await;
        assert_eq!(
            puts,
            [serde_json::json!({"description": adf_paragraph("New")})]
        );
        assert!(
            report.contains("description: (none) -> (rewritten from the body)"),
            "{report}"
        );

        let (preview, _) =
            write_over_description(Some(stored_body()), &labelled_document("old", ""), true).await;
        let yaml: serde_norway::Value = serde_norway::from_str(&preview).unwrap();
        assert_eq!(
            yaml["body"]["fields"]["description"]["content"],
            serde_norway::Value::Sequence(Vec::new()),
            "{preview}"
        );
        assert!(
            preview.contains("description: (rich text) -> (none)"),
            "{preview}"
        );
    }

    // ── an unchanged description without a document (rust-works/jiraiya#544) ──

    /// Raw ADF and plain markdown saying `Body`, each with its `format`.
    const BODY_CONTENT: [(&str, &str); 2] = [
        (
            r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Body"}]}]}"#,
            "adf",
        ),
        ("Body\n", "jfm"),
    ];

    /// Mounts PROJ-1 with the description `description` (`Null` for none),
    /// and a PUT that succeeds.
    async fn mount_description(description: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"key": "PROJ-1", "fields": {"description": description}}),
            ))
            .mount(&server)
            .await;
        mount_put(&server).await;
        server
    }

    async fn mount_put(server: &MockServer) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    /// Writes `content` to PROJ-1 on `server`, with `assignee`.
    async fn write_plain(
        server: &MockServer,
        content: &str,
        format: &str,
        assignee: Option<&str>,
        dry_run: bool,
    ) -> String {
        run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            Some(content),
            ReadFormat::parse(Some(format)).unwrap(),
            assignee,
            None,
            None,
            dry_run,
            false,
        )
        .await
        .unwrap()
    }

    /// The method of each request, in order, and the fields of each PUT.
    async fn traffic(server: &MockServer) -> (Vec<String>, Vec<serde_json::Value>) {
        let requests = server.received_requests().await.unwrap();
        let methods = requests.iter().map(|r| r.method.to_string()).collect();
        let puts = requests
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["fields"].clone())
            .collect();
        (methods, puts)
    }

    #[tokio::test]
    async fn run_jira_write_of_identical_plain_content_sends_nothing() {
        let empty = r#"{"version":1,"type":"doc","content":[]}"#;
        let cases = BODY_CONTENT
            .map(|(content, format)| (stored_body(), content, format))
            .into_iter()
            .chain([
                (serde_json::Value::Null, empty, "adf"),
                // As `jira_read` gives it, in ADF.
                (serde_json::Value::Null, "null", "adf"),
                (serde_json::Value::Null, "", "jfm"),
            ]);
        for (stored, content, format) in cases {
            let server = mount_description(stored).await;
            for (dry_run, would) in [(false, "was"), (true, "would be")] {
                let report = write_plain(&server, content, format, None, dry_run).await;
                assert_eq!(
                    report,
                    format!("No writable changes for PROJ-1; nothing {would} sent.\nchanges: []\n")
                );
            }
            assert_eq!(traffic(&server).await.0, ["GET", "GET"], "{content}");
        }
    }

    #[tokio::test]
    async fn run_jira_write_sends_different_plain_content() {
        let empty = r#"{"version":1,"type":"doc","content":[]}"#;
        let cases = BODY_CONTENT
            .map(|(content, format)| (serde_json::Value::Null, content, format))
            .into_iter()
            .chain([
                (stored_body(), empty, "adf"),
                (stored_body(), "", "jfm"),
                (stored_body(), "Other\n", "jfm"),
            ]);
        for (stored, content, format) in cases {
            let server = mount_description(stored).await;
            let report = write_plain(&server, content, format, None, false).await;
            assert_eq!(report, "Updated PROJ-1.\n");
            let (methods, puts) = traffic(&server).await;
            assert_eq!(methods, ["GET", "PUT"], "{content}");
            assert!(puts[0]["description"].is_object(), "{puts:?}");
        }
    }

    #[tokio::test]
    async fn run_jira_write_leaves_identical_plain_content_out_beside_a_field() {
        const ID: &str = "000000000000000000000abc";
        let assignee = serde_json::json!({"assignee": {"accountId": ID}});
        for (content, format) in BODY_CONTENT {
            let server = mount_description(stored_body()).await;
            let preview = write_plain(&server, content, format, Some(ID), true).await;
            let yaml: serde_norway::Value = serde_norway::from_str(&preview).unwrap();
            assert!(
                yaml["body"]["fields"].get("description").is_none(),
                "{preview}"
            );
            let report = write_plain(&server, content, format, Some(ID), false).await;
            assert_eq!(report, "Updated PROJ-1.\n");
            assert_eq!(traffic(&server).await.1, std::slice::from_ref(&assignee));
        }
    }

    #[tokio::test]
    async fn run_jira_write_sends_plain_content_when_the_issue_cannot_be_read() {
        // Leaving it out by mistake would lose a change.
        for (content, format) in BODY_CONTENT {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(403))
                .mount(&server)
                .await;
            mount_put(&server).await;
            let (preview, warned) = crate::atlassian::warnings::collect(write_plain(
                &server, content, format, None, true,
            ))
            .await;
            assert!(preview.contains("description:"), "{preview}");
            assert!(
                warned[0].starts_with("PROJ-1 was not read, so the description was not compared"),
                "{warned:?}"
            );
            let report = write_plain(&server, content, format, None, false).await;
            assert_eq!(report, "Updated PROJ-1.\n");
            let (methods, puts) = traffic(&server).await;
            assert_eq!(methods, ["GET", "GET", "PUT"]);
            assert_eq!(
                puts,
                [serde_json::json!({"description": adf_paragraph("Body")})]
            );
        }
    }

    // ── an unchanged description given as a field (rust-works/jiraiya#650) ──

    /// Mounts an edit screen of PROJ-1 with the description and labels.
    async fn mount_description_screen(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"fields": {
                    "description": {"name": "Description",
                        "schema": {"type": "string", "system": "description"}},
                    "labels": {"name": "Labels",
                        "schema": {"type": "array", "items": "string", "system": "labels"}}
                }})),
            )
            .mount(server)
            .await;
    }

    /// `jira_write` of `fields` alone to PROJ-1 on `server`.
    async fn write_fields(
        server: &MockServer,
        fields: &[(&str, serde_json::Value)],
        dry_run: bool,
    ) -> String {
        run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&edit_fields(fields)),
            dry_run,
            false,
        )
        .await
        .unwrap()
    }

    /// `jira_edit` of `fields` on PROJ-1 on `server`, with its report as YAML.
    async fn edit_report(
        server: &MockServer,
        fields: &[(&str, serde_json::Value)],
        dry_run: bool,
    ) -> serde_norway::Value {
        let report = run_jira_edit(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            &edit_fields(fields),
            dry_run,
        )
        .await
        .unwrap();
        serde_norway::from_str(&report).unwrap()
    }

    /// Descriptions that say what the stored one does.
    fn identical_descriptions() -> Vec<(serde_json::Value, serde_json::Value)> {
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        vec![
            (stored_body(), adf_paragraph("Body")),
            (stored_body(), serde_json::json!("Body")),
            (serde_json::Value::Null, serde_json::Value::Null),
            (serde_json::Value::Null, serde_json::json!("")),
            (serde_json::Value::Null, empty),
        ]
    }

    /// Descriptions that do not.
    fn different_descriptions() -> Vec<(serde_json::Value, serde_json::Value)> {
        vec![
            (serde_json::Value::Null, adf_paragraph("Body")),
            (stored_body(), serde_json::json!("Other")),
            (stored_body(), serde_json::Value::Null),
        ]
    }

    /// The GETs of the issue itself, and the fields of each PUT.
    async fn issue_reads_and_puts(server: &MockServer) -> (usize, Vec<serde_json::Value>) {
        let reads = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::GET)
            .filter(|r| r.url.path() == "/rest/api/3/issue/PROJ-1")
            .count();
        (reads, traffic(server).await.1)
    }

    #[tokio::test]
    async fn run_jira_write_of_an_identical_description_field_sends_nothing() {
        for (stored, given) in identical_descriptions() {
            let server = mount_description(stored).await;
            mount_description_screen(&server).await;
            let fields = [("description", given.clone())];
            for (dry_run, would) in [(false, "was"), (true, "would be")] {
                assert_eq!(
                    write_fields(&server, &fields, dry_run).await,
                    format!("No writable changes for PROJ-1; nothing {would} sent.\nchanges: []\n"),
                    "{given}"
                );
            }
            assert_eq!(issue_reads_and_puts(&server).await, (2, vec![]), "{given}");
        }
    }

    #[tokio::test]
    async fn run_jira_write_sends_a_different_description_field() {
        for (stored, given) in different_descriptions() {
            let server = mount_description(stored).await;
            mount_description_screen(&server).await;
            let report = write_fields(&server, &[("description", given.clone())], false).await;
            assert_eq!(report, "Updated PROJ-1.\n");
            let (reads, puts) = issue_reads_and_puts(&server).await;
            assert_eq!(reads, 1, "{given}");
            assert!(puts[0].get("description").is_some(), "{puts:?}");
        }
    }

    #[tokio::test]
    async fn run_jira_write_leaves_an_identical_description_field_out_beside_another() {
        let server = mount_description(stored_body()).await;
        let fields = [
            ("description", adf_paragraph("Body")),
            ("labels", serde_json::json!(["a"])),
        ];
        let preview = write_fields(&server, &fields, true).await;
        let yaml: serde_norway::Value = serde_norway::from_str(&preview).unwrap();
        assert!(
            yaml["body"]["fields"].get("description").is_none(),
            "{preview}"
        );
        assert_eq!(
            write_fields(&server, &fields, false).await,
            "Updated PROJ-1.\n"
        );
        assert_eq!(
            traffic(&server).await.1,
            [serde_json::json!({"labels": ["a"]})]
        );
    }

    #[tokio::test]
    async fn run_jira_write_does_not_compare_a_description_field_that_is_not_adf() {
        // Jira judges it.
        let server = mount_description(stored_body()).await;
        write_fields(&server, &[("description", serde_json::json!(5))], false).await;
        assert_eq!(
            issue_reads_and_puts(&server).await,
            (0, vec![serde_json::json!({"description": 5})])
        );
    }

    #[tokio::test]
    async fn run_jira_edit_of_an_identical_description_sends_nothing() {
        for (stored, given) in identical_descriptions() {
            let server = mount_description(stored).await;
            mount_description_screen(&server).await;
            for dry_run in [false, true] {
                let report = edit_report(&server, &[("Description", given.clone())], dry_run).await;
                let expected: serde_norway::Value = serde_norway::from_str(
                    "status: ok\nkey: PROJ-1\nupdated_fields: []\nunchanged_fields:\n- description\n",
                )
                .unwrap();
                assert_eq!(report, expected, "{given}");
            }
            assert_eq!(issue_reads_and_puts(&server).await, (2, vec![]), "{given}");
        }
    }

    #[tokio::test]
    async fn run_jira_edit_sends_a_different_description() {
        for (stored, given) in different_descriptions() {
            let server = mount_description(stored).await;
            mount_description_screen(&server).await;
            let report = edit_report(&server, &[("Description", given.clone())], false).await;
            assert_eq!(report["updated_fields"][0].as_str(), Some("description"));
            assert!(report.get("unchanged_fields").is_none(), "{report:?}");
            let (reads, puts) = issue_reads_and_puts(&server).await;
            assert_eq!(reads, 1, "{given}");
            assert!(puts[0].get("description").is_some(), "{puts:?}");
        }
    }

    #[tokio::test]
    async fn run_jira_edit_leaves_an_identical_description_out_beside_a_field() {
        let server = mount_description(stored_body()).await;
        mount_description_screen(&server).await;
        let fields = [
            ("Description", serde_json::json!("Body")),
            ("Labels", serde_json::json!(["a"])),
        ];
        let preview = edit_report(&server, &fields, true).await;
        assert!(
            preview["body"]["fields"].get("description").is_none(),
            "{preview:?}"
        );
        assert_eq!(preview["unchanged_fields"][0].as_str(), Some("description"));
        let report = edit_report(&server, &fields, false).await;
        assert_eq!(report["updated_fields"][0].as_str(), Some("labels"));
        assert_eq!(report["unchanged_fields"][0].as_str(), Some("description"));
        assert_eq!(
            traffic(&server).await.1,
            [serde_json::json!({"labels": ["a"]})]
        );
    }

    #[tokio::test]
    async fn run_jira_edit_sends_a_description_when_the_issue_cannot_be_read() {
        let server = MockServer::start().await;
        mount_description_screen(&server).await;
        mount_put(&server).await;
        let fields = [("Description", serde_json::json!("Body"))];
        let (report, warned) =
            crate::atlassian::warnings::collect(edit_report(&server, &fields, false)).await;
        assert_eq!(report["updated_fields"][0].as_str(), Some("description"));
        assert!(
            warned[0].starts_with("PROJ-1 was not read, so the description was not compared"),
            "{warned:?}"
        );
        assert_eq!(
            traffic(&server).await.1,
            [serde_json::json!({"description": adf_paragraph("Body")})]
        );
    }

    #[tokio::test]
    async fn run_jira_write_of_plain_content_is_refused_with_a_pat_before_any_request() {
        let server = MockServer::start().await;
        for (content, format) in BODY_CONTENT {
            for dry_run in [false, true] {
                let err = run_jira_write(
                    &pat_client(&server.uri()),
                    &mock_cache(),
                    "PROJ-1",
                    Some(content),
                    ReadFormat::parse(Some(format)).unwrap(),
                    None,
                    None,
                    None,
                    dry_run,
                    false,
                )
                .await
                .unwrap_err();
                assert_rich_text_refusal(&err);
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// `jira_write` refuses a rendered Confluence read in either format,
    /// before any request (rust-works/jiraiya#448).
    #[tokio::test]
    async fn run_jira_write_refuses_adf_that_breaks_the_schema() {
        let server = MockServer::start().await;
        let error = run_jira_write(
            &mock_client(&server.uri()),
            &CatalogueCache::default(),
            "PROJ-1",
            Some(r#"{"version":1,"type":"doc","content":[{"type":"text","text":"x"}]}"#),
            ReadFormat::Adf,
            None,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("ADF"), "{error:#}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_write_refuses_a_rendered_read() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        for format in [ReadFormat::Jfm, ReadFormat::Adf] {
            let error = run_jira_write(
                &client,
                &CatalogueCache::default(),
                "PROJ-1",
                Some("---\ntype: confluence-rendered\nread_only: true\n---\n\ntext\n"),
                format,
                None,
                None,
                None,
                false,
                false,
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains("rendered, read-only view"),
                "{error:#}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Issue rust-works/jiraiya#633: each tool that sends a comment refuses a
    /// blank one, naming the parameter or file, before any request.
    #[tokio::test(flavor = "current_thread")]
    async fn comment_tools_refuse_a_blank_body_before_any_request() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blank.md");
        std::fs::write(&file, "\n  \n").unwrap();
        let path = file.to_str().unwrap();
        let tools = JiraiyaServer::new();
        let refusal = |input: &str| {
            format!(
                "The comment body from {input} is blank: it holds no text or other content, so \
                 nothing was sent"
            )
        };

        for (field, value, input) in [
            ("body", "", "`body`".to_string()),
            ("body_path", path, format!("the `body_path` file {path}")),
        ] {
            let add = tools
                .jira_comment(Parameters(
                    serde_json::from_value(
                        serde_json::json!({"key": "PROJ-1", "action": "add", field: value}),
                    )
                    .unwrap(),
                ))
                .await;
            let edit = tools
                .jira_comment_edit(Parameters(
                    serde_json::from_value(
                        serde_json::json!({"key": "PROJ-1", "comment_id": "100", field: value}),
                    )
                    .unwrap(),
                ))
                .await;
            for result in [add, edit] {
                assert_eq!(result.unwrap_err().message, refusal(&input));
            }
        }

        let transition = tools
            .jira_transition(Parameters(
                serde_json::from_value(
                    serde_json::json!({"key": "PROJ-1", "transition": "Done", "comment": "  "}),
                )
                .unwrap(),
            ))
            .await;
        assert_eq!(transition.unwrap_err().message, refusal("`comment`"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_jira_edit_reads_the_screen_again_for_a_new_version_named_in_digits() {
        // Issue #576: the cached screen lacks the name, so it is taken for an
        // ID that the project does not have.
        let server = MockServer::start().await;
        let screen = |versions: serde_json::Value| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {"fixVersions": {"name": "Fix versions",
                    "schema": {"type": "array", "items": "version"},
                    "allowedValues": versions}}
            }))
        };
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(screen(serde_json::json!([{"id": "11", "name": "1.0"}])))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(screen(serde_json::json!([{"id": "13", "name": "2025"}])))
            .expect(1)
            .mount(&server)
            .await;
        crate::test_support::mount_project_values(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"fixVersions": [{"id": "13"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let fields = edit_fields(&[("Fix versions", serde_json::json!(["2025"]))]);

        run_jira_edit(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            &fields,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn jira_edit_and_jira_transition_refuse_a_component_the_project_lacks() {
        // Issue #576.
        let server = MockServer::start().await;
        crate::test_support::mount_project_values(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .mount(&server)
            .await;
        let cache = mock_cache();
        mount_transitions(
            &server,
            "PROJ-1",
            serde_json::json!({"transitions": [{
                "id": "21", "name": "Done", "hasScreen": true,
                "fields": crate::test_support::named_lists_screen()
            }]}),
        )
        .await;
        for verb in ["PUT", "POST"] {
            Mock::given(method(verb))
                .respond_with(ResponseTemplate::new(204))
                .expect(0)
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Components", serde_json::json!(["99"]))]);
        let refused = "project PROJ has no component with the ID 99";

        for dry_run in [true, false] {
            let err = run_jira_edit(&client, &cache, "PROJ-1", &fields, dry_run)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(refused), "{err:#}");
        }
        let err = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Done"),
            None,
            None,
            None,
            Some(&fields),
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(refused), "{err:#}");
    }

    /// Issue rust-works/jiraiya#636: a new key is never cut, behind the
    /// warnings of a document or not.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_create_keeps_the_new_keys() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_create_ok(&server).await;
        let _env = EnvGuard::set(&server.uri());
        let _cap = cap_responses_at(20);
        let tools = JiraiyaServer::new();

        // Its `key:` is not the new issue's, which a warning says.
        let document = "---\ntype: jira\nkey: PROJ-7\nsummary: Round-tripped\n---\n";
        let result = tools
            .jira_create(Parameters(
                serde_json::from_value(serde_json::json!({"document": document})).unwrap(),
            ))
            .await
            .unwrap();
        let answer = cut_answer(&result);
        let record = answer.strip_prefix("\n\n[output truncated]\n").unwrap();
        assert!(record.starts_with("key: PROJ-100\n"), "{answer}");
        assert!(record.ends_with("/100\n"), "{answer}");

        let result = tools
            .jira_create(Parameters(
                serde_json::from_value(
                    serde_json::json!({"project": "PROJ", "summary": "Story A"}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let answer = texts(&result);
        assert_eq!(answer.len(), 1, "{answer:?}");
        assert!(answer[0].starts_with("key: PROJ-100\n"), "{answer:?}");

        // Every issue of a bulk create is reported whole.
        let result = tools
            .jira_bulk_create(Parameters(
                serde_json::from_value(serde_json::json!({
                    "issues": [{"project": "PROJ", "summary": "Story A"}]
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let answer = texts(&result);
        assert_eq!(answer.len(), 1, "{answer:?}");
        assert!(answer[0].contains("key: PROJ-100"), "{answer:?}");
        assert!(answer[0].contains("stopped_early: false"), "{answer:?}");
    }

    /// Issue rust-works/jiraiya#636: a write that echoes content keeps what it
    /// did, and a listing by a tool that also writes is capped as a read.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_comment_write_keeps_its_record() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
        let _lock = env_lock();
        let server = MockServer::start().await;
        let comment = serde_json::json!({
            "id": "100", "author": {"displayName": "A"}, "created": "2026-01-01",
            "body": {"version": 1, "type": "doc", "content": []}
        });
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "comments": [comment], "total": 1, "startAt": 0, "maxResults": 100
            })))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());
        let _cap = cap_responses_at(5);
        let tools = JiraiyaServer::new();

        let result = tools
            .jira_comment_edit(Parameters(
                serde_json::from_value(
                    serde_json::json!({"key": "PROJ-1", "comment_id": "100", "body": "x"}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(cut_answer(&result), "id: '100'\n\n\n[output truncated]");

        let result = tools
            .jira_comment(Parameters(
                serde_json::from_value(serde_json::json!({"key": "PROJ-1", "action": "list"}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert!(!cut_answer(&result).contains("author"), "a listing is cut");
    }

    /// Issue rust-works/jiraiya#1006: a capped comment listing keeps the
    /// newest comments, oldest first.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_comment_listing_keeps_the_newest() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
        let _lock = env_lock();
        let server = MockServer::start().await;
        let comments: Vec<_> = (100..130)
            .map(|n| serde_json::json!({"id": n.to_string(), "author": {"displayName": "A"}}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "comments": comments, "total": 30, "startAt": 0, "maxResults": 100
            })))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());
        let _cap = cap_responses_at(600);

        for format in ["jfm", "adf"] {
            let result = JiraiyaServer::new()
                .jira_comment(Parameters(
                    serde_json::from_value(serde_json::json!(
                        {"key": "PROJ-1", "action": "list", "format": format}
                    ))
                    .unwrap(),
                ))
                .await
                .unwrap();
            let answer = cut_answer(&result);
            assert!(answer.len() <= 600, "{answer}");
            assert!(!answer.contains("id: '100'"), "{answer}");
            let newest = answer.find("id: '129'").unwrap();
            assert!(answer.find("id: '128'").unwrap() < newest, "{answer}");
        }
    }

    /// Issue rust-works/jiraiya#636: the report of a bulk create is whole under
    /// the cap, so a reason that quotes a long response body is shortened.
    #[tokio::test]
    async fn run_jira_bulk_create_shortens_a_long_reason() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string("x".repeat(50_000)))
            .mount(&server)
            .await;
        let issues = [issue_spec(None, "Story A")];
        let links = [link_spec("PROJ-1", "PROJ-2")];
        let yaml = run_jira_bulk_create(&mock_client(&server.uri()), &issues, &links, false)
            .await
            .unwrap();
        assert!(yaml.len() < 5_000, "{}", yaml.len());
        assert_eq!(yaml.matches("[output truncated]").count(), 2, "{yaml}");
        assert!(yaml.contains("links_failed: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn jira_edit_names_an_archived_version_the_issue_holds() {
        // rust-works/jiraiya#754: the edit screen lists no archived version.
        let server = MockServer::start().await;
        crate::test_support::mount_project_values(&server).await;
        crate::test_support::mount_issue_with_named_lists(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"versions": [{"id": "10"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let fields = edit_fields(&[("Affects versions", serde_json::json!(["0.9"]))]);

        run_jira_edit(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            &fields,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_jira_edit_meta_returns_yaml_and_filters_by_search() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-42/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "summary": {
                        "name": "Summary",
                        "required": true,
                        "schema": { "type": "string" },
                        "operations": ["set"]
                    },
                    "priority": {
                        "name": "Priority",
                        "required": false,
                        "schema": { "type": "priority" },
                        "operations": ["set"],
                        "allowedValues": [
                            { "id": "1", "name": "High" },
                            { "id": "3", "name": "Medium" }
                        ]
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let all = run_jira_edit_meta(&client, "PROJ-42", None).await.unwrap();
        assert!(all.contains("key: PROJ-42"), "{all}");
        assert!(all.contains("field_id: summary"), "{all}");
        assert!(all.contains("field_id: priority"), "{all}");
        assert!(all.contains("value: High"), "{all}");

        let filtered = run_jira_edit_meta(&client, "PROJ-42", Some("prio"))
            .await
            .unwrap();
        assert!(filtered.contains("field_id: priority"), "{filtered}");
        assert!(!filtered.contains("field_id: summary"), "{filtered}");

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1/editmeta"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let err = run_jira_edit_meta(&client, "NOPE-1", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_edit_meta_handler_runs_end_to_end() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-7/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "summary": {
                        "name": "Summary",
                        "required": true,
                        "schema": { "type": "string" },
                        "operations": ["set"]
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tools = JiraiyaServer::new();
        let result = tools
            .jira_edit_meta(Parameters(JiraEditMetaParams {
                key: "PROJ-7".to_string(),
                search: None,
            }))
            .await
            .unwrap();
        let text = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map_or("", |t| t.text.as_str());
        assert!(text.contains("key: PROJ-7"), "{text}");
        assert!(text.contains("field_id: summary"), "{text}");
    }

    #[tokio::test]
    async fn run_jira_edit_sets_and_clears_timetracking_cascading_and_sprint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "timetracking": {
                        "name": "Time tracking",
                        "schema": {"type": "timetracking", "system": "timetracking"}
                    },
                    "customfield_10055": {
                        "name": "Region",
                        "schema": {
                            "type": "option-with-child",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                        },
                        "allowedValues": [{
                            "id": "10100",
                            "value": "Europe",
                            "children": [{"id": "10101", "value": "France"}]
                        }]
                    },
                    "customfield_10020": {
                        "name": "Sprint",
                        "schema": {
                            "type": "array",
                            "items": "json",
                            "custom": "com.pyxis.greenhopper.jira:gh-sprint"
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let cache = CatalogueCache::new(std::time::Duration::from_secs(60));

        // Dry-run set all three via MCP JSON values.
        let fields = std::collections::BTreeMap::from([
            (
                "Time tracking".to_string(),
                serde_json::json!({"originalEstimate": "2h", "remainingEstimate": "1h"}),
            ),
            (
                "Region".to_string(),
                serde_json::json!({"value": "Europe", "child": "France"}),
            ),
            ("Sprint".to_string(), serde_json::json!(42)),
        ]);
        let yaml = run_jira_edit(&client, &cache, "PROJ-1", &fields, true)
            .await
            .unwrap();
        let preview: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let sent = &preview["body"]["fields"];
        assert_eq!(sent["timetracking"]["originalEstimate"], "2h");
        assert_eq!(sent["timetracking"]["remainingEstimate"], "1h");
        assert_eq!(sent["customfield_10055"]["value"], "Europe");
        assert_eq!(sent["customfield_10055"]["child"]["value"], "France");
        assert_eq!(sent["customfield_10020"], 42);

        // Dry-run clear all three via `null`.
        let clear = std::collections::BTreeMap::from([
            ("Time tracking".to_string(), serde_json::Value::Null),
            ("Region".to_string(), serde_json::Value::Null),
            ("Sprint".to_string(), serde_json::Value::Null),
        ]);
        let yaml = run_jira_edit(&client, &cache, "PROJ-1", &clear, true)
            .await
            .unwrap();
        let preview: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let sent = &preview["body"]["fields"];
        assert_eq!(sent["timetracking"]["originalEstimate"], "");
        assert_eq!(sent["timetracking"]["remainingEstimate"], "");
        assert!(sent["customfield_10055"].is_null());
        assert!(sent["customfield_10020"].is_null());
    }

    #[tokio::test]
    async fn run_jira_permissions_returns_yaml_and_rejects_both_project_and_issue() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", "EDIT_ISSUES,DELETE_ISSUES"))
            .and(query_param("issueKey", "PROJ-9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "permissions": {
                    "EDIT_ISSUES": {
                        "key": "EDIT_ISSUES",
                        "name": "Edit Issues",
                        "type": "PROJECT",
                        "havePermission": true
                    },
                    "DELETE_ISSUES": {
                        "key": "DELETE_ISSUES",
                        "name": "Delete Issues",
                        "type": "PROJECT",
                        "havePermission": false
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let yaml = run_jira_permissions(
            &client,
            Some("  "),
            Some("PROJ-9"),
            &["edit_issues".to_string(), "DELETE_ISSUES".to_string()],
        )
        .await
        .unwrap();
        assert!(yaml.contains("issue: PROJ-9"), "{yaml}");
        assert!(yaml.contains("all_allowed: false"), "{yaml}");
        assert!(yaml.contains("key: EDIT_ISSUES"), "{yaml}");

        let err = run_jira_permissions(&client, Some("PROJ"), Some("PROJ-9"), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_permissions_handler_runs_end_to_end() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", "BROWSE_PROJECTS"))
            .and(query_param("projectKey", "PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "permissions": {
                    "BROWSE_PROJECTS": {
                        "key": "BROWSE_PROJECTS",
                        "name": "Browse Projects",
                        "type": "PROJECT",
                        "havePermission": true
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tools = JiraiyaServer::new();
        let result = tools
            .jira_permissions(Parameters(JiraPermissionsParams {
                project: Some("PROJ".to_string()),
                issue: None,
                permissions: Some(vec!["BROWSE_PROJECTS".to_string()]),
            }))
            .await
            .unwrap();
        let text = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map_or("", |t| t.text.as_str());
        assert!(text.contains("project: PROJ"), "{text}");
        assert!(text.contains("all_allowed: true"), "{text}");
    }

    #[tokio::test]
    async fn run_jira_comment_read_and_field_section_handle_edge_cases() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10010",
                "body": null
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10011"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10011",
                "body": {"type": "doc", "content": "bad"}
            })))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let empty_jfm = run_jira_comment_read(
            &client,
            &server.uri(),
            "PROJ-1",
            "10010",
            ReadFormat::Jfm,
            None,
        )
        .await
        .unwrap();
        assert_eq!(empty_jfm, "");

        let empty_adf = run_jira_comment_read(
            &client,
            &server.uri(),
            "PROJ-1",
            "10010",
            ReadFormat::Adf,
            None,
        )
        .await
        .unwrap();
        assert_eq!(empty_adf.trim(), "null");

        let err = run_jira_comment_read(
            &client,
            &server.uri(),
            "PROJ-1",
            "10011",
            ReadFormat::Jfm,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to parse ADF body of comment 10011 on PROJ-1"),
            "{err}"
        );

        let pat_err = run_jira_read_section(
            crate::test_support::pat_client(&server.uri()),
            &server.uri(),
            "PROJ-1",
            &SectionSelector {
                heading: "Install".to_string(),
                level: None,
                occurrence: None,
            },
            Some("customfield_10088"),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            pat_err
                .to_string()
                .contains("not supported on Jira Server/Data Center"),
            "{pat_err}"
        );
    }

    // ── upload_images checks before uploading (issue #891) ──────────

    /// Calls `tool` with `params` against the image upload fixture, `BODY` in
    /// them replaced by the path of a body file holding `content`; returns
    /// whether it failed and the writes it made.
    #[allow(clippy::future_not_send)]
    async fn call_uploading(
        tool: &str,
        mut params: serde_json::Value,
        content: &str,
    ) -> (bool, Vec<String>) {
        use crate::test_support::image_upload;

        let server = image_upload::jira().await;
        let (_dir, file) = image_upload::body_file(content);
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        for value in params.as_object_mut().unwrap().values_mut() {
            if value == "BODY" {
                *value = file.clone().into();
            }
        }
        params["upload_images"] = true.into();
        let tools = JiraiyaServer::new();
        let result = match tool {
            "jira_write" => {
                tools
                    .jira_write(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
            "jira_comment" => {
                tools
                    .jira_comment(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
            _ => {
                tools
                    .jira_comment_edit(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
        };
        (result.is_err(), image_upload::writes(&server).await)
    }

    #[tokio::test]
    async fn jira_write_uploads_nothing_for_a_section_it_declines() {
        use crate::test_support::image_upload;

        let server = image_upload::jira().await;
        image_upload::add_unscreened_field(&server).await;
        let content = format!(
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\nText.\n\n{}",
            image_upload::UNSCREENED_SECTION
        );
        let (_dir, file) = image_upload::body_file(&content);
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let params =
            serde_json::json!({"key": "PROJ-1", "content_path": file, "upload_images": true});
        JiraiyaServer::new()
            .jira_write(Parameters(serde_json::from_value(params).unwrap()))
            .await
            .unwrap();
        assert_eq!(
            image_upload::writes(&server).await,
            ["PUT /rest/api/3/issue/PROJ-1"]
        );
    }

    #[tokio::test]
    async fn refused_writes_with_images_upload_nothing() {
        use crate::test_support::image_upload::INVALID_BODY;

        let good = "![s](shot.png)\n";
        let invalid = format!("![s](shot.png)\n\n{INVALID_BODY}\n");
        let other =
            "---\ntype: jira\ninstance: ''\nkey: PROJ-2\nsummary: T\n---\n\n![s](shot.png)\n";
        let write = serde_json::json!({"key": "PROJ-1", "content_path": "BODY"});
        let cases = [
            ("jira_write", write.clone(), invalid.as_str()),
            ("jira_write", write, other),
            (
                "jira_write",
                serde_json::json!({
                    "key": "PROJ-1",
                    "content_path": "BODY",
                    "fields": {"description": "x"}
                }),
                good,
            ),
            (
                "jira_comment",
                serde_json::json!({"key": "PROJ-1", "action": "add", "body_path": "BODY"}),
                invalid.as_str(),
            ),
            (
                "jira_comment_edit",
                serde_json::json!({"key": "PROJ-1", "comment_id": "99", "body_path": "BODY"}),
                good,
            ),
        ];
        for (tool, params, content) in cases {
            let (failed, writes) = call_uploading(tool, params.clone(), content).await;
            assert!(failed, "{tool} {params}");
            assert!(writes.is_empty(), "{tool} {params}: {writes:?}");
        }
    }

    #[tokio::test]
    async fn accepted_writes_with_images_upload_then_write() {
        let cases = [
            (
                "jira_write",
                serde_json::json!({"key": "PROJ-1", "content_path": "BODY"}),
                "PUT /rest/api/3/issue/PROJ-1",
            ),
            (
                "jira_comment",
                serde_json::json!({"key": "PROJ-1", "action": "add", "body_path": "BODY"}),
                "POST /rest/api/3/issue/PROJ-1/comment",
            ),
            (
                "jira_comment_edit",
                serde_json::json!({"key": "PROJ-1", "comment_id": "10", "body_path": "BODY"}),
                "PUT /rest/api/3/issue/PROJ-1/comment/10",
            ),
        ];
        for (tool, params, write) in cases {
            let (failed, writes) = call_uploading(tool, params, "![s](shot.png)\n").await;
            assert!(!failed, "{tool}");
            assert_eq!(
                writes,
                ["POST /rest/api/3/issue/PROJ-1/attachments", write],
                "{tool}"
            );
        }
    }

    // ── jira_transition dry run (rust-works/jiraiya#780) ───────────────────

    #[tokio::test]
    async fn run_jira_transition_dry_run_shows_the_requests_and_warns() {
        let server = MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "service_desk").await;
        mount_screenless_transitions(&server).await;
        let client = mock_client(&server.uri());
        let admins = admins_param();
        let (yaml, warned) = crate::atlassian::warnings::collect(run_jira_transition_dry_run(
            &client,
            "PROJ-1",
            Some("resolve"),
            Some("note"),
            Some(&admins),
            None,
            None,
            false,
        ))
        .await;
        let preview: serde_json::Value = serde_norway::from_str(&yaml.unwrap()).unwrap();
        assert_eq!(preview["dry_run"], true);
        assert_eq!(
            preview["outcome"],
            "PROJ-1 would be transitioned to \"Resolve\" (id: 21). The transition has no screen, \
             so its comment, restricted to role Administrators, would be added separately, before \
             it."
        );
        let requests = preview["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["method"], "POST");
        assert_eq!(requests[0]["path"], "/rest/api/3/issue/PROJ-1/comment");
        assert_eq!(requests[0]["body"]["visibility"]["value"], "Administrators");
        assert_eq!(requests[1]["path"], "/rest/api/3/issue/PROJ-1/transitions");
        assert_eq!(requests[1]["body"]["transition"]["id"], "21");
        assert_eq!(preview["not_checked"].as_array().unwrap().len(), 2);
        let [warning] = warned.as_slice() else {
            panic!("{warned:?}")
        };
        assert!(
            warning.contains("an ordinary comment is public")
                && warning.contains("run the transition without `comment`"),
            "{warning}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn run_jira_transition_dry_run_needs_a_transition_to_execute() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        for (transition, list) in [(None, false), (None, true), (Some("Done"), true)] {
            let err = run_jira_transition_dry_run(
                &client, "PROJ-1", transition, None, None, None, None, list,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string()
                    .starts_with("`dry_run` previews a transition being executed"),
                "{err}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Issue rust-works/jiraiya#915: a dry run refuses what the call would.
    #[tokio::test]
    async fn run_jira_transition_and_its_dry_run_refuse_an_attachment_image() {
        const IMAGE: &str = "![a](attachment:a.png)";
        let fields = std::collections::BTreeMap::from([(
            "Notes".to_string(),
            serde_json::Value::String(IMAGE.to_string()),
        )]);
        for (comment, custom_fields) in [(Some(IMAGE), None), (None, Some(&fields))] {
            let server = MockServer::start().await;
            mount_resolve_transition(
                &server,
                true,
                serde_json::json!({"customfield_100": {"name": "Notes", "schema": {
                    "type": "string",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                }}}),
            )
            .await;
            let client = mock_client(&server.uri());
            let real = run_jira_transition(
                &client,
                "PROJ-1",
                Some("Resolve"),
                comment,
                None,
                None,
                custom_fields,
                false,
            )
            .await
            .unwrap_err();
            let dry = run_jira_transition_dry_run(
                &client,
                "PROJ-1",
                Some("Resolve"),
                comment,
                None,
                None,
                custom_fields,
                false,
            )
            .await
            .unwrap_err();

            assert!(
                format!("{real:#}").contains("`attachment:a.png`"),
                "{real:#}"
            );
            assert_eq!(format!("{dry:#}"), format!("{real:#}"));
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    /// The tool itself, asked for a dry run, sends no write.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_transition_tool_dry_run_sends_no_write() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_screenless_transitions(&server).await;
        let _env = EnvGuard::set(&server.uri());
        let params: JiraTransitionParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1", "transition": "Resolve", "comment": "note", "dry_run": true,
        }))
        .unwrap();
        let result = JiraiyaServer::new()
            .jira_transition(Parameters(params))
            .await
            .unwrap();
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// Listed comments carry Jira's `jsdPublic` as `jsd_public` in both
    /// formats, and nothing where Jira gives none (rust-works/jiraiya#780).
    #[tokio::test]
    async fn run_jira_comment_list_shows_jsd_public_where_jira_gives_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "comments": [
                    {"id": "1", "jsdPublic": true},
                    {"id": "2", "jsdPublic": false},
                    {"id": "3"}
                ],
                "total": 3
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        for format in ["jfm", "adf"] {
            let yaml = run_jira_comment(
                &client,
                "PROJ-1",
                "list",
                None,
                0,
                None,
                CommentMode {
                    format: Some(format),
                    ..CommentMode::default()
                },
            )
            .await
            .unwrap();
            let listed: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
            assert_eq!(listed[0]["jsd_public"], true, "{yaml}");
            assert_eq!(listed[1]["jsd_public"], false, "{yaml}");
            assert!(listed[2].get("jsd_public").is_none(), "{yaml}");
        }
    }

    /// Every argument of `jira_transition` with `dry_run` reaches the body it
    /// previews, through the tool itself.
    #[tokio::test(flavor = "current_thread")]
    async fn jira_transition_tool_dry_run_previews_every_argument() {
        let _lock = env_lock();
        let server = MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "resolution"}},
                "customfield_100": {
                    "name": "Severity",
                    "schema": {"type": "option"},
                    "allowedValues": [{"value": "High"}]
                }
            }),
        )
        .await;
        // What a restricted comment on the screen reads first.
        for (route, answer) in [
            (
                "/rest/api/3/myself",
                serde_json::json!({"displayName": "Me", "accountId": "me"}),
            ),
            (
                "/rest/api/3/issue/PROJ-1/comment",
                serde_json::json!({"comments": []}),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
        }
        let _env = EnvGuard::set(&server.uri());
        let arguments = serde_json::json!({
            "key": "PROJ-1",
            "transition": "Resolve",
            "comment": "all done",
            "visibility": {"type": "role", "value": "Administrators"},
            "resolution": "Fixed",
            "custom_fields": {"Severity": "High"},
            "dry_run": true,
        });
        let tools = JiraiyaServer::new();
        let result = tools
            .jira_transition(Parameters(
                serde_json::from_value(arguments.clone()).unwrap(),
            ))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        let preview: serde_json::Value = serde_norway::from_str(text).unwrap();
        assert_eq!(
            preview["requests"],
            serde_json::json!([{
                "method": "POST",
                "path": "/rest/api/3/issue/PROJ-1/transitions",
                "body": {
                    "transition": {"id": "21"},
                    "fields": {
                        "customfield_100": {"value": "High"},
                        "resolution": {"name": "Fixed"}
                    },
                    "update": {"comment": [{"add": {
                        "body": {"type": "doc", "version": 1, "content": [
                            {"type": "paragraph", "content": [
                                {"type": "text", "text": "all done"}
                            ]}
                        ]},
                        "visibility": {"type": "role", "value": "Administrators"}
                    }}]}
                }
            }])
        );

        // `list` reaches the dry run too, which refuses it.
        let mut listing = arguments;
        listing["list"] = serde_json::json!(true);
        let refused = tools
            .jira_transition(Parameters(serde_json::from_value(listing).unwrap()))
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("`dry_run` previews"),
            "{refused:?}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    /// An issue whose description and Environment hold an `attachment:` image,
    /// with an edit screen that has both, and the JFM a read gives for them.
    async fn mount_broken_issue() -> (MockServer, serde_json::Value, String) {
        let server = MockServer::start().await;
        let stored = crate::test_support::broken_image_body();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"fields": {
                    "summary": {"name": "Summary",
                        "schema": {"type": "string", "system": "summary"}},
                    "description": {"name": "Description",
                        "schema": {"type": "string", "system": "description"}},
                    "environment": {"name": "Environment",
                        "schema": {"type": "string", "system": "environment"}}
                }})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {"summary": "T", "description": stored, "environment": stored},
                "names": {"environment": "Environment"},
                "schema": {"environment": {"type": "string", "system": "environment"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let document: AdfDocument = serde_json::from_value(stored.clone()).unwrap();
        let jfm = adf_to_markdown(&document).unwrap();
        assert!(jfm.contains("![a](attachment:a.png)"), "{jfm}");
        (server, stored, jfm)
    }

    /// The `fields` of each PUT the server got.
    async fn sent_fields(server: &MockServer) -> Vec<serde_json::Value> {
        crate::test_support::put_bodies(server)
            .await
            .into_iter()
            .map(|mut body| body["fields"].take())
            .collect()
    }

    #[tokio::test]
    async fn run_jira_edit_keeps_the_attachment_image_a_field_holds_and_adds_none() {
        let (server, stored, jfm) = mount_broken_issue().await;
        let client = mock_client(&server.uri());
        let edit = |fields: serde_json::Value| {
            let client = &client;
            async move {
                let fields = serde_json::from_value(fields).unwrap();
                run_jira_edit(client, &mock_cache(), "PROJ-1", &fields, false).await
            }
        };
        // A description as the issue holds it is left out, as before.
        for description in [stored.clone(), serde_json::json!(jfm)] {
            edit(serde_json::json!({"description": description, "summary": "S"}))
                .await
                .unwrap();
        }
        // A changed field that holds the image once is sent.
        let changed = jfm.replace("Call it.", "Call it again.");
        assert_ne!(changed, jfm);
        edit(serde_json::json!({"environment": changed}))
            .await
            .unwrap();
        let sent = sent_fields(&server).await;
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], serde_json::json!({"summary": "S"}));
        assert_eq!(sent[1], serde_json::json!({"summary": "S"}));
        assert!(sent[2]["environment"]
            .to_string()
            .contains("attachment:a.png"));

        for field in ["description", "environment"] {
            let twice = format!("{jfm}\n\n![a](attachment:a.png)\n");
            let err = edit(serde_json::json!({ field: twice })).await.unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        }
        assert_eq!(sent_fields(&server).await.len(), 3);
    }

    #[tokio::test]
    async fn run_jira_write_keeps_the_attachment_image_the_issue_holds_and_adds_none() {
        let (server, stored, jfm) = mount_broken_issue().await;
        let client = mock_client(&server.uri());
        // What the tool passes on: an ADF body, and `fields`. A JFM body has
        // its references resolved before it gets here.
        let write = |content: Option<String>, fields: Option<serde_json::Value>| {
            let client = &client;
            async move {
                let fields = fields.map(|fields| serde_json::from_value(fields).unwrap());
                run_jira_write(
                    client,
                    &mock_cache(),
                    "PROJ-1",
                    content.as_deref(),
                    ReadFormat::Adf,
                    None,
                    None,
                    fields.as_ref(),
                    false,
                    false,
                )
                .await
            }
        };
        let mut twice = stored.clone();
        let image = twice["content"][0].clone();
        twice["content"].as_array_mut().unwrap().push(image);
        let added = format!("{jfm}\n\n![a](attachment:a.png)\n");

        for (content, fields) in [
            (Some(twice.to_string()), None),
            (None, Some(serde_json::json!({"description": added}))),
            (None, Some(serde_json::json!({"environment": twice}))),
        ] {
            let err = write(content, fields).await.unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        }
        assert!(sent_fields(&server).await.is_empty());

        let mut changed = stored.clone();
        changed["content"][2]["content"][0]["text"] = serde_json::json!("Changed.");
        write(Some(changed.to_string()), None).await.unwrap();
        write(
            None,
            Some(serde_json::json!({"description": jfm, "summary": "S"})),
        )
        .await
        .unwrap();
        write(
            None,
            Some(serde_json::json!({"environment": jfm.replace("Call it.", "Call it again.")})),
        )
        .await
        .unwrap();
        let sent = sent_fields(&server).await;
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1], serde_json::json!({"summary": "S"}));
        assert!(sent[2]["environment"]
            .to_string()
            .contains("Call it again."));
    }

    #[tokio::test]
    async fn run_jira_create_refuses_an_attachment_image_before_any_request() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let params: JiraCreateParams = serde_json::from_value(serde_json::json!({
            "project": "PROJ", "summary": "S", "description": "![a](attachment:a.png)"
        }))
        .unwrap();
        let err = run_jira_create(&client, &params).await.unwrap_err();
        assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");

        let issues: Vec<BulkIssueSpec> = serde_json::from_value(serde_json::json!([
            {"project": "PROJ", "summary": "A"},
            {"project": "PROJ", "summary": "B", "description": "![a](attachment:a.png)"}
        ]))
        .unwrap();
        let err = run_jira_bulk_create(&client, &issues, &[], false)
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("Issue 2 of the batch"), "{message}");
        assert!(message.contains("`attachment:a.png`"), "{message}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── documents inside field values (rust-works/jiraiya#914) ──

    /// An issue whose edit screen has a text field, `customfield_1`, and a
    /// rich-text one, `customfield_2`, both holding `held`.
    async fn mount_issue_holding_documents(held: &serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        let textarea = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"fields": {
                    "customfield_1": {"name": "Code", "schema": {"type": "string"}},
                    "customfield_2": {"name": "Notes",
                        "schema": {"type": "string", "custom": textarea}}
                }})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {"summary": "T", "customfield_1": held, "customfield_2": held},
                "names": {"customfield_1": "Code", "customfield_2": "Notes"},
                "schema": {"customfield_1": {"type": "string"},
                    "customfield_2": {"type": "string", "custom": textarea}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    /// A `jira_write` of `fields` alone.
    async fn write_raw_fields(
        server: &MockServer,
        fields: serde_json::Value,
        dry_run: bool,
    ) -> Result<String> {
        let fields = serde_json::from_value(fields).unwrap();
        run_jira_write(
            &mock_client(&server.uri()),
            &mock_cache(),
            "PROJ-1",
            None,
            ReadFormat::Jfm,
            None,
            None,
            Some(&fields),
            dry_run,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn run_jira_write_refuses_an_invalid_document_in_fields() {
        let server = mount_issue_holding_documents(&serde_json::Value::Null).await;
        let invalid = crate::test_support::expand_in_panel_body("a");
        for field in ["customfield_1", "customfield_2", "description"] {
            for dry_run in [true, false] {
                let err = write_raw_fields(&server, serde_json::json!({ field: invalid }), dry_run)
                    .await
                    .unwrap_err();
                let message = format!("{err:#}");
                assert!(
                    message.starts_with(&format!(
                        "The field `{field}` cannot be sent: invalid ADF nesting"
                    )),
                    "{message}"
                );
            }
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn run_jira_write_sends_a_valid_document_in_fields_unchanged() {
        let server = mount_issue_holding_documents(&serde_json::Value::Null).await;
        // What a parsed document would not keep is sent too.
        let mut valid = crate::test_support::paragraph_body("a");
        valid["extra"] = serde_json::json!(true);
        write_raw_fields(&server, serde_json::json!({"customfield_2": valid}), false)
            .await
            .unwrap();
        assert_eq!(
            sent_fields(&server).await,
            vec![serde_json::json!({"customfield_2": valid})]
        );
    }

    /// Issue rust-works/jiraiya#939: Jira refuses a task or decision node
    /// without a `localId`, whichever way the field's value is given.
    #[tokio::test]
    async fn run_jira_write_and_edit_give_a_document_in_a_field_local_ids() {
        let server = mount_issue_holding_documents(&serde_json::Value::Null).await;
        let given = crate::test_support::task_and_decision_body(false);
        let filled = crate::test_support::task_and_decision_body(true);
        let edit_fields = serde_json::from_value(serde_json::json!({"Code": given})).unwrap();
        for dry_run in [true, false] {
            let mut said = Vec::new();
            for field in ["customfield_1", "customfield_2", "description"] {
                let fields = serde_json::json!({ field: given });
                said.push(write_raw_fields(&server, fields, dry_run).await.unwrap());
            }
            let edited = run_jira_edit(
                &mock_client(&server.uri()),
                &mock_cache(),
                "PROJ-1",
                &edit_fields,
                dry_run,
            )
            .await
            .unwrap();
            said.push(edited);
            if dry_run {
                for preview in said {
                    // Four nodes, each shown with the id it is sent with.
                    assert_eq!(preview.matches("localId: ''").count(), 4, "{preview}");
                }
                assert!(crate::test_support::writes_sent(&server).await.is_empty());
            }
        }
        assert_eq!(
            sent_fields(&server).await,
            [
                "customfield_1",
                "customfield_2",
                "description",
                "customfield_1"
            ]
            .map(|field| serde_json::json!({ field: filled }))
        );
    }

    /// A held document that is not ADF passes only for being the one held,
    /// which it still is once given its `localId`s (issue
    /// rust-works/jiraiya#939).
    #[tokio::test]
    async fn run_jira_write_and_edit_send_back_a_held_document_lacking_local_ids() {
        let without_version = |local_ids| {
            let mut body = crate::test_support::task_and_decision_body(local_ids);
            body.as_object_mut().unwrap().remove("version");
            body
        };
        let (held, filled) = (without_version(false), without_version(true));
        let server = mount_issue_holding_documents(&held).await;
        // As held, and with the ids already filled in.
        for document in [&held, &filled] {
            write_raw_fields(
                &server,
                serde_json::json!({"customfield_1": document}),
                false,
            )
            .await
            .unwrap();
            let fields = serde_json::from_value(serde_json::json!({"Code": document})).unwrap();
            run_jira_edit(
                &mock_client(&server.uri()),
                &mock_cache(),
                "PROJ-1",
                &fields,
                false,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            sent_fields(&server).await,
            vec![serde_json::json!({"customfield_1": filled}); 4]
        );
    }

    #[tokio::test]
    async fn run_jira_write_and_edit_send_back_the_invalid_document_a_field_holds() {
        let held = crate::test_support::expand_in_panel_body("a");
        let server = mount_issue_holding_documents(&held).await;
        let edited = crate::test_support::expand_in_panel_body("changed");
        let mut further = edited.clone();
        further["content"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "bulletList", "content": []}));
        for document in [&held, &edited] {
            for field in ["customfield_1", "customfield_2"] {
                write_raw_fields(&server, serde_json::json!({ field: document }), false)
                    .await
                    .unwrap();
            }
            let fields = serde_json::from_value(serde_json::json!({"Code": document})).unwrap();
            run_jira_edit(
                &mock_client(&server.uri()),
                &mock_cache(),
                "PROJ-1",
                &fields,
                false,
            )
            .await
            .unwrap();
        }
        assert_eq!(sent_fields(&server).await.len(), 6);

        let fields = serde_json::from_value(serde_json::json!({"Code": further})).unwrap();
        for err in [
            write_raw_fields(
                &server,
                serde_json::json!({"customfield_1": further}),
                false,
            )
            .await
            .unwrap_err(),
            run_jira_edit(
                &mock_client(&server.uri()),
                &mock_cache(),
                "PROJ-1",
                &fields,
                false,
            )
            .await
            .unwrap_err(),
        ] {
            let message = format!("{err:#}");
            assert!(message.contains("customfield_1"), "{message}");
            assert!(message.contains("bulletList"), "{message}");
        }
        assert_eq!(sent_fields(&server).await.len(), 6);
    }

    /// A transition's fields are new to it, so what the issue holds does not
    /// excuse them; the dry run refuses them too.
    #[tokio::test]
    async fn run_jira_transition_and_its_dry_run_refuse_an_invalid_document() {
        let fields = std::collections::BTreeMap::from([(
            "Code".to_string(),
            crate::test_support::expand_in_panel_body("a"),
        )]);
        let server = MockServer::start().await;
        mount_resolve_transition(
            &server,
            true,
            serde_json::json!({"customfield_1": {"name": "Code", "schema": {"type": "string"}}}),
        )
        .await;
        let client = mock_client(&server.uri());
        let real = run_jira_transition(
            &client,
            "PROJ-1",
            Some("Resolve"),
            None,
            None,
            None,
            Some(&fields),
            false,
        )
        .await
        .unwrap_err();
        let dry = run_jira_transition_dry_run(
            &client,
            "PROJ-1",
            Some("Resolve"),
            None,
            None,
            None,
            Some(&fields),
            false,
        )
        .await
        .unwrap_err();

        let message = format!("{real:#}");
        assert!(
            message.contains("Field 'Code' (customfield_1) cannot be sent: invalid ADF nesting"),
            "{message}"
        );
        assert_eq!(format!("{dry:#}"), message);
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── Team field (rust-works/jiraiya#516) ──────────────────

    /// Answers the suggestions with one team, `Platform`.
    async fn mount_platform_team(server: &MockServer) {
        use crate::atlassian::jira_team::test_support::TEAM_ID;
        crate::atlassian::jql_reference::test_support::mount_suggestions(
            server,
            serde_json::json!([{"value": TEAM_ID, "displayName": "Platform"}]),
        )
        .await;
    }

    #[tokio::test]
    async fn run_jira_edit_looks_a_team_name_up() {
        use crate::atlassian::jira_team::test_support::{team_meta, TEAM_ID};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"fields": {"customfield_10500": team_meta()}}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_platform_team(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"customfield_10500": TEAM_ID}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Team", serde_json::json!("Platform"))]);
        run_jira_edit(&client, &mock_cache(), "PROJ-1", &fields, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_jira_transition_looks_a_team_name_up() {
        use crate::atlassian::jira_team::test_support::{team_meta, TEAM_ID};

        let server = MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({"customfield_10500": team_meta()}),
        )
        .await;
        mount_platform_team(&server).await;
        let client = mock_client(&server.uri());
        let fields = edit_fields(&[("Team", serde_json::json!("Platform"))]);
        let (_, resolved) =
            resolve_mcp_transition(&client, "PROJ-1", "Resolve", None, Some(&fields))
                .await
                .unwrap();
        assert_eq!(resolved.fields["customfield_10500"], TEAM_ID);
    }
}
