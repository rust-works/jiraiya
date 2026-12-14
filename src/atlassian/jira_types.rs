//! JIRA Cloud REST API wire types (DTOs).
//!
//! Response and request data-transfer objects for the JIRA endpoints served by
//! [`crate::atlassian::client::AtlassianClient`]. Split out of `client.rs` (see
//! issue #1156) so that module holds only transport logic.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::atlassian::jira_bulk::BulkFieldOption;

/// JIRA issue data returned by `GET /rest/api/3/issue/{key}`.
///
/// The [`custom_fields`](Self::custom_fields) vector is selection-gated:
/// it is empty under the default [`FieldSelection::Standard`] and only
/// populated when the request used [`FieldSelection::Named`] or
/// [`FieldSelection::All`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraIssue {
    /// Issue key (e.g., "PROJ-123").
    pub key: String,

    /// Issue summary (title).
    pub summary: String,

    /// Issue description as raw ADF JSON. Absent from serialized output when
    /// the issue has none or it was not fetched, as in listings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_adf: Option<serde_json::Value>,

    /// Issue status name.
    pub status: Option<String>,

    /// Issue type name.
    pub issue_type: Option<String>,

    /// Assignee display name.
    pub assignee: Option<String>,

    /// Assignee account ID, which `jira write --assignee` and the watcher
    /// and user commands take. `None` when the issue is unassigned or Jira
    /// gives no ID.
    pub assignee_account_id: Option<String>,

    /// Reporter display name. Absent when the issue has none or it was not
    /// fetched, as in listings (unless `reporter` is asked for).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reporter: Option<String>,

    /// Reporter account ID. Absent when the reporter is, or Jira gives no ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reporter_account_id: Option<String>,

    /// Priority name.
    pub priority: Option<String>,

    /// Labels.
    pub labels: Vec<String>,

    /// Key of the parent issue (the epic of a story, the story of a
    /// sub-task). Absent when the issue has none or it was not fetched, as in
    /// listings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,

    /// Custom fields populated on the issue. Non-empty only when the fetch
    /// was made with [`FieldSelection::Named`] or [`FieldSelection::All`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_fields: Vec<JiraCustomField>,
}

/// Selector for which fields to request when fetching a JIRA issue.
///
/// Controls both the `fields` query parameter sent to
/// `GET /rest/api/3/issue/{key}` and which fields end up populated on the
/// returned [`JiraIssue`]. In particular, [`JiraIssue::custom_fields`] is only
/// populated for [`Self::Named`] and [`Self::All`].
#[derive(Debug, Clone, Default)]
pub enum FieldSelection {
    /// Only the standard fields jiraiya tracks (summary, description,
    /// status, issuetype, assignee, reporter, priority, labels, parent).
    #[default]
    Standard,

    /// Standard fields plus the named custom fields. Each entry may be a
    /// field ID (e.g., `customfield_10088`) or a human name (e.g.,
    /// `Acceptance Criteria`); names are resolved to IDs before the request,
    /// since the issue endpoint ignores them.
    Named(Vec<String>),

    /// Every field populated on the issue, including all custom fields.
    All,
}

/// A JIRA custom field value keyed by both its stable ID and human name.
///
/// Embedded in [`JiraIssue::custom_fields`]; populated only when the issue was
/// fetched with [`FieldSelection::Named`] or [`FieldSelection::All`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraCustomField {
    /// Field ID (e.g., "customfield_10088"). Stable across renames.
    pub id: String,

    /// Human-readable field name (e.g., "Acceptance Criteria"). Falls back
    /// to `id` when the API did not return `expand=names`.
    pub name: String,

    /// Raw field value as returned by the API (ADF JSON, option object,
    /// scalar, etc.).
    pub value: serde_json::Value,
}

/// Metadata returned by `GET /rest/api/3/issue/{key}/editmeta`.
///
/// Scoped to fields on the issue's screen, so names are unambiguous for a
/// given issue even when multiple custom fields share a display name
/// globally.
#[derive(Debug, Clone, Default)]
pub struct EditMeta {
    /// Field metadata keyed by field ID (e.g., `customfield_10088`).
    pub fields: std::collections::BTreeMap<String, EditMetaField>,
}

/// A single field descriptor from the editmeta response.
#[derive(Debug, Clone)]
pub struct EditMetaField {
    /// Human-readable field name.
    pub name: String,

    /// Schema describing the field's wire type.
    pub schema: EditMetaSchema,

    /// Permitted option `value`s for option-like fields (`select`,
    /// `radiobuttons`, multi-select), taken from the meta `allowedValues`.
    /// Empty when the field does not enumerate values (free text, numbers,
    /// user pickers, cascading selects) — in which case `--set-field` values
    /// pass through for the API to validate. Used to reject an out-of-range
    /// option before the request; see
    /// [`crate::atlassian::custom_fields`].
    pub allowed_values: Vec<String>,

    /// The meta `allowedValues` that carry an ID, with their display names:
    /// the versions a version picker offers, for one. A version picker's
    /// value is resolved against these and sent by ID; see
    /// [`crate::atlassian::custom_fields`]. Empty when the meta lists none.
    pub allowed_options: Vec<BulkFieldOption>,

    /// Parent and child options for a cascading-select field
    /// (`schema.kind == "option-with-child"`), taken from the meta
    /// `allowedValues` with each entry's nested `children`. Empty for other
    /// field types or when the meta lists none.
    pub cascading_options: Vec<CreateMetaAllowedValue>,

    /// Whether the screen marks the field required, so it cannot be emptied:
    /// a sub-task's `parent`, for one. `false` when the meta leaves it out.
    pub required: bool,

    /// Whether Jira gives the field a value when a create leaves it out, as it
    /// does the priority. Only a create screen says so.
    pub has_default: bool,
}

/// The create screen of a project and issue type, with the type it is of.
#[derive(Debug, Clone)]
pub struct CreateScreen {
    /// The issue type's name, as the site spells it.
    pub issue_type: String,
    /// Whether that type is a sub-task type.
    pub subtask: bool,
    /// The screen's fields.
    pub meta: EditMeta,
}

/// Schema type information for an editable field.
#[derive(Debug, Clone, Default)]
pub struct EditMetaSchema {
    /// Base type: `string`, `number`, `option`, `array`, `user`, `date`, etc.
    pub kind: String,

    /// For custom fields: the plugin type URI, e.g.
    /// `com.atlassian.jira.plugin.system.customfieldtypes:textarea`.
    pub custom: Option<String>,

    /// For `array` fields: the element type, e.g. `string` (labels),
    /// `option`, `component`, `version`.
    pub items: Option<String>,

    /// For system fields: the canonical system name, e.g. `labels`,
    /// `description`. `None` for custom fields.
    pub system: Option<String>,
}

impl EditMetaField {
    /// Returns `true` when the field carries rich-text (ADF) content on the
    /// wire: textarea custom fields, plus the system `description` and
    /// `environment` fields.
    pub fn is_adf_rich_text(&self) -> bool {
        self.schema.custom.as_deref() == Some(TEXTAREA_CUSTOM_TYPE)
            || matches!(
                self.schema.system.as_deref(),
                Some("description" | "environment")
            )
    }
}

/// Introspection of the create screen for a project + issue type, returned by
/// [`AtlassianClient::get_project_create_meta`](crate::atlassian::client::AtlassianClient::get_project_create_meta).
///
/// Unlike [`EditMeta`] (which keeps only `name` + `schema`), this carries the
/// `required` flag, allowed values, and defaults — collapsing the
/// create→HTTP&nbsp;400→`field list`→`field options` recovery loop into a single
/// pre-flight call.
#[derive(Debug, Clone, Serialize)]
pub struct CreateMeta {
    /// Project key the metadata was requested for (e.g., `PROJ`).
    pub project: String,

    /// Issue type the metadata was requested for (e.g., `Task`).
    pub issue_type: String,

    /// Fields on the create screen, sorted required-first then by name.
    pub fields: Vec<CreateMetaField>,
}

/// A single field on the create screen.
#[derive(Debug, Clone, Serialize)]
pub struct CreateMetaField {
    /// Field ID (e.g., `summary` or `customfield_10001`).
    pub field_id: String,

    /// Human-readable field name.
    pub name: String,

    /// Whether the field must be supplied to create the issue.
    pub required: bool,

    /// Base schema type: `string`, `option`, `array`, `user`, `date`, etc.
    pub schema_type: String,

    /// For `array` fields: the element type (`schema.items`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<String>,

    /// For custom fields: the plugin type URI, e.g.
    /// `com.atlassian.jira.plugin.system.customfieldtypes:select`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,

    /// Allowed values for option/select/cascading-select fields (empty for
    /// free-form fields).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_values: Vec<CreateMetaAllowedValue>,

    /// The field's default value, if the create screen defines one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<serde_json::Value>,
}

/// One allowed value for a field, normalized across the shapes JIRA returns
/// (option `value`, version/component/priority `name`, cascading `children`).
#[derive(Debug, Clone, Serialize)]
pub struct CreateMetaAllowedValue {
    /// Option ID, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// Display value: the option's `value`, falling back to its `name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,

    /// Nested options for cascading-select fields.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}

/// Introspection of the edit screen for a single issue, returned by
/// [`AtlassianClient::get_issue_edit_meta`](crate::atlassian::client::AtlassianClient::get_issue_edit_meta).
///
/// Unlike [`EditMeta`] (the internal map used for write-time field resolution),
/// this preserves every editable field's `required` flag, supported
/// `operations`, full `allowed_values` (including IDs and cascading children),
/// and `default_value` in a stable display order.
#[derive(Debug, Clone, Serialize)]
pub struct IssueEditMeta {
    /// Issue key the metadata was requested for (e.g., `PROJ-123`).
    pub key: String,

    /// Fields on the edit screen, sorted required-first then by name and ID.
    pub fields: Vec<IssueEditMetaField>,
}

impl IssueEditMeta {
    /// Keeps only fields whose display `name` or `field_id` contains `search`
    /// (case-insensitive substring match). A `None` or blank query returns all
    /// fields unchanged.
    #[must_use]
    pub fn filter_search(mut self, search: Option<&str>) -> Self {
        let Some(query) = search.map(str::trim).filter(|q| !q.is_empty()) else {
            return self;
        };
        let query_lower = query.to_lowercase();
        self.fields.retain(|f| {
            f.name.to_lowercase().contains(&query_lower)
                || f.field_id.to_lowercase().contains(&query_lower)
        });
        self
    }
}

/// A single editable field on an issue's edit screen.
#[derive(Debug, Clone, Serialize)]
pub struct IssueEditMetaField {
    /// Field ID (e.g., `summary` or `customfield_10001`).
    pub field_id: String,

    /// Human-readable field name.
    pub name: String,

    /// Whether the field is required on the edit screen.
    pub required: bool,

    /// Base schema type: `string`, `option`, `array`, `user`, `date`, etc.
    pub schema_type: String,

    /// For `array` fields: the element type (`schema.items`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<String>,

    /// For custom fields: the plugin type URI, e.g.
    /// `com.atlassian.jira.plugin.system.customfieldtypes:select`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,

    /// Update operations the edit screen permits (e.g., `set`, `add`, `remove`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<String>,

    /// Allowed values for option/select/cascading-select/priority/component/version
    /// fields (empty for free-form fields).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_values: Vec<CreateMetaAllowedValue>,

    /// The field's default value, if the edit screen defines one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<serde_json::Value>,
}

/// A JIRA user, returned by `GET /rest/api/3/myself` and embedded in
/// [`JiraWatcherList::watchers`].
///
/// Jira Cloud names a user by account ID. Server and Data Center have no
/// account ID: they name a user by `name` (the user name) and `key`. Each
/// field the deployment does not have is empty (`account_id`) or `None`, and
/// left out of the output. It is read under Jira's names and written under
/// these field names, as other users in the output are.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JiraUser {
    /// User display name.
    #[serde(rename(deserialize = "displayName"))]
    pub display_name: String,

    /// User email address.
    #[serde(rename(deserialize = "emailAddress"))]
    pub email_address: Option<String>,

    /// Account ID (Jira Cloud); empty on Server and Data Center.
    #[serde(
        rename(deserialize = "accountId"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub account_id: String,

    /// User name (Server and Data Center).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// User key (Server and Data Center).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl JiraUser {
    /// What names the user in requests: the account ID on Jira Cloud, the
    /// user name on Server and Data Center (empty when Jira sent neither).
    #[must_use]
    pub fn id(&self) -> &str {
        user_id(&self.account_id, self.name.as_deref())
    }
}

/// Whether users given as `(account ID, user name)` pairs are named by user
/// name (Server and Data Center): none has an account ID and some has a user
/// name. Tables then head their ID column `USERNAME`.
pub fn named_by_user_name<'a>(users: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> bool {
    let mut any_name = false;
    for (account_id, name) in users {
        if !account_id.is_empty() {
            return false;
        }
        any_name |= name.is_some();
    }
    any_name
}

/// The account ID when there is one, else the user name, else empty.
fn user_id<'a>(account_id: &'a str, name: Option<&'a str>) -> &'a str {
    if account_id.is_empty() {
        name.unwrap_or_default()
    } else {
        account_id
    }
}

/// Result from `GET /rest/api/3/issue/{key}/watchers`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraWatcherList {
    /// Watchers on the issue.
    pub watchers: Vec<JiraUser>,

    /// Total number of watchers.
    pub watch_count: u32,
}

/// Result from `GET /rest/api/3/issue/{key}/votes`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraVotes {
    /// Total number of votes on the issue.
    pub votes: u32,

    /// Whether the current user has voted for the issue.
    pub has_voted: bool,

    /// The voters, which Jira lists only to users allowed to see them; it may
    /// be shorter than `votes`.
    pub voters: Vec<JiraUser>,
}

/// What `POST /rest/api/3/issue/{key}/remotelink` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraRemoteLinkWrite {
    /// The link's ID.
    pub id: String,
    /// Whether an existing link with the same global ID was updated (Jira
    /// answers `200 OK`) rather than a new link created (`201 Created`). An
    /// update replaces every field of the link.
    pub updated: bool,
}

/// Response from `POST /rest/api/3/issue`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraCreatedIssue {
    /// Issue key (e.g., "PROJ-124").
    pub key: String,
    /// Issue numeric ID.
    pub id: String,
    /// API self URL.
    pub self_url: String,
}

/// Issues listed by a JQL search (`POST /rest/api/3/search/jql`, or
/// `GET /rest/api/2/search` on Server and Data Center) or a board
/// or sprint listing, auto-paginated up to the caller's limit.
#[derive(Debug, Clone, Serialize)]
pub struct JiraSearchResult {
    /// Matching issues.
    pub issues: Vec<JiraIssue>,

    /// How many issues match. For a search the limit cut short this is
    /// Jira's count of every match (approximate on Jira Cloud), and for a
    /// board, sprint or backlog listing on Server or Data Center the count
    /// Jira reports; otherwise (including those listings on Jira Cloud, whose
    /// API reports no count) it is the number returned.
    pub total: u32,

    /// Whether more issues match than were returned: the limit cut the
    /// results short.
    pub has_more: bool,
}

impl JiraSearchResult {
    /// The line a table of these issues ends with when it does not show every
    /// match, or `None` when it does.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.issues.len(), self.total, self.has_more, "issues")
    }
}

/// The line a table of `shown` listed `noun` ends with when it does not show
/// every match (`has_more`, or a `total` above `shown`), or `None` when it
/// does.
pub(crate) fn listing_note(shown: usize, total: u32, has_more: bool, noun: &str) -> Option<String> {
    let total = total as usize;
    if has_more && total > shown {
        Some(format!(
            "Showing {shown} of {total} {noun}. Raise --limit, or pass 0 for all, to see more."
        ))
    } else if has_more {
        Some(format!(
            "Showing the first {shown} {noun}; more match. Raise --limit, or pass 0 for all, to see more."
        ))
    } else if total > shown {
        Some(format!("Showing {shown} of {total} {noun}."))
    } else {
        None
    }
}

/// How many issues a JQL query matches: Jira Cloud's estimate
/// (`POST /rest/api/3/search/approximate-count`), or on Server and Data
/// Center the exact `total` of `GET /rest/api/2/search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JiraIssueCount {
    /// Number of matching issues, approximate on Jira Cloud.
    pub count: u64,
}

/// A single user hit from `GET /rest/api/3/user/search`.
///
/// See [`JiraUserSearchResults`] for the wrapper. JIRA's
/// `/rest/api/3/user/search` endpoint may omit `emailAddress` and
/// `displayName` for tenants where the operating account lacks the
/// privacy-controlled fields permission, so both are optional. `accountId`
/// is the canonical identifier and is always present for atlassian-account
/// users.
#[derive(Debug, Clone, Serialize)]
pub struct JiraUserSearchResult {
    /// Account ID (unique identifier on Jira Cloud); empty on Server and Data
    /// Center, which name users by [`Self::name`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    /// User name (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// User key (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Display name. May be absent on GDPR-redacted tenants.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Email address. Often absent due to GDPR / privacy settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_address: Option<String>,
    /// Whether the account is currently active.
    pub active: bool,
    /// Account type, e.g. `"atlassian"`, `"app"`, `"customer"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
}

impl JiraUserSearchResult {
    /// What names the user in requests: the account ID on Jira Cloud, the
    /// user name on Server and Data Center.
    #[must_use]
    pub fn id(&self) -> &str {
        user_id(&self.account_id, self.name.as_deref())
    }
}

impl From<JiraUserSearchEntry> for JiraUserSearchResult {
    fn from(entry: JiraUserSearchEntry) -> Self {
        Self {
            account_id: entry.account_id,
            name: entry.name,
            key: entry.key,
            display_name: entry.display_name,
            email_address: entry.email_address,
            active: entry.active,
            account_type: entry.account_type,
        }
    }
}

/// Wrapper around [`JiraUserSearchResult`] hits from
/// `GET /rest/api/3/user/search`.
///
/// Unlike the JQL search wrappers, the user-search endpoint does not return a
/// total across all pages; `count` is therefore `users.len()`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraUserSearchResults {
    /// Matching users.
    pub users: Vec<JiraUserSearchResult>,
    /// Number of users returned (the JIRA API does not report a true total
    /// across all pages; `count` is `users.len()`).
    pub count: u32,
}

/// What a search for assignable users is about: the users Jira lets be
/// assigned one existing issue, or new issues in one or more projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignableScope {
    /// An existing issue, by key (e.g. `PROJ-123`).
    Issue(String),
    /// New issues in these projects, by key (case-sensitive, as Jira has them).
    Projects(Vec<String>),
}

impl AssignableScope {
    /// The scope in words, for messages: `PROJ-1`, or `issues in PROJ`.
    pub fn describe(&self) -> String {
        match self {
            Self::Issue(key) => key.trim().to_string(),
            Self::Projects(keys) => format!("issues in {}", Self::project_keys(keys).join(", ")),
        }
    }

    /// The `jira user assignable` flag that lists the users in this scope.
    pub fn cli_flag(&self) -> String {
        match self {
            Self::Issue(key) => format!("--issue {}", key.trim()),
            Self::Projects(keys) => format!("--project {}", Self::project_keys(keys).join(",")),
        }
    }

    /// The project keys with surrounding whitespace removed and blanks dropped.
    pub(crate) fn project_keys(keys: &[String]) -> Vec<&str> {
        keys.iter()
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
            .collect()
    }
}

/// A single user resolved by account ID via `GET /rest/api/3/user?accountId=`.
///
/// Unlike the search result, this is the *reverse* direction (ID → record) and
/// is failure-tolerant: on a per-ID lookup failure (unknown / anonymised
/// account, or a non-auth error) all fields except `account_id` are `None` and
/// `error` carries the reason, so a batch lookup never aborts for one bad ID.
/// Deactivated accounts still come back as a real record with `active: false`.
///
/// See [`JiraUserGetResults`] for the batch wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct JiraUserRecord {
    /// Account ID (always present on Jira Cloud — echoed back even when the
    /// lookup failed); empty on Server and Data Center.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    /// User name (Server and Data Center; echoed back even when the lookup
    /// failed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// User key (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Display name. Absent on GDPR-redacted tenants or failed lookups.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Email address. Often absent due to GDPR / privacy settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_address: Option<String>,
    /// Whether the account is currently active. `None` when the lookup failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    /// Account type, e.g. `"atlassian"`, `"app"`, `"customer"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    /// Reason this ID could not be resolved (e.g. `"HTTP 404"`). Absent on
    /// success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl JiraUserRecord {
    /// What names the user in requests: the account ID on Jira Cloud, the
    /// user name on Server and Data Center.
    #[must_use]
    pub fn id(&self) -> &str {
        user_id(&self.account_id, self.name.as_deref())
    }
}

/// Batch wrapper around [`JiraUserRecord`] from resolving one or more account
/// IDs via `GET /rest/api/3/user?accountId=`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraUserGetResults {
    /// Resolved users, one per requested account ID (in request order).
    pub users: Vec<JiraUserRecord>,
}

/// A JIRA issue comment returned by `GET /rest/api/3/issue/{key}/comment`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraComment {
    /// Comment ID.
    pub id: String,
    /// Author display name.
    pub author: String,
    /// Author account ID, when Jira gives one (not for an anonymous or
    /// deleted author).
    pub author_account_id: Option<String>,
    /// Comment body as raw ADF JSON.
    pub body_adf: Option<serde_json::Value>,
    /// ISO 8601 creation timestamp.
    pub created: String,
    /// ISO 8601 last-update timestamp, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// The group or project role the comment is restricted to. Absent when
    /// the comment is visible to everyone who can see the issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<JiraReportedVisibility>,
    /// Jira's `jsdPublic`, when it gives one. `false` on an internal comment of
    /// a Service Management request. `true` does not mean that a customer can
    /// see the comment: Jira also gives it for a restricted comment, for an
    /// issue that is not a customer request and in other kinds of project
    /// (rust-works/jiraiya#779).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jsd_public: Option<bool>,
}

/// A comment with its author's account ID: what is needed to recognise a
/// comment the caller wrote. The ID is also on the comment itself, as
/// [`JiraComment::author_account_id`].
#[derive(Debug, Clone)]
pub struct JiraAuthoredComment {
    /// The comment.
    pub comment: JiraComment,
    /// The author's account ID, when Jira gives one.
    pub author_account_id: Option<String>,
}

/// A comment's or worklog's visibility restriction as Jira reports it, in the
/// `visibility` object of a read or write response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraReportedVisibility {
    /// `"group"` or `"role"`. Jira's schema does not require it, so an item
    /// without one reads as an empty type rather than failing the whole read.
    #[serde(rename = "type", default)]
    pub ty: String,
    /// Group name or project role name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Group ID, or for a role its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
}

impl std::fmt::Display for JiraReportedVisibility {
    /// Renders as `<type> <name>`, falling back to the identifier when Jira
    /// gives no name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let target = self
            .value
            .as_deref()
            .or(self.identifier.as_deref())
            .unwrap_or("?");
        write!(f, "{} {target}", self.ty)
    }
}

impl JiraReportedVisibility {
    /// Whether this restriction, as Jira reports it, can be the one
    /// `requested`: false only when it names a different type, group or role.
    ///
    /// Names compare without regard to case, as Jira matches them. A part
    /// Jira leaves out is not held against it: a group asked for by name
    /// matches one reported by ID alone, and one asked for by ID matches one
    /// reported by name alone, since neither can be compared. A role's
    /// `identifier` is its name.
    pub fn may_be(&self, requested: &JiraVisibility) -> bool {
        let same = |reported: Option<&str>, asked: &str| {
            reported.is_none_or(|reported| reported.eq_ignore_ascii_case(asked))
        };
        if !self.ty.is_empty() && !self.ty.eq_ignore_ascii_case(&requested.ty.to_string()) {
            return false;
        }
        match (&requested.target, requested.ty) {
            (JiraVisibilityTarget::Name(name), JiraVisibilityType::Role) => {
                same(self.value.as_deref(), name) && same(self.identifier.as_deref(), name)
            }
            (JiraVisibilityTarget::Name(name), JiraVisibilityType::Group) => {
                same(self.value.as_deref(), name)
            }
            (JiraVisibilityTarget::Id(id), _) => same(self.identifier.as_deref(), id),
        }
    }
}

/// Visibility restriction kind sent in the `visibility` object of a comment
/// or worklog write.
///
/// Note: this is a write-path type — it is *sent* to JIRA when scoping an
/// item, not parsed from read responses (see [`JiraReportedVisibility`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JiraVisibilityType {
    /// Restrict to members of a JIRA group.
    Group,
    /// Restrict to holders of a project role.
    Role,
}

impl std::fmt::Display for JiraVisibilityType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Group => "group",
            Self::Role => "role",
        })
    }
}

/// How a visibility restriction names its group or role.
///
/// Jira takes a name as `value` and an ID as `identifier`, and refuses a body
/// that has both. For a group, `identifier` is the group ID (a group name sent
/// there is reported as an unknown group ID); for a role it is the role name,
/// so a role is only ever given by [`Name`](Self::Name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JiraVisibilityTarget {
    /// Group name or project role name, sent as `value`.
    Name(String),
    /// Group ID, sent as `identifier`.
    Id(String),
}

/// Visibility restriction applied when posting or editing a JIRA comment or
/// worklog.
///
/// Serialised as the `visibility` object on the request body of the comment
/// and worklog add and edit endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraVisibility {
    /// Whether the restriction targets a group or a project role.
    pub ty: JiraVisibilityType,
    /// The group or role, by name or by ID.
    pub target: JiraVisibilityTarget,
}

impl JiraVisibility {
    /// A restriction on `item` (`"comment"`, `"worklog"`, named in errors),
    /// refusing what Jira would reject with a less clear message: a blank name
    /// or ID, and a project role given by ID (Jira reads a role's `identifier`
    /// as its name, so a role ID matches no role).
    pub fn new(
        item: &str,
        ty: JiraVisibilityType,
        target: JiraVisibilityTarget,
    ) -> anyhow::Result<Self> {
        let (JiraVisibilityTarget::Name(text) | JiraVisibilityTarget::Id(text)) = &target;
        if text.trim().is_empty() {
            anyhow::bail!("the {ty} to restrict the {item} to is blank");
        }
        if matches!(
            (ty, &target),
            (JiraVisibilityType::Role, JiraVisibilityTarget::Id(_))
        ) {
            anyhow::bail!(
                "a project role is given by name (`--visibility-value`, MCP `visibility.value`), \
                 not by ID; only a group can be given by ID"
            );
        }
        Ok(Self { ty, target })
    }

    /// A restriction on `item` from a name (`value`) or a group ID
    /// (`identifier`), as the CLI flags and the MCP `visibility` object give
    /// them. Refuses neither and both, then whatever [`Self::new`] refuses.
    pub fn from_parts(
        item: &str,
        ty: JiraVisibilityType,
        value: Option<String>,
        identifier: Option<String>,
    ) -> anyhow::Result<Self> {
        let target = match (value, identifier) {
            (Some(name), None) => JiraVisibilityTarget::Name(name),
            (None, Some(id)) => JiraVisibilityTarget::Id(id),
            _ => anyhow::bail!(
                "a {item} restricted to a {ty} needs exactly one of a name \
                 (`--visibility-value`, MCP `visibility.value`) or a group ID \
                 (`--visibility-id`, MCP `visibility.identifier`)"
            ),
        };
        Self::new(item, ty, target)
    }
}

impl std::fmt::Display for JiraVisibility {
    /// Renders as `<type> <name>` or `<type> ID <id>`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.target {
            JiraVisibilityTarget::Name(name) => write!(f, "{} {name}", self.ty),
            JiraVisibilityTarget::Id(id) => write!(f, "{} ID {id}", self.ty),
        }
    }
}

impl Serialize for JiraVisibility {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("JiraVisibility", 2)?;
        s.serialize_field("type", &self.ty)?;
        match &self.target {
            JiraVisibilityTarget::Name(name) => s.serialize_field("value", name)?,
            JiraVisibilityTarget::Id(id) => s.serialize_field("identifier", id)?,
        }
        s.end()
    }
}

/// A change to the restriction of an existing comment or worklog.
///
/// Jira keeps an item's restriction when an edit's body has no `visibility`
/// key, so "keep" is the absence of a change (`Option::None`). Removing one
/// takes `"visibility": null`, which this serialises as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JiraVisibilityChange {
    /// Restrict the item to a group or project role.
    Restrict(JiraVisibility),
    /// Remove the item's restriction, so everyone who can see the issue can
    /// see it.
    Remove,
}

impl Serialize for JiraVisibilityChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Restrict(visibility) => visibility.serialize(serializer),
            Self::Remove => serializer.serialize_none(),
        }
    }
}

/// A JIRA project hit from `GET /rest/api/3/project/search`.
///
/// See [`JiraProjectList`] for the paginated wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct JiraProject {
    /// Project ID.
    pub id: String,
    /// Project key (e.g., "PROJ").
    pub key: String,
    /// Project name.
    pub name: String,
    /// Project type key (e.g., "software", "business").
    pub project_type: Option<String>,
    /// Project lead display name.
    pub lead: Option<String>,
}

/// Paginated wrapper around [`JiraProject`] hits from
/// `GET /rest/api/3/project/search`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraProjectList {
    /// Projects returned.
    pub projects: Vec<JiraProject>,
    /// How many projects there are: the count Jira reports, or the number
    /// returned when Jira reports none.
    pub total: u32,
    /// Whether more projects exist than were returned: the limit cut the
    /// list short.
    pub has_more: bool,
}

impl JiraProjectList {
    /// The line a table of these projects ends with when it does not show
    /// every one, or `None` when it does.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.projects.len(), self.total, self.has_more, "projects")
    }
}

/// One project's details, from `GET /rest/api/3/project/{projectIdOrKey}`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraProjectDetails {
    /// Project ID.
    pub id: String,
    /// Project key (e.g., "PROJ").
    pub key: String,
    /// Project name.
    pub name: String,
    /// Project description, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Project type key (e.g., "software", "business").
    pub project_type: Option<String>,
    /// `classic` for a company-managed project, `next-gen` for a team-managed one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// Project lead display name.
    pub lead: Option<String>,
    /// The project's issue types.
    pub issue_types: Vec<JiraIssueType>,
}

/// An issue type, as listed for a project.
#[derive(Debug, Clone, Serialize)]
pub struct JiraIssueType {
    /// Issue type ID.
    pub id: String,
    /// Issue type name (e.g., "Task").
    pub name: String,
    /// Whether issues of this type are subtasks.
    pub subtask: bool,
    /// Level in the issue hierarchy: `1` for epics, `0` for standard types,
    /// `-1` for subtasks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hierarchy_level: Option<i32>,
    /// Issue type description, when it is not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The statuses one issue type of a project can be in, from
/// `GET /rest/api/3/project/{projectIdOrKey}/statuses`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraIssueTypeStatuses {
    /// Issue type ID.
    pub issue_type_id: String,
    /// Issue type name.
    pub issue_type: String,
    /// Whether issues of this type are subtasks.
    pub subtask: bool,
    /// The statuses of the issue type's workflow.
    pub statuses: Vec<JiraStatus>,
}

/// A workflow status.
#[derive(Debug, Clone, Serialize)]
pub struct JiraStatus {
    /// Status ID.
    pub id: String,
    /// Status name (e.g., "In Progress").
    pub name: String,
    /// Status category key: `new`, `indeterminate` or `done`.
    pub category: Option<String>,
}

/// An issue priority, from `GET /rest/api/3/priority/search` (Cloud) or
/// `GET /rest/api/2/priority` (Server and Data Center).
#[derive(Debug, Clone, Serialize)]
pub struct JiraPriority {
    /// Priority ID.
    pub id: String,
    /// Priority name (e.g., "High").
    pub name: String,
    /// Priority description, when it is not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether this is the default priority, or `None` when Jira does not
    /// say (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
}

/// An issue resolution, from `GET /rest/api/3/resolution/search` (Cloud) or
/// `GET /rest/api/2/resolution` (Server and Data Center).
#[derive(Debug, Clone, Serialize)]
pub struct JiraResolution {
    /// Resolution ID.
    pub id: String,
    /// Resolution name (e.g., "Done").
    pub name: String,
    /// Resolution description, when it is not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether this is the default resolution, or `None` when Jira does not
    /// say (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
}

/// Plugin type URI for the rich-text "textarea" custom field. Used to
/// distinguish ADF-required custom fields from scalar ones.
pub(crate) const TEXTAREA_CUSTOM_TYPE: &str =
    "com.atlassian.jira.plugin.system.customfieldtypes:textarea";

/// A JIRA field definition returned by `GET /rest/api/3/field`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraField {
    /// Field ID (e.g., "summary", "customfield_10001").
    pub id: String,
    /// Human-readable field name.
    pub name: String,
    /// Whether this is a custom field.
    pub custom: bool,
    /// Schema type. Mostly the raw `schema.type` from the API (`"string"`,
    /// `"array"`, `"option"`, ...). For rich-text custom fields this is
    /// `"richtext"`, mapped from `schema.custom` so callers can detect
    /// ADF-required fields without inspecting the plugin URI.
    pub schema_type: Option<String>,
    /// Raw `schema.custom` plugin URI for custom fields, e.g.
    /// `com.atlassian.jira.plugin.system.customfieldtypes:textarea`. Absent
    /// for system fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_custom: Option<String>,
    /// The ID of the one project a team-managed project's field belongs to;
    /// `None` for a field of the whole site. Not part of `jira field list`.
    #[serde(skip)]
    pub project_id: Option<String>,
}

/// An option value for a select, multi-select or cascading-select JIRA
/// custom field, returned by
/// `GET /rest/api/3/field/{id}/context/{ctxId}/option`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraFieldOption {
    /// Option ID.
    pub id: String,
    /// Option display value.
    pub value: String,
    /// Whether the option is disabled: kept on issues that have it, but not
    /// offered for new values.
    pub disabled: bool,
    /// For a cascading-select child option, the ID of its parent option.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// For a cascading-select child option, the value of its parent option.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_value: Option<String>,
}

/// A JIRA agile board hit from `GET /rest/agile/1.0/board`.
///
/// See [`AgileBoardList`] for the paginated wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoard {
    /// Board ID.
    pub id: u64,
    /// Board name.
    pub name: String,
    /// Board type (e.g., "scrum", "kanban").
    pub board_type: String,
    /// Project key associated with the board, if available.
    pub project_key: Option<String>,
    /// ID of the project associated with the board, if available.
    pub project_id: Option<String>,
}

/// Paginated wrapper around [`AgileBoard`] hits from
/// `GET /rest/agile/1.0/board`.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoardList {
    /// Boards returned.
    pub boards: Vec<AgileBoard>,
    /// How many boards match: the count Jira reports, or the number returned
    /// when Jira reports none.
    pub total: u32,
    /// Whether more boards match than were returned: the limit cut the list
    /// short.
    pub has_more: bool,
}

impl AgileBoardList {
    /// The line a table of these boards ends with when it does not show
    /// every match, or `None` when it does.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.boards.len(), self.total, self.has_more, "boards")
    }
}

/// A JIRA agile sprint hit from `GET /rest/agile/1.0/board/{boardId}/sprint`.
///
/// See [`AgileSprintList`] for the paginated wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct AgileSprint {
    /// Sprint ID.
    pub id: u64,
    /// Sprint name.
    pub name: String,
    /// Sprint state (e.g., "active", "future", "closed").
    pub state: String,
    /// Sprint start date (ISO 8601).
    pub start_date: Option<String>,
    /// Sprint end date (ISO 8601).
    pub end_date: Option<String>,
    /// Sprint goal.
    pub goal: Option<String>,
    /// When the sprint was closed (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complete_date: Option<String>,
    /// The board the sprint was created on. A board also lists the sprints of
    /// other boards that hold its issues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_board_id: Option<u64>,
}

/// Paginated wrapper around [`AgileSprint`] hits from
/// `GET /rest/agile/1.0/board/{boardId}/sprint`.
#[derive(Debug, Clone, Serialize)]
pub struct AgileSprintList {
    /// Sprints returned.
    pub sprints: Vec<AgileSprint>,
    /// How many sprints match: the count Jira reports, or the number
    /// returned when Jira reports none.
    pub total: u32,
    /// Whether more sprints match than were returned: the limit cut the list
    /// short.
    pub has_more: bool,
}

impl AgileSprintList {
    /// The line a table of these sprints ends with when it does not show
    /// every match, or `None` when it does.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.sprints.len(), self.total, self.has_more, "sprints")
    }
}

/// A board's configuration, from
/// `GET /rest/agile/1.0/board/{boardId}/configuration`.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoardConfig {
    /// Board ID.
    pub id: u64,
    /// Board name.
    pub name: String,
    /// Board type (e.g., "scrum", "kanban", "simple"), when Jira reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_type: Option<String>,
    /// The project or user the board belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<AgileBoardConfigLocation>,
    /// ID of the saved filter that selects the board's issues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter_id: Option<String>,
    /// The kanban board's JQL sub-query, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_query: Option<String>,
    /// Columns, in board order.
    pub columns: Vec<AgileBoardColumn>,
    /// What the column minimum and maximum count (`none`, `issueCount`,
    /// `issueCountExclSubs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraint_type: Option<String>,
    /// How issues are estimated (scrum boards).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimation: Option<AgileBoardEstimation>,
    /// ID of the custom field that holds the rank.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank_field_id: Option<u64>,
}

/// The container a board belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgileBoardConfigLocation {
    /// `project` or `user`.
    #[serde(
        rename(deserialize = "type"),
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub location_type: Option<String>,
    /// Project key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Project or user ID (Jira sends it as a string or a number).
    #[serde(
        default,
        deserialize_with = "string_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    /// Project or user name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Reads an optional ID that Jira sends as a string or as a number.
pub(crate) fn string_or_number<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(s)) => Some(s),
            Some(serde_json::Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        },
    )
}

/// One column of a board.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoardColumn {
    /// Column name.
    pub name: String,
    /// The statuses mapped to the column.
    pub statuses: Vec<AgileBoardColumnStatus>,
    /// Minimum issue count, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    /// Maximum issue count, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
}

/// A status mapped to a board column.
///
/// Jira's board configuration names each status by ID only; the name and
/// category come from Jira's status list, read alongside it, and are absent
/// when that list could not be read or does not hold the status.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoardColumnStatus {
    /// Status ID.
    pub id: String,
    /// Status name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Jira's status category key: `new`, `indeterminate`, `done`, or
    /// `undefined` for a status with no category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// An epic on a board, from `GET /rest/agile/1.0/board/{boardId}/epic`.
///
/// See [`AgileEpicList`] for the paginated wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct AgileEpic {
    /// Epic issue ID.
    pub id: u64,
    /// Epic issue key.
    pub key: String,
    /// Epic name. A team-managed project's epics have none; their title is
    /// the summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Epic summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Epic colour key (e.g. `color_4`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Whether the epic is done.
    pub done: bool,
}

impl AgileEpic {
    /// The epic's title: its name, or its summary when it has no name.
    #[must_use]
    pub fn title(&self) -> &str {
        self.name
            .as_deref()
            .or(self.summary.as_deref())
            .unwrap_or_default()
    }
}

/// Paginated wrapper around [`AgileEpic`] hits from
/// `GET /rest/agile/1.0/board/{boardId}/epic`.
#[derive(Debug, Clone, Serialize)]
pub struct AgileEpicList {
    /// Epics returned.
    pub epics: Vec<AgileEpic>,
    /// How many epics match: the count Jira reports, or the number returned
    /// when Jira reports none.
    pub total: u32,
    /// Whether more epics match than were returned: the limit cut the list
    /// short.
    pub has_more: bool,
}

impl AgileEpicList {
    /// The line a table of these epics ends with when it does not show every
    /// match, or `None` when it does.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.epics.len(), self.total, self.has_more, "epics")
    }
}

/// How a board estimates issues.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoardEstimation {
    /// `none`, `issueCount` or `field`.
    pub estimation_type: String,
    /// The estimation field's ID, when the type is `field`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_id: Option<String>,
    /// The estimation field's display name, when the type is `field`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_name: Option<String>,
}

/// Where ranked issues go relative to another issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RankPosition {
    /// Immediately before this issue (key or ID).
    Before(String),
    /// Immediately after this issue (key or ID).
    After(String),
}

/// The outcome for one issue of a move or rank request.
#[derive(Debug, Clone, Serialize)]
pub struct AgileIssueResult {
    /// The issue key, or the key or ID as given when Jira reported none.
    pub issue: String,
    /// Whether the issue was moved or ranked.
    pub ok: bool,
    /// Why it was not, as Jira reported it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Per-issue outcomes of a move or rank request, which Jira can apply to some
/// issues and not others (HTTP 207).
#[derive(Debug, Clone, Serialize)]
pub struct AgileIssueResults {
    /// Number of issues moved or ranked.
    pub succeeded: u32,
    /// Number of issues that were not.
    pub failed: u32,
    /// One entry per issue, in request order.
    pub issues: Vec<AgileIssueResult>,
}

impl AgileIssueResults {
    /// How many issues were moved or ranked, and which were not and why, in
    /// one line: the record of a call cancelled during its last request.
    #[must_use]
    pub fn progress(&self) -> String {
        let mut progress = format!(
            "{} of {} issues succeeded",
            self.succeeded,
            self.issues.len()
        );
        let failed: Vec<String> = self
            .issues
            .iter()
            .filter(|r| !r.ok)
            .map(|r| {
                if r.errors.is_empty() {
                    r.issue.clone()
                } else {
                    format!("{} ({})", r.issue, r.errors.join(", "))
                }
            })
            .collect();
        if !failed.is_empty() {
            progress.push_str(&format!("; failed: {}", failed.join(", ")));
        }
        progress
    }
}

/// What an edit does with one of a version's dates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JiraVersionDateChange<'a> {
    /// Leaves the date as it is.
    #[default]
    Keep,
    /// Sets the date (ISO 8601, `YYYY-MM-DD`).
    Set(&'a str),
    /// Removes the date.
    Clear,
}

impl<'a> JiraVersionDateChange<'a> {
    /// The change a caller asked for with an optional new date and a request
    /// to clear it, or `None` when it asked for both.
    pub fn from_request(date: Option<&'a str>, clear: bool) -> Option<Self> {
        match (date, clear) {
            (None, false) => Some(Self::Keep),
            (Some(date), false) => Some(Self::Set(date)),
            (None, true) => Some(Self::Clear),
            (Some(_), true) => None,
        }
    }
}

impl<'a> From<Option<&'a str>> for JiraVersionDateChange<'a> {
    /// `Some` sets the date and `None` keeps it.
    fn from(date: Option<&'a str>) -> Self {
        date.map_or(Self::Keep, Self::Set)
    }
}

/// The changes [`AtlassianClient::edit_project_version`] makes to a version.
/// What is left at its default keeps its value.
///
/// [`AtlassianClient::edit_project_version`]: crate::atlassian::client::AtlassianClient::edit_project_version
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JiraVersionEdit<'a> {
    /// New name.
    pub name: Option<&'a str>,
    /// New description.
    pub description: Option<&'a str>,
    /// Whether the version is released.
    pub released: Option<bool>,
    /// Whether the version is archived.
    pub archived: Option<bool>,
    /// What to do with the start date.
    pub start_date: JiraVersionDateChange<'a>,
    /// What to do with the release date.
    pub release_date: JiraVersionDateChange<'a>,
    /// Self-link URI of the version to move unresolved issues to when
    /// releasing (`moveUnfixedIssuesTo`).
    pub move_unfixed_issues_to: Option<&'a str>,
}

/// A JIRA project version (release version), returned by
/// `GET /rest/api/3/project/{projectIdOrKey}/version` and created via
/// `POST /rest/api/3/version`.
///
/// See [`JiraProjectVersionList`] for the paginated wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct JiraProjectVersion {
    /// Version ID.
    pub id: String,
    /// Version name (e.g., "1.0.0").
    pub name: String,
    /// Version description.
    pub description: Option<String>,
    /// Owning project key.
    pub project_key: String,
    /// Whether the version is released.
    pub released: bool,
    /// Whether the version is archived.
    pub archived: bool,
    /// Release date (ISO 8601, `YYYY-MM-DD`).
    pub release_date: Option<String>,
    /// Start date (ISO 8601, `YYYY-MM-DD`).
    pub start_date: Option<String>,
}

/// Paginated wrapper around [`JiraProjectVersion`] hits from
/// `GET /rest/api/3/project/{projectIdOrKey}/version`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraProjectVersionList {
    /// Versions returned.
    pub versions: Vec<JiraProjectVersion>,
    /// Number of versions returned. The listing is not paged or limited, so
    /// this is every version that matches the filters.
    pub total: u32,
}

/// One project version with its issue counts, from
/// `GET /rest/api/3/version/{id}`, `.../relatedIssueCounts` and
/// `.../unresolvedIssueCount`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraVersionDetails {
    /// Version ID.
    pub id: String,
    /// Version name (e.g., "1.0.0").
    pub name: String,
    /// Version description.
    pub description: Option<String>,
    /// ID of the owning project (Jira returns no key here).
    pub project_id: Option<u64>,
    /// Whether the version is released.
    pub released: bool,
    /// Whether the version is archived.
    pub archived: bool,
    /// Whether Jira considers the version overdue (unreleased past its
    /// release date); absent when Jira does not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overdue: Option<bool>,
    /// Release date (ISO 8601, `YYYY-MM-DD`).
    pub release_date: Option<String>,
    /// Start date (ISO 8601, `YYYY-MM-DD`).
    pub start_date: Option<String>,
    /// How many issues reference the version.
    pub issue_counts: JiraVersionIssueCounts,
}

/// How many issues reference a version, and how many of them are unresolved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct JiraVersionIssueCounts {
    /// Issues whose Fix versions include the version.
    pub fixed: u64,
    /// Issues whose Affects versions include the version.
    pub affected: u64,
    /// Issues where a version-picker custom field holds the version.
    pub in_custom_fields: u64,
    /// The same, per custom field.
    pub custom_fields: Vec<JiraVersionCustomFieldCount>,
    /// Issues in the version, as Jira counts them for its unresolved count.
    pub issues: u64,
    /// Those of `issues` that are unresolved.
    pub unresolved: u64,
}

/// How many issues hold a version in one version-picker custom field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraVersionCustomFieldCount {
    /// Field ID (`customfield_<n>`).
    pub field_id: String,
    /// Field name.
    pub field_name: String,
    /// Issues where the field holds the version.
    pub issues: u64,
}

/// A version's issue count and unresolved issue count
/// (`GET /rest/api/3/version/{id}/unresolvedIssueCount`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct JiraVersionUnresolvedCount {
    /// Issues in the version.
    #[serde(rename = "issuesCount", default)]
    pub issues: u64,
    /// Those of them that are unresolved.
    #[serde(rename = "issuesUnresolvedCount", default)]
    pub unresolved: u64,
}

/// What releasing a version found about its unresolved issues.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct JiraVersionRelease {
    /// Unresolved issues left in the version, when Jira could count them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved_issues: Option<u64>,
    /// Unresolved issues moved to [`moved_to`](Self::moved_to), when
    /// `move_unfixed_issues_to` was given and Jira could count them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_unresolved_issues: Option<u64>,
    /// Target version ID that unresolved issues were moved to, when
    /// `move_unfixed_issues_to` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    /// Display name of the target version (`version 10001 (1.1)`), when
    /// `move_unfixed_issues_to` was given; omitted in serialized YAML.
    #[serde(skip_serializing)]
    pub moved_to_name: Option<String>,
    /// A warning for the caller: unresolved issues remain, or they could not
    /// be counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl JiraVersionRelease {
    /// Clause describing what happened (`past = true`) or would happen
    /// (`past = false`) to unresolved issues when [`moved_to_name`](Self::moved_to_name)
    /// is set; `None` when no move target was given.
    #[must_use]
    pub fn move_clause(&self, past: bool) -> Option<String> {
        let target = self.moved_to_name.as_deref()?;
        Some(match self.moved_unresolved_issues {
            Some(0) => format!(" (no unresolved issues to move to {target})"),
            Some(n) => {
                let noun = if n == 1 { "issue" } else { "issues" };
                if past {
                    format!(" (moved {n} unresolved {noun} to {target})")
                } else {
                    format!(", moving {n} unresolved {noun} to {target}")
                }
            }
            None => {
                if past {
                    format!(" (moving unresolved issues to {target})")
                } else {
                    format!(", moving unresolved issues to {target}")
                }
            }
        })
    }
}

/// What a dry run of releasing a version read and would send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraVersionReleasePreview {
    /// Display name of the version to release (`version 10000 (1.0)`).
    pub version: String,
    /// What the dry run found about unresolved issues and any move target.
    pub release: JiraVersionRelease,
    /// API path of the `PUT` request (e.g. `/rest/api/3/version/10000`).
    pub path: String,
    /// JSON body that would be sent in the `PUT` request.
    pub body: serde_json::Value,
}

/// A project component (`GET /rest/api/3/project/{key}/components`,
/// `POST /rest/api/3/component`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct JiraComponent {
    /// Component ID.
    pub id: String,
    /// Component name.
    pub name: String,
    /// Component description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The lead's display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead: Option<String>,
    /// The lead's account ID (Jira Cloud).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_account_id: Option<String>,
    /// The lead's user name (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_user_name: Option<String>,
    /// Whom a new issue of the component is nominally assigned, as Jira
    /// spells it: `PROJECT_DEFAULT`, `COMPONENT_LEAD`, `PROJECT_LEAD` or
    /// `UNASSIGNED`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_type: Option<String>,
    /// The assignee type Jira applies, which differs from
    /// [`assignee_type`](Self::assignee_type) when that one cannot be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_assignee_type: Option<String>,
}

impl JiraComponent {
    /// The assignee type Jira applies in place of the component's own, when
    /// it cannot apply that one.
    pub fn assignee_fallback(&self) -> Option<&str> {
        let kept = self.assignee_type.as_deref()?;
        self.real_assignee_type
            .as_deref()
            .filter(|real| *real != kept)
    }
}

/// Wire shape for a component (`GET`/`POST`/`PUT` component responses).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JiraComponentEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) lead: Option<JiraComponentLeadEntry>,
    #[serde(default)]
    pub(crate) assignee_type: Option<String>,
    #[serde(default)]
    pub(crate) real_assignee_type: Option<String>,
}

/// Wire shape for a component's lead: a user, named by account ID on Jira
/// Cloud and by user name on Server and Data Center.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JiraComponentLeadEntry {
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

impl From<JiraComponentEntry> for JiraComponent {
    fn from(entry: JiraComponentEntry) -> Self {
        let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
        let (lead, lead_account_id, lead_user_name) =
            entry.lead.map_or((None, None, None), |lead| {
                (
                    filled(lead.display_name),
                    filled(lead.account_id),
                    filled(lead.name),
                )
            });
        Self {
            id: entry.id,
            name: entry.name,
            description: entry.description,
            lead,
            lead_account_id,
            lead_user_name,
            assignee_type: filled(entry.assignee_type),
            real_assignee_type: filled(entry.real_assignee_type),
        }
    }
}

/// Whom Jira nominally assigns a new issue of a component: its
/// `assigneeType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JiraComponentAssigneeType {
    /// The project's default assignee.
    ProjectDefault,
    /// The component's lead.
    ComponentLead,
    /// The project's lead.
    ProjectLead,
    /// Nobody.
    Unassigned,
}

impl JiraComponentAssigneeType {
    /// Jira's spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectDefault => "PROJECT_DEFAULT",
            Self::ComponentLead => "COMPONENT_LEAD",
            Self::ProjectLead => "PROJECT_LEAD",
            Self::Unassigned => "UNASSIGNED",
        }
    }
}

/// A change to a component's lead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JiraComponentLeadChange<'a> {
    /// Leaves the lead as it is.
    #[default]
    Keep,
    /// Makes this user the lead: an account ID (Jira Cloud), a user name
    /// (Server and Data Center) or `me`.
    Set(&'a str),
    /// Removes the lead.
    Clear,
}

impl<'a> JiraComponentLeadChange<'a> {
    /// The change a caller asked for with an optional new lead and a request
    /// to clear it, or `None` when it asked for both.
    pub fn from_request(lead: Option<&'a str>, clear: bool) -> Option<Self> {
        match (lead, clear) {
            (None, false) => Some(Self::Keep),
            (Some(lead), false) => Some(Self::Set(lead)),
            (None, true) => Some(Self::Clear),
            (Some(_), true) => None,
        }
    }
}

/// A component for [`AtlassianClient::create_component_with`] to create. What
/// is left at its default Jira chooses.
///
/// [`AtlassianClient::create_component_with`]: crate::atlassian::client::AtlassianClient::create_component_with
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JiraNewComponent<'a> {
    /// Name.
    pub name: &'a str,
    /// Description.
    pub description: Option<&'a str>,
    /// Lead: an account ID (Jira Cloud), a user name (Server and Data Center)
    /// or `me`.
    pub lead: Option<&'a str>,
    /// Default assignee type.
    pub assignee_type: Option<JiraComponentAssigneeType>,
}

/// The changes [`AtlassianClient::edit_component`] makes to a component. What
/// is left at its default keeps its value.
///
/// [`AtlassianClient::edit_component`]: crate::atlassian::client::AtlassianClient::edit_component
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JiraComponentEdit<'a> {
    /// New name.
    pub name: Option<&'a str>,
    /// New description.
    pub description: Option<&'a str>,
    /// What to do with the lead.
    pub lead: JiraComponentLeadChange<'a>,
    /// New default assignee type.
    pub assignee_type: Option<JiraComponentAssigneeType>,
}

/// A JIRA issue changelog entry, returned in the `changelog.histories` array
/// of `GET /rest/api/3/issue/{key}?expand=changelog`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraChangelogEntry {
    /// Entry ID.
    pub id: String,
    /// Author display name.
    pub author: String,
    /// Author account ID, when Jira gives one (not for a change made by an
    /// anonymous or deleted user, or by Jira itself).
    pub author_account_id: Option<String>,
    /// Author user name, on Server and Data Center, which have no account
    /// IDs. Absent on Jira Cloud.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    /// ISO 8601 timestamp.
    pub created: String,
    /// Changed items.
    pub items: Vec<JiraChangelogItem>,
}

/// A single field change embedded in a [`JiraChangelogEntry`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraChangelogItem {
    /// Field name that changed.
    pub field: String,
    /// Previous value (display string).
    pub from_string: Option<String>,
    /// New value (display string).
    pub to_string: Option<String>,
}

/// A JIRA issue link type returned by `GET /rest/api/3/issueLinkType`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraLinkType {
    /// Link type ID.
    pub id: String,
    /// Link type name (e.g., "Blocks", "Clones").
    pub name: String,
    /// Inward description (e.g., "is blocked by").
    pub inward: String,
    /// Outward description (e.g., "blocks").
    pub outward: String,
}

/// A link on a JIRA issue, as it appears in the `issuelinks` field of
/// `GET /rest/api/3/issue/{key}`. Created via `POST /rest/api/3/issueLink` and
/// removed via `DELETE /rest/api/3/issueLink/{id}`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraIssueLink {
    /// Link ID (used for removal).
    pub id: String,
    /// Link type name.
    pub link_type: String,
    /// Direction: "inward" or "outward".
    pub direction: String,
    /// The linked issue key.
    pub linked_issue_key: String,
    /// The linked issue summary.
    pub linked_issue_summary: String,
}

/// Standard Jira remote-link `application.type` for Confluence pages.
///
/// Jira uses this value to place the remote link in the issue's native
/// Confluence pages panel rather than generic web links.
pub const CONFLUENCE_APPLICATION_TYPE: &str = "com.atlassian.confluence";

/// Default `application.name` for a Confluence remote link on Jira Cloud.
pub const CONFLUENCE_DEFAULT_APPLICATION_NAME: &str = "System Confluence";

/// Default `relationship` label for a Confluence remote link.
pub const CONFLUENCE_DEFAULT_RELATIONSHIP: &str = "Wiki Page";

/// A Confluence page resolved for linking to a Jira issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceRemoteLinkTarget {
    /// Confluence page ID.
    pub page_id: String,
    /// Canonical web URL of the page.
    pub url: String,
    /// Page title (or caller-supplied override).
    pub title: String,
}

/// Application metadata for a [`JiraRemoteIssueLink`].
///
/// Jira uses `application.type = "com.atlassian.confluence"` to group a remote
/// link into the issue's Confluence pages panel instead of generic web links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraRemoteIssueLinkApplication {
    /// Application type identifier (e.g., `com.atlassian.confluence`).
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub app_type: Option<String>,
    /// Human-readable application name (e.g., `System Confluence`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A remote (external URL) issue link on a JIRA issue.
///
/// Returned by `GET /rest/api/3/issue/{issueIdOrKey}/remotelink`. These
/// point out to non-JIRA resources (Confluence pages, Bitbucket PRs,
/// external trackers).
#[derive(Debug, Clone, Serialize)]
pub struct JiraRemoteIssueLink {
    /// Remote link ID assigned by JIRA.
    pub id: String,
    /// Application-defined global identifier, when the linking application
    /// supplied one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_id: Option<String>,
    /// Linking application metadata, when present (e.g. `com.atlassian.confluence`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application: Option<JiraRemoteIssueLinkApplication>,
    /// Free-form description of how the issue relates to the remote object
    /// (e.g., "mentioned in", "causes").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relationship: Option<String>,
    /// The remote object the link points at.
    pub object: JiraRemoteIssueLinkObject,
}

/// The remote object an entry of [`JiraRemoteIssueLink`] points at.
#[derive(Debug, Clone, Serialize)]
pub struct JiraRemoteIssueLinkObject {
    /// Remote URL.
    pub url: String,
    /// Display title for the remote object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Short summary text for the remote object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Icon associated with the remote object (often labels the kind of
    /// external target, e.g. "Confluence Page").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<JiraRemoteIssueLinkIcon>,
}

/// Icon metadata for a [`JiraRemoteIssueLinkObject`]. Mirrors the upstream
/// `object.icon` shape, with JIRA's `url16x16` flattened to `url`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraRemoteIssueLinkIcon {
    /// Icon URL (from JIRA's `url16x16`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Icon title — typically the label of the external target kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// A JIRA issue attachment, embedded in the `attachment` field of
/// `GET /rest/api/3/issue/{key}`.
///
/// Uploaded via `POST /rest/api/3/issue/{key}/attachments` and removed via
/// `DELETE /rest/api/3/attachment/{id}`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraAttachment {
    /// Attachment ID.
    pub id: String,
    /// File name.
    pub filename: String,
    /// MIME type (e.g., "image/png", "application/pdf").
    pub mime_type: String,
    /// File size in bytes.
    pub size: u64,
    /// Download URL.
    pub content_url: String,
}

impl From<JiraAttachmentEntry> for JiraAttachment {
    fn from(entry: JiraAttachmentEntry) -> Self {
        Self {
            id: entry.id,
            filename: entry.filename,
            mime_type: entry.mime_type,
            size: entry.size,
            content_url: entry.content,
        }
    }
}

/// A JIRA workflow transition returned by
/// `GET /rest/api/3/issue/{key}/transitions`. Executed via
/// `POST /rest/api/3/issue/{key}/transitions`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraTransition {
    /// Transition ID.
    pub id: String,
    /// Transition name (e.g., "In Progress", "Done").
    pub name: String,
    /// Status the transition moves the issue into.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_status: Option<JiraTransitionToStatus>,
    /// Whether executing the transition triggers a screen requiring extra fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_screen: Option<bool>,
    /// Fields on the transition's screen, sorted required-first then by name
    /// and field ID. Populated only when screen fields are requested
    /// (`expand=transitions.fields`); omitted when empty or not requested.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<IssueEditMetaField>,
}

/// Destination status of a JIRA workflow transition, embedded in
/// [`JiraTransition::to_status`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraTransitionToStatus {
    /// Status ID.
    pub id: String,
    /// Status name (e.g., "In Progress", "Done").
    pub name: String,
    /// Status category key (e.g., "new", "indeterminate", "done").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// A pull request entry from Jira's DevStatus detail endpoint
/// (`GET /rest/dev-status/1.0/issue/detail?issueId={id}&applicationType=…&dataType=pullrequest`).
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevPullRequest {
    /// PR identifier (e.g., "#2174").
    pub id: String,
    /// PR title.
    pub name: String,
    /// Status (e.g., "OPEN", "MERGED", "DECLINED").
    pub status: String,
    /// URL to the pull request.
    pub url: String,
    /// Repository name (e.g., "org/repo").
    pub repository_name: String,
    /// Source branch name.
    pub source_branch: String,
    /// Destination branch name.
    pub destination_branch: String,
    /// PR author name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Reviewer names.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reviewers: Vec<String>,
    /// Number of comments on the PR.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_count: Option<u32>,
    /// Last update timestamp (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update: Option<String>,
}

/// A commit entry from Jira's DevStatus detail endpoint
/// (`dataType=repository`), embedded in [`JiraDevRepository::commits`] and
/// [`JiraDevBranch::last_commit`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevCommit {
    /// Full commit SHA.
    pub id: String,
    /// Short commit SHA.
    pub display_id: String,
    /// Commit message.
    pub message: String,
    /// Commit author name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Author timestamp (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// URL to the commit.
    pub url: String,
    /// Number of files changed.
    pub file_count: u32,
    /// Whether this is a merge commit.
    pub merge: bool,
}

/// A branch entry from Jira's DevStatus detail endpoint
/// (`dataType=branch`).
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevBranch {
    /// Branch name.
    pub name: String,
    /// URL to the branch.
    pub url: String,
    /// Repository name (e.g., "org/repo").
    pub repository_name: String,
    /// URL to create a pull request from this branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_pr_url: Option<String>,
    /// Most recent commit on this branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<JiraDevCommit>,
}

/// A repository entry from Jira's DevStatus detail endpoint
/// (`dataType=repository`).
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevRepository {
    /// Repository name (e.g., "org/repo").
    pub name: String,
    /// URL to the repository.
    pub url: String,
    /// Commits linked to this issue in the repository.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<JiraDevCommit>,
}

/// Aggregated development data for a Jira issue, assembled from the DevStatus
/// detail endpoint (`GET /rest/dev-status/1.0/issue/detail`) across the PR,
/// branch, and repository data types.
///
/// See [`JiraDevStatusSummary`] for the high-level count-only summary.
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevStatus {
    /// Linked pull requests.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<JiraDevPullRequest>,
    /// Linked branches.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<JiraDevBranch>,
    /// Linked repositories.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<JiraDevRepository>,
}

/// Per-category count from Jira's DevStatus summary endpoint
/// (`GET /rest/dev-status/1.0/issue/summary?issueId={id}`). Embedded in
/// [`JiraDevStatusSummary`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevStatusCount {
    /// Number of items.
    pub count: u32,
    /// Providers that have data for this category.
    pub providers: Vec<JiraDevProvider>,
}

/// A development-info provider that has data for a JIRA issue, as reported by
/// the DevStatus summary endpoint's `byInstanceType` map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraDevProvider {
    /// Instance-type identifier — the value the detail endpoint expects as
    /// `applicationType` (e.g. "stash", "bitbucket", "GitHub"). This is the
    /// round-trip key; do not substitute the display name here.
    pub instance_type: String,
    /// Human-readable display name (e.g. "Bitbucket Server", "GitHub").
    pub name: String,
}

/// High-level dev-status summary from
/// `GET /rest/dev-status/1.0/issue/summary?issueId={id}`. Count-only — use
/// [`JiraDevStatus`] when the individual PRs / branches / repos are needed.
#[derive(Debug, Clone, Serialize)]
pub struct JiraDevStatusSummary {
    /// Pull request summary.
    pub pullrequest: JiraDevStatusCount,
    /// Branch summary.
    pub branch: JiraDevStatusCount,
    /// Repository summary.
    pub repository: JiraDevStatusCount,
}

/// A JIRA issue worklog entry returned by
/// `GET /rest/api/3/issue/{key}/worklog`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraWorklog {
    /// Worklog ID.
    pub id: String,
    /// Author display name.
    pub author: String,
    /// Author account ID, when Jira gives one (not for an anonymous or
    /// deleted author).
    pub author_account_id: Option<String>,
    /// Time spent in human-readable format (e.g., "2h 30m").
    pub time_spent: String,
    /// Time spent in seconds.
    pub time_spent_seconds: u64,
    /// ISO 8601 timestamp when the work was started.
    pub started: String,
    /// Comment as JFM markdown, rendered from its ADF.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Set, instead of `comment`, when the worklog has a comment that could
    /// not be rendered as JFM: says so, and why. Writing a comment to such a
    /// worklog replaces it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_unrendered: Option<String>,
    /// The group or project role the worklog is restricted to. Absent when
    /// the worklog is visible to everyone who can see the issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<JiraReportedVisibility>,
}

/// Paginated wrapper around [`JiraWorklog`] entries from
/// `GET /rest/api/3/issue/{key}/worklog`.
#[derive(Debug, Clone, Serialize)]
pub struct JiraWorklogList {
    /// Worklog entries.
    pub worklogs: Vec<JiraWorklog>,
    /// Total number of worklogs.
    pub total: u32,
}

/// Which worklog write a [`WorklogWriteOptions`] goes with. The three Jira
/// endpoints take slightly different estimate parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorklogWrite {
    /// `POST /rest/api/3/issue/{key}/worklog`.
    Add,
    /// `PUT /rest/api/3/issue/{key}/worklog/{id}`.
    Update,
    /// `DELETE /rest/api/3/issue/{key}/worklog/{id}`.
    Delete,
}

impl WorklogWrite {
    /// The parameter that carries the amount of a `manual` adjustment: Jira
    /// reduces the estimate by `reduceBy` on an add and increases it by
    /// `increaseBy` on a delete. An update has none.
    fn manual_amount_param(self) -> Option<&'static str> {
        match self {
            Self::Add => Some("reduceBy"),
            Self::Update => None,
            Self::Delete => Some("increaseBy"),
        }
    }

    /// The CLI flag and MCP parameter naming that amount, for messages.
    fn manual_amount_names(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Add => Some(("--reduce-by", "reduce_by")),
            Self::Update => None,
            Self::Delete => Some(("--increase-by", "increase_by")),
        }
    }
}

/// The estimate adjustment a caller asked for, before its duration is
/// attached: the value of Jira's `adjustEstimate` query parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorklogEstimateMode {
    /// Jira's default: reduce the remaining estimate by the time logged (on a
    /// delete, increase it by the time removed; on an edit, by the change).
    Auto,
    /// Leave the remaining estimate unchanged.
    Leave,
    /// Set the remaining estimate to a new value.
    New,
    /// Change the remaining estimate by a given amount.
    Manual,
}

/// How a worklog write changes the issue's remaining estimate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorklogEstimate {
    /// `adjustEstimate=auto`.
    Auto,
    /// `adjustEstimate=leave`.
    Leave,
    /// `adjustEstimate=new&newEstimate=<duration>`.
    New(String),
    /// `adjustEstimate=manual` with `reduceBy` (add) or `increaseBy`
    /// (delete) set to the duration. Not available on an update.
    Manual(String),
}

impl WorklogEstimate {
    /// Builds the adjustment from its separate parts, as the CLI flags and
    /// MCP parameters give them, refusing a combination Jira would reject or
    /// silently ignore: a new estimate without `new`, `new` without one, an
    /// amount without `manual`, `manual` without one (or on an update), and a
    /// blank duration. `None` when nothing was asked for.
    pub fn from_parts(
        write: WorklogWrite,
        mode: Option<WorklogEstimateMode>,
        new_estimate: Option<String>,
        amount: Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let names = write.manual_amount_names();
        let amount_name = names.map_or_else(String::new, |(flag, param)| {
            format!("`{flag}` (MCP `{param}`)")
        });
        if new_estimate.is_some() && mode != Some(WorklogEstimateMode::New) {
            anyhow::bail!(
                "a new remaining estimate (`--new-estimate`, MCP `new_estimate`) needs \
                 `--adjust-estimate new` (MCP `adjust_estimate: new`)"
            );
        }
        if amount.is_some() && mode != Some(WorklogEstimateMode::Manual) {
            anyhow::bail!(
                "{amount_name} needs `--adjust-estimate manual` (MCP `adjust_estimate: manual`)"
            );
        }
        let Some(mode) = mode else {
            return Ok(None);
        };
        let duration = |value: Option<String>, mode: &str, name: &str| -> anyhow::Result<String> {
            match value {
                Some(value) if !value.trim().is_empty() => Ok(value),
                Some(_) => anyhow::bail!("{name} is blank"),
                None => anyhow::bail!(
                    "`--adjust-estimate {mode}` (MCP `adjust_estimate: {mode}`) needs {name}"
                ),
            }
        };
        Ok(Some(match mode {
            WorklogEstimateMode::Auto => Self::Auto,
            WorklogEstimateMode::Leave => Self::Leave,
            WorklogEstimateMode::New => Self::New(duration(
                new_estimate,
                "new",
                "`--new-estimate` (MCP `new_estimate`)",
            )?),
            WorklogEstimateMode::Manual => {
                if names.is_none() {
                    anyhow::bail!(
                        "`--adjust-estimate manual` (MCP `adjust_estimate: manual`) is not \
                         available when editing a worklog; use `new`, `leave` or `auto`"
                    );
                }
                Self::Manual(duration(amount, "manual", &amount_name)?)
            }
        }))
    }

    /// The query parameters for `write`, `adjustEstimate` first.
    fn query_pairs(&self, write: WorklogWrite) -> anyhow::Result<Vec<(&'static str, String)>> {
        Ok(match self {
            Self::Auto => vec![("adjustEstimate", "auto".to_string())],
            Self::Leave => vec![("adjustEstimate", "leave".to_string())],
            Self::New(estimate) => vec![
                ("adjustEstimate", "new".to_string()),
                ("newEstimate", estimate.clone()),
            ],
            Self::Manual(amount) => {
                let Some(param) = write.manual_amount_param() else {
                    anyhow::bail!(
                        "a manual estimate adjustment is not available on a worklog update"
                    );
                };
                vec![
                    ("adjustEstimate", "manual".to_string()),
                    (param, amount.clone()),
                ]
            }
        })
    }
}

/// The optional parts of a worklog add, edit or delete beyond its fields:
/// the estimate adjustment and notification (query parameters) and the
/// visibility restriction (body; add and edit only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorklogWriteOptions {
    /// How to change the remaining estimate; Jira's default (`auto`) when
    /// `None`, and then no `adjustEstimate` is sent.
    pub estimate: Option<WorklogEstimate>,
    /// Whether Jira emails the issue's watchers (its default). `false` sends
    /// `notifyUsers=false`.
    pub notify_users: bool,
    /// Who may see the worklog: a new restriction, or (on an edit) the removal
    /// of the current one. Unchanged (or, on an add, unrestricted) when
    /// `None`.
    pub visibility: Option<JiraVisibilityChange>,
}

impl Default for WorklogWriteOptions {
    fn default() -> Self {
        Self {
            estimate: None,
            notify_users: true,
            visibility: None,
        }
    }
}

impl WorklogWriteOptions {
    /// Whether an update that changes none of the worklog's fields still
    /// changes something: a restriction, or a new remaining estimate (Jira
    /// applies `adjustEstimate=new` to a body with no fields).
    pub fn changes_something_alone(&self) -> bool {
        self.visibility.is_some() || matches!(self.estimate, Some(WorklogEstimate::New(_)))
    }

    /// The query parameters for `write`, in the order they are sent:
    /// `notifyUsers`, then the estimate adjustment. Empty when every option
    /// is Jira's default. Refuses a visibility on a delete, which has no body,
    /// and the removal of a restriction on an add, which has none to remove.
    pub(crate) fn query_pairs(
        &self,
        write: WorklogWrite,
    ) -> anyhow::Result<Vec<(&'static str, String)>> {
        match (write, &self.visibility) {
            (WorklogWrite::Delete, Some(_)) => {
                anyhow::bail!("a worklog's visibility cannot be set when deleting it")
            }
            (WorklogWrite::Add, Some(JiraVisibilityChange::Remove)) => {
                anyhow::bail!("a new worklog has no restriction to remove")
            }
            _ => {}
        }
        let mut pairs = Vec::new();
        if !self.notify_users {
            pairs.push(("notifyUsers", "false".to_string()));
        }
        if let Some(estimate) = &self.estimate {
            pairs.extend(estimate.query_pairs(write)?);
        }
        Ok(pairs)
    }
}

// ── Internal API response structs ───────────────────────────────────

/// Flexible deserialization target for `GET /rest/api/3/issue/{key}` that
/// retains every field value as raw JSON so custom fields can be extracted.
#[derive(Clone, Deserialize)]
pub(crate) struct JiraIssueEnvelope {
    /// The issue ID, which a bulk read matches a numeric identifier against.
    #[serde(default)]
    pub(crate) id: String,
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) fields: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub(crate) names: std::collections::BTreeMap<String, String>,
}

impl JiraIssueEnvelope {
    pub(crate) fn into_issue(mut self, selection: &FieldSelection) -> JiraIssue {
        let names = std::mem::take(&mut self.names);
        self.into_issue_named(selection, &names)
    }

    /// As [`Self::into_issue`], naming custom fields from `names` (a listing's
    /// page-level map) instead of the issue's own.
    pub(crate) fn into_issue_named(
        self,
        selection: &FieldSelection,
        names: &std::collections::BTreeMap<String, String>,
    ) -> JiraIssue {
        let Self {
            key, mut fields, ..
        } = self;

        let description_adf = fields.remove("description").filter(|v| !v.is_null());
        let summary = fields
            .remove("summary")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let status = extract_named_field(fields.remove("status"));
        let issue_type = extract_named_field(fields.remove("issuetype"));
        let assignee_value = fields.remove("assignee");
        let assignee_account_id = extract_account_id(assignee_value.as_ref());
        let assignee = extract_display_name(assignee_value);
        // Left among the custom fields too, as `parent` is, so that a listing
        // asked for `reporter` can show it as a column.
        let reporter_value = fields.get("reporter");
        let reporter_account_id = extract_account_id(reporter_value);
        let reporter = extract_display_name(reporter_value.cloned());
        let priority = extract_named_field(fields.remove("priority"));
        let labels = fields
            .remove("labels")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
            .unwrap_or_default();
        // Left among the custom fields too, under its site's name, so that a
        // document entry naming it can be compared with it; a document shows
        // it only as `parent`.
        let parent = fields
            .get("parent")
            .and_then(|v| v.get("key").and_then(|k| k.as_str().map(str::to_string)));

        let collect_customs = !matches!(selection, FieldSelection::Standard);
        let custom_fields = if collect_customs {
            fields
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(id, value)| {
                    let name = names.get(&id).cloned().unwrap_or_else(|| id.clone());
                    JiraCustomField { id, name, value }
                })
                .collect()
        } else {
            Vec::new()
        };

        JiraIssue {
            key,
            summary,
            description_adf,
            status,
            issue_type,
            assignee,
            assignee_account_id,
            reporter,
            reporter_account_id,
            priority,
            labels,
            parent,
            custom_fields,
        }
    }
}

fn extract_named_field(value: Option<serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.get("name").cloned())
        .and_then(|n| n.as_str().map(str::to_string))
}

fn extract_display_name(value: Option<serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.get("displayName").cloned())
        .and_then(|n| n.as_str().map(str::to_string))
}

/// The `accountId` of a user object, as Jira gives it for a person field.
fn extract_account_id(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.get("accountId"))
        .and_then(|n| n.as_str().map(str::to_string))
}

#[derive(Deserialize)]
pub(crate) struct JiraEditMetaResponse {
    #[serde(default)]
    pub(crate) fields: std::collections::BTreeMap<String, JiraEditMetaField>,
}

#[derive(Deserialize)]
pub(crate) struct JiraEditMetaField {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) schema: Option<JiraEditMetaSchemaRaw>,
    #[serde(rename = "allowedValues", default)]
    pub(crate) allowed_values: Vec<JiraAllowedValueRaw>,
    #[serde(default)]
    pub(crate) required: bool,
    #[serde(default)]
    pub(crate) operations: Vec<String>,
    #[serde(rename = "hasDefaultValue", default)]
    pub(crate) has_default_value: bool,
    #[serde(rename = "defaultValue", default)]
    pub(crate) default_value: Option<serde_json::Value>,
}

impl JiraEditMetaField {
    /// Flattens the raw `allowedValues` to their display `value`s (falling back
    /// to `name`) for option validation. Cascading `children` are ignored —
    /// `--set-field` targets only the top-level option.
    pub(crate) fn allowed_value_strings(&self) -> Vec<String> {
        self.allowed_values
            .iter()
            .filter_map(|v| v.value.clone().or_else(|| v.name.clone()))
            .collect()
    }

    /// The raw `allowedValues` that carry an ID, each with its display
    /// `value` (falling back to `name`, then to the ID).
    pub(crate) fn allowed_options(&self) -> Vec<BulkFieldOption> {
        self.allowed_values
            .iter()
            .filter_map(|v| {
                let id = v.id.clone()?;
                let name = v
                    .value
                    .clone()
                    .or_else(|| v.name.clone())
                    .unwrap_or_else(|| id.clone());
                Some(BulkFieldOption { id, name })
            })
            .collect()
    }

    /// The raw `allowedValues` as a parent/child option tree, for cascading
    /// select validation.
    pub(crate) fn cascading_options(&self) -> Vec<CreateMetaAllowedValue> {
        self.allowed_values
            .iter()
            .map(JiraAllowedValueRaw::to_allowed_value)
            .collect()
    }
}

#[derive(Deserialize)]
pub(crate) struct JiraEditMetaSchemaRaw {
    #[serde(rename = "type", default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) custom: Option<String>,
    #[serde(default)]
    pub(crate) items: Option<String>,
    #[serde(default)]
    pub(crate) system: Option<String>,
}

impl From<Option<JiraEditMetaSchemaRaw>> for EditMetaSchema {
    fn from(raw: Option<JiraEditMetaSchemaRaw>) -> Self {
        raw.map_or_else(Self::default, |s| Self {
            kind: s.kind.unwrap_or_default(),
            custom: s.custom,
            items: s.items,
            system: s.system,
        })
    }
}

/// One page of `GET /rest/api/{3,2}/issue/createmeta/{projectIdOrKey}/issuetypes`.
///
/// Paged by `startAt` and `total`. Cloud lists the types under `issueTypes`
/// and sends no `isLast`; Server and Data Center list them under `values`
/// and add `isLast`.
#[derive(Deserialize)]
pub(crate) struct JiraCreateMetaIssueTypesPage {
    #[serde(rename = "issueTypes", alias = "values", default)]
    pub(crate) issue_types: Vec<JiraIssueTypeEntry>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "maxResults", default)]
    pub(crate) max_results: Option<u32>,
    #[serde(rename = "isLast", alias = "last", default)]
    pub(crate) is_last: bool,
}

/// An issue type as the createmeta, project and status endpoints return it.
#[derive(Deserialize)]
pub(crate) struct JiraIssueTypeEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) subtask: bool,
    #[serde(rename = "hierarchyLevel", default)]
    pub(crate) hierarchy_level: Option<i32>,
    #[serde(default)]
    pub(crate) description: Option<String>,
}

impl JiraIssueTypeEntry {
    /// The public issue type, with an empty description dropped.
    pub(crate) fn into_issue_type(self) -> JiraIssueType {
        JiraIssueType {
            id: self.id,
            name: self.name,
            subtask: self.subtask,
            hierarchy_level: self.hierarchy_level,
            description: self.description.filter(|d| !d.trim().is_empty()),
        }
    }
}

/// One page of `GET /rest/api/{3,2}/issue/createmeta/{projectIdOrKey}/issuetypes/{issueTypeId}`:
/// the create-screen fields, each carrying its own `fieldId`. `T` is the raw
/// field shape the caller wants (lean or full). Paged by `startAt` and
/// `total`. Cloud lists the fields under `fields`; Server and Data Center
/// list them under `values` and add `isLast`.
#[derive(Deserialize)]
pub(crate) struct JiraCreateMetaFieldsPage<T> {
    #[serde(alias = "values", default = "Vec::new")]
    pub(crate) fields: Vec<JiraCreateMetaFieldEntry<T>>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "maxResults", default)]
    pub(crate) max_results: Option<u32>,
    #[serde(rename = "isLast", alias = "last", default)]
    pub(crate) is_last: bool,
}

/// One create-screen field: its ID beside the rest of its metadata.
#[derive(Deserialize)]
pub(crate) struct JiraCreateMetaFieldEntry<T> {
    #[serde(rename = "fieldId")]
    pub(crate) field_id: String,
    #[serde(flatten)]
    pub(crate) field: T,
}

/// A create-screen field parsed for the richer `create-meta` introspection
/// (keeps `required`, `allowedValues`, and `defaultValue`, which the lean
/// [`JiraEditMetaField`] discards).
#[derive(Deserialize)]
pub(crate) struct JiraCreateMetaFieldRaw {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) required: bool,
    #[serde(default)]
    pub(crate) schema: Option<JiraCreateMetaSchemaRaw>,
    #[serde(rename = "allowedValues", default)]
    pub(crate) allowed_values: Vec<JiraAllowedValueRaw>,
    #[serde(rename = "defaultValue", default)]
    pub(crate) default_value: Option<serde_json::Value>,
}

#[derive(Deserialize)]
pub(crate) struct JiraCreateMetaSchemaRaw {
    #[serde(rename = "type", default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) items: Option<String>,
    #[serde(default)]
    pub(crate) custom: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraAllowedValueRaw {
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) value: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) children: Vec<Self>,
}

impl JiraAllowedValueRaw {
    /// Normalizes one raw allowed value: display value is `value` falling back
    /// to `name`; children recurse.
    pub(crate) fn into_allowed_value(self) -> CreateMetaAllowedValue {
        CreateMetaAllowedValue {
            id: self.id,
            value: self.value.or(self.name),
            children: self
                .children
                .into_iter()
                .map(Self::into_allowed_value)
                .collect(),
        }
    }

    /// Borrows and normalizes one raw allowed value into a
    /// [`CreateMetaAllowedValue`], preserving nested `children`.
    pub(crate) fn to_allowed_value(&self) -> CreateMetaAllowedValue {
        CreateMetaAllowedValue {
            id: self.id.clone(),
            value: self.value.clone().or_else(|| self.name.clone()),
            children: self.children.iter().map(Self::to_allowed_value).collect(),
        }
    }
}

/// One page of `POST /rest/api/3/search/jql`. `names` maps field IDs to
/// display names and is present only when the request asked for
/// `expand=names`.
#[derive(Deserialize)]
pub(crate) struct JiraSearchResponse {
    pub(crate) issues: Vec<JiraIssueEnvelope>,
    #[serde(default)]
    pub(crate) names: std::collections::BTreeMap<String, String>,
    #[serde(rename = "nextPageToken", default)]
    pub(crate) next_page_token: Option<String>,
}

/// One page of `GET /rest/api/2/search` (Server and Data Center), which pages
/// by `startAt` and reports the exact `total`. `names` is present only when
/// the request asked for `expand=names`.
#[derive(Deserialize)]
pub(crate) struct JiraOffsetSearchResponse {
    #[serde(default)]
    pub(crate) issues: Vec<JiraIssueEnvelope>,
    #[serde(default)]
    pub(crate) names: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
}

/// One page of an agile 1.0 issue listing
/// (`GET /rest/agile/1.0/board/{id}/{issue,backlog}` or
/// `GET /rest/agile/1.0/sprint/{id}/issue`), as Server and Data Center serve
/// it. `names` is present only when the request asked for `expand=names`.
#[derive(Deserialize)]
pub(crate) struct AgileIssueListResponse {
    #[serde(default)]
    pub(crate) issues: Vec<JiraIssueEnvelope>,
    #[serde(default)]
    pub(crate) names: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) total: u32,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

#[derive(Deserialize)]
pub(crate) struct JiraTransitionsResponse {
    pub(crate) transitions: Vec<JiraTransitionEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraTransitionEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) to: Option<JiraTransitionToEntry>,
    #[serde(rename = "hasScreen", default)]
    pub(crate) has_screen: Option<bool>,
    /// Transition-screen field metadata, populated only when the request adds
    /// `expand=transitions.fields`. Same shape as the editmeta fields map, so it
    /// reuses [`JiraEditMetaField`]. Empty for the lean list path.
    #[serde(default)]
    pub(crate) fields: std::collections::BTreeMap<String, JiraEditMetaField>,
}

#[derive(Deserialize)]
pub(crate) struct JiraTransitionToEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(rename = "statusCategory", default)]
    pub(crate) status_category: Option<JiraStatusCategoryEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraStatusCategoryEntry {
    #[serde(default)]
    pub(crate) key: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraCommentsResponse {
    #[serde(default)]
    pub(crate) comments: Vec<JiraCommentEntry>,
    #[serde(default)]
    pub(crate) total: u32,
    #[serde(rename = "startAt", default)]
    pub(crate) start_at: u32,
    #[serde(rename = "maxResults", default)]
    #[allow(dead_code)]
    pub(crate) max_results: u32,
}

#[derive(Deserialize)]
pub(crate) struct JiraCommentEntry {
    pub(crate) id: String,
    pub(crate) author: Option<JiraCommentAuthor>,
    pub(crate) body: Option<serde_json::Value>,
    pub(crate) created: Option<String>,
    #[serde(default)]
    pub(crate) updated: Option<String>,
    #[serde(default)]
    pub(crate) visibility: Option<JiraReportedVisibility>,
    #[serde(rename = "jsdPublic", default)]
    pub(crate) jsd_public: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct JiraCommentAuthor {
    #[serde(rename = "displayName")]
    pub(crate) display_name: Option<String>,
    #[serde(rename = "accountId", default)]
    pub(crate) account_id: Option<String>,
    /// The user name (Server and Data Center).
    #[serde(default)]
    pub(crate) name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraWorklogResponse {
    #[serde(default)]
    pub(crate) worklogs: Vec<JiraWorklogEntry>,
    #[serde(default)]
    pub(crate) total: u32,
}

/// `GET /rest/api/3/myself`, for the time zone a worklog start time
/// without an offset is read in.
#[derive(Deserialize)]
pub(crate) struct JiraProfileTimeZone {
    #[serde(rename = "timeZone", default)]
    pub(crate) time_zone: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraWorklogEntry {
    pub(crate) id: String,
    pub(crate) author: Option<JiraCommentAuthor>,
    #[serde(rename = "timeSpent")]
    pub(crate) time_spent: Option<String>,
    #[serde(rename = "timeSpentSeconds", default)]
    pub(crate) time_spent_seconds: u64,
    pub(crate) started: Option<String>,
    pub(crate) comment: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) visibility: Option<JiraReportedVisibility>,
}

// ── JIRA user search API response struct ──────────────────────────

#[derive(Deserialize)]
pub(crate) struct JiraUserSearchEntry {
    /// Absent on Server and Data Center, which send `name` and `key`.
    #[serde(rename = "accountId", default)]
    pub(crate) account_id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) key: Option<String>,
    #[serde(rename = "displayName", default)]
    pub(crate) display_name: Option<String>,
    #[serde(rename = "emailAddress", default)]
    pub(crate) email_address: Option<String>,
    #[serde(default)]
    pub(crate) active: bool,
    #[serde(rename = "accountType", default)]
    pub(crate) account_type: Option<String>,
}

// ── Agile API response structs ─────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct AgileBoardListResponse {
    pub(crate) values: Vec<AgileBoardEntry>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

#[derive(Deserialize)]
pub(crate) struct AgileBoardEntry {
    pub(crate) id: u64,
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) board_type: String,
    pub(crate) location: Option<AgileBoardLocation>,
}

#[derive(Deserialize)]
pub(crate) struct AgileBoardLocation {
    #[serde(rename = "projectKey")]
    pub(crate) project_key: Option<String>,
    /// Jira sends it as a number.
    #[serde(rename = "projectId", default, deserialize_with = "string_or_number")]
    pub(crate) project_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AgileSprintListResponse {
    pub(crate) values: Vec<AgileSprintEntry>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

#[derive(Deserialize)]
pub(crate) struct AgileSprintEntry {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) state: String,
    #[serde(rename = "startDate")]
    pub(crate) start_date: Option<String>,
    #[serde(rename = "endDate")]
    pub(crate) end_date: Option<String>,
    pub(crate) goal: Option<String>,
    #[serde(rename = "completeDate", default)]
    pub(crate) complete_date: Option<String>,
    #[serde(rename = "originBoardId", default)]
    pub(crate) origin_board_id: Option<u64>,
}

impl From<AgileSprintEntry> for AgileSprint {
    fn from(entry: AgileSprintEntry) -> Self {
        Self {
            id: entry.id,
            name: entry.name,
            state: entry.state,
            start_date: entry.start_date,
            end_date: entry.end_date,
            goal: entry.goal,
            complete_date: entry.complete_date,
            origin_board_id: entry.origin_board_id,
        }
    }
}

/// One page of a Jira Software API issue listing
/// (`GET /rest/software/1.0/board/{boardId}/{issue,backlog}` or
/// `GET /rest/software/1.0/sprint/{sprintId}/issue`), which pages by token
/// rather than by offset and reports no `total`. `names` is present only
/// when the request asked for `expand=names`.
#[derive(Deserialize)]
pub(crate) struct SoftwareIssuePage {
    #[serde(default)]
    pub(crate) issues: Vec<JiraIssueEnvelope>,
    #[serde(default)]
    pub(crate) names: std::collections::BTreeMap<String, String>,
    #[serde(rename = "nextPageToken", default)]
    pub(crate) next_page_token: Option<String>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

#[derive(Deserialize)]
pub(crate) struct AgileBoardConfigResponse {
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(rename = "type", default)]
    pub(crate) board_type: Option<String>,
    #[serde(default)]
    pub(crate) location: Option<AgileBoardConfigLocation>,
    #[serde(default)]
    pub(crate) filter: Option<AgileIdRef>,
    #[serde(rename = "subQuery", default)]
    pub(crate) sub_query: Option<AgileSubQuery>,
    #[serde(rename = "columnConfig", default)]
    pub(crate) column_config: Option<AgileColumnConfig>,
    #[serde(default)]
    pub(crate) estimation: Option<AgileEstimationResponse>,
    #[serde(default)]
    pub(crate) ranking: Option<AgileRanking>,
}

#[derive(Deserialize)]
pub(crate) struct AgileIdRef {
    pub(crate) id: serde_json::Value,
}

#[derive(Deserialize)]
pub(crate) struct AgileSubQuery {
    #[serde(default)]
    pub(crate) query: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AgileColumnConfig {
    #[serde(default)]
    pub(crate) columns: Vec<AgileColumnResponse>,
    #[serde(rename = "constraintType", default)]
    pub(crate) constraint_type: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AgileColumnResponse {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) statuses: Vec<AgileIdRef>,
    #[serde(default)]
    pub(crate) min: Option<u64>,
    #[serde(default)]
    pub(crate) max: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct AgileEstimationResponse {
    #[serde(rename = "type", default)]
    pub(crate) estimation_type: String,
    #[serde(default)]
    pub(crate) field: Option<AgileEstimationField>,
}

#[derive(Deserialize)]
pub(crate) struct AgileEstimationField {
    #[serde(rename = "fieldId", default)]
    pub(crate) field_id: Option<String>,
    #[serde(rename = "displayName", default)]
    pub(crate) display_name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AgileRanking {
    #[serde(rename = "rankCustomFieldId", default)]
    pub(crate) rank_custom_field_id: Option<u64>,
}

/// One entry of `GET /rest/api/3/status`.
#[derive(Deserialize)]
pub(crate) struct JiraStatusEntry {
    pub(crate) id: serde_json::Value,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(rename = "statusCategory", default)]
    pub(crate) status_category: Option<JiraStatusCategoryRef>,
}

#[derive(Deserialize)]
pub(crate) struct JiraStatusCategoryRef {
    #[serde(default)]
    pub(crate) key: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AgileEpicListResponse {
    #[serde(default)]
    pub(crate) values: Vec<AgileEpicEntry>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

#[derive(Deserialize)]
pub(crate) struct AgileEpicEntry {
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) color: Option<AgileEpicColor>,
    #[serde(default)]
    pub(crate) done: bool,
}

#[derive(Deserialize)]
pub(crate) struct AgileEpicColor {
    #[serde(default)]
    pub(crate) key: Option<String>,
}

/// The body of a 207 answer to a move or rank request.
#[derive(Deserialize)]
pub(crate) struct AgileIssueStatusResponse {
    #[serde(default)]
    pub(crate) entries: Vec<AgileIssueStatusEntry>,
}

#[derive(Deserialize)]
pub(crate) struct AgileIssueStatusEntry {
    #[serde(rename = "issueKey", default)]
    pub(crate) issue_key: Option<String>,
    #[serde(rename = "issueId", default)]
    pub(crate) issue_id: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) status: Option<u16>,
    #[serde(default)]
    pub(crate) errors: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraProjectVersionEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(rename = "self", default)]
    pub(crate) self_url: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) released: bool,
    #[serde(default)]
    pub(crate) archived: bool,
    #[serde(rename = "releaseDate", default)]
    pub(crate) release_date: Option<String>,
    #[serde(rename = "startDate", default)]
    pub(crate) start_date: Option<String>,
    #[serde(rename = "projectId", default)]
    pub(crate) project_id: Option<u64>,
    #[serde(default)]
    pub(crate) overdue: Option<bool>,
}

/// `GET /rest/api/3/version/{id}/relatedIssueCounts`.
#[derive(Deserialize)]
pub(crate) struct JiraVersionRelatedCountsResponse {
    #[serde(rename = "issuesFixedCount", default)]
    pub(crate) fixed: u64,
    #[serde(rename = "issuesAffectedCount", default)]
    pub(crate) affected: u64,
    #[serde(rename = "issueCountWithCustomFieldsShowingVersion", default)]
    pub(crate) in_custom_fields: u64,
    #[serde(rename = "customFieldUsage", default)]
    pub(crate) custom_field_usage: Vec<JiraVersionCustomFieldUsageEntry>,
}

/// One entry of `customFieldUsage` in a version's related issue counts.
#[derive(Deserialize)]
pub(crate) struct JiraVersionCustomFieldUsageEntry {
    #[serde(rename = "customFieldId", default)]
    pub(crate) custom_field_id: u64,
    #[serde(rename = "fieldName", default)]
    pub(crate) field_name: String,
    #[serde(rename = "issueCountWithVersionInCustomField", default)]
    pub(crate) issues: u64,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueLinksResponse {
    pub(crate) fields: JiraIssueLinksFields,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueLinksFields {
    #[serde(default)]
    pub(crate) issuelinks: Vec<JiraIssueLinkEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueLinkEntry {
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) link_type: JiraIssueLinkType,
    #[serde(rename = "inwardIssue")]
    pub(crate) inward_issue: Option<JiraIssueLinkIssue>,
    #[serde(rename = "outwardIssue")]
    pub(crate) outward_issue: Option<JiraIssueLinkIssue>,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueLinkType {
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueLinkIssue {
    pub(crate) key: String,
    pub(crate) fields: Option<JiraIssueLinkIssueFields>,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueLinkIssueFields {
    pub(crate) summary: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraRemoteIssueLinkEntry {
    pub(crate) id: serde_json::Value,
    #[serde(rename = "globalId", default)]
    pub(crate) global_id: Option<String>,
    #[serde(default)]
    pub(crate) application: Option<JiraRemoteIssueLinkApplicationEntry>,
    #[serde(default)]
    pub(crate) relationship: Option<String>,
    pub(crate) object: JiraRemoteIssueLinkObjectEntry,
}

#[derive(Deserialize)]
pub(crate) struct JiraRemoteIssueLinkApplicationEntry {
    #[serde(rename = "type", default)]
    pub(crate) app_type: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraRemoteIssueLinkObjectEntry {
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) icon: Option<JiraRemoteIssueLinkIconEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraRemoteIssueLinkIconEntry {
    #[serde(rename = "url16x16", default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) title: Option<String>,
}

/// Response body of `POST /rest/api/3/issue/{key}/remotelink`. JIRA returns the
/// new link id as a number; kept as a `Value` and normalized by the caller.
#[derive(Deserialize)]
pub(crate) struct JiraRemoteLinkCreateResponse {
    pub(crate) id: serde_json::Value,
}

#[derive(Deserialize)]
pub(crate) struct JiraLinkTypesResponse {
    #[serde(rename = "issueLinkTypes")]
    pub(crate) issue_link_types: Vec<JiraLinkTypeEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraLinkTypeEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) inward: String,
    pub(crate) outward: String,
}

#[derive(Deserialize)]
pub(crate) struct JiraAttachmentIssueResponse {
    pub(crate) fields: JiraAttachmentFields,
}

#[derive(Deserialize)]
pub(crate) struct JiraAttachmentFields {
    #[serde(default)]
    pub(crate) attachment: Vec<JiraAttachmentEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraAttachmentEntry {
    pub(crate) id: String,
    pub(crate) filename: String,
    #[serde(rename = "mimeType")]
    pub(crate) mime_type: String,
    pub(crate) size: u64,
    pub(crate) content: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
pub(crate) struct JiraChangelogResponse {
    pub(crate) values: Vec<JiraChangelogEntryResponse>,
    #[serde(default)]
    pub(crate) total: u32,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

/// `GET /rest/api/2/issue/{key}?expand=changelog` on Server and Data
/// Center: the issue's whole history under `changelog.histories`, each entry
/// in the shape a Cloud changelog page lists.
#[derive(Deserialize)]
pub(crate) struct JiraExpandedChangelogIssue {
    #[serde(default)]
    pub(crate) changelog: Option<JiraExpandedChangelog>,
}

/// The `changelog` of an issue read with `expand=changelog`.
#[derive(Deserialize)]
pub(crate) struct JiraExpandedChangelog {
    #[serde(default)]
    pub(crate) histories: Vec<JiraChangelogEntryResponse>,
    /// How many entries the issue's history has, which may be more than
    /// `histories` holds when the site caps the expansion.
    #[serde(default)]
    pub(crate) total: Option<u32>,
}

#[derive(Deserialize)]
pub(crate) struct JiraChangelogEntryResponse {
    pub(crate) id: String,
    pub(crate) author: Option<JiraCommentAuthor>,
    pub(crate) created: Option<String>,
    #[serde(default)]
    pub(crate) items: Vec<JiraChangelogItemResponse>,
}

#[derive(Deserialize)]
pub(crate) struct JiraChangelogItemResponse {
    pub(crate) field: String,
    #[serde(rename = "fieldId", default)]
    pub(crate) field_id: Option<String>,
    #[serde(default)]
    pub(crate) from: Option<String>,
    #[serde(rename = "fromString")]
    pub(crate) from_string: Option<String>,
    #[serde(default)]
    pub(crate) to: Option<String>,
    #[serde(rename = "toString")]
    pub(crate) to_string: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraFieldEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) custom: bool,
    pub(crate) schema: Option<JiraFieldSchema>,
    pub(crate) scope: Option<JiraFieldScope>,
}

/// Where a field applies: given for a team-managed project's own fields.
#[derive(Deserialize)]
pub(crate) struct JiraFieldScope {
    pub(crate) project: Option<JiraFieldScopeProject>,
}

#[derive(Deserialize)]
pub(crate) struct JiraFieldScopeProject {
    pub(crate) id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraFieldSchema {
    #[serde(rename = "type")]
    pub(crate) schema_type: Option<String>,
    pub(crate) custom: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraOffsetPage<T> {
    pub(crate) values: Vec<T>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: Option<bool>,
    #[serde(default)]
    pub(crate) total: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct JiraFieldContextEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraFieldOptionEntry {
    pub(crate) id: String,
    pub(crate) value: String,
    #[serde(default)]
    pub(crate) disabled: bool,
    /// The parent option of a cascading-select child option.
    #[serde(rename = "optionId", default)]
    pub(crate) option_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct JiraProjectSearchResponse {
    pub(crate) values: Vec<JiraProjectEntry>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: bool,
}

#[derive(Deserialize)]
pub(crate) struct JiraProjectEntry {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) name: String,
    #[serde(rename = "projectTypeKey")]
    pub(crate) project_type_key: Option<String>,
    pub(crate) lead: Option<JiraProjectLead>,
}

#[derive(Deserialize)]
pub(crate) struct JiraProjectLead {
    #[serde(rename = "displayName")]
    pub(crate) display_name: Option<String>,
}

/// `GET /rest/api/3/project/{projectIdOrKey}`.
#[derive(Deserialize)]
pub(crate) struct JiraProjectDetailsEntry {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(rename = "projectTypeKey", default)]
    pub(crate) project_type_key: Option<String>,
    #[serde(default)]
    pub(crate) style: Option<String>,
    #[serde(default)]
    pub(crate) lead: Option<JiraProjectLead>,
    #[serde(rename = "issueTypes", default)]
    pub(crate) issue_types: Vec<JiraIssueTypeEntry>,
}

/// One issue type of `GET /rest/api/3/project/{projectIdOrKey}/statuses`.
#[derive(Deserialize)]
pub(crate) struct JiraProjectStatusesEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) subtask: bool,
    #[serde(default)]
    pub(crate) statuses: Vec<JiraTransitionToEntry>,
}

/// One page of `GET /rest/api/3/priority/search` or
/// `GET /rest/api/3/resolution/search`.
#[derive(Deserialize)]
pub(crate) struct JiraListValuesPage {
    #[serde(default)]
    pub(crate) values: Vec<JiraListValueEntry>,
    #[serde(rename = "isLast", default)]
    pub(crate) is_last: Option<bool>,
    #[serde(default)]
    pub(crate) total: Option<u32>,
    #[serde(rename = "maxResults", default)]
    pub(crate) max_results: Option<u32>,
}

/// One page of `GET /rest/api/2/priority/page` (Server and Data Center).
/// Atlassian's reference shows a bare array, while the endpoint's name and
/// paging parameters suggest a page object, so either is read.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum JiraListPage {
    /// A bare array of priorities.
    Values(Vec<JiraListValueEntry>),
    /// A page object (`values`, `isLast`, `total`).
    Page(JiraListValuesPage),
}

/// A priority or a resolution: both have the same shape. Server and Data
/// Center send no `isDefault`.
#[derive(Deserialize)]
pub(crate) struct JiraListValueEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(rename = "isDefault", default)]
    pub(crate) is_default: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct JiraCreateResponse {
    pub(crate) key: String,
    pub(crate) id: String,
    #[serde(rename = "self")]
    pub(crate) self_url: String,
}

// ── DevStatus API response structs ─────────────────────────────────

/// Minimal response for resolving an issue key to its numeric ID.
#[derive(Deserialize)]
pub(crate) struct JiraIssueIdResponse {
    pub(crate) id: String,
}

// ── Issue sub-tasks (for deletion) ─────────────────────────────────

/// An issue's summary and sub-tasks, read before deleting it.
///
/// Jira refuses to delete an issue that has sub-tasks unless asked to
/// delete them too, so the delete command reads them to name them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraIssueSubtasks {
    /// Issue key (e.g., "PROJ-123").
    pub key: String,
    /// Issue summary.
    pub summary: String,
    /// The issue's sub-tasks, in Jira's order.
    pub subtasks: Vec<JiraSubtask>,
}

/// One sub-task of an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraSubtask {
    /// Sub-task key (e.g., "PROJ-124").
    pub key: String,
    /// Sub-task summary.
    pub summary: String,
}

impl JiraIssueSubtasks {
    /// Names the sub-tasks as `PROJ-2 (First), PROJ-3 (Second)`.
    #[must_use]
    pub fn subtask_list(&self) -> String {
        self.subtasks
            .iter()
            .map(|s| format!("{} ({})", s.key, s.summary))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `1 sub-task` or `N sub-tasks`.
    #[must_use]
    pub fn subtask_count(&self) -> String {
        match self.subtasks.len() {
            1 => "1 sub-task".to_string(),
            n => format!("{n} sub-tasks"),
        }
    }
}

/// Where an issue stands in the hierarchy, from
/// [`AtlassianClient::get_issue_place`](crate::atlassian::client::AtlassianClient::get_issue_place).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraIssuePlace {
    /// The issue's key.
    pub key: String,
    /// The key of its project.
    pub project: Option<String>,
    /// The name of its issue type.
    pub issue_type: String,
    /// Whether its type is a sub-task type.
    pub subtask: bool,
    /// Its type's level in the hierarchy: `1` for epics, `0` for standard
    /// types, `-1` for sub-tasks. Server and Data Center give none.
    pub hierarchy_level: Option<i32>,
    /// The parent it has.
    pub parent: Option<JiraIssuePlaceParent>,
}

/// The parent of an issue, as [`JiraIssuePlace`] holds it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct JiraIssuePlaceParent {
    /// The parent's key.
    pub key: String,
    /// The parent's ID.
    #[serde(default)]
    pub id: Option<String>,
}

/// Wire shape of `GET /rest/api/3/issue/{key}?fields=issuetype,project,parent`.
#[derive(Deserialize)]
pub(crate) struct JiraIssuePlaceResponse {
    pub(crate) key: String,
    pub(crate) fields: JiraIssuePlaceFields,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssuePlaceFields {
    pub(crate) issuetype: JiraIssuePlaceType,
    #[serde(default)]
    pub(crate) project: Option<JiraIssuePlaceProject>,
    #[serde(default)]
    pub(crate) parent: Option<JiraIssuePlaceParent>,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssuePlaceType {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) subtask: bool,
    #[serde(rename = "hierarchyLevel", default)]
    pub(crate) hierarchy_level: Option<i32>,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssuePlaceProject {
    pub(crate) key: String,
}

impl From<JiraIssuePlaceResponse> for JiraIssuePlace {
    fn from(resp: JiraIssuePlaceResponse) -> Self {
        let JiraIssuePlaceFields {
            issuetype,
            project,
            parent,
        } = resp.fields;
        Self {
            key: resp.key,
            project: project.map(|project| project.key),
            issue_type: issuetype.name,
            subtask: issuetype.subtask,
            hierarchy_level: issuetype.hierarchy_level,
            parent,
        }
    }
}

/// Wire shape of `GET /rest/api/3/issue/{key}?fields=summary,subtasks`.
#[derive(Deserialize)]
pub(crate) struct JiraIssueSubtasksResponse {
    pub(crate) key: String,
    pub(crate) fields: JiraIssueSubtasksFields,
}

#[derive(Deserialize)]
pub(crate) struct JiraIssueSubtasksFields {
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) subtasks: Vec<JiraSubtaskEntry>,
}

#[derive(Deserialize)]
pub(crate) struct JiraSubtaskEntry {
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) fields: JiraSubtaskEntryFields,
}

#[derive(Deserialize, Default)]
pub(crate) struct JiraSubtaskEntryFields {
    #[serde(default)]
    pub(crate) summary: Option<String>,
}

impl From<JiraIssueSubtasksResponse> for JiraIssueSubtasks {
    fn from(resp: JiraIssueSubtasksResponse) -> Self {
        Self {
            key: resp.key,
            summary: resp.fields.summary.unwrap_or_default(),
            subtasks: resp
                .fields
                .subtasks
                .into_iter()
                .map(|s| JiraSubtask {
                    key: s.key,
                    summary: s.fields.summary.unwrap_or_default(),
                })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct DevStatusResponse {
    #[serde(default)]
    pub(crate) detail: Vec<DevStatusDetail>,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusDetail {
    #[serde(rename = "pullRequests", default)]
    pub(crate) pull_requests: Vec<DevStatusPullRequest>,
    #[serde(default)]
    pub(crate) branches: Vec<DevStatusBranch>,
    #[serde(default)]
    pub(crate) repositories: Vec<DevStatusRepositoryEntry>,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusPullRequest {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(rename = "repositoryName", default)]
    pub(crate) repository_name: String,
    #[serde(default)]
    pub(crate) source: Option<DevStatusBranchRef>,
    #[serde(default)]
    pub(crate) destination: Option<DevStatusBranchRef>,
    #[serde(default)]
    pub(crate) author: Option<DevStatusAuthor>,
    #[serde(default)]
    pub(crate) reviewers: Vec<DevStatusReviewer>,
    #[serde(rename = "commentCount", default)]
    pub(crate) comment_count: Option<u32>,
    #[serde(rename = "lastUpdate", default)]
    pub(crate) last_update: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusBranchRef {
    #[serde(default)]
    pub(crate) branch: String,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusAuthor {
    #[serde(default)]
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusReviewer {
    #[serde(default)]
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusCommit {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(rename = "displayId", default)]
    pub(crate) display_id: String,
    #[serde(default)]
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) author: Option<DevStatusAuthor>,
    #[serde(rename = "authorTimestamp", default)]
    pub(crate) author_timestamp: Option<String>,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(rename = "fileCount", default)]
    pub(crate) file_count: u32,
    #[serde(default)]
    pub(crate) merge: bool,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusBranch {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(rename = "repositoryName", default)]
    pub(crate) repository_name: String,
    #[serde(rename = "createPullRequestUrl", default)]
    pub(crate) create_pr_url: Option<String>,
    #[serde(rename = "lastCommit", default)]
    pub(crate) last_commit: Option<DevStatusCommit>,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusRepositoryEntry {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) commits: Vec<DevStatusCommit>,
}

// ── DevStatus summary response structs ────────────────────────────

#[derive(Deserialize)]
pub(crate) struct DevStatusSummaryResponse {
    #[serde(default)]
    pub(crate) summary: DevStatusSummaryData,
}

#[derive(Deserialize, Default)]
pub(crate) struct DevStatusSummaryData {
    #[serde(default)]
    pub(crate) pullrequest: Option<DevStatusSummaryCategory>,
    #[serde(default)]
    pub(crate) branch: Option<DevStatusSummaryCategory>,
    #[serde(default)]
    pub(crate) repository: Option<DevStatusSummaryCategory>,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusSummaryCategory {
    pub(crate) overall: Option<DevStatusSummaryOverall>,
    // Keyed by instance-type identifier (e.g. "github", "stash"); only the
    // keys are needed for provider discovery, so the values are ignored.
    #[serde(rename = "byInstanceType", default)]
    pub(crate) by_instance_type: HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
pub(crate) struct DevStatusSummaryOverall {
    #[serde(default)]
    pub(crate) count: u32,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod worklog_option_tests {
    use super::*;

    fn parts(
        write: WorklogWrite,
        mode: Option<WorklogEstimateMode>,
        new_estimate: Option<&str>,
        amount: Option<&str>,
    ) -> anyhow::Result<Option<WorklogEstimate>> {
        WorklogEstimate::from_parts(
            write,
            mode,
            new_estimate.map(String::from),
            amount.map(String::from),
        )
    }

    fn err(result: anyhow::Result<impl std::fmt::Debug>) -> String {
        result.unwrap_err().to_string()
    }

    // ── WorklogEstimate::from_parts ────────────────────────────────

    #[test]
    fn nothing_asked_for_is_no_adjustment() {
        for write in [
            WorklogWrite::Add,
            WorklogWrite::Update,
            WorklogWrite::Delete,
        ] {
            assert_eq!(parts(write, None, None, None).unwrap(), None);
        }
    }

    #[test]
    fn each_mode_builds_its_adjustment() {
        use WorklogEstimateMode as M;
        let add = WorklogWrite::Add;
        assert_eq!(
            parts(add, Some(M::Auto), None, None).unwrap(),
            Some(WorklogEstimate::Auto)
        );
        assert_eq!(
            parts(add, Some(M::Leave), None, None).unwrap(),
            Some(WorklogEstimate::Leave)
        );
        assert_eq!(
            parts(add, Some(M::New), Some("2d"), None).unwrap(),
            Some(WorklogEstimate::New("2d".to_string()))
        );
        assert_eq!(
            parts(add, Some(M::Manual), None, Some("1h")).unwrap(),
            Some(WorklogEstimate::Manual("1h".to_string()))
        );
        assert_eq!(
            parts(WorklogWrite::Delete, Some(M::Manual), None, Some("1h")).unwrap(),
            Some(WorklogEstimate::Manual("1h".to_string()))
        );
        assert_eq!(
            parts(WorklogWrite::Update, Some(M::New), Some("3h"), None).unwrap(),
            Some(WorklogEstimate::New("3h".to_string()))
        );
    }

    #[test]
    fn a_new_estimate_needs_the_new_mode() {
        for mode in [None, Some(WorklogEstimateMode::Leave)] {
            let msg = err(parts(WorklogWrite::Add, mode, Some("2d"), None));
            assert!(msg.contains("needs `--adjust-estimate new`"), "{msg}");
        }
    }

    #[test]
    fn the_new_mode_needs_a_new_estimate() {
        let msg = err(parts(
            WorklogWrite::Update,
            Some(WorklogEstimateMode::New),
            None,
            None,
        ));
        assert_eq!(
            msg,
            "`--adjust-estimate new` (MCP `adjust_estimate: new`) needs `--new-estimate` \
             (MCP `new_estimate`)"
        );
    }

    #[test]
    fn an_amount_needs_the_manual_mode() {
        let msg = err(parts(WorklogWrite::Add, None, None, Some("1h")));
        assert_eq!(
            msg,
            "`--reduce-by` (MCP `reduce_by`) needs `--adjust-estimate manual` \
             (MCP `adjust_estimate: manual`)"
        );
        let msg = err(parts(
            WorklogWrite::Delete,
            Some(WorklogEstimateMode::Auto),
            None,
            Some("1h"),
        ));
        assert!(
            msg.starts_with("`--increase-by` (MCP `increase_by`) needs"),
            "{msg}"
        );
    }

    #[test]
    fn the_manual_mode_needs_an_amount() {
        let msg = err(parts(
            WorklogWrite::Delete,
            Some(WorklogEstimateMode::Manual),
            None,
            None,
        ));
        assert_eq!(
            msg,
            "`--adjust-estimate manual` (MCP `adjust_estimate: manual`) needs \
             `--increase-by` (MCP `increase_by`)"
        );
    }

    #[test]
    fn the_manual_mode_is_refused_on_an_update() {
        let msg = err(parts(
            WorklogWrite::Update,
            Some(WorklogEstimateMode::Manual),
            None,
            None,
        ));
        assert!(
            msg.contains("not available when editing a worklog"),
            "{msg}"
        );
    }

    #[test]
    fn a_blank_duration_is_refused() {
        let msg = err(parts(
            WorklogWrite::Add,
            Some(WorklogEstimateMode::New),
            Some("  "),
            None,
        ));
        assert_eq!(msg, "`--new-estimate` (MCP `new_estimate`) is blank");
        let msg = err(parts(
            WorklogWrite::Add,
            Some(WorklogEstimateMode::Manual),
            None,
            Some(""),
        ));
        assert_eq!(msg, "`--reduce-by` (MCP `reduce_by`) is blank");
    }

    // ── query parameters ───────────────────────────────────────────

    fn query(options: &WorklogWriteOptions, write: WorklogWrite) -> Vec<(&'static str, String)> {
        options.query_pairs(write).unwrap()
    }

    #[test]
    fn default_options_send_no_parameters() {
        let options = WorklogWriteOptions::default();
        assert!(options.notify_users);
        for write in [
            WorklogWrite::Add,
            WorklogWrite::Update,
            WorklogWrite::Delete,
        ] {
            assert!(query(&options, write).is_empty());
        }
    }

    #[test]
    fn options_render_as_jira_parameters() {
        let pair = |name: &'static str, value: &str| (name, value.to_string());
        let mut options = WorklogWriteOptions {
            estimate: Some(WorklogEstimate::Manual("1h".to_string())),
            notify_users: false,
            visibility: None,
        };
        assert_eq!(
            query(&options, WorklogWrite::Add),
            [
                pair("notifyUsers", "false"),
                pair("adjustEstimate", "manual"),
                pair("reduceBy", "1h"),
            ]
        );
        assert_eq!(
            query(&options, WorklogWrite::Delete),
            [
                pair("notifyUsers", "false"),
                pair("adjustEstimate", "manual"),
                pair("increaseBy", "1h"),
            ]
        );
        let msg = err(options.query_pairs(WorklogWrite::Update));
        assert!(msg.contains("not available on a worklog update"), "{msg}");

        options.notify_users = true;
        options.estimate = Some(WorklogEstimate::New("2d 4h".to_string()));
        assert_eq!(
            query(&options, WorklogWrite::Update),
            [pair("adjustEstimate", "new"), pair("newEstimate", "2d 4h")]
        );
        options.estimate = Some(WorklogEstimate::Leave);
        assert_eq!(
            query(&options, WorklogWrite::Add),
            [pair("adjustEstimate", "leave")]
        );
        options.estimate = Some(WorklogEstimate::Auto);
        assert_eq!(
            query(&options, WorklogWrite::Delete),
            [pair("adjustEstimate", "auto")]
        );
    }

    #[test]
    fn a_visibility_is_refused_on_a_delete() {
        let mut options = WorklogWriteOptions {
            visibility: Some(restrict(role("Developers"))),
            ..WorklogWriteOptions::default()
        };
        assert!(query(&options, WorklogWrite::Add).is_empty());
        let msg = err(options.query_pairs(WorklogWrite::Delete));
        assert!(msg.contains("cannot be set when deleting"), "{msg}");
        options.visibility = Some(JiraVisibilityChange::Remove);
        let msg = err(options.query_pairs(WorklogWrite::Delete));
        assert!(msg.contains("cannot be set when deleting"), "{msg}");
    }

    #[test]
    fn a_removal_is_refused_on_an_add_only() {
        let options = WorklogWriteOptions {
            visibility: Some(JiraVisibilityChange::Remove),
            ..WorklogWriteOptions::default()
        };
        assert!(query(&options, WorklogWrite::Update).is_empty());
        let msg = err(options.query_pairs(WorklogWrite::Add));
        assert_eq!(msg, "a new worklog has no restriction to remove");
    }

    // ── JiraVisibility ─────────────────────────────────────────────

    fn role(name: &str) -> JiraVisibility {
        JiraVisibility::from_parts(
            "worklog",
            JiraVisibilityType::Role,
            Some(name.to_string()),
            None,
        )
        .unwrap()
    }

    fn restrict(visibility: JiraVisibility) -> JiraVisibilityChange {
        JiraVisibilityChange::Restrict(visibility)
    }

    #[test]
    fn a_name_is_sent_as_value_and_a_group_id_as_identifier() {
        assert_eq!(
            serde_json::to_value(role("Developers")).unwrap(),
            serde_json::json!({"type": "role", "value": "Developers"})
        );
        let group = JiraVisibilityType::Group;
        let by_name =
            JiraVisibility::from_parts("comment", group, Some("team".to_string()), None).unwrap();
        assert_eq!(
            serde_json::to_value(&by_name).unwrap(),
            serde_json::json!({"type": "group", "value": "team"})
        );
        assert_eq!(by_name.to_string(), "group team");
        let by_id =
            JiraVisibility::from_parts("comment", group, None, Some("0000-group-id".to_string()))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&by_id).unwrap(),
            serde_json::json!({"type": "group", "identifier": "0000-group-id"})
        );
        assert_eq!(by_id.to_string(), "group ID 0000-group-id");
    }

    #[test]
    fn a_change_is_sent_as_the_restriction_or_null() {
        assert_eq!(
            serde_json::to_value(restrict(role("Developers"))).unwrap(),
            serde_json::json!({"type": "role", "value": "Developers"})
        );
        assert_eq!(
            serde_json::to_value(JiraVisibilityChange::Remove).unwrap(),
            serde_json::Value::Null
        );
    }

    #[test]
    fn a_visibility_needs_exactly_one_target_and_names_the_item() {
        let ty = JiraVisibilityType::Group;
        let neither = err(JiraVisibility::from_parts("worklog", ty, None, None));
        assert!(
            neither.starts_with("a worklog restricted to a group needs exactly one of a name"),
            "{neither}"
        );
        let both = err(JiraVisibility::from_parts(
            "comment",
            ty,
            Some("team".to_string()),
            Some("0000".to_string()),
        ));
        assert!(
            both.starts_with("a comment restricted to a group needs exactly one of a name"),
            "{both}"
        );
    }

    #[test]
    fn a_blank_target_and_a_role_by_id_are_refused() {
        let blank = err(JiraVisibility::from_parts(
            "worklog",
            JiraVisibilityType::Role,
            Some(" ".to_string()),
            None,
        ));
        assert_eq!(blank, "the role to restrict the worklog to is blank");
        let blank_id = err(JiraVisibility::from_parts(
            "comment",
            JiraVisibilityType::Group,
            None,
            Some(String::new()),
        ));
        assert_eq!(blank_id, "the group to restrict the comment to is blank");
        let role_id = err(JiraVisibility::from_parts(
            "worklog",
            JiraVisibilityType::Role,
            None,
            Some("10002".to_string()),
        ));
        assert!(
            role_id.contains("a project role is given by name"),
            "{role_id}"
        );
    }

    #[test]
    fn a_reported_visibility_displays_its_name_or_identifier() {
        let read: JiraReportedVisibility = serde_json::from_value(serde_json::json!({
            "type": "role", "value": "Administrators", "identifier": "Administrators"
        }))
        .unwrap();
        assert_eq!(read.to_string(), "role Administrators");
        let by_id: JiraReportedVisibility =
            serde_json::from_value(serde_json::json!({"type": "group", "identifier": "0000"}))
                .unwrap();
        assert_eq!(by_id.to_string(), "group 0000");
        let unnamed: JiraReportedVisibility =
            serde_json::from_value(serde_json::json!({"type": "group"})).unwrap();
        assert_eq!(unnamed.to_string(), "group ?");
        // Jira's schema does not require `type`.
        let untyped: JiraReportedVisibility =
            serde_json::from_value(serde_json::json!({"identifier": "0000"})).unwrap();
        assert_eq!(untyped.ty, "");
    }

    #[test]
    fn a_reported_visibility_may_be_the_one_requested() {
        let reported = |json: serde_json::Value| -> JiraReportedVisibility {
            serde_json::from_value(json).unwrap()
        };
        let role = |name: &str| JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name(name.to_string()),
        };
        let group = |target| JiraVisibility {
            ty: JiraVisibilityType::Group,
            target,
        };
        let admins = reported(serde_json::json!({
            "type": "role", "value": "Administrators", "identifier": "Administrators"
        }));
        assert!(admins.may_be(&role("Administrators")));
        assert!(admins.may_be(&role("administrators")));
        assert!(!admins.may_be(&role("Developers")));
        assert!(!admins.may_be(&group(JiraVisibilityTarget::Name(
            "Administrators".to_string()
        ))));
        // A role reported by its identifier alone is still compared.
        assert!(
            !reported(serde_json::json!({"type": "role", "identifier": "Developers"}))
                .may_be(&role("Administrators"))
        );

        let team = reported(serde_json::json!({
            "type": "group", "value": "team", "identifier": "0000"
        }));
        assert!(team.may_be(&group(JiraVisibilityTarget::Name("Team".to_string()))));
        assert!(team.may_be(&group(JiraVisibilityTarget::Id("0000".to_string()))));
        assert!(!team.may_be(&group(JiraVisibilityTarget::Name("other".to_string()))));
        assert!(!team.may_be(&group(JiraVisibilityTarget::Id("1111".to_string()))));
        // What Jira leaves out cannot be compared, so is not held against it.
        let by_id = reported(serde_json::json!({"type": "group", "identifier": "0000"}));
        assert!(by_id.may_be(&group(JiraVisibilityTarget::Name("team".to_string()))));
        let by_name = reported(serde_json::json!({"type": "group", "value": "team"}));
        assert!(by_name.may_be(&group(JiraVisibilityTarget::Id("0000".to_string()))));
        assert!(reported(serde_json::json!({})).may_be(&role("Administrators")));
    }

    #[test]
    fn only_a_restriction_or_a_new_estimate_changes_something_alone() {
        let with = |estimate, visibility| WorklogWriteOptions {
            estimate,
            notify_users: false,
            visibility,
        };
        assert!(!with(None, None).changes_something_alone());
        assert!(!with(Some(WorklogEstimate::Leave), None).changes_something_alone());
        assert!(!with(Some(WorklogEstimate::Auto), None).changes_something_alone());
        assert!(with(Some(WorklogEstimate::New("1d".to_string())), None).changes_something_alone());
        assert!(with(None, Some(restrict(role("Developers")))).changes_something_alone());
        assert!(with(None, Some(JiraVisibilityChange::Remove)).changes_something_alone());
    }

    #[test]
    fn version_release_move_clause_covers_past_and_future_tenses() {
        assert_eq!(JiraVersionRelease::default().move_clause(true), None);
        assert_eq!(JiraVersionRelease::default().move_clause(false), None);

        let moved = |count: Option<u64>| JiraVersionRelease {
            moved_unresolved_issues: count,
            moved_to: Some("10001".to_string()),
            moved_to_name: Some("version 10001 (1.1)".to_string()),
            ..JiraVersionRelease::default()
        };
        assert_eq!(
            moved(Some(0)).move_clause(true).as_deref(),
            Some(" (no unresolved issues to move to version 10001 (1.1))")
        );
        assert_eq!(
            moved(Some(0)).move_clause(false).as_deref(),
            Some(" (no unresolved issues to move to version 10001 (1.1))")
        );
        assert_eq!(
            moved(Some(1)).move_clause(true).as_deref(),
            Some(" (moved 1 unresolved issue to version 10001 (1.1))")
        );
        assert_eq!(
            moved(Some(1)).move_clause(false).as_deref(),
            Some(", moving 1 unresolved issue to version 10001 (1.1)")
        );
        assert_eq!(
            moved(Some(3)).move_clause(true).as_deref(),
            Some(" (moved 3 unresolved issues to version 10001 (1.1))")
        );
        assert_eq!(
            moved(Some(3)).move_clause(false).as_deref(),
            Some(", moving 3 unresolved issues to version 10001 (1.1)")
        );
        assert_eq!(
            moved(None).move_clause(true).as_deref(),
            Some(" (moving unresolved issues to version 10001 (1.1))")
        );
        assert_eq!(
            moved(None).move_clause(false).as_deref(),
            Some(", moving unresolved issues to version 10001 (1.1)")
        );
    }

    #[test]
    fn issue_edit_meta_filter_search_matches_name_or_field_id_and_ignores_blank() {
        let meta = || IssueEditMeta {
            key: "PROJ-1".to_string(),
            fields: vec![
                IssueEditMetaField {
                    field_id: "summary".to_string(),
                    name: "Summary".to_string(),
                    required: true,
                    schema_type: "string".to_string(),
                    items: None,
                    custom: None,
                    operations: vec!["set".to_string()],
                    allowed_values: vec![],
                    default_value: None,
                },
                IssueEditMetaField {
                    field_id: "customfield_10042".to_string(),
                    name: "Severity".to_string(),
                    required: false,
                    schema_type: "option".to_string(),
                    items: None,
                    custom: Some(
                        "com.atlassian.jira.plugin.system.customfieldtypes:select".to_string(),
                    ),
                    operations: vec![],
                    allowed_values: vec![],
                    default_value: None,
                },
            ],
        };

        assert_eq!(meta().filter_search(None).fields.len(), 2);
        assert_eq!(meta().filter_search(Some("")).fields.len(), 2);
        assert_eq!(meta().filter_search(Some("   ")).fields.len(), 2);

        let by_name = meta().filter_search(Some("  SEV "));
        assert_eq!(by_name.fields.len(), 1);
        assert_eq!(by_name.fields[0].field_id, "customfield_10042");

        let by_id = meta().filter_search(Some("10042"));
        assert_eq!(by_id.fields.len(), 1);
        assert_eq!(by_id.fields[0].name, "Severity");

        let none = meta().filter_search(Some("nonexistent"));
        assert!(none.fields.is_empty());

        // Optional/empty fields are omitted when serialized.
        let json = serde_json::to_value(&meta().fields[0]).unwrap();
        assert_eq!(json["operations"], serde_json::json!(["set"]));
        assert!(json.get("items").is_none());
        assert!(json.get("custom").is_none());
        assert!(json.get("allowed_values").is_none());
        assert!(json.get("default_value").is_none());

        let json_empty_ops = serde_json::to_value(&meta().fields[1]).unwrap();
        assert!(json_empty_ops.get("operations").is_none());
    }
}
