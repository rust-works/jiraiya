//! Confluence Cloud REST API wire types (DTOs).
//!
//! Response and request data-transfer objects for the Confluence endpoints
//! served by [`crate::atlassian::client::AtlassianClient`] and
//! [`crate::atlassian::confluence_api::ConfluenceApi`]. Split out of `client.rs`
//! and `confluence_api.rs` (see issue #1156) so those modules hold only
//! transport logic.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::error::AtlassianError;

/// A single hit from a Confluence CQL search (`GET /wiki/rest/api/search`).
///
/// See [`ConfluenceSearchResults`] for the paginated wrapper. `id`, `title`
/// and `space_key` predate the other fields, which were added after them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ConfluenceSearchResult {
    /// Content ID; for a space, its key.
    pub id: String,
    /// Title; for a space, its name.
    pub title: String,
    /// Space key (e.g., "ENG"), or empty when Confluence names none.
    pub space_key: String,
    /// What the hit is: `page`, `blogpost`, `attachment`, `comment`,
    /// `folder`, `space`, `user`, ...
    #[serde(rename = "type")]
    pub content_type: String,
    /// Absolute link to the hit in the Confluence web UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Text around the match, as plain text. Absent when Confluence gives
    /// none, or when no excerpt was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    /// When the hit last changed (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// ID of what the hit sits under: the page holding a comment or
    /// attachment, or a page's or folder's parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Title of what the hit sits under (see `parent_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_title: Option<String>,
}

/// Paginated wrapper around [`ConfluenceSearchResult`] hits from
/// `GET /wiki/rest/api/search` (`/rest/api/search` on Server and Data
/// Center).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ConfluenceSearchResults {
    /// Matching content.
    pub results: Vec<ConfluenceSearchResult>,
    /// The number of results returned.
    pub total: u32,
    /// Whether more content matches than was returned: the limit cut the
    /// results short.
    pub has_more: bool,
    /// Confluence's count of every match (`totalSize`), which can exceed
    /// `total` when the limit cut the results short. Absent when Confluence
    /// does not report it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_size: Option<u32>,
}

/// The excerpt a Confluence search returns with each hit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SearchExcerpt {
    /// The text around the match.
    #[default]
    Highlight,
    /// The start of the indexed text.
    Indexed,
    /// No excerpt.
    None,
}

impl SearchExcerpt {
    /// The value of the search endpoint's `excerpt` parameter. The
    /// `_unescaped` variants keep the text plain: the others HTML-escape it.
    pub(crate) fn api_value(self) -> &'static str {
        match self {
            Self::Highlight => "highlight_unescaped",
            Self::Indexed => "indexed_unescaped",
            Self::None => "none",
        }
    }

    /// [`Self::api_value`] on Server and Data Center, whose REST reference
    /// lists only `highlight`, `indexed` and `none`.
    pub(crate) fn server_dc_value(self) -> &'static str {
        match self {
            Self::Highlight => "highlight",
            Self::Indexed => "indexed",
            Self::None => "none",
        }
    }
}

impl std::str::FromStr for SearchExcerpt {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "highlight" => Ok(Self::Highlight),
            "indexed" => Ok(Self::Indexed),
            "none" => Ok(Self::None),
            other => anyhow::bail!(
                "Invalid excerpt \"{other}\"; expected \"highlight\", \"indexed\" or \"none\""
            ),
        }
    }
}

/// A single user hit from `GET /wiki/rest/api/search/user`.
///
/// See [`ConfluenceUserSearchResults`] for the paginated wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceUserSearchResult {
    /// Account ID (unique identifier). Absent for some user types such as
    /// app users or deactivated users.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Display name.
    pub display_name: String,
    /// Email address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// Paginated wrapper around [`ConfluenceUserSearchResult`] hits from
/// `GET /wiki/rest/api/search/user`.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceUserSearchResults {
    /// Matching users.
    pub users: Vec<ConfluenceUserSearchResult>,
    /// Total number of matching results.
    pub total: u32,
}

/// A single user resolved by account ID via `GET /wiki/rest/api/user?accountId=`,
/// or on Server and Data Center by user name or key via `GET /rest/api/user`.
///
/// The Confluence v1 user object does not report an `active` flag, so `active`
/// is always `None` here. Failure-tolerant in the same way as
/// [`JiraUserRecord`](crate::atlassian::jira_types::JiraUserRecord). See [`ConfluenceUserGetResults`] for the batch wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceUserRecord {
    /// Account ID (always present on Confluence Cloud — echoed back even when
    /// the lookup failed); empty on Server and Data Center.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    /// User name (Server and Data Center; a failed lookup by name echoes it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// User key (Server and Data Center; a failed lookup by key echoes it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Display name (falls back to `publicName` when `displayName` is absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Email address. Absent unless the caller has permission to see it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Account type, e.g. `"atlassian"`, `"app"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    /// Always `None` — the Confluence v1 user endpoint does not return an
    /// active flag. Present for parity with [`JiraUserRecord`](crate::atlassian::jira_types::JiraUserRecord).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    /// Reason this ID could not be resolved (e.g. `"HTTP 404"`). Absent on
    /// success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ConfluenceUserRecord {
    /// What names the user in requests: the account ID on Confluence Cloud,
    /// the user name (else `key:` and the user key) on Server and Data Center.
    #[must_use]
    pub fn id(&self) -> std::borrow::Cow<'_, str> {
        match (self.account_id.as_str(), &self.name, &self.key) {
            ("", Some(name), _) => name.into(),
            ("", None, Some(key)) => format!("key:{key}").into(),
            (account_id, _, _) => account_id.into(),
        }
    }
}

/// Batch wrapper around [`ConfluenceUserRecord`] from resolving one or more
/// account IDs via `GET /wiki/rest/api/user?accountId=`.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceUserGetResults {
    /// Resolved users, one per requested account ID (in request order).
    pub users: Vec<ConfluenceUserRecord>,
}

/// A Confluence group, as `GET /wiki/rest/api/group/picker` and
/// `GET /wiki/rest/api/group/by-id` report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfluenceGroup {
    /// Group ID, which content restrictions address the group by.
    pub id: String,
    /// Group name.
    pub name: String,
}

/// What to read besides a content's own restrictions, and what of the users
/// to keep. The default reads the content's own and keeps no email address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestrictionReadOptions {
    /// Also read the view restrictions inherited from the content's ancestors.
    pub inherited: bool,
    /// Keep each user's email address, where Confluence gives it.
    pub include_email: bool,
}

/// The view and edit restrictions of a page or other content, as
/// `restriction get` reports them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceRestrictions {
    /// Content ID.
    pub id: String,
    /// `page`, `blogpost`, `folder`, ..., when Confluence says.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Title, when Confluence says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The content's own restrictions, one entry per operation Confluence
    /// reports (`read`, `update`). An operation with no users and no groups is
    /// not restricted here.
    pub restrictions: Vec<ConfluenceOperationRestriction>,
    /// The view restrictions of the ancestors that have one, from the top of
    /// the space down. Absent unless they were asked for, and empty when no
    /// ancestor has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherited: Option<Vec<ConfluenceInheritedRestriction>>,
}

/// Who an operation is restricted to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceOperationRestriction {
    /// The operation: `read` (view) or `update` (edit).
    pub operation: String,
    /// The users named.
    pub users: Vec<ConfluenceRestrictionUser>,
    /// The groups named.
    pub groups: Vec<ConfluenceGroup>,
}

/// The view restriction of one ancestor, which everything under it inherits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceInheritedRestriction {
    /// The ancestor's content ID.
    pub id: String,
    /// `page`, `folder`, ...
    #[serde(rename = "type")]
    pub content_type: String,
    /// The ancestor's title, when Confluence says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The users who may view it.
    pub users: Vec<ConfluenceRestrictionUser>,
    /// The groups who may view it.
    pub groups: Vec<ConfluenceGroup>,
}

/// A user a restriction names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceRestrictionUser {
    /// Account ID, which `restriction grant` and `revoke` take.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Display name, or the public name when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Account type, e.g. `atlassian` or `app`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    /// Email address. Absent unless it was asked for and Confluence gives it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// The groups `GET /wiki/rest/api/group/picker` matched.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceGroupSearchResults {
    /// Matching groups, in the order Confluence returned them.
    pub groups: Vec<ConfluenceGroup>,
    /// The number of groups returned.
    pub total: u32,
    /// Whether more groups match than were returned: the limit cut the
    /// results short.
    pub has_more: bool,
}

/// A content item's general access (its "restriction state"), as the v2
/// content permission operations name it. It covers the item's own setting
/// only, not what it inherits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneralAccess {
    /// No restriction of its own.
    Open,
    /// Only those listed with `update` may edit it.
    EditRestricted,
    /// Only those listed may view or edit it.
    ViewRestricted,
}

impl GeneralAccess {
    /// Every setting.
    pub const ALL: [Self; 3] = [Self::Open, Self::EditRestricted, Self::ViewRestricted];

    /// The name jiraiya takes and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::EditRestricted => "edit-restricted",
            Self::ViewRestricted => "view-restricted",
        }
    }

    /// The name Confluence takes and reports.
    pub(crate) fn api_value(self) -> &'static str {
        match self {
            Self::Open => "OPEN",
            Self::EditRestricted => "EDIT_RESTRICTED",
            Self::ViewRestricted => "VIEW_RESTRICTED",
        }
    }

    /// Who the setting lets in, for a question or preview.
    pub fn effect(self) -> &'static str {
        match self {
            Self::Open => "it has no restriction of its own",
            Self::EditRestricted => "only those listed with update may edit it",
            Self::ViewRestricted => "only those listed may view or edit it",
        }
    }

    /// The name jiraiya reports for Confluence's `value`. One it does not
    /// know is reported as given.
    pub(crate) fn reported(value: String) -> String {
        Self::ALL
            .into_iter()
            .find(|known| known.api_value() == value)
            .map_or(value, |known| known.as_str().to_string())
    }
}

impl std::str::FromStr for GeneralAccess {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|known| known.as_str() == value)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid general access {value:?}: must be \"open\", \"edit-restricted\" or \
                     \"view-restricted\""
                )
            })
    }
}

/// The general access and specific access of a content item, as `access get`
/// reports them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceAccess {
    /// Content ID.
    pub id: String,
    /// `page`, `blogpost`, `folder`, `whiteboard` or `database`.
    #[serde(rename = "type")]
    pub content_type: String,
    /// `open`, `edit-restricted` or `view-restricted`.
    pub general_access: String,
    /// When the restriction was set. Absent for open content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_at: Option<String>,
    /// Account ID of who set it. Absent for open content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_by: Option<String>,
    /// The users and groups listed on the item itself.
    pub specific_access: Vec<ConfluenceAccessEntry>,
}

/// A user or group listed in a content item's specific access. Confluence
/// gives its ID alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceAccessEntry {
    /// `read` (can view) or `update` (can view and edit).
    pub operation: String,
    /// `user` or `group`.
    pub principal_type: String,
    /// The user's account ID, or the group's ID.
    pub principal_id: String,
}

/// One response of `GET /wiki/rest/api/group/picker`.
#[derive(Deserialize)]
pub(crate) struct ConfluenceGroupPickerResponse {
    #[serde(default)]
    pub(crate) results: Vec<ConfluenceGroup>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceSearchLinks>,
}

#[derive(Deserialize, Default)]
pub(crate) struct ConfluenceSearchLinks {
    pub(crate) next: Option<String>,
}

/// A page of `GET /wiki/rest/api/search` (Confluence v1 `searchByCQL`).
#[derive(Deserialize)]
pub(crate) struct ConfluenceCqlSearchResponse {
    /// Required, so a body that is not a search result fails to parse.
    pub(crate) results: Vec<ConfluenceCqlSearchEntry>,
    /// Confluence's count of every match, not only this page's.
    #[serde(rename = "totalSize", default)]
    pub(crate) total_size: Option<u32>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceCqlSearchLinks>,
}

/// `_links` of a [`ConfluenceCqlSearchResponse`]: the cursor link to the next
/// page, and the base that each result's relative `url` hangs off.
#[derive(Deserialize, Default)]
pub(crate) struct ConfluenceCqlSearchLinks {
    pub(crate) next: Option<String>,
    pub(crate) base: Option<String>,
}

/// One result of `GET /wiki/rest/api/search`. Content hits carry `content`,
/// space hits `space`, and user hits `user`. The Server and Data Center
/// reference also describes a hit that carries `entity`, whatever it is.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ConfluenceCqlSearchEntry {
    pub(crate) content: Option<ConfluenceCqlSearchContent>,
    pub(crate) space: Option<ConfluenceCqlSearchSpace>,
    pub(crate) user: Option<ConfluenceCqlSearchUser>,
    /// What `content`, `space` or `user` hold, when none of them is there
    /// (Server and Data Center).
    pub(crate) entity: Option<serde_json::Value>,
    /// The hit's title; may hold `@@@hl@@@` highlight markers.
    pub(crate) title: Option<String>,
    pub(crate) excerpt: Option<String>,
    /// Relative to the response's `_links.base`.
    pub(crate) url: Option<String>,
    /// `content`, `space` or `user`.
    pub(crate) entity_type: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) result_global_container: Option<ConfluenceCqlSearchContainer>,
}

/// The `content` of a [`ConfluenceCqlSearchEntry`], with the `space`,
/// `ancestors` and `container` expansions the search requests.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct ConfluenceCqlSearchContent {
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) content_type: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) space: Option<ConfluenceCqlSearchSpace>,
    /// From the root down to the direct parent.
    pub(crate) ancestors: Vec<ConfluenceCqlSearchParent>,
    /// The page holding a comment or attachment, or the space holding a page
    /// (which has a name, not a title).
    pub(crate) container: Option<ConfluenceCqlSearchParent>,
    #[serde(rename = "_expandable")]
    pub(crate) expandable: Option<ConfluenceExpandable>,
}

/// An ancestor or container of a content hit.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct ConfluenceCqlSearchParent {
    #[serde(deserialize_with = "deserialize_id_string")]
    pub(crate) id: Option<String>,
    pub(crate) title: Option<String>,
}

/// A space, as a search hit or as a content hit's expanded space.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct ConfluenceCqlSearchSpace {
    pub(crate) key: Option<String>,
    pub(crate) name: Option<String>,
}

/// A user search hit.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ConfluenceCqlSearchUser {
    pub(crate) account_id: Option<String>,
    /// The user name (Server and Data Center).
    pub(crate) username: Option<String>,
    /// The user key (Server and Data Center).
    pub(crate) user_key: Option<String>,
    pub(crate) display_name: Option<String>,
}

/// `resultGlobalContainer`: the space a hit is in, as a title and a
/// `/spaces/<KEY>` path.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ConfluenceCqlSearchContainer {
    pub(crate) display_url: Option<String>,
}

#[derive(Deserialize, Default)]
pub(crate) struct ConfluenceExpandable {
    pub(crate) space: Option<String>,
}

/// Reads an ID that Confluence sends as a string or a number (a space
/// container's ID is numeric).
fn deserialize_id_string<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(id)) => Some(id),
            Some(serde_json::Value::Number(id)) => Some(id.to_string()),
            _ => None,
        },
    )
}

// ── Confluence user search API response structs ───────────────────

#[derive(Deserialize)]
pub(crate) struct ConfluenceUserSearchResponse {
    pub(crate) results: Vec<ConfluenceUserSearchEntry>,
    /// The page size the server applied, which can be below the one requested.
    #[serde(default)]
    pub(crate) limit: Option<u32>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceSearchLinks>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceUserSearchEntry {
    #[serde(default)]
    pub(crate) user: Option<ConfluenceSearchUser>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceSearchUser {
    #[serde(rename = "accountId", default)]
    pub(crate) account_id: Option<String>,
    #[serde(rename = "displayName", default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) email: Option<String>,
    #[serde(rename = "publicName", default)]
    pub(crate) public_name: Option<String>,
}

// ── Confluence user-get API response struct ───────────────────────

/// Deserialization helper for `GET /wiki/rest/api/user?accountId=` — a bare
/// user object (not wrapped in `results`). `publicName` is the fallback when
/// `displayName` is unavailable; the v1 endpoint has no `active` flag.
#[derive(Deserialize)]
pub(crate) struct ConfluenceUserGetEntry {
    #[serde(rename = "accountId", default)]
    pub(crate) account_id: Option<String>,
    #[serde(rename = "accountType", default)]
    pub(crate) account_type: Option<String>,
    #[serde(rename = "displayName", default)]
    pub(crate) display_name: Option<String>,
    #[serde(rename = "publicName", default)]
    pub(crate) public_name: Option<String>,
    #[serde(default)]
    pub(crate) email: Option<String>,
}

// ── Internal API response structs ───────────────────────────────────

/// Whether `subtype`, as the v2 API reports it, is a live doc's.
fn is_live_subtype(subtype: Option<&str>) -> bool {
    subtype == Some("live")
}

#[derive(Deserialize)]
pub(crate) struct ConfluencePageResponse {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) status: String,
    /// `live` for a live doc; absent for any other page or blog post.
    #[serde(default)]
    pub(crate) subtype: Option<String>,
    #[serde(rename = "spaceId")]
    pub(crate) space_id: String,
    pub(crate) version: Option<ConfluenceVersion>,
    pub(crate) body: Option<ConfluenceBody>,
    #[serde(rename = "parentId")]
    pub(crate) parent_id: Option<String>,
    /// The account that owns a page; absent for a blog post.
    #[serde(rename = "ownerId", default)]
    pub(crate) owner_id: Option<String>,
    /// The web link, which for a published blog post carries its date.
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceWebLinks>,
}

impl ConfluencePageResponse {
    /// Whether this is a live doc.
    pub(crate) fn is_live_doc(&self) -> bool {
        is_live_subtype(self.subtype.as_deref())
    }

    /// The publication date in a blog post's web link, if it has one. A
    /// draft's link carries none, and neither does a page's.
    pub(crate) fn link_date(&self) -> Option<jiff::civil::Date> {
        self.links
            .as_ref()
            .and_then(|links| links.webui.as_deref())
            .and_then(crate::atlassian::blog_date::link_date)
    }
}

/// `GET /wiki/api/v2/pages/{id}/ancestors`, ordered from the root down.
#[derive(Deserialize)]
pub(crate) struct ConfluenceAncestorsResponse {
    pub(crate) results: Vec<ConfluenceAncestorEntry>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceAncestorEntry {
    pub(crate) id: String,
    /// `page`, `folder`, `whiteboard`, ... Pages' ancestors are read by ID
    /// alone.
    #[serde(rename = "type", default)]
    pub(crate) content_type: Option<String>,
}

// ── Folders ─────────────────────────────────────────────────────────

/// A Confluence folder, as `confluence folder get` and the folder tools
/// report it.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceFolder {
    /// Folder ID.
    pub id: String,
    /// Folder title.
    pub title: String,
    /// `current`, or `trashed` for a folder in the space's trash; `unknown`
    /// when Confluence does not say.
    pub status: String,
    /// The key of the folder's space, when it was looked up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// The ID of the folder's space.
    pub space_id: String,
    /// The ID of the page or folder the folder sits under. A trashed folder
    /// has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The type of the parent: `page` or `folder`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_type: Option<String>,
    /// The folder's ancestors, from the top of the space down to its parent.
    /// Left out when none were read: they are read only for a current
    /// folder, and a create does not read them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<FolderAncestor>,
    /// The folder's web link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl ConfluenceFolder {
    /// The folder's parent, as `page 123`, if it has one.
    pub fn parent(&self) -> Option<String> {
        let id = self.parent_id.as_deref()?;
        Some(match self.parent_type.as_deref() {
            Some(kind) => format!("{kind} {id}"),
            None => id.to_string(),
        })
    }

    /// Where the folder's pages and folders go when it is deleted: up to its
    /// parent.
    pub fn children_destination(&self) -> String {
        self.location()
    }

    /// Where the folder sits: its parent, or the top level of the space.
    pub fn location(&self) -> String {
        self.parent()
            .unwrap_or_else(|| "the top level of the space".to_string())
    }
}

/// An ancestor of a [`ConfluenceFolder`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderAncestor {
    /// Content ID.
    pub id: String,
    /// `page` or `folder`.
    #[serde(rename = "type")]
    pub content_type: String,
}

/// `GET`/`POST /wiki/api/v2/folders`: a folder as Confluence returns it.
#[derive(Deserialize)]
pub(crate) struct ConfluenceFolderResponse {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "spaceId", default)]
    pub(crate) space_id: String,
    #[serde(rename = "parentId", default)]
    pub(crate) parent_id: Option<String>,
    #[serde(rename = "parentType", default)]
    pub(crate) parent_type: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<ConfluenceVersion>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceWebLinks>,
}

/// The checked request of a folder restore from the trash: the folder is
/// trashed and no other current folder of its space holds its title. Made by
/// `ConfluenceApi::plan_folder_restore`.
///
/// The v2 API has no folder update, so the restore is a v1 content update
/// that makes the folder current.
#[derive(Debug, Clone)]
pub struct FolderRestore {
    /// The folder as it was read, in the trash.
    pub folder: ConfluenceFolder,
    /// The version the request carries: the folder's own plus one.
    /// Confluence ignores it, and keeps the folder at its old version.
    pub version: u32,
}

impl FolderRestore {
    /// The path the restore is sent to, relative to the instance URL.
    pub fn path(&self) -> String {
        format!("/wiki/rest/api/content/{}", self.folder.id)
    }

    /// The body of the restore request.
    pub fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.folder.id,
            "type": "folder",
            "status": "current",
            "title": self.folder.title,
            "version": {"number": self.version},
        })
    }
}

/// The checked request of a folder create: every check a create makes has
/// passed. Made by `ConfluenceApi::check_new_folder`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFolder {
    /// The key of the space the folder goes in.
    pub space_key: String,
    /// The ID of that space.
    pub space_id: String,
    /// The folder's title.
    pub title: String,
    /// The page or folder it goes under, if any.
    pub parent_id: Option<String>,
}

impl NewFolder {
    /// The path the create is sent to, relative to the instance URL.
    pub const PATH: &'static str = "/wiki/api/v2/folders";

    /// The body of the create request.
    pub fn body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "spaceId": self.space_id,
            "title": self.title,
        });
        if let Some(parent_id) = &self.parent_id {
            body["parentId"] = serde_json::Value::String(parent_id.clone());
        }
        body
    }
}

// ── Whiteboards, databases and Smart Links (embeds) ─────────────────

/// A Confluence Cloud non-page content tree item managed by the v2 Whiteboard,
/// Database or Smart Link APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TreeContentKind {
    /// A Confluence whiteboard (`/wiki/api/v2/whiteboards`).
    Whiteboard,
    /// A Confluence database (`/wiki/api/v2/databases`).
    Database,
    /// A Confluence Smart Link in the content tree (`/wiki/api/v2/embeds`).
    #[serde(rename = "embed")]
    SmartLink,
}

impl TreeContentKind {
    /// The v2 REST collection segment (`whiteboards`, `databases` or `embeds`).
    #[must_use]
    pub const fn collection(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboards",
            Self::Database => "databases",
            Self::SmartLink => "embeds",
        }
    }

    /// The relative create path (`/wiki/api/v2/{collection}`).
    #[must_use]
    pub const fn create_path(self) -> &'static str {
        match self {
            Self::Whiteboard => "/wiki/api/v2/whiteboards",
            Self::Database => "/wiki/api/v2/databases",
            Self::SmartLink => "/wiki/api/v2/embeds",
        }
    }

    /// The content type as Confluence names it (`whiteboard`, `database` or `embed`).
    #[must_use]
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboard",
            Self::Database => "database",
            Self::SmartLink => "embed",
        }
    }

    /// Lowercase singular noun for user messages (`whiteboard`, `database` or `Smart Link`).
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboard",
            Self::Database => "database",
            Self::SmartLink => "Smart Link",
        }
    }

    /// Sentence-initial singular noun (`Whiteboard`, `Database` or `Smart Link`).
    #[must_use]
    pub const fn capitalized(self) -> &'static str {
        match self {
            Self::Whiteboard => "Whiteboard",
            Self::Database => "Database",
            Self::SmartLink => "Smart Link",
        }
    }

    /// Lowercase plural noun (`whiteboards`, `databases` or `Smart Links`).
    #[must_use]
    pub const fn plural(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboards",
            Self::Database => "databases",
            Self::SmartLink => "Smart Links",
        }
    }

    /// ID label for path-segment validation (`whiteboard ID`, `database ID`, `Smart Link ID`).
    #[must_use]
    pub const fn id_label(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboard ID",
            Self::Database => "database ID",
            Self::SmartLink => "Smart Link ID",
        }
    }

    /// The CLI subcommand name (`whiteboard`, `database` or `smart-link`).
    #[must_use]
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboard",
            Self::Database => "database",
            Self::SmartLink => "smart-link",
        }
    }

    /// The MCP tool prefix (`confluence_whiteboard`, `confluence_database` or
    /// `confluence_smart_link`).
    #[must_use]
    pub const fn mcp_prefix(self) -> &'static str {
        match self {
            Self::Whiteboard => "confluence_whiteboard",
            Self::Database => "confluence_database",
            Self::SmartLink => "confluence_smart_link",
        }
    }
}

/// A Confluence whiteboard, database or Smart Link (embed), as `get` and
/// `create` report it.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceContentItem {
    /// Content ID.
    pub id: String,
    /// Content type as Confluence names it: `whiteboard`, `database` or `embed`.
    #[serde(rename = "type")]
    pub content_type: String,
    /// Title.
    pub title: String,
    /// `current`, `trashed`, `archived`, etc.; `unknown` when Confluence does
    /// not say.
    pub status: String,
    /// The key of the item's space, when it was looked up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// The ID of the item's space.
    pub space_id: String,
    /// The ID of the parent content, if any. A trashed item has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The type of the parent (`page`, `folder`, `whiteboard`, `database`,
    /// `embed`), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_type: Option<String>,
    /// Embedded URL of a Smart Link, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embed_url: Option<String>,
    /// Account ID of the author, when Confluence reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    /// Account ID of the owner, when Confluence reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    /// Creation timestamp (ISO 8601), when Confluence reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Ancestors, from the top of the space down to the parent. Read only for a
    /// current item on `get`; left out when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<FolderAncestor>,
    /// The item's web link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl ConfluenceContentItem {
    /// The item's parent, as `page 123`, if it has one.
    #[must_use]
    pub fn parent(&self) -> Option<String> {
        let id = self.parent_id.as_deref()?;
        Some(match self.parent_type.as_deref() {
            Some(kind) => format!("{kind} {id}"),
            None => id.to_string(),
        })
    }

    /// Where any child content under the item moves when it is deleted: up to
    /// its parent, or to the top level of the space.
    #[must_use]
    pub fn children_destination(&self) -> String {
        self.parent()
            .unwrap_or_else(|| "the top level of the space".to_string())
    }
}

/// `GET`/`POST /wiki/api/v2/{whiteboards,databases,embeds}`: an item as
/// Confluence returns it.
#[derive(Deserialize)]
pub(crate) struct ConfluenceContentItemResponse {
    pub(crate) id: String,
    #[serde(rename = "type", default)]
    pub(crate) content_type: Option<String>,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "spaceId", default)]
    pub(crate) space_id: String,
    #[serde(rename = "parentId", default)]
    pub(crate) parent_id: Option<String>,
    #[serde(rename = "parentType", default)]
    pub(crate) parent_type: Option<String>,
    #[serde(rename = "embedUrl", default)]
    pub(crate) embed_url: Option<String>,
    #[serde(rename = "authorId", default)]
    pub(crate) author_id: Option<String>,
    #[serde(rename = "ownerId", default)]
    pub(crate) owner_id: Option<String>,
    #[serde(
        rename = "createdAt",
        default,
        deserialize_with = "opt_timestamp_string"
    )]
    pub(crate) created_at: Option<String>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceWebLinks>,
}

/// Deserializes an optional timestamp that Confluence v2 returns either as an
/// ISO 8601 string or as Unix epoch milliseconds (observed on live
/// `POST`/`GET /wiki/api/v2/{whiteboards,databases,embeds}`).
fn opt_timestamp_string<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum TimestampValue {
        Text(String),
        Millis(i64),
    }
    match Option::<TimestampValue>::deserialize(deserializer)? {
        None => Ok(None),
        Some(TimestampValue::Text(s)) => Ok(Some(s)),
        Some(TimestampValue::Millis(ms)) => Ok(Some(
            jiff::Timestamp::from_millisecond(ms)
                .map_or_else(|_| ms.to_string(), |ts| ts.to_string()),
        )),
    }
}

/// Type-specific options for creating a whiteboard, database or Smart Link.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewContentItemOptions {
    /// Whether the new whiteboard or database is private (only the caller can
    /// view and edit it). Not supported for Smart Links.
    pub private: bool,
    /// Whiteboard template key (e.g. `2x2-prioritization`, `kanban-board`).
    pub template_key: Option<String>,
    /// Locale for a whiteboard template (e.g. `en-US`). Requires `template_key`.
    pub locale: Option<String>,
    /// Target URL for a Smart Link (`embedUrl`). Required for Smart Links.
    pub embed_url: Option<String>,
}

/// The checked request of a whiteboard, database or Smart Link create: every
/// check a create makes has passed. Made by
/// `ConfluenceApi::check_new_content_item`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewContentItem {
    /// Which content type is being created.
    pub kind: TreeContentKind,
    /// The key of the space the item goes in.
    pub space_key: String,
    /// The ID of that space.
    pub space_id: String,
    /// The item's title.
    pub title: String,
    /// The parent content ID, if any.
    pub parent_id: Option<String>,
    /// Whether the item is created with `?private=true`.
    pub private: bool,
    /// Whiteboard template key, if any.
    pub template_key: Option<String>,
    /// Whiteboard template locale, if any.
    pub locale: Option<String>,
    /// Smart Link embedded URL, if any.
    pub embed_url: Option<String>,
}

impl NewContentItem {
    /// The path (and `?private=true` query when set) the create is sent to,
    /// relative to the instance URL.
    #[must_use]
    pub fn path(&self) -> String {
        if self.private {
            format!("{}?private=true", self.kind.create_path())
        } else {
            self.kind.create_path().to_string()
        }
    }

    /// The JSON body of the create request.
    #[must_use]
    pub fn body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "spaceId": self.space_id,
            "title": self.title,
        });
        if let Some(parent_id) = &self.parent_id {
            body["parentId"] = serde_json::Value::String(parent_id.clone());
        }
        if let Some(template_key) = &self.template_key {
            body["templateKey"] = serde_json::Value::String(template_key.clone());
        }
        if let Some(locale) = &self.locale {
            body["locale"] = serde_json::Value::String(locale.clone());
        }
        if let Some(embed_url) = &self.embed_url {
            body["embedUrl"] = serde_json::Value::String(embed_url.clone());
        }
        body
    }
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceVersion {
    pub(crate) number: u32,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceBody {
    pub(crate) atlas_doc_format: Option<ConfluenceAtlasDoc>,
    /// The body as Confluence renders it for export, when asked for.
    #[serde(default)]
    pub(crate) export_view: Option<ConfluenceExportView>,
    /// The body in Confluence XHTML storage format, when asked for.
    #[serde(default)]
    pub(crate) storage: Option<ConfluenceStorageBody>,
}

/// A body rendered to HTML.
#[derive(Deserialize)]
pub(crate) struct ConfluenceExportView {
    pub(crate) value: String,
}

/// A body in Confluence XHTML storage format.
#[derive(Deserialize)]
pub(crate) struct ConfluenceStorageBody {
    pub(crate) value: String,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceAtlasDoc {
    pub(crate) value: String,
}

// ── Space lookup ────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceResponse {
    pub(crate) key: String,
    #[serde(rename = "homepageId", default)]
    pub(crate) homepage_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceSpacesResponse {
    pub(crate) results: Vec<ConfluenceSpaceEntry>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceSpaceLinks>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceLinks {
    pub(crate) next: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) key: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(rename = "type", default)]
    pub(crate) type_: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "homepageId", default)]
    pub(crate) homepage_id: Option<String>,
}

/// A Confluence space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceSpace {
    /// Space ID.
    pub id: String,
    /// Space key (e.g. "ENG").
    pub key: String,
    /// Display name.
    pub name: String,
    /// Space type ("global", "personal", "collaboration", "knowledge_base").
    #[serde(rename = "type")]
    pub type_: String,
    /// Status ("current" or "archived").
    pub status: String,
    /// Homepage page ID, when reported by the API.
    #[serde(rename = "homepageId", skip_serializing_if = "Option::is_none")]
    pub homepage_id: Option<String>,
}

impl From<ConfluenceSpaceEntry> for ConfluenceSpace {
    fn from(e: ConfluenceSpaceEntry) -> Self {
        Self {
            id: e.id,
            key: e.key.unwrap_or_default(),
            name: e.name.unwrap_or_default(),
            type_: e.type_.unwrap_or_default(),
            status: e.status.unwrap_or_default(),
            homepage_id: e.homepage_id,
        }
    }
}

/// A page of spaces returned by [`ConfluenceApi::list_spaces`](crate::atlassian::confluence_api::ConfluenceApi::list_spaces).
///
/// Pagination is *not* auto-drained: callers receive one page at a time and
/// pass `next_cursor` back to fetch the next page. Mirrors the
/// [`ConfluenceAttachmentPage`] shape so MCP/CLI callers can stream large
/// space inventories without buffering everything in memory.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceSpacePage {
    /// Spaces on this page.
    pub results: Vec<ConfluenceSpace>,
    /// Opaque cursor for the next page, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// The v2 response for one space, read with its description, labels and
/// permitted operations included.
#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceDetailsEntry {
    #[serde(flatten)]
    pub(crate) space: ConfluenceSpaceEntry,
    #[serde(default)]
    pub(crate) description: Option<ConfluenceSpaceDescription>,
    #[serde(rename = "createdAt", default)]
    pub(crate) created_at: Option<String>,
    #[serde(rename = "authorId", default)]
    pub(crate) author_id: Option<String>,
    #[serde(default)]
    pub(crate) labels: Option<ConfluenceIncluded<ConfluenceLabelEntry>>,
    #[serde(default)]
    pub(crate) operations: Option<ConfluenceIncluded<ConfluenceSpaceOperation>>,
}

/// A space's description, in the representation that was asked for.
#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceDescription {
    #[serde(default)]
    pub(crate) plain: Option<ConfluenceSpaceDescriptionValue>,
}

/// One representation of a space description.
#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceDescriptionValue {
    #[serde(default)]
    pub(crate) value: String,
}

/// A list embedded in a v2 response by an `include-*` parameter; `hasMore`
/// says it was cut short.
#[derive(Deserialize)]
pub(crate) struct ConfluenceIncluded<T> {
    #[serde(default = "Vec::new")]
    pub(crate) results: Vec<T>,
    #[serde(default)]
    pub(crate) meta: Option<ConfluenceIncludedMeta>,
}

impl<T> ConfluenceIncluded<T> {
    /// Whether Confluence left entries out of the embedded list.
    pub(crate) fn has_more(&self) -> bool {
        self.meta.as_ref().is_some_and(|m| m.has_more)
    }
}

/// The `meta` of an embedded list.
#[derive(Deserialize)]
pub(crate) struct ConfluenceIncludedMeta {
    #[serde(rename = "hasMore", default)]
    pub(crate) has_more: bool,
}

/// The response of `GET /wiki/api/v2/spaces/{id}/operations`.
#[derive(Deserialize)]
pub(crate) struct ConfluenceSpaceOperationsResponse {
    #[serde(default)]
    pub(crate) operations: Vec<ConfluenceSpaceOperation>,
}

/// An operation the current user may perform in a space: an action and the
/// kind of thing it acts on, such as `create` on `page`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfluenceSpaceOperation {
    /// The action, such as `read`, `create` or `administer`.
    pub operation: String,
    /// What the action applies to, such as `space`, `page` or `attachment`.
    #[serde(rename = "targetType")]
    pub target_type: String,
}

/// One Confluence space in detail, as `confluence space get` shows it.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceSpaceDetails {
    /// The fields `space list` shows.
    #[serde(flatten)]
    pub space: ConfluenceSpace,
    /// The description as plain text, when the space has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// When the space was created.
    #[serde(rename = "createdAt", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Account ID of the user who created the space.
    #[serde(rename = "authorId", skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    /// The space's labels.
    pub labels: Vec<ConfluenceLabel>,
    /// What the current user may do in the space. Confluence Server and Data
    /// Center do not report it, so it is `None` and left out there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operations: Option<Vec<ConfluenceSpaceOperation>>,
}

/// A Confluence space created by [`ConfluenceApi::create_space`](crate::atlassian::confluence_api::ConfluenceApi::create_space),
/// updated by [`ConfluenceApi::send_space_update`](crate::atlassian::confluence_api::ConfluenceApi::send_space_update),
/// or read before a space change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedSpace {
    /// The fields `space list` shows.
    #[serde(flatten)]
    pub space: ConfluenceSpace,
    /// The description as plain text, when the space has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Absolute link to the space in the Confluence web UI, when Confluence
    /// reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A summary record for a Confluence page in a space.
#[derive(Debug, Clone, Serialize)]
pub struct PageSummary {
    /// Page ID.
    pub id: String,
    /// Page title.
    pub title: String,
    /// Page status (e.g. `current`, `archived`, `draft`, `trashed`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Parent page ID, when reported by the API.
    #[serde(rename = "parentId", skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Author account ID, when reported by the API.
    #[serde(rename = "authorId", skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    /// ISO 8601 creation timestamp, when reported by the API.
    #[serde(rename = "createdAt", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// A page of [`PageSummary`] records returned by
/// [`ConfluenceApi::list_space_pages`](crate::atlassian::confluence_api::ConfluenceApi::list_space_pages).
///
/// Pagination is *not* auto-drained: callers receive one page at a time and
/// pass `next_cursor` back to fetch the next page. Spaces can contain
/// thousands of pages, so we avoid buffering the whole inventory in memory.
#[derive(Debug, Clone, Serialize)]
pub struct PageSummaryPage {
    /// Pages on this response.
    pub results: Vec<PageSummary>,
    /// Opaque cursor for the next page, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A summary record for a Confluence blog post, from
/// [`ConfluenceApi::list_blog_posts`](crate::atlassian::confluence_api::ConfluenceApi::list_blog_posts).
#[derive(Debug, Clone, Serialize)]
pub struct BlogPostSummary {
    /// Blog post ID.
    pub id: String,
    /// Blog post title.
    pub title: String,
    /// Status (`current`, `trashed` or `deleted`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// ID of the space the blog post is in, when reported by the API.
    #[serde(rename = "spaceId", skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// Key of that space, when it could be read.
    #[serde(rename = "spaceKey", skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// Author account ID, when reported by the API.
    #[serde(rename = "authorId", skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    /// ISO 8601 creation timestamp, when reported by the API.
    #[serde(rename = "createdAt", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// One response of [`BlogPostSummary`] records. Pass `next_cursor` back to
/// fetch the next one.
#[derive(Debug, Clone, Serialize)]
pub struct BlogPostSummaryPage {
    /// Blog posts on this response.
    pub results: Vec<BlogPostSummary>,
    /// Opaque cursor for the next response, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A blog post as a v2 listing by title, or a read, gives it: its web link
/// carries its publication date, which Confluence compares titles within.
#[derive(Deserialize)]
pub(crate) struct ConfluenceDatedBlogPost {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceWebLinks>,
}

impl ConfluenceDatedBlogPost {
    /// The publication date in the post's web link, if it has one.
    pub(crate) fn date(&self) -> Option<jiff::civil::Date> {
        self.links
            .as_ref()
            .and_then(|links| links.webui.as_deref())
            .and_then(crate::atlassian::blog_date::link_date)
    }
}

/// The `_links` of v2 content, for its web link.
#[derive(Deserialize)]
pub(crate) struct ConfluenceWebLinks {
    #[serde(default)]
    pub(crate) webui: Option<String>,
}

/// `GET /wiki/rest/api/settings/systemInfo`, for the site's time zone.
#[derive(Deserialize)]
pub(crate) struct ConfluenceSystemInfo {
    #[serde(rename = "defaultTimeZone", default)]
    pub(crate) default_time_zone: Option<String>,
}

/// An entry of a v2 blog post listing.
#[derive(Deserialize)]
pub(crate) struct ConfluenceBlogPostEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "spaceId", default)]
    pub(crate) space_id: Option<String>,
    #[serde(rename = "authorId", default)]
    pub(crate) author_id: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub(crate) created_at: Option<String>,
}

impl From<ConfluenceBlogPostEntry> for BlogPostSummary {
    fn from(entry: ConfluenceBlogPostEntry) -> Self {
        Self {
            id: entry.id,
            title: entry.title,
            status: entry.status.unwrap_or_default(),
            space_id: entry.space_id,
            space_key: None,
            author_id: entry.author_id,
            created_at: entry.created_at,
        }
    }
}

// ── Children response ──────────────────────────────────────────────

/// One response of a listing that continues through `_links.next`.
#[derive(Deserialize)]
pub(crate) struct ConfluenceListing<T> {
    pub(crate) results: Vec<T>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceChildrenLinks>,
}

/// An entry of a v2 `direct-children` listing.
#[derive(Deserialize)]
pub(crate) struct ConfluenceChildEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "type", default)]
    pub(crate) content_type: Option<String>,
    /// Reported for a single item, not in a listing of children.
    #[serde(rename = "parentId", default)]
    pub(crate) parent_id: Option<String>,
}

/// An entry of a v1 content search made with `expand=ancestors`.
#[derive(Deserialize)]
pub(crate) struct ConfluenceContainerEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "type")]
    pub(crate) content_type: String,
    /// Absent when the response did not expand it.
    #[serde(default)]
    pub(crate) ancestors: Option<Vec<serde::de::IgnoredAny>>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceChildrenLinks {
    pub(crate) next: Option<String>,
}

// V2 space-pages entry (for `depth=root`).
#[derive(Deserialize)]
pub(crate) struct ConfluenceSpacePageEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "parentId", default)]
    pub(crate) parent_id: Option<String>,
}

// V2 space-pages response carrying author/createdAt for `list_space_pages`.
// Kept separate from `ConfluenceSpacePagesResponse` to avoid widening that
// type's contract (used by `get_space_root_pages`).
#[derive(Deserialize)]
pub(crate) struct ConfluenceSpacePagesSummaryResponse {
    pub(crate) results: Vec<ConfluenceSpacePageSummaryEntry>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceChildrenLinks>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceSpacePageSummaryEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(rename = "parentId", default)]
    pub(crate) parent_id: Option<String>,
    #[serde(rename = "authorId", default)]
    pub(crate) author_id: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub(crate) created_at: Option<String>,
}

impl From<ConfluenceSpacePageSummaryEntry> for PageSummary {
    fn from(entry: ConfluenceSpacePageSummaryEntry) -> Self {
        Self {
            id: entry.id,
            title: entry.title,
            status: entry.status.unwrap_or_default(),
            parent_id: entry.parent_id,
            author_id: entry.author_id,
            created_at: entry.created_at,
        }
    }
}

/// The content type of a [`ChildPage`] that is a page.
pub(crate) const PAGE_CONTENT_TYPE: &str = "page";

/// A page, or other content that can hold pages, returned from a listing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ChildPage {
    /// Content ID.
    pub id: String,
    /// Content type: `page`, or something else that can hold pages, such as
    /// `folder`, `whiteboard` or `database`.
    #[serde(rename = "type")]
    pub content_type: String,
    /// Page title.
    pub title: String,
    /// Page status (e.g. "current", "draft"). Empty if not provided by the API.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Parent page ID, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Space key, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
}

// ── Comment types ─────────────────────────────────────────────────

/// Distinguishes the two kinds of Confluence page comments.
///
/// Confluence v2 exposes footer comments (page-level discussion) and inline
/// comments (anchored to a text selection) on separate endpoints. Tracking the
/// kind on each [`ConfluenceComment`] lets a merged listing identify which
/// endpoint each entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentKind {
    /// A page-level footer comment.
    Footer,
    /// A comment anchored to a text selection in the page body.
    Inline,
}

impl CommentKind {
    /// Returns the URL segment Confluence v2 uses for this kind
    /// (`"footer-comments"` or `"inline-comments"`).
    #[must_use]
    pub fn endpoint_segment(self) -> &'static str {
        match self {
            Self::Footer => "footer-comments",
            Self::Inline => "inline-comments",
        }
    }
}

impl std::fmt::Display for CommentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Footer => f.write_str("footer"),
            Self::Inline => f.write_str("inline"),
        }
    }
}

/// Anchor metadata required when creating an inline comment.
///
/// Confluence's `inline-comment-properties` payload identifies which text
/// selection on the page the comment attaches to. `match_index` is 0-based;
/// `match_count` is the total number of occurrences of `text` on the page.
#[derive(Debug, Clone)]
pub struct InlineAnchor {
    /// The selected text the comment anchors to.
    pub text: String,
    /// 0-based index of which occurrence on the page this comment anchors to.
    pub match_index: usize,
    /// Total number of occurrences of `text` on the page.
    pub match_count: usize,
}

/// A comment on a Confluence page.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceComment {
    /// Comment ID.
    pub id: String,
    /// Account ID of whoever wrote the comment.
    pub author: String,
    /// Whether this is a footer or inline comment.
    pub kind: CommentKind,
    /// Comment body as raw ADF JSON.
    pub body_adf: Option<serde_json::Value>,
    /// ISO 8601 creation timestamp.
    pub created: String,
    /// Current version number, which an edit can be made conditional on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// When the latest version was made, for a comment edited since it was
    /// written. Resolving a comment does not make a new version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Account ID of whoever made that change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    /// Confluence's resolution status, e.g. `open`, `resolved`, `reopened` or
    /// `dangling`. `None` for replies, which have none of their own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_status: Option<String>,
    /// For inline comments: the `id` of the `annotation` mark this comment is
    /// anchored to inside the page ADF (Confluence's `inlineMarkerRef`). `None`
    /// for footer comments, and for an inline comment anchored to no text,
    /// whose marker Confluence leaves empty or out. Used to locate — and
    /// re-anchor — the highlighted run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_marker_ref: Option<String>,
    /// For inline comments: Confluence's `inlineOriginalSelection`, the
    /// plaintext highlighted. Confluence can rewrite it when the page is first
    /// edited, so the audit reads the highlight from the page's history and
    /// only falls back to this. `None` for footer comments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_original_selection: Option<String>,
    /// For a reply: the comment it answers. Set when replies are listed,
    /// from the comment whose replies were asked for; `None` for a comment
    /// listed on its page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_comment_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceCommentEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) version: Option<ConfluenceCommentVersion>,
    #[serde(rename = "resolutionStatus", default)]
    pub(crate) resolution_status: Option<String>,
    #[serde(default)]
    pub(crate) body: Option<ConfluenceCommentBody>,
    /// Inline-comment anchor metadata. Present on the v2 `inline-comments`
    /// endpoint regardless of `body-format`; absent for footer comments.
    #[serde(default)]
    pub(crate) properties: Option<ConfluenceInlineCommentProperties>,
}

/// The `properties` object on an inline-comment entry. Both fields are optional
/// so we deserialize tolerantly across footer comments (no `properties`) and any
/// future shape changes.
#[derive(Deserialize)]
pub(crate) struct ConfluenceInlineCommentProperties {
    /// The `annotation`-mark `id` this comment is anchored to in the page ADF.
    #[serde(rename = "inlineMarkerRef", default)]
    pub(crate) inline_marker_ref: Option<String>,
    /// The plaintext the reviewer highlighted when the comment was posted.
    #[serde(rename = "inlineOriginalSelection", default)]
    pub(crate) inline_original_selection: Option<String>,
}

#[derive(Default, Deserialize)]
pub(crate) struct ConfluenceCommentVersion {
    #[serde(rename = "authorId", default)]
    pub(crate) author_id: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub(crate) created_at: Option<String>,
    /// Monotonic version number, from 1.
    #[serde(default)]
    pub(crate) number: Option<u32>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceCommentBody {
    pub(crate) atlas_doc_format: Option<ConfluenceAtlasDoc>,
}

/// The page or blog post a new comment is added to, serialized as the
/// request's `pageId` or `blogPostId`.
#[derive(Serialize)]
pub(crate) enum CommentContainer {
    /// A page.
    #[serde(rename = "pageId")]
    Page(String),
    /// A blog post.
    #[serde(rename = "blogPostId")]
    BlogPost(String),
}

impl CommentContainer {
    /// The `content_type` content `id`.
    pub(crate) fn new(content_type: ConfluenceContentType, id: &str) -> Self {
        match content_type {
            ConfluenceContentType::Page => Self::Page(id.to_string()),
            ConfluenceContentType::BlogPost => Self::BlogPost(id.to_string()),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ConfluenceAddCommentRequest {
    #[serde(flatten)]
    pub(crate) container: CommentContainer,
    pub(crate) body: ConfluenceUpdateBody,
}

/// Request body for a reply: `POST /wiki/api/v2/{footer|inline}-comments`
/// with the parent comment instead of the page, and no inline-comment
/// properties (those apply only to the comment that starts a thread).
#[derive(Serialize)]
pub(crate) struct ConfluenceAddCommentReplyRequest {
    #[serde(rename = "parentCommentId")]
    pub(crate) parent_comment_id: String,
    pub(crate) body: ConfluenceUpdateBody,
}

/// The part of a create-comment response that is read: the new comment's ID.
/// Its `parentCommentId` is not read: for a footer reply to a reply it names
/// the thread's first comment, although Confluence nests the reply deeper.
#[derive(Deserialize)]
pub(crate) struct ConfluenceCreatedComment {
    pub(crate) id: String,
}

/// A reply added to a Confluence comment thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentReply {
    /// The new comment's ID, `None` when Confluence's response did not name
    /// it, although the reply was posted.
    pub id: Option<String>,
    /// Whether the thread is footer or inline.
    pub kind: CommentKind,
    /// The comment the reply was sent to.
    pub requested_parent_id: String,
    /// The comment Confluence attached the reply to. An inline reply to a
    /// reply is attached to the thread's first comment, so this can differ
    /// from `requested_parent_id`; a footer reply nests under the comment
    /// named.
    pub parent_id: String,
    /// The resolution status, e.g. `resolved`, of the inline thread the reply
    /// joined; `None` for a footer reply. A reply leaves a resolved thread
    /// resolved.
    pub thread_resolution_status: Option<String>,
    /// Whether the status of the inline thread the reply joined could not be
    /// read, in which case `thread_resolution_status` is `None` without the
    /// thread being known to be open.
    pub thread_status_unknown: bool,
}

#[derive(Serialize)]
pub(crate) struct ConfluenceAddInlineCommentRequest {
    #[serde(flatten)]
    pub(crate) container: CommentContainer,
    pub(crate) body: ConfluenceUpdateBody,
    #[serde(rename = "inlineCommentProperties")]
    pub(crate) inline_comment_properties: InlineCommentProperties,
}

#[derive(Serialize)]
pub(crate) struct InlineCommentProperties {
    #[serde(rename = "textSelection")]
    pub(crate) text_selection: String,
    #[serde(rename = "textSelectionMatchCount")]
    pub(crate) text_selection_match_count: usize,
    #[serde(rename = "textSelectionMatchIndex")]
    pub(crate) text_selection_match_index: usize,
}

/// Request body for `PUT /wiki/api/v2/{footer|inline}-comments/{id}` — used by
/// both comment edit, which sends `body`, and inline-comment resolve/reopen,
/// which sends `resolved` (footer comments cannot be resolved). Each is omitted
/// when `None`: a body sent back as read would be stored again, losing media
/// Confluence cannot find (rust-works/jiraiya#580).
#[derive(Serialize)]
pub(crate) struct ConfluenceUpdateCommentRequest {
    pub(crate) version: ConfluenceUpdateVersion,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<ConfluenceUpdateBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resolved: Option<bool>,
}

/// Minimal read of a single comment (`GET /wiki/api/v2/{segment}/{id}`) — just
/// enough to learn its current `version.number` (required to build the next
/// version on update), its place in a thread and what it is on. Reuses the
/// shared [`ConfluenceCommentVersion`] shape.
///
/// Cloud names what a comment is on with one of the four content IDs, for a
/// reply at any depth as for the comment that starts a thread.
#[derive(Deserialize)]
pub(crate) struct ConfluenceCommentDetail {
    /// Set on a reply.
    #[serde(rename = "parentCommentId", default)]
    pub(crate) parent_comment_id: Option<String>,
    /// Set on an inline comment that starts a thread.
    #[serde(rename = "resolutionStatus", default)]
    pub(crate) resolution_status: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<ConfluenceCommentVersion>,
    #[serde(rename = "pageId", default)]
    pub(crate) page_id: Option<String>,
    #[serde(rename = "blogPostId", default)]
    pub(crate) blog_post_id: Option<String>,
    #[serde(rename = "customContentId", default)]
    pub(crate) custom_content_id: Option<String>,
    /// Set instead of the three above on a comment on an attachment, which
    /// does not name the content holding the attachment.
    #[serde(rename = "attachmentId", default)]
    pub(crate) attachment_id: Option<String>,
}

impl ConfluenceCommentDetail {
    /// The content the comment says it is on, as its v2 collection name and ID.
    pub(crate) fn owner(&self) -> Option<(&'static str, &str)> {
        content_owner(&self.page_id, &self.blog_post_id, &self.custom_content_id)
    }
}

/// The v2 collection and ID of whichever of the three content IDs is set.
fn content_owner<'a>(
    page_id: &'a Option<String>,
    blog_post_id: &'a Option<String>,
    custom_content_id: &'a Option<String>,
) -> Option<(&'static str, &'a str)> {
    [
        ("pages", page_id),
        ("blogposts", blog_post_id),
        ("custom-content", custom_content_id),
    ]
    .into_iter()
    .find_map(|(collection, id)| id.as_deref().map(|id| (collection, id)))
}

/// What a Confluence watch is on: a page or blog post, a space, or a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchTarget<'a> {
    /// A page or blog post, by content ID.
    Content(&'a str),
    /// A space, by key.
    Space(&'a str),
    /// A label, by name.
    Label(&'a str),
}

impl<'a> WatchTarget<'a> {
    /// The target named by whichever one of a content ID, a space key and a
    /// label name is given, trimmed; a blank value counts as not given.
    /// Giving none, or more than one, is an error.
    pub fn from_parts(
        content_id: Option<&'a str>,
        space_key: Option<&'a str>,
        label: Option<&'a str>,
    ) -> Result<Self> {
        let given = |value: Option<&'a str>| value.map(str::trim).filter(|v| !v.is_empty());
        match (given(content_id), given(space_key), given(label)) {
            (Some(id), None, None) => Ok(Self::Content(id)),
            (None, Some(key), None) => Ok(Self::Space(key)),
            (None, None, Some(name)) => Ok(Self::Label(name)),
            _ => anyhow::bail!("Give exactly one of a page ID, a space key or a label name"),
        }
    }

    /// The page or space whose watchers are listed, as
    /// [`Self::from_parts`] with no label: Confluence lists no watchers of one.
    pub fn listed(content_id: Option<&'a str>, space_key: Option<&'a str>) -> Result<Self> {
        Self::from_parts(content_id, space_key, None)
            .map_err(|_| anyhow::anyhow!("Give exactly one of a page ID or a space key"))
    }

    /// The segment of `/wiki/rest/api/user/watch/{segment}/...` for this kind
    /// of target, and what its value is called in an error.
    pub(crate) fn endpoint(self) -> (&'static str, &'static str, &'a str) {
        match self {
            Self::Content(id) => ("content", "content ID", id),
            Self::Space(key) => ("space", "space key", key),
            Self::Label(name) => ("label", "label name", name),
        }
    }
}

impl std::fmt::Display for WatchTarget<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Content(id) => write!(f, "page {id}"),
            Self::Space(key) => write!(f, "space {key}"),
            Self::Label(name) => write!(f, "label {name}"),
        }
    }
}

/// Response of `GET /wiki/rest/api/user/watch/{content|space|label}/{...}`:
/// whether the (current or specified) user is watching the target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfluenceWatchStatus {
    /// Whether the user is watching the content.
    #[serde(default)]
    pub watching: bool,
}

/// What to read besides what is asked about, and what of the watchers to
/// keep. The default reads only that and keeps no email address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatcherListOptions {
    /// For a page, also read the watchers of its space.
    pub include_space: bool,
    /// Keep each watcher's email address, where Confluence gives it.
    pub include_email: bool,
}

/// What a watch in a [`ConfluenceWatcherList`] is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WatchedThrough {
    /// The page or blog post itself.
    Page,
    /// A whole space.
    Space,
}

impl WatchedThrough {
    /// The name the output gives it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Space => "space",
        }
    }
}

/// A user watching a page, blog post or space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceWatcher {
    /// Account ID, which `watcher status`, `add` and `remove` take.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Display name, or the public name when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Account type, e.g. `atlassian` or `app`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    /// Email address. Absent unless it was asked for and Confluence gives it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// What the user watches: the page, or the space.
    pub watches: WatchedThrough,
}

/// The watchers of a page or a space, as `watcher list` reports them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceWatcherList {
    /// The number of entries read. It is written before them, so a listing
    /// that is cut short still says how long it is.
    pub total: u32,
    /// The watchers, in the order Confluence returned them: a page's own
    /// first, then its space's when they were asked for. A user who watches
    /// both is listed once for each.
    pub watchers: Vec<ConfluenceWatcher>,
}

// ── Labels ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct ConfluenceLabelEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) prefix: String,
}

/// A label on a Confluence page.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceLabel {
    /// Label ID.
    pub id: String,
    /// Label name.
    pub name: String,
    /// Label prefix (e.g. "global").
    pub prefix: String,
}

#[derive(Serialize)]
pub(crate) struct ConfluenceAddLabelEntry {
    pub(crate) prefix: String,
    pub(crate) name: String,
}

// ── Versions ───────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct ConfluenceVersionsResponse {
    pub(crate) results: Vec<ConfluenceVersionEntry>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceVersionsLinks>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceVersionEntry {
    pub(crate) number: u32,
    #[serde(rename = "createdAt", default)]
    pub(crate) created_at: Option<String>,
    #[serde(default)]
    pub(crate) message: Option<String>,
    #[serde(rename = "minorEdit", default)]
    pub(crate) minor_edit: Option<bool>,
    #[serde(rename = "authorId", default)]
    pub(crate) author_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceVersionsLinks {
    pub(crate) next: Option<String>,
}

/// A single version entry from a Confluence page's history.
///
/// Optional fields (`created_at`, `author_id`, `message`) are returned as
/// empty strings when the API omits them — older pages can have null author
/// or timestamp data, see issue #708.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageVersion {
    /// Version number (1-based; current version at the head of the list).
    pub number: u32,
    /// ISO 8601 creation timestamp; empty if the API returned null.
    #[serde(default)]
    pub created_at: String,
    /// Account ID of the author; empty if the API returned null.
    #[serde(default)]
    pub author_id: String,
    /// Version comment / edit message; empty if the API returned null.
    #[serde(default)]
    pub message: String,
    /// Whether the edit was marked as minor.
    #[serde(default)]
    pub minor_edit: bool,
}

impl PageVersion {
    /// When the version was created, if the API said.
    pub(crate) fn created_instant(&self) -> Option<jiff::Timestamp> {
        self.created_at.parse().ok()
    }
}

/// Parses an ISO 8601 date or timestamp as an instant. A timestamp without an
/// offset is in UTC, and a date alone is its midnight in UTC.
pub(crate) fn parse_version_date(raw: &str) -> Result<jiff::Timestamp> {
    raw.parse::<jiff::Timestamp>()
        .or_else(|_| {
            raw.parse::<jiff::civil::DateTime>()
                .and_then(|local| jiff::tz::Offset::UTC.to_timestamp(local))
        })
        .with_context(|| {
            format!(
                "Invalid ISO 8601 date \"{raw}\"; expected e.g. \"2026-01-31\" or \
                 \"2026-01-31T12:00:00Z\""
            )
        })
}

/// Filter applied to a version listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinceFilter {
    /// Keep versions whose `number >= n`.
    Version(u32),
    /// Keep versions created at or after this instant.
    CreatedAt(jiff::Timestamp),
}

impl SinceFilter {
    /// Parses a `since` parameter. A purely numeric input is interpreted as
    /// a version number; anything containing `-` or `T` (the typical ISO 8601
    /// markers) is treated as a date.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("`since` must be a version number or ISO 8601 date");
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) {
            let n: u32 = trimmed
                .parse()
                .with_context(|| format!("Invalid version number \"{trimmed}\""))?;
            return Ok(Self::Version(n));
        }
        if trimmed.contains('-') || trimmed.contains('T') {
            return parse_version_date(trimmed).map(Self::CreatedAt);
        }
        anyhow::bail!(
            "`since` must be a numeric version (e.g. \"5\") or ISO 8601 date \
             (e.g. \"2026-01-01T00:00:00Z\"); got \"{trimmed}\""
        );
    }

    /// Whether `version` satisfies this filter (i.e. should be kept).
    pub(crate) fn matches(&self, version: &PageVersion) -> bool {
        match self {
            Self::Version(min) => version.number >= *min,
            // A missing timestamp is treated as too old.
            Self::CreatedAt(min) => version.created_instant().is_some_and(|at| at >= *min),
        }
    }
}

// ── Page metadata ──────────────────────────────────────────────────

/// Lightweight metadata about a Confluence page, returned by
/// [`ConfluenceApi::get_page_metadata`](crate::atlassian::confluence_api::ConfluenceApi::get_page_metadata).
#[derive(Debug, Clone, Serialize)]
pub struct PageMetadata {
    /// Page ID.
    pub id: String,
    /// Page title.
    pub title: String,
    /// Current version number, if known.
    pub current_version: Option<u32>,
}

// ── Attachments ────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct ConfluenceAttachmentsResponse {
    pub(crate) results: Vec<ConfluenceAttachmentEntry>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceAttachmentLinks>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceAttachmentLinks {
    pub(crate) next: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceAttachmentEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    /// `current`, or `trashed` once it is in the trash, which a delete and an
    /// update read.
    #[serde(default)]
    pub(crate) status: Option<String>,
    /// The current version's comment, which Confluence shows as the
    /// attachment's description.
    #[serde(default)]
    pub(crate) comment: Option<String>,
    #[serde(rename = "mediaType", default)]
    pub(crate) media_type: Option<String>,
    #[serde(rename = "fileSize", default)]
    pub(crate) file_size: Option<u64>,
    #[serde(rename = "downloadLink", default)]
    pub(crate) download_link: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<ConfluenceAttachmentVersion>,
    #[serde(rename = "pageId", default)]
    pub(crate) page_id: Option<String>,
    #[serde(rename = "blogPostId", default)]
    pub(crate) blog_post_id: Option<String>,
    #[serde(rename = "customContentId", default)]
    pub(crate) custom_content_id: Option<String>,
    #[serde(rename = "fileId", default)]
    pub(crate) file_id: Option<String>,
}

impl ConfluenceAttachmentEntry {
    /// The content holding the attachment, as its v2 collection name and ID.
    pub(crate) fn owner(&self) -> Option<(&'static str, &str)> {
        content_owner(&self.page_id, &self.blog_post_id, &self.custom_content_id)
    }
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceAttachmentVersion {
    pub(crate) number: u32,
}

// ── v1 attachment-upload response ───────────────────────────────────
//
// Attachment *creation* is only available on the Confluence Cloud v1 REST
// API (`POST /wiki/rest/api/content/{id}/child/attachment`); the v2 API
// exposes no attachment-creation endpoint. The v1 response nests its
// metadata differently from the v2 list shape above, so it needs its own
// deserialization structs.
#[derive(Deserialize)]
pub(crate) struct ConfluenceV1AttachmentResponse {
    pub(crate) results: Vec<ConfluenceV1AttachmentEntry>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceV1AttachmentEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) extensions: Option<ConfluenceV1AttachmentExtensions>,
    #[serde(default)]
    pub(crate) version: Option<ConfluenceAttachmentVersion>,
    #[serde(default)]
    pub(crate) container: Option<ConfluenceV1AttachmentContainer>,
    #[serde(rename = "_links", default)]
    pub(crate) links: Option<ConfluenceV1AttachmentEntryLinks>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceV1AttachmentExtensions {
    #[serde(rename = "mediaType", default)]
    pub(crate) media_type: Option<String>,
    #[serde(rename = "fileSize", default)]
    pub(crate) file_size: Option<u64>,
    #[serde(rename = "fileId", default)]
    pub(crate) file_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceV1AttachmentContainer {
    #[serde(default)]
    pub(crate) id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceV1AttachmentEntryLinks {
    #[serde(default)]
    pub(crate) download: Option<String>,
}

impl From<ConfluenceV1AttachmentEntry> for ConfluenceAttachment {
    fn from(e: ConfluenceV1AttachmentEntry) -> Self {
        let (media_type, file_size, file_id) = match e.extensions {
            Some(x) => (x.media_type, x.file_size, x.file_id),
            None => (None, None, None),
        };
        Self {
            id: e.id,
            title: e.title,
            media_type,
            file_size,
            download_url: e.links.and_then(|l| l.download),
            version: e.version.map(|v| v.number),
            page_id: e.container.and_then(|c| c.id),
            file_id,
        }
    }
}

/// An attachment on a Confluence page.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceAttachment {
    /// Attachment ID (used for delete and get).
    pub id: String,
    /// Display title (filename).
    pub title: String,
    /// MIME type, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// File size in bytes, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    /// Download URL path or absolute URL, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// Version number, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Owning page ID, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    /// Underlying file ID, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
}

impl From<ConfluenceAttachmentEntry> for ConfluenceAttachment {
    fn from(e: ConfluenceAttachmentEntry) -> Self {
        Self {
            id: e.id,
            title: e.title,
            media_type: e.media_type,
            file_size: e.file_size,
            download_url: e.download_link,
            version: e.version.map(|v| v.number),
            page_id: e.page_id,
            file_id: e.file_id,
        }
    }
}

/// The checked request of an attachment restore from the trash.
///
/// The attachment is trashed and no other current attachment on its owning
/// content holds its filename. Made by `ConfluenceApi::plan_attachment_restore`.
///
/// The v2 API has no attachment update or restore, so the restore is a v1
/// content update that makes the attachment current.
#[derive(Debug, Clone)]
pub struct AttachmentRestore {
    /// The attachment as it was read, in the trash.
    pub attachment: ConfluenceAttachment,
    /// Human-readable description of the owning content (e.g. `page 12345`),
    /// when reported by the API.
    pub holder: Option<String>,
    /// The version the request carries: the attachment's own plus one.
    pub version: u32,
}

impl AttachmentRestore {
    /// The path the restore is sent to, relative to the instance URL.
    pub fn path(&self) -> String {
        format!("/wiki/rest/api/content/{}", self.attachment.id)
    }

    /// The body of the restore request.
    pub fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.attachment.id,
            "type": "attachment",
            "status": "current",
            "title": self.attachment.title,
            "version": {"number": self.version},
        })
    }
}

/// A page of attachments returned by [`ConfluenceApi::list_attachments`](crate::atlassian::confluence_api::ConfluenceApi::list_attachments).
///
/// Pagination is *not* auto-drained: callers receive one page at a time and
/// pass `next_cursor` back to fetch the next page. Other v2 list helpers in
/// this module (e.g. [`ConfluenceApi::get_labels`](crate::atlassian::confluence_api::ConfluenceApi::get_labels)) auto-drain — attachments
/// expose the cursor explicitly so MCP/CLI callers can stream very large
/// attachment lists without buffering everything in memory.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceAttachmentPage {
    /// Attachments on this page.
    pub results: Vec<ConfluenceAttachment>,
    /// Opaque cursor for the next page, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

// ── Create request ─────────────────────────────────────────────────

#[derive(Serialize)]
pub(crate) struct ConfluenceCreateRequest {
    #[serde(rename = "spaceId")]
    pub(crate) space_id: String,
    pub(crate) title: String,
    pub(crate) body: ConfluenceUpdateBody,
    #[serde(rename = "parentId", skip_serializing_if = "Option::is_none")]
    pub(crate) parent_id: Option<String>,
    pub(crate) status: String,
    /// `live` to create a live doc; absent for any other page or blog post.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subtype: Option<&'static str>,
}

/// The part of the response to adding labels that is read.
#[derive(Default, Deserialize)]
pub(crate) struct ConfluenceAddLabelResponse {
    #[serde(default)]
    pub(crate) results: Vec<ConfluenceLabelEntry>,
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceCreateResponse {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    /// Read loosely: an answer that names no usable version is still a create.
    #[serde(default)]
    pub(crate) version: serde_json::Value,
}

impl ConfluenceCreateResponse {
    /// The version the answer says the new content is at.
    pub(crate) fn version_number(&self) -> Option<u32> {
        let number = self.version.get("number")?.as_u64()?;
        u32::try_from(number).ok()
    }
}

// ── Update request ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfluenceUpdateRequest {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) title: String,
    pub(crate) body: ConfluenceUpdateBody,
    pub(crate) version: ConfluenceUpdateVersion,
    /// The account to give a page to; absent to leave its owner as it is.
    #[serde(rename = "ownerId", skip_serializing_if = "Option::is_none")]
    pub(crate) owner_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfluenceUpdateBody {
    pub(crate) representation: String,
    pub(crate) value: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfluenceUpdateVersion {
    pub(crate) number: u32,
    pub(crate) message: Option<String>,
}

/// The part of the answer to an update that is read: the version the page or
/// blog post is at after it.
#[derive(Deserialize)]
pub(crate) struct ConfluenceUpdateResponse {
    pub(crate) version: Option<ConfluenceVersion>,
}

/// An update of a page's or blog post's status that has been checked and is
/// ready to send: publishing a draft, or restoring it from the trash.
///
/// Made by [`ConfluenceApi::plan_publish_of`] or
/// [`ConfluenceApi::plan_trash_restore_of`] and sent by
/// [`ConfluenceApi::send_page_update`], so a dry run or a confirmation prompt
/// shows what will be sent. A command that asks plans it again after a yes, to
/// check it against the content as it is then (see
/// [`crate::atlassian::recheck`]).
///
/// [`ConfluenceApi::plan_publish_of`]: crate::atlassian::confluence_api::ConfluenceApi::plan_publish_of
/// [`ConfluenceApi::plan_trash_restore_of`]: crate::atlassian::confluence_api::ConfluenceApi::plan_trash_restore_of
/// [`ConfluenceApi::send_page_update`]: crate::atlassian::confluence_api::ConfluenceApi::send_page_update
#[derive(Debug, Clone)]
pub struct PageUpdate {
    /// Whether the update is of a page or a blog post.
    pub content_type: ConfluenceContentType,
    /// Page or blog post ID.
    pub page_id: String,
    /// The title the page will have.
    pub title: String,
    /// The version number the update carries.
    pub version: u32,
    /// The page's version when the update was planned.
    pub based_on: u32,
    /// Why the title was not checked against the space's blog posts, when
    /// the date it is compared within could not be told.
    pub unchecked: Option<String>,
    /// Whether it restores the content from the trash, rather than publishing
    /// a draft.
    pub(crate) from_trash: bool,
    /// The request body.
    pub(crate) request: ConfluenceUpdateRequest,
}

impl PageUpdate {
    /// The request body as JSON, with the ADF body as a JSON value rather than
    /// a string, for a dry-run preview.
    pub fn request_json(&self) -> serde_json::Value {
        let mut json = serde_json::to_value(&self.request).unwrap_or_default();
        if let Ok(adf) = serde_json::from_str::<serde_json::Value>(&self.request.body.value) {
            json["body"]["value"] = adf;
        }
        json
    }
}

/// A restore of an earlier version of a page that has been checked and is
/// ready to send with
/// [`ConfluenceApi::send_version_restore`](crate::atlassian::confluence_api::ConfluenceApi::send_version_restore).
#[derive(Debug, Clone)]
pub struct VersionRestore {
    /// Whether the restore is of a page or a blog post.
    pub content_type: ConfluenceContentType,
    /// Page or blog post ID.
    pub page_id: String,
    /// The page's current title.
    pub title: String,
    /// The title the restore brings back, with `restore_title`: the title
    /// the version had.
    pub restored_title: Option<String>,
    /// The page's current version.
    pub current_version: u32,
    /// The version to restore.
    pub version: u32,
    /// Why the restored title was not checked against the space's blog
    /// posts, when the post's date could not be told.
    pub unchecked: Option<String>,
    /// The page's current body (ADF JSON), which the restore replaces; `None`
    /// when Confluence returned none.
    pub(crate) current_body: Option<String>,
    /// Whether the page is a live doc, whose editor holds typed text that no
    /// check sees before it is saved (rust-works/jiraiya#680).
    pub(crate) live_doc: bool,
    /// The request body.
    pub(crate) request: ConfluenceVersionRestoreRequest,
}

impl VersionRestore {
    /// The request body as JSON, for a dry-run preview.
    pub fn request_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.request).unwrap_or_default()
    }
}

/// `POST /wiki/rest/api/content/{id}/version`, restoring an earlier version.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfluenceVersionRestoreRequest {
    #[serde(rename = "operationKey")]
    pub(crate) operation_key: &'static str,
    pub(crate) params: ConfluenceVersionRestoreParams,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfluenceVersionRestoreParams {
    pub(crate) version_number: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message: Option<String>,
    pub(crate) restore_title: bool,
}

/// The part of the version-restore response that is read: the version the
/// restore created.
#[derive(Deserialize)]
pub(crate) struct ConfluenceVersionRestoreResponse {
    pub(crate) number: u32,
}

// ── Content type ───────────────────────────────────────────────────

/// The kind of Confluence content that has a body jiraiya reads and writes.
///
/// Serialized as the frontmatter `content_type` value, which is the name CQL
/// gives the type (`type = blogpost`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfluenceContentType {
    /// A page.
    #[default]
    #[serde(rename = "page")]
    Page,
    /// A blog post.
    #[serde(rename = "blogpost")]
    BlogPost,
}

impl ConfluenceContentType {
    /// The type an ID names: a blog post's when `blog` (the `--blog` flag, or
    /// the MCP `blog` parameter) is set, a page's otherwise.
    pub fn from_blog_flag(blog: bool) -> Self {
        if blog {
            Self::BlogPost
        } else {
            Self::Page
        }
    }

    /// The other type: a blog post for a page, a page for a blog post.
    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Self::Page => Self::BlogPost,
            Self::BlogPost => Self::Page,
        }
    }

    /// The v2 collection that serves this type (`pages` or `blogposts`).
    pub fn collection(self) -> &'static str {
        match self {
            Self::Page => "pages",
            Self::BlogPost => "blogposts",
        }
    }

    /// The frontmatter and CQL name of this type.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::BlogPost => "blogpost",
        }
    }

    /// The name of this type in messages.
    pub fn noun(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::BlogPost => "blog post",
        }
    }

    /// The name of this type at the start of a sentence.
    pub fn capitalized(self) -> &'static str {
        match self {
            Self::Page => "Page",
            Self::BlogPost => "Blog post",
        }
    }

    /// How a draft of this type is named in messages: a page's is just a
    /// "draft", as it always has been.
    pub fn draft_noun(self) -> &'static str {
        match self {
            Self::Page => "draft",
            Self::BlogPost => "draft blog post",
        }
    }

    /// The error context of a response from this type's collection that
    /// cannot be parsed.
    pub(crate) fn parse_failure(self) -> &'static str {
        match self {
            Self::Page => "Failed to parse Confluence page response",
            Self::BlogPost => "Failed to parse Confluence blog post response",
        }
    }

    /// Whether this is a page, the type a document is taken to describe when
    /// it does not say.
    #[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes a reference
    pub fn is_page(&self) -> bool {
        *self == Self::Page
    }
}

impl std::fmt::Display for ConfluenceContentType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.noun())
    }
}

// ── Page status ────────────────────────────────────────────────────

/// The status Confluence reports for a superseded version of a page, such as
/// one read with `--version`. It describes that snapshot, not the page, so a
/// document carrying it asks for no particular status.
pub(crate) const HISTORICAL_STATUS: &str = "historical";

/// A status in which a page's content can be written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageStatus {
    /// Published.
    #[default]
    Current,
    /// Not yet published.
    Draft,
}

impl PageStatus {
    /// Parses a writable status, ignoring case. Any other status, such as
    /// `trashed` or `archived`, is `None`.
    pub fn parse(status: &str) -> Option<Self> {
        [Self::Current, Self::Draft]
            .into_iter()
            .find(|s| s.as_str().eq_ignore_ascii_case(status.trim()))
    }

    /// The status of page `page_id`, as reported by Confluence, if a write may
    /// be sent to it. A page that reports no status is current.
    pub fn of_page(page_id: &str, status: Option<&str>) -> Result<Self> {
        Self::of_content(ConfluenceContentType::Page, page_id, status)
    }

    /// [`Self::of_page`] for a page or blog post.
    pub fn of_content(
        content_type: ConfluenceContentType,
        id: &str,
        status: Option<&str>,
    ) -> Result<Self> {
        let Some(status) = status else {
            return Ok(Self::Current);
        };
        let writable = Self::parse(status).ok_or_else(|| AtlassianError::PageNotWritable {
            content_type,
            page_id: id.to_string(),
            status: status.to_string(),
        })?;
        Ok(writable)
    }

    /// The value the API uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Draft => "draft",
        }
    }

    /// The version number an update of a page at version `current` must carry.
    /// A draft has only version 1 until it is published.
    pub fn next_version(self, current: u32) -> u32 {
        match self {
            Self::Current => current.saturating_add(1),
            Self::Draft => 1,
        }
    }
}

/// What a new page is created as, besides its space, title, body, parent and
/// status. The default is an ordinary page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NewContentOptions {
    /// Only the user who creates it may view and edit it. This is made of page
    /// restrictions, which Confluence's Free plan does not have.
    pub private: bool,
    /// At the root level of the space, outside the tree of its home page.
    /// Such a page has no parent. Pages only.
    pub root_level: bool,
    /// A live doc, whose edits Confluence publishes by itself. Pages only,
    /// and published ones: Confluence publishes a live doc asked for as a
    /// draft.
    pub live_doc: bool,
}

impl NewContentOptions {
    /// Fails when `content_type` content under `parent_id`, in `status`,
    /// cannot be created with these options. Needs no request.
    pub fn check(
        self,
        content_type: ConfluenceContentType,
        parent_id: Option<&str>,
        status: PageStatus,
    ) -> Result<()> {
        if content_type == ConfluenceContentType::BlogPost && (self.root_level || self.live_doc) {
            anyhow::bail!(
                "A blog post is neither created at the root level of a space nor as a live doc: \
                 those are for pages"
            );
        }
        if self.root_level && parent_id.is_some() {
            anyhow::bail!(
                "A page at the root level of a space has no parent: leave out the parent, or do \
                 not create the page at the root level"
            );
        }
        // Confluence answers such a create with success and a published page.
        if self.live_doc && status == PageStatus::Draft {
            anyhow::bail!(
                "A live doc cannot be created as a draft: Confluence would publish it. Leave out \
                 `status: draft`, or do not create a live doc"
            );
        }
        Ok(())
    }

    /// The query string of the create, with its `?`; empty when it needs none.
    pub(crate) fn query(self) -> String {
        let parameters: Vec<&str> = [
            (self.private, "private=true"),
            (self.root_level, "root-level=true"),
        ]
        .into_iter()
        .filter_map(|(wanted, parameter)| wanted.then_some(parameter))
        .collect();
        if parameters.is_empty() {
            String::new()
        } else {
            format!("?{}", parameters.join("&"))
        }
    }

    /// The `subtype` of the create's body.
    pub(crate) fn subtype(self) -> Option<&'static str> {
        self.live_doc.then_some("live")
    }
}

/// The longest page title Confluence stores, in UTF-16 code units: it counts
/// the title as sent, so an emoji counts twice and a trailing space once.
pub const MAX_TITLE_LENGTH: usize = 255;

/// Fails when Confluence would refuse `title` for its length.
///
/// Confluence's own error for a long title does not mention the title, so
/// every create, write and copy checks it before sending anything.
pub fn check_page_title(title: &str) -> Result<()> {
    let length = title.encode_utf16().count();
    if length > MAX_TITLE_LENGTH {
        anyhow::bail!(
            "The title is too long: Confluence allows at most {MAX_TITLE_LENGTH} characters \
             (counted in UTF-16 code units, as Confluence counts them), and this one has {length}"
        );
    }
    Ok(())
}

/// The status, space and title of a page, folder or blog post, from the v2
/// read of its type (`GET /wiki/api/v2/{pages,folders,blogposts}/{id}`). The
/// collection that has it says what it is.
#[derive(Deserialize)]
pub(crate) struct ConfluenceV2ContentState {
    #[serde(default)]
    pub(crate) title: Option<String>,
    pub(crate) status: String,
    #[serde(rename = "spaceId")]
    pub(crate) space_id: String,
}

/// `GET /wiki/rest/api/content/{id}?expand=space&status=any`, read for the
/// parent of a new page: its type, status and space. A trashed item has no
/// space. On Cloud it is built from the v2 read where one answers
/// ([`ConfluenceV2ContentState`]).
#[derive(Deserialize)]
pub(crate) struct ConfluenceParentResponse {
    /// `page`, `blogpost`, `folder`, `comment`, `attachment` and so on.
    #[serde(rename = "type", default)]
    pub(crate) content_type: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) space: Option<ConfluenceParentSpace>,
}

/// The space of a [`ConfluenceParentResponse`]. The v1 API gives the ID as a
/// number.
#[derive(Deserialize)]
pub(crate) struct ConfluenceParentSpace {
    #[serde(default)]
    pub(crate) id: Option<serde_json::Value>,
    pub(crate) key: String,
}

impl ConfluenceParentSpace {
    /// The space ID as the v2 API writes it.
    pub(crate) fn id(&self) -> Option<String> {
        match self.id.as_ref()? {
            serde_json::Value::String(id) => Some(id.clone()),
            serde_json::Value::Number(id) => Some(id.to_string()),
            _ => None,
        }
    }
}

// ── Move types ─────────────────────────────────────────────────────

/// Position for [`ConfluenceApi::move_page`](crate::atlassian::confluence_api::ConfluenceApi::move_page).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovePosition {
    /// Place what moves as the last child of the target (target becomes the new parent).
    Append,
    /// Place what moves as a sibling immediately before the target.
    Before,
    /// Place what moves as a sibling immediately after the target.
    After,
}

impl MovePosition {
    /// Returns the URL-path segment used by the Confluence move endpoint.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// Whether [`ConfluenceApi::move_page`](crate::atlassian::confluence_api::ConfluenceApi::move_page)
/// may move a page or folder into another space.
///
/// It goes to the target's space with everything under it, and their
/// permissions, URLs and search scope change, so a target in another space has
/// to be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossSpaceMove {
    /// Fail before moving. The string, if any, tells the user how to move it
    /// regardless.
    Refuse(Option<&'static str>),
    /// Move into the target's space.
    Allow,
}

/// `GET /wiki/rest/api/content/{id}?expand=space&status=any`: what is read
/// about a page, folder or other content item whatever it is, as for the two a
/// move names. On Cloud it is built from the v2 reads where they answer
/// ([`ConfluenceV2ContentState`]).
#[derive(Deserialize)]
pub(crate) struct ConfluenceContentSpaceResponse {
    /// `page`, `folder`, `blogpost`, `whiteboard`, ...
    #[serde(rename = "type", default)]
    pub(crate) content_type: Option<String>,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    /// Trashed content has none.
    #[serde(default)]
    pub(crate) space: Option<ConfluenceContentSpace>,
    /// Why `space` is not known of content a v2 read found, when the read of
    /// the space failed and the v1 read was gone or refused.
    #[serde(skip)]
    pub(crate) space_unread: Option<SpaceUnread>,
}

/// Why the space of content a v2 read found is not known.
pub(crate) enum SpaceUnread {
    /// The scopes of an OAuth login refused the read of the space.
    Scope(String),
    /// The read of the space failed for another reason.
    Failed(String),
}

#[derive(Deserialize)]
pub(crate) struct ConfluenceContentSpace {
    pub(crate) key: String,
}

impl ConfluenceContentSpaceResponse {
    /// The key of the space the content is in.
    pub(crate) fn space_key(&self) -> Result<String> {
        match &self.space_unread {
            Some(SpaceUnread::Scope(why)) => {
                return Err(AtlassianError::OAuthScopeMismatch(why.clone()).into());
            }
            // Kept as text: `anyhow::Error` cannot be cloned, this borrows,
            // and its callers need only the message.
            Some(SpaceUnread::Failed(why)) => return Err(anyhow::anyhow!("{why}")),
            None => {}
        }
        self.space
            .as_ref()
            .map(|space| space.key.clone())
            .context("Confluence did not say which space it is in")
    }
}

/// Where a page or folder is after a move, as returned by
/// [`ConfluenceApi::move_page`](crate::atlassian::confluence_api::ConfluenceApi::move_page).
#[derive(Debug, Clone, Serialize)]
pub struct MovedPage {
    /// ID of what moved.
    pub id: String,
    /// Its title, when it could be read back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Key of the space it is in after the move, when it could be read back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// Key of the space it was in before the move, present only when the move
    /// took it into another space.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_space_key: Option<String>,
    /// ID of the new parent (a page, a folder, ...), if it now has one and it
    /// could be read back. At the top level of a space it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Ancestor IDs from root toward the immediate parent, when they could be
    /// read back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ancestors: Option<Vec<String>>,
    /// What could not be read back after the move, which itself succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// The page [`ConfluenceApi::copy_page`](crate::atlassian::confluence_api::ConfluenceApi::copy_page) created.
#[derive(Debug, Clone, Serialize)]
pub struct CopiedPage {
    /// The new page's ID.
    pub id: String,
    /// The title Confluence stored, which is not the requested one if that was
    /// taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Where a single-page copy goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyDestination {
    /// Under this parent page or folder (Confluence takes a folder ID as a
    /// `parent_page` destination).
    ParentPage(String),
    /// At the top level of the space with this key.
    Space(String),
}

impl CopyDestination {
    /// The `destination` object of the v1 copy request.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let (kind, value) = match self {
            Self::ParentPage(id) => ("parent_page", id),
            Self::Space(key) => ("space", key),
        };
        serde_json::json!({ "type": kind, "value": value })
    }
}

/// What a copy carries over from the source page or pages.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Deserialize,
    Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum CopyItem {
    /// The attachments.
    Attachments,
    /// The labels.
    Labels,
    /// The view and edit restrictions.
    Permissions,
    /// The content properties.
    Properties,
}

/// The items a copy carries over: [`CopyOptions::default`] is attachments,
/// labels and properties, but not permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CopyOptions {
    /// Carry the attachments.
    pub attachments: bool,
    /// Carry the labels.
    pub labels: bool,
    /// Carry the restrictions.
    pub permissions: bool,
    /// Carry the content properties.
    pub properties: bool,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self::from_items(&Self::DEFAULT_ITEMS)
    }
}

impl CopyOptions {
    /// What a copy carries when nothing is chosen.
    pub const DEFAULT_ITEMS: [CopyItem; 3] = [
        CopyItem::Attachments,
        CopyItem::Labels,
        CopyItem::Properties,
    ];

    /// Carries exactly `items`.
    #[must_use]
    pub fn from_items(items: &[CopyItem]) -> Self {
        Self {
            attachments: items.contains(&CopyItem::Attachments),
            labels: items.contains(&CopyItem::Labels),
            permissions: items.contains(&CopyItem::Permissions),
            properties: items.contains(&CopyItem::Properties),
        }
    }

    /// Adds the `copy*` fields both copy endpoints take to `body`.
    pub(crate) fn add_to(self, body: &mut serde_json::Map<String, serde_json::Value>) {
        for (key, value) in [
            ("copyAttachments", self.attachments),
            ("copyPermissions", self.permissions),
            ("copyProperties", self.properties),
            ("copyLabels", self.labels),
            ("copyCustomContents", false),
        ] {
            body.insert(key.to_string(), serde_json::Value::Bool(value));
        }
    }
}

/// How a page hierarchy copy renames the pages it copies.
///
/// Confluence needs unique titles within a space, so a copy into the source's
/// own space needs one of the two.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleOptions {
    /// Text put before every copied title.
    pub prefix: Option<String>,
    /// Text replaced in every copied title, and what replaces it.
    pub replace: Option<(String, String)>,
}

impl TitleOptions {
    /// The `titleOptions` object of the hierarchy-copy request, or `None` when
    /// neither option is set.
    #[must_use]
    pub fn to_json(&self) -> Option<serde_json::Value> {
        let mut options = serde_json::Map::new();
        if let Some(prefix) = &self.prefix {
            options.insert("prefix".to_string(), prefix.clone().into());
        }
        if let Some((search, replace)) = &self.replace {
            options.insert("search".to_string(), search.clone().into());
            options.insert("replace".to_string(), replace.clone().into());
        }
        (!options.is_empty()).then_some(serde_json::Value::Object(options))
    }
}

/// A Confluence long-running task, such as a page hierarchy copy, from
/// `GET /wiki/rest/api/longtask/{id}` (`/rest/api/longtask/{id}` on Server and
/// Data Center).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceLongTask {
    /// The task ID.
    pub id: String,
    /// What kind of task it is, as Confluence names its runner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Confluence's status key, such as `STATUS_COPIED_PAGES`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Whether the task has stopped. `None` on Server and Data Center, which
    /// do not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished: Option<bool>,
    /// Whether it succeeded (meaningful once finished).
    pub successful: bool,
    /// How far it has got, 0 to 100.
    pub percentage_complete: u32,
    /// How long it has run, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// For a page hierarchy copy, the ID of the new root page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_id: Option<String>,
    /// For a page hierarchy copy, how many pages it copies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages_to_copy: Option<u64>,
    /// The task's messages.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
    /// The errors it reported.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl ConfluenceLongTask {
    /// Why a finished task did not succeed, or `None` when it has not finished
    /// (or does not say) or succeeded.
    #[must_use]
    pub fn failure(&self) -> Option<String> {
        if self.finished != Some(true) || self.successful {
            return None;
        }
        let mut message = format!("Confluence task {} failed", self.id);
        if let Some(status) = &self.status {
            message.push_str(&format!(" (status {status})"));
        }
        let reasons = if self.errors.is_empty() {
            &self.messages
        } else {
            &self.errors
        };
        if !reasons.is_empty() {
            message.push_str(": ");
            message.push_str(&reasons.join("; "));
        }
        Some(message)
    }
}

/// `GET /wiki/rest/api/longtask/{id}` as sent.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfluenceLongTaskRaw {
    id: String,
    #[serde(default)]
    name: Option<ConfluenceLongTaskName>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    finished: bool,
    #[serde(default)]
    successful: bool,
    #[serde(default)]
    percentage_complete: serde_json::Value,
    #[serde(default)]
    elapsed_time: serde_json::Value,
    #[serde(default)]
    messages: Vec<serde_json::Value>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
    #[serde(default)]
    additional_details: Option<ConfluenceLongTaskDetails>,
}

/// A long-running task's `name`.
#[derive(Debug, Deserialize)]
struct ConfluenceLongTaskName {
    #[serde(default)]
    key: Option<String>,
}

/// A long-running task's `additionalDetails`, as a page hierarchy copy fills
/// them (not in the published schema).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfluenceLongTaskDetails {
    #[serde(default)]
    destination_id: serde_json::Value,
    #[serde(default)]
    total_page_need_to_copy: serde_json::Value,
}

/// An ID sent as a string or a number, or `None` for anything else.
fn long_task_id(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(id) => Some(id.clone()),
        serde_json::Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

/// A count sent as a number or a numeric string, or `None` (negative or
/// otherwise unreadable).
fn long_task_count(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// The text of a long-running task's message or error: its `translation`
/// (directly or under `message`), or the value as JSON.
fn long_task_text(value: &serde_json::Value) -> String {
    let translation = value
        .get("translation")
        .or_else(|| value.pointer("/message/translation"))
        .and_then(serde_json::Value::as_str);
    match (translation, value) {
        (Some(text), _) => text.to_string(),
        (None, serde_json::Value::String(text)) => text.clone(),
        (None, other) => other.to_string(),
    }
}

impl From<ConfluenceLongTaskRaw> for ConfluenceLongTask {
    fn from(raw: ConfluenceLongTaskRaw) -> Self {
        let details = raw.additional_details;
        Self {
            id: raw.id,
            name: raw.name.and_then(|name| name.key),
            status: raw.status,
            finished: Some(raw.finished),
            successful: raw.successful,
            percentage_complete: long_task_count(&raw.percentage_complete)
                .map_or(0, |percent| u32::try_from(percent.min(100)).unwrap_or(100)),
            elapsed_ms: long_task_count(&raw.elapsed_time),
            destination_id: details
                .as_ref()
                .and_then(|d| long_task_id(&d.destination_id)),
            pages_to_copy: details.and_then(|d| long_task_count(&d.total_page_need_to_copy)),
            messages: raw.messages.iter().map(long_task_text).collect(),
            errors: raw.errors.iter().map(long_task_text).collect(),
        }
    }
}

/// `GET /rest/api/longtask/{id}` on Server and Data Center, as their REST
/// reference describes it. It has no `finished` field, and its `id` is not
/// read: the reference does not settle whether it is a string or an object.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerDcLongTaskRaw {
    #[serde(default)]
    name: Option<ConfluenceLongTaskName>,
    percentage_complete: u32,
    successful: bool,
    #[serde(default)]
    elapsed_time: Option<u64>,
    #[serde(default)]
    messages: Vec<serde_json::Value>,
}

impl ServerDcLongTaskRaw {
    /// The task, under the `id` that was asked for.
    pub(crate) fn into_task(self, id: &str) -> ConfluenceLongTask {
        ConfluenceLongTask {
            id: id.to_string(),
            name: self.name.and_then(|name| name.key),
            status: None,
            finished: None,
            successful: self.successful,
            percentage_complete: self.percentage_complete.min(100),
            elapsed_ms: self.elapsed_time,
            destination_id: None,
            pages_to_copy: None,
            messages: self.messages.iter().map(long_task_text).collect(),
            errors: Vec::new(),
        }
    }
}

/// The task a page hierarchy copy started, from
/// `POST /wiki/rest/api/content/{id}/pagehierarchy/copy`.
#[derive(Debug, Deserialize)]
pub(crate) struct ConfluenceLongTaskRef {
    pub id: String,
}

/// Deserializes an optional ID that Confluence may encode as a string or an
/// integer.
fn opt_string_or_int<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Int(u64),
    }
    Ok(
        Option::<Value>::deserialize(deserializer)?.map(|v| match v {
            Value::Text(s) => s,
            Value::Int(n) => n.to_string(),
        }),
    )
}

/// The status of a page and where it sits, from
/// `GET /wiki/api/v2/pages/{id}`.
#[derive(Deserialize)]
pub(crate) struct ConfluencePageStatus {
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<ConfluenceVersion>,
    #[serde(rename = "spaceId", default, deserialize_with = "opt_string_or_int")]
    pub(crate) space_id: Option<String>,
    #[serde(rename = "parentId", default)]
    pub(crate) parent_id: Option<String>,
    #[serde(rename = "parentType", default)]
    pub(crate) parent_type: Option<String>,
    /// `live` for a live doc; absent for any other page or blog post.
    #[serde(default)]
    pub(crate) subtype: Option<String>,
}

impl ConfluencePageStatus {
    /// Whether this is a live doc.
    pub(crate) fn is_live_doc(&self) -> bool {
        is_live_subtype(self.subtype.as_deref())
    }

    /// The page or folder the content sits under, if it has a parent. A blog
    /// post has none, and neither does a trashed page.
    pub(crate) fn parent(self) -> Option<ContentParent> {
        Some(ContentParent {
            id: self.parent_id?,
            content_type: self.parent_type,
        })
    }
}

/// The page or folder a page sits under. It displays as `page 123`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentParent {
    /// Content ID.
    pub id: String,
    /// `page`, `folder`, ..., when Confluence says.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

impl std::fmt::Display for ContentParent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.content_type {
            Some(kind) => write!(f, "{kind} {}", self.id),
            None => f.write_str(&self.id),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn watch_target_from_parts_trims_and_ignores_blank_values() {
        assert_eq!(
            WatchTarget::from_parts(Some(""), Some(" ENG "), Some("  ")).unwrap(),
            WatchTarget::Space("ENG")
        );
        assert_eq!(
            WatchTarget::from_parts(Some("12345"), None, Some("")).unwrap(),
            WatchTarget::Content("12345")
        );
        assert_eq!(
            WatchTarget::from_parts(None, None, Some("release-notes")).unwrap(),
            WatchTarget::Label("release-notes")
        );
        for (content, space, label) in [
            (None, None, None),
            (Some(" "), Some(""), None),
            (Some("12345"), None, Some("release-notes")),
        ] {
            let err = WatchTarget::from_parts(content, space, label).unwrap_err();
            assert!(err.to_string().contains("exactly one"), "{err}");
        }
    }

    #[test]
    fn watch_target_listed_takes_a_page_or_a_space() {
        assert_eq!(
            WatchTarget::listed(Some("12345"), Some(" ")).unwrap(),
            WatchTarget::Content("12345")
        );
        assert_eq!(
            WatchTarget::listed(None, Some("ENG")).unwrap(),
            WatchTarget::Space("ENG")
        );
        for (content, space) in [(None, None), (Some("12345"), Some("ENG"))] {
            assert_eq!(
                WatchTarget::listed(content, space).unwrap_err().to_string(),
                "Give exactly one of a page ID or a space key"
            );
        }
    }

    #[test]
    fn watch_target_names_what_it_is() {
        assert_eq!(WatchTarget::Content("12345").to_string(), "page 12345");
        assert_eq!(WatchTarget::Space("ENG").to_string(), "space ENG");
        assert_eq!(
            WatchTarget::Label("release-notes").to_string(),
            "label release-notes"
        );
    }

    #[test]
    fn a_title_is_measured_in_utf16_code_units() {
        // As Confluence counts: 255 units pass, 256 fail, whatever the bytes.
        for title in ["x".repeat(255), "é".repeat(255), "😀".repeat(127) + "x"] {
            check_page_title(&title).unwrap();
        }
        for (title, length) in [
            ("x".repeat(256), 256),
            ("😀".repeat(128), 256),
            ("x".repeat(255) + " ", 256),
        ] {
            let error = check_page_title(&title).unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "The title is too long: Confluence allows at most 255 characters (counted in \
                     UTF-16 code units, as Confluence counts them), and this one has {length}"
                )
            );
        }
    }

    #[test]
    fn a_parent_space_id_reads_as_a_string() {
        let space = |id: serde_json::Value| -> ConfluenceParentSpace {
            serde_json::from_value(serde_json::json!({"id": id, "key": "ENG"})).unwrap()
        };
        assert_eq!(
            space(serde_json::json!(98765)).id().as_deref(),
            Some("98765")
        );
        assert_eq!(
            space(serde_json::json!("98765")).id().as_deref(),
            Some("98765")
        );
        assert_eq!(space(serde_json::json!(null)).id(), None);
        assert_eq!(space(serde_json::json!(true)).id(), None);
    }

    #[test]
    fn new_content_options_name_the_query_and_the_subtype() {
        let ordinary = NewContentOptions::default();
        assert_eq!((ordinary.query().as_str(), ordinary.subtype()), ("", None));
        let private = NewContentOptions {
            private: true,
            ..ordinary
        };
        assert_eq!(private.query(), "?private=true");
        let all = NewContentOptions {
            private: true,
            root_level: true,
            live_doc: true,
        };
        assert_eq!(all.query(), "?private=true&root-level=true");
        assert_eq!(all.subtype(), Some("live"));
    }

    #[test]
    fn new_content_options_refuse_what_cannot_be_created() {
        let ordinary = NewContentOptions::default();
        let root = NewContentOptions {
            root_level: true,
            ..ordinary
        };
        let live = NewContentOptions {
            live_doc: true,
            ..ordinary
        };
        let private = NewContentOptions {
            private: true,
            ..ordinary
        };
        root.check(ConfluenceContentType::Page, None, PageStatus::Draft)
            .unwrap();
        live.check(ConfluenceContentType::Page, Some("1"), PageStatus::Current)
            .unwrap();
        let error = live
            .check(ConfluenceContentType::Page, None, PageStatus::Draft)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be created as a draft"), "{error}");
        private
            .check(ConfluenceContentType::BlogPost, None, PageStatus::Current)
            .unwrap();
        let error = root
            .check(ConfluenceContentType::Page, Some("1"), PageStatus::Current)
            .unwrap_err()
            .to_string();
        assert!(error.contains("has no parent"), "{error}");
        for options in [root, live] {
            let error = options
                .check(ConfluenceContentType::BlogPost, None, PageStatus::Current)
                .unwrap_err()
                .to_string();
            assert!(error.contains("those are for pages"), "{error}");
        }
    }
}
