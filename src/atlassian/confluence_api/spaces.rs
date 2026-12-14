//! Creating, updating and deleting Confluence Cloud spaces.
//!
//! Confluence Cloud splits space lifecycle mutations across REST API v2 and v1:
//! - [`ConfluenceApi::create_space`] calls `POST /wiki/api/v2/spaces` (`201 Created`).
//! - [`ConfluenceApi::send_space_update`] calls `PUT /wiki/rest/api/space/{spaceKey}`
//!   (`200 OK`), after [`ConfluenceApi::plan_space_update`] reads the space and
//!   merges unspecified fields so the full-replacement `PUT` preserves them.
//! - [`ConfluenceApi::send_space_delete`] calls `DELETE /wiki/rest/api/space/{spaceKey}`
//!   (`202 Accepted`), which starts a Confluence long-running task polled with
//!   [`ConfluenceApi::wait_for_long_task`].
//!
//! Confluence Server and Data Center are not supported for these operations yet
//! and are refused under a personal access token before any request is sent.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};

use super::{is_not_found, resolve_attachment_download_url, ConfluenceApi, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ConfluenceLongTask, ConfluenceSpace, ConfluenceV2ContentState, SavedSpace,
};
use crate::atlassian::delete_target::{missing_target_of, UNREAD_AFTER_ANSWER};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

/// Path of the v2 endpoint that creates a Confluence space.
pub const CREATE_SPACE_PATH: &str = "/wiki/api/v2/spaces";

/// Maximum length of a Confluence space key, in ASCII characters.
pub const MAX_SPACE_KEY_LENGTH: usize = 255;

/// Maximum length of a Confluence space display name, in UTF-16 code units.
pub const MAX_SPACE_NAME_LENGTH: usize = 200;

/// Warning shown before permanently deleting a Confluence space.
pub const SPACE_DELETE_CONSEQUENCES: &str =
    "Confluence deletes the space permanently, without sending it to the trash: every page, blog \
     post, folder, comment and attachment in it is lost and cannot be restored.";

/// A Confluence space checked by [`ConfluenceApi::check_new_space`] and ready
/// to create with [`ConfluenceApi::create_space`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSpace {
    /// Space key (ASCII letters and digits, 1..=255 characters).
    pub key: String,
    /// Space display name (non-blank, at most 200 UTF-16 code units).
    pub name: String,
    /// Plain-text description, when non-empty.
    pub description: Option<String>,
    /// Whether only the creator may view and administer the new space.
    pub private: bool,
}

impl NewSpace {
    /// Endpoint path that creates the space.
    pub const PATH: &'static str = CREATE_SPACE_PATH;

    /// Validates a new space's key and display name before any credentials are
    /// read or HTTP requests are sent.
    pub fn validate_input(key: &str, name: &str) -> Result<(String, String)> {
        let key = check_space_key(key)?;
        let name = check_space_name(name, "Nothing was created")?;
        Ok((key, name))
    }

    /// Builds the `POST /wiki/api/v2/spaces` JSON request body.
    #[must_use]
    pub fn body(&self) -> Value {
        let mut body = Map::new();
        body.insert("key".to_string(), json!(self.key));
        body.insert("name".to_string(), json!(self.name));
        if let Some(description) = &self.description {
            body.insert(
                "description".to_string(),
                json!({
                    "value": description,
                    "representation": "plain",
                }),
            );
        }
        if self.private {
            body.insert("createPrivateSpace".to_string(), Value::Bool(true));
        }
        Value::Object(body)
    }
}

/// Requested changes to an existing Confluence space.
///
/// Any field left `None` keeps the space's current value; setting `description`
/// to `Some("")` clears the space's plain-text description.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceUpdateInput {
    /// Updated display name.
    pub name: Option<String>,
    /// Updated plain-text description (`""` clears it).
    pub description: Option<String>,
    /// Updated homepage page ID.
    pub homepage_id: Option<String>,
}

impl SpaceUpdateInput {
    /// Whether no field was given to update.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.description.is_none() && self.homepage_id.is_none()
    }

    /// Validates the requested edits before any credentials are read or HTTP
    /// requests are sent.
    pub fn validate(&self) -> Result<()> {
        if self.is_empty() {
            anyhow::bail!(
                "Give at least one field to update: a name, description or homepage. Nothing was \
                 updated."
            );
        }
        if let Some(name) = &self.name {
            check_space_name(name, "Nothing was updated")?;
        }
        if let Some(homepage_id) = &self.homepage_id {
            let trimmed = homepage_id.trim();
            if trimmed.is_empty() {
                anyhow::bail!(
                    "Invalid homepage page ID {homepage_id:?}: it must not be empty. Nothing was \
                     updated."
                );
            }
            path_segment("homepage page ID", trimmed).context("Nothing was updated")?;
        }
        Ok(())
    }
}

/// A space update planned by [`ConfluenceApi::plan_space_update`] and ready to
/// send with [`ConfluenceApi::send_space_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceUpdatePlan {
    /// The space as read before the update.
    pub current: SavedSpace,
    /// The space with the requested updates merged in.
    pub merged: SavedSpace,
    /// Whether the merged fields equal `current` and `allow_unchanged` was not
    /// set, so no `PUT` should be sent.
    pub unchanged: bool,
}

impl SpaceUpdatePlan {
    /// Path of the v1 endpoint that updates the space.
    pub fn path(&self) -> Result<String> {
        Ok(format!(
            "/wiki/rest/api/space/{}",
            path_segment("space key", &self.current.space.key)?
        ))
    }

    /// Builds the `PUT /wiki/rest/api/space/{spaceKey}` JSON request body.
    #[must_use]
    pub fn body(&self) -> Value {
        let mut body = Map::new();
        body.insert("name".to_string(), json!(self.merged.space.name));
        body.insert(
            "description".to_string(),
            json!({
                "plain": {
                    "value": self.merged.description.as_deref().unwrap_or(""),
                    "representation": "plain",
                }
            }),
        );
        if let Some(homepage_id) = &self.merged.space.homepage_id {
            body.insert("homepage".to_string(), json!({ "id": homepage_id }));
        }
        Value::Object(body)
    }

    /// Message reported when the space already holds the requested values.
    #[must_use]
    pub fn unchanged_message(&self) -> String {
        format!(
            "Space {} ({}) already has the requested settings; nothing was updated.",
            self.current.space.key, self.current.space.name
        )
    }

    /// Dry-run message reported when the space already holds the requested
    /// values.
    #[must_use]
    pub fn dry_run_unchanged_message(&self) -> String {
        format!(
            "Space {} ({}) already has the requested settings; nothing would be updated.",
            self.current.space.key, self.current.space.name
        )
    }
}

/// A space delete planned by [`ConfluenceApi::plan_space_delete`] and ready to
/// send with [`ConfluenceApi::send_space_delete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceDeletePlan {
    /// The space as read before the delete.
    pub space: SavedSpace,
}

impl SpaceDeletePlan {
    /// Path of the v1 endpoint that deletes the space.
    pub fn path(&self) -> Result<String> {
        Ok(format!(
            "/wiki/rest/api/space/{}",
            path_segment("space key", &self.space.space.key)?
        ))
    }

    /// Short description naming the space (`space KEY (Name)`).
    #[must_use]
    pub fn named(&self) -> String {
        format!("space {} ({})", self.space.space.key, self.space.space.name)
    }

    /// Verifies that the space read again after an interactive confirmation
    /// prompt still matches what the user was asked about.
    pub fn recheck(&self, now: Result<Self>) -> Result<()> {
        let now = now.context(UNREAD_AFTER_ANSWER)?;
        let before = &self.space;
        let after = &now.space;
        let mut changed = Vec::new();
        if after.space.id != before.space.id {
            changed.push(format!("its ID (now {})", after.space.id));
        }
        if after.space.name != before.space.name {
            changed.push(format!("its name (now {:?})", after.space.name));
        }
        if after.space.type_ != before.space.type_ {
            changed.push(format!("its type (now {})", after.space.type_));
        }
        if after.space.status != before.space.status {
            changed.push(format!("its status (now {})", after.space.status));
        }
        if after.description != before.description {
            changed.push("its description".to_string());
        }
        if after.space.homepage_id != before.space.homepage_id {
            changed.push("its homepage".to_string());
        }
        let Some((last, rest)) = changed.split_last() else {
            return Ok(());
        };
        let list = if rest.is_empty() {
            last.clone()
        } else {
            format!("{} and {last}", rest.join(", "))
        };
        anyhow::bail!(
            "Space {} was not deleted: {list} changed while you were asked, and deleting a space \
             cannot be undone. Nothing was deleted: look at the space, then run the command again",
            before.space.key
        )
    }
}

/// Validates a new Confluence space key: 1..=255 ASCII letters and digits.
fn check_space_key(key: &str) -> Result<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Invalid space key {key:?}: it must not be empty. Nothing was created.");
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        anyhow::bail!(
            "Invalid space key {key:?}: Confluence space keys allow only ASCII letters and \
             digits (A-Z, a-z, 0-9). Nothing was created."
        );
    }
    if trimmed.len() > MAX_SPACE_KEY_LENGTH {
        anyhow::bail!(
            "Invalid space key {trimmed:?}: Confluence allows at most {MAX_SPACE_KEY_LENGTH} \
             characters in a space key, and this one has {}. Nothing was created.",
            trimmed.len()
        );
    }
    Ok(trimmed.to_string())
}

/// Validates a Confluence space display name: non-blank and at most 200 UTF-16
/// code units.
fn check_space_name(name: &str, nothing_done: &str) -> Result<String> {
    if name.trim().is_empty() {
        anyhow::bail!("Invalid space name {name:?}: it must not be blank. {nothing_done}.");
    }
    let length = name.encode_utf16().count();
    if length > MAX_SPACE_NAME_LENGTH {
        anyhow::bail!(
            "The space name is too long: Confluence allows at most {MAX_SPACE_NAME_LENGTH} \
             characters (counted in UTF-16 code units), and this one has {length}. \
             {nothing_done}."
        );
    }
    Ok(name.to_string())
}

/// Deserializes an ID sent as either a string or an integer.
fn id_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Text(String),
        Number(i64),
    }
    Ok(match Id::deserialize(deserializer)? {
        Id::Text(text) => text,
        Id::Number(number) => number.to_string(),
    })
}

/// Deserializes an optional ID sent as a string, an integer, or `null`.
fn opt_id_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptId {
        Text(String),
        Number(i64),
        Null,
    }
    Ok(match Option::<OptId>::deserialize(deserializer)? {
        Some(OptId::Text(text)) if !text.is_empty() => Some(text),
        Some(OptId::Number(number)) => Some(number.to_string()),
        _ => None,
    })
}

/// `_links` object on a space response.
#[derive(Deserialize)]
struct SpaceWebLinks {
    #[serde(default)]
    webui: Option<String>,
}

/// Plain-text value inside a space `description`.
#[derive(Deserialize)]
struct PlainValue {
    #[serde(default)]
    value: String,
}

/// Space `description` in either v2/v1 nested (`{"plain": {"value": ...}}`) or
/// flat (`{"value": ...}`) form.
#[derive(Deserialize)]
struct SpaceDescriptionWire {
    #[serde(default)]
    plain: Option<PlainValue>,
    #[serde(default)]
    value: Option<String>,
}

impl SpaceDescriptionWire {
    /// Whether the response included a concrete plain-text description value
    /// (rather than only an unexpanded `_expandable` stub).
    fn has_value(&self) -> bool {
        self.plain.is_some() || self.value.is_some()
    }

    /// Non-empty plain-text description, when present.
    fn into_plain(self) -> Option<String> {
        self.plain
            .map(|plain| plain.value)
            .or(self.value)
            .filter(|text| !text.is_empty())
    }
}

/// v2 space response (`POST /wiki/api/v2/spaces` and
/// `GET /wiki/api/v2/spaces/{id}?description-format=plain`).
#[derive(Deserialize)]
struct V2SpaceSummary {
    #[serde(deserialize_with = "id_string")]
    id: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    type_: String,
    #[serde(default)]
    status: String,
    #[serde(rename = "homepageId", default, deserialize_with = "opt_id_string")]
    homepage_id: Option<String>,
    #[serde(default)]
    description: Option<SpaceDescriptionWire>,
    #[serde(rename = "_links", default)]
    links: Option<SpaceWebLinks>,
}

impl V2SpaceSummary {
    fn into_saved(self, instance_url: &str) -> SavedSpace {
        let url = self
            .links
            .and_then(|links| links.webui)
            .filter(|webui| !webui.is_empty())
            .map(|webui| resolve_attachment_download_url(instance_url, &webui));
        SavedSpace {
            space: ConfluenceSpace {
                id: self.id,
                key: self.key,
                name: self.name,
                type_: self.type_,
                status: self.status,
                homepage_id: self.homepage_id,
            },
            description: self.description.and_then(SpaceDescriptionWire::into_plain),
            url,
        }
    }
}

/// Homepage reference in a v1 space response.
#[derive(Deserialize)]
struct V1HomepageRef {
    #[serde(deserialize_with = "id_string")]
    id: String,
}

/// `_expandable` links in a v1 space response, used when `homepage` is not
/// expanded inline.
#[derive(Deserialize)]
struct V1SpaceExpandable {
    #[serde(default)]
    homepage: Option<String>,
}

impl V1SpaceExpandable {
    /// Extracts the page ID from an `_expandable.homepage` path such as
    /// `"/rest/api/content/12345"`.
    fn homepage_id(&self) -> Option<String> {
        let path = self.homepage.as_deref()?;
        let id = path.rsplit('/').next()?.split('?').next()?.trim();
        (!id.is_empty() && id != "content").then(|| id.to_string())
    }
}

/// v1 `Space` response returned by `PUT /wiki/rest/api/space/{spaceKey}`.
#[derive(Deserialize)]
struct V1UpdatedSpace {
    #[serde(default, deserialize_with = "opt_id_string")]
    id: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "type", default)]
    type_: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    homepage: Option<V1HomepageRef>,
    #[serde(default)]
    description: Option<SpaceDescriptionWire>,
    #[serde(rename = "_expandable", default)]
    expandable: Option<V1SpaceExpandable>,
    #[serde(rename = "_links", default)]
    links: Option<SpaceWebLinks>,
}

impl V1UpdatedSpace {
    fn into_saved(self, instance_url: &str, plan: &SpaceUpdatePlan) -> SavedSpace {
        let homepage_id = self
            .homepage
            .map(|h| h.id)
            .or_else(|| self.expandable.and_then(|e| e.homepage_id()))
            .or_else(|| plan.merged.space.homepage_id.clone());
        let description = match self.description {
            Some(desc) if desc.has_value() => desc.into_plain(),
            _ => plan.merged.description.clone(),
        };
        let url = self
            .links
            .and_then(|links| links.webui)
            .filter(|webui| !webui.is_empty())
            .map(|webui| resolve_attachment_download_url(instance_url, &webui))
            .or_else(|| plan.current.url.clone());
        SavedSpace {
            space: ConfluenceSpace {
                id: self.id.unwrap_or_else(|| plan.current.space.id.clone()),
                key: self
                    .key
                    .filter(|k| !k.is_empty())
                    .unwrap_or_else(|| plan.current.space.key.clone()),
                name: self
                    .name
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| plan.merged.space.name.clone()),
                type_: self
                    .type_
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| plan.current.space.type_.clone()),
                status: self
                    .status
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| plan.current.space.status.clone()),
                homepage_id,
            },
            description,
            url,
        }
    }
}

/// `links` / `_links` on the `202 Accepted` response of
/// `DELETE /wiki/rest/api/space/{spaceKey}`.
#[derive(Deserialize)]
struct DeleteTaskLinks {
    #[serde(default)]
    status: Option<String>,
}

/// `LongTask` pointer returned by `DELETE /wiki/rest/api/space/{spaceKey}`.
#[derive(Deserialize)]
struct SpaceDeleteTaskResponse {
    #[serde(default, deserialize_with = "opt_id_string")]
    id: Option<String>,
    #[serde(default, alias = "_links")]
    links: Option<DeleteTaskLinks>,
}

impl SpaceDeleteTaskResponse {
    /// Task ID reported directly in `id`, or parsed from `links.status`
    /// (`/wiki/rest/api/longtask/{id}` or `/rest/api/longtask/{id}`).
    fn task_id(self) -> Option<String> {
        if let Some(id) = self
            .id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
        {
            return Some(id);
        }
        let status = self.links?.status?;
        let (_, tail) = status.rsplit_once("/longtask/")?;
        let id = tail.split(['?', '/']).next()?.trim();
        (!id.is_empty()).then(|| id.to_string())
    }
}

/// `Create` description for `POST /wiki/api/v2/spaces`.
fn new_space_create(space: &NewSpace) -> Create {
    Create::new(
        format!(
            "The space {:?} (key {}) may have been created",
            space.name, space.key
        ),
        format!(
            "with `confluence space get {}` (MCP: `confluence_space_get` with `space: {}`)",
            space.key, space.key
        ),
    )
}

/// `Create` description for `DELETE /wiki/rest/api/space/{spaceKey}`.
fn space_delete_create(plan: &SpaceDeletePlan) -> Create {
    let key = &plan.space.space.key;
    Create::new(
        format!(
            "Deleting space {key} ({:?}) may have been started",
            plan.space.space.name
        ),
        format!(
            "whether it is still there with `confluence space get {key}` (MCP: \
             `confluence_space_get` with `space: {key}`); Confluence deletes spaces in the \
             background"
        ),
    )
}

impl ConfluenceApi {
    /// Validates a new space's key and name, checks that no visible space
    /// already holds the key, and returns the [`NewSpace`] request.
    ///
    /// Dry runs call this to validate input and check for duplicate keys
    /// without creating the space.
    pub async fn check_new_space(
        &self,
        key: &str,
        name: &str,
        description: Option<&str>,
        private: bool,
    ) -> Result<NewSpace> {
        self.require_cloud("Creating a Confluence space", Gap::V1Form)?;
        let (key, name) = NewSpace::validate_input(key, name)?;
        let existing = self
            .list_spaces(&[&key], None, None, None, 1)
            .await
            .context("Failed to check whether the Confluence space key is already in use")?;
        if let Some(found) = existing
            .results
            .into_iter()
            .find(|space| space.key.eq_ignore_ascii_case(&key))
        {
            anyhow::bail!(
                "Space key {key:?} is already in use by space {} ({:?}, ID {}). Choose another \
                 key. Nothing was created.",
                found.key,
                found.name,
                found.id
            );
        }
        Ok(NewSpace {
            key,
            name,
            description: description.filter(|d| !d.is_empty()).map(str::to_string),
            private,
        })
    }

    /// Creates a Confluence space checked by [`Self::check_new_space`].
    ///
    /// Calls `POST /wiki/api/v2/spaces` (`201 Created`).
    pub async fn create_space(&self, space: &NewSpace) -> Result<SavedSpace> {
        self.require_cloud("Creating a Confluence space", Gap::V1Form)?;
        let url = format!("{}{}", self.client.instance_url(), NewSpace::PATH);
        let create = new_space_create(space);
        let response = self
            .client
            .post_json(&url, &space.body())
            .await
            .map_err(|error| {
                create.send_failed(error.context("Failed to send Confluence space create request"))
            })?;
        let status = response.status().as_u16();
        let created: V2SpaceSummary = AtlassianClient::parse_created(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| {
                    format!(
                        "Failed to create Confluence space {:?} (key {})",
                        space.name, space.key
                    )
                })
                .map_err(|error| create.answered(status, error))?,
            "Failed to parse Confluence space create response",
            &create,
        )
        .await?;
        let mut saved = created.into_saved(self.client.instance_url());
        if saved.space.key.is_empty() {
            saved.space.key.clone_from(&space.key);
        }
        if saved.space.name.is_empty() {
            saved.space.name.clone_from(&space.name);
        }
        Ok(saved)
    }

    /// Reads a space by key or numeric ID for an update or delete, returning
    /// its summary fields, plain-text description and web link.
    async fn read_space_summary(&self, space: &str, done: &str) -> Result<SavedSpace> {
        let space = space.trim();
        if space.is_empty() {
            anyhow::bail!("Space key must not be empty. Nothing was {done}.");
        }
        let missing = || {
            missing_target_of(
                AtlassianError::ApiRequestFailed {
                    status: 404,
                    body: String::new(),
                }
                .into(),
                &format!("space {space}"),
                done,
            )
        };
        let numeric = space.bytes().all(|b| b.is_ascii_digit());
        if numeric {
            if let Some(found) = self.fetch_space_summary_by_id(space).await? {
                return Ok(found);
            }
        }
        let listed = self
            .list_spaces(&[space], None, None, None, 1)
            .await
            .with_context(|| format!("Failed to look up Confluence space {space}"))?;
        let Some(entry) = listed.results.into_iter().next() else {
            return Err(missing());
        };
        self.fetch_space_summary_by_id(&entry.id)
            .await?
            .ok_or_else(missing)
    }

    /// Fetches one space by v2 ID (`GET /wiki/api/v2/spaces/{id}?description-format=plain`),
    /// returning `None` on HTTP 404.
    async fn fetch_space_summary_by_id(&self, id: &str) -> Result<Option<SavedSpace>> {
        let url = format!(
            "{}/wiki/api/v2/spaces/{}?description-format=plain",
            self.client.instance_url(),
            path_segment("space ID", id)?
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence space")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let summary: V2SpaceSummary = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| format!("Failed to read Confluence space {id}"))?,
            "Failed to parse Confluence space response",
        )
        .await?;
        Ok(Some(summary.into_saved(self.client.instance_url())))
    }

    /// Validates that `homepage_id` is a published (`current`) page belonging
    /// to `space`.
    async fn check_space_homepage(&self, space: &ConfluenceSpace, homepage_id: &str) -> Result<()> {
        let url = self.page_url(homepage_id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch homepage page {homepage_id}"))?;
        let page: ConfluenceV2ContentState = match AtlassianClient::ensure_success(response).await {
            Err(error) if is_not_found(&error) => {
                return Err(error.context(format!(
                    "Page {homepage_id} does not exist, is not a page, or cannot be viewed, so \
                     space {} was not updated",
                    space.key
                )));
            }
            other => {
                AtlassianClient::parse_json(
                    other?,
                    "Failed to parse Confluence homepage page response",
                )
                .await?
            }
        };
        if page.status != "current" {
            anyhow::bail!(
                "Page {homepage_id} is {}: a space's homepage must be a current (published) \
                 page. Space {} was not updated.",
                page.status,
                space.key
            );
        }
        if page.space_id != space.id {
            anyhow::bail!(
                "Page {homepage_id} belongs to another space (space ID {}), not space {} (ID \
                 {}): a space's homepage must be a page in that space. Space {} was not updated.",
                page.space_id,
                space.key,
                space.id,
                space.key
            );
        }
        Ok(())
    }

    /// Reads `space` (a key or numeric ID), validates `input` (including any
    /// new `homepage_id`), and merges the updates over the current fields so
    /// the replacement `PUT` preserves unspecified fields.
    pub async fn plan_space_update(
        &self,
        space: &str,
        input: &SpaceUpdateInput,
        allow_unchanged: bool,
    ) -> Result<SpaceUpdatePlan> {
        self.require_cloud("Updating a Confluence space", Gap::ResponseShape)?;
        input.validate()?;
        let current = self.read_space_summary(space, "updated").await?;
        path_segment("space key", &current.space.key)?;
        let homepage_id = match &input.homepage_id {
            Some(raw) => {
                let id = raw.trim().to_string();
                self.check_space_homepage(&current.space, &id).await?;
                Some(id)
            }
            None => current.space.homepage_id.clone(),
        };
        let name = input
            .name
            .clone()
            .unwrap_or_else(|| current.space.name.clone());
        let description = match &input.description {
            Some(desc) if desc.is_empty() => None,
            Some(desc) => Some(desc.clone()),
            None => current.description.clone(),
        };
        let merged = SavedSpace {
            space: ConfluenceSpace {
                id: current.space.id.clone(),
                key: current.space.key.clone(),
                name,
                type_: current.space.type_.clone(),
                status: current.space.status.clone(),
                homepage_id,
            },
            description,
            url: current.url.clone(),
        };
        let unchanged = !allow_unchanged && merged == current;
        Ok(SpaceUpdatePlan {
            current,
            merged,
            unchanged,
        })
    }

    /// Sends a space update planned by [`Self::plan_space_update`].
    ///
    /// Calls `PUT /wiki/rest/api/space/{spaceKey}` (`200 OK`).
    pub async fn send_space_update(&self, plan: &SpaceUpdatePlan) -> Result<SavedSpace> {
        self.require_cloud("Updating a Confluence space", Gap::ResponseShape)?;
        let key = &plan.current.space.key;
        let url = self
            .client
            .confluence_rest_url(&format!("space/{}", path_segment("space key", key)?));
        let response = self
            .client
            .put_json(&url, &plan.body())
            .await
            .context("Failed to send Confluence space update request")?;
        let updated: V1UpdatedSpace = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| format!("Failed to update Confluence space {key}"))?,
            "Failed to parse Confluence space update response",
        )
        .await?;
        Ok(updated.into_saved(self.client.instance_url(), plan))
    }

    /// Reads `space` (a key or numeric ID) before permanently deleting it.
    pub async fn plan_space_delete(&self, space: &str) -> Result<SpaceDeletePlan> {
        self.require_cloud("Deleting a Confluence space", Gap::ResponseShape)?;
        let space = self.read_space_summary(space, "deleted").await?;
        path_segment("space key", &space.space.key)?;
        Ok(SpaceDeletePlan { space })
    }

    /// Starts deleting the space in `plan`, returning the Confluence
    /// long-running task ID (`DELETE /wiki/rest/api/space/{spaceKey}`,
    /// `202 Accepted`). Follow it with [`Self::wait_for_long_task`] and
    /// [`Self::check_space_deleted`].
    ///
    /// A cancelled call ([`interrupt::requested`]) sends nothing and fails with
    /// [`Cancelled`].
    pub async fn send_space_delete(&self, plan: &SpaceDeletePlan) -> Result<String> {
        self.require_cloud("Deleting a Confluence space", Gap::ResponseShape)?;
        let key = &plan.space.space.key;
        let url = self
            .client
            .confluence_rest_url(&format!("space/{}", path_segment("space key", key)?));
        let check = || {
            if interrupt::requested() {
                return Err(
                    Cancelled(format!("{NOTHING_SUBMITTED}: space {key} was not deleted")).into(),
                );
            }
            Ok(())
        };
        let create = space_delete_create(plan);
        let response = self
            .client
            .delete_checked(&url, check)
            .await
            .map_err(|error| {
                if error.downcast_ref::<Cancelled>().is_some() {
                    error
                } else {
                    create.send_failed(
                        error.context("Failed to send the Confluence space delete request"),
                    )
                }
            })?;
        let status = response.status().as_u16();
        let task: SpaceDeleteTaskResponse = AtlassianClient::parse_created(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| format!("Failed to delete Confluence space {key}"))
                .map_err(|error| create.answered(status, error))?,
            "Failed to parse the Confluence space delete response",
            &create,
        )
        .await?;
        task.task_id().ok_or_else(|| {
            create.response_unread(anyhow::anyhow!(
                "Confluence space delete response named no long-running task ID"
            ))
        })
    }

    /// Verifies that `task` succeeded and `plan`'s space no longer exists,
    /// returning `None` when the space is gone or an explanation when the task
    /// failed or left the space behind.
    ///
    /// When `task` succeeded, retries the v2 read once after `retry_interval`
    /// if the space still appears immediately after task completion.
    pub async fn check_space_deleted(
        &self,
        plan: &SpaceDeletePlan,
        task: &ConfluenceLongTask,
        retry_interval: Duration,
    ) -> Option<String> {
        let key = &plan.space.space.key;
        let id = &plan.space.space.id;
        let failure = task.failure();
        let mut read = self.space_active_status(id).await;
        if failure.is_none() && matches!(read, Ok(Some(_))) {
            tokio::time::sleep(retry_interval).await;
            read = self.space_active_status(id).await;
        }
        match (failure, read) {
            (None, Ok(None)) => None,
            (Some(why), Ok(None)) => {
                Some(format!("{why}. Space {key} nevertheless no longer exists"))
            }
            (Some(why), Ok(Some(status))) => Some(format!(
                "{why}. Space {key} (ID {id}) still reads as {status}"
            )),
            (None, Ok(Some(status))) => Some(format!(
                "Confluence task {} finished without an error, but space {key} (ID {id}) still \
                 reads as {status}",
                task.id
            )),
            (Some(why), Err(_)) => Some(why),
            (None, Err(err)) => Some(format!(
                "Confluence task {} finished, but checking whether space {key} was deleted \
                 failed: {err:#}",
                task.id
            )),
        }
    }

    /// Current status of space `id` when it still exists and is not `"deleted"`,
    /// or `None` when HTTP 404 or `"deleted"`.
    async fn space_active_status(&self, id: &str) -> Result<Option<String>> {
        let Some(found) = self.fetch_space_summary_by_id(id).await? else {
            return Ok(None);
        };
        if found.space.status.eq_ignore_ascii_case("deleted") {
            return Ok(None);
        }
        let status = if found.space.status.is_empty() {
            "present".to_string()
        } else {
            found.space.status
        };
        Ok(Some(status))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    fn sample_saved() -> SavedSpace {
        SavedSpace {
            space: ConfluenceSpace {
                id: "98".to_string(),
                key: "ENG".to_string(),
                name: "Engineering".to_string(),
                type_: "global".to_string(),
                status: "current".to_string(),
                homepage_id: Some("100".to_string()),
            },
            description: Some("Team docs".to_string()),
            url: Some("https://site.test/wiki/spaces/ENG".to_string()),
        }
    }

    async fn mount_space(server: &MockServer, key: &str, id: &str, homepage: Option<&str>) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": id,
                    "key": key,
                    "name": "Engineering",
                    "type": "global",
                    "status": "current",
                    "homepageId": homepage,
                }]
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/spaces/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "key": key,
                "name": "Engineering",
                "type": "global",
                "status": "current",
                "homepageId": homepage,
                "description": { "plain": { "value": "Team docs", "representation": "plain" } },
                "_links": { "webui": format!("/spaces/{key}") },
            })))
            .mount(server)
            .await;
    }

    #[test]
    fn key_and_name_validation_reject_invalid_values() {
        for bad_key in ["", "   ", "ENG-1", "ENG_1", "~personal", "éng"] {
            let err = check_space_key(bad_key).unwrap_err().to_string();
            assert!(err.contains("Invalid space key"), "{bad_key}: {err}");
        }
        let long_key = "A".repeat(256);
        assert!(check_space_key(&long_key)
            .unwrap_err()
            .to_string()
            .contains("255"));
        assert_eq!(check_space_key("  ENG2026 ").unwrap(), "ENG2026");

        for blank_name in ["", "   \t\n"] {
            assert!(check_space_name(blank_name, "Nothing was created")
                .unwrap_err()
                .to_string()
                .contains("must not be blank"));
        }
        let max_name = "x".repeat(200);
        assert_eq!(
            check_space_name(&max_name, "Nothing was created").unwrap(),
            max_name
        );
        let too_long = "😀".repeat(101);
        assert!(check_space_name(&too_long, "Nothing was created")
            .unwrap_err()
            .to_string()
            .contains("202"));
    }

    #[tokio::test]
    async fn check_new_space_refuses_existing_key_and_create_space_posts_v2_payload() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "eng"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "98",
                    "key": "ENG",
                    "name": "Engineering",
                    "type": "global",
                    "status": "current"
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "OPS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/spaces"))
            .and(body_json(json!({
                "key": "OPS",
                "name": "Operations",
                "description": { "value": "Runbooks", "representation": "plain" },
                "createPrivateSpace": true,
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": "99",
                "key": "OPS",
                "name": "Operations",
                "type": "personal",
                "status": "current",
                "homepageId": "200",
                "description": { "plain": { "value": "Runbooks", "representation": "plain" } },
                "_links": { "webui": "/spaces/OPS" },
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let dup = api
            .check_new_space("eng", "Duplicate", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(dup.contains("already in use by space ENG"), "{dup}");

        let new = api
            .check_new_space(" OPS ", "Operations", Some("Runbooks"), true)
            .await
            .unwrap();
        let created = api.create_space(&new).await.unwrap();
        assert_eq!(created.space.id, "99");
        assert_eq!(created.space.key, "OPS");
        assert_eq!(created.description.as_deref(), Some("Runbooks"));
        assert_eq!(
            created.url.as_deref(),
            Some(format!("{}/wiki/spaces/OPS", server.uri()).as_str())
        );
    }

    #[tokio::test]
    async fn plan_and_send_space_update_preserve_fields_clear_description_and_validate_homepage() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "98", Some("100")).await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/101"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "101", "title": "New Home", "status": "current", "spaceId": "98"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/102"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "102", "title": "Draft", "status": "draft", "spaceId": "98"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/103"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "103", "title": "Other", "status": "current", "spaceId": "777"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/404"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/space/ENG"))
            .and(body_json(json!({
                "name": "Engineering",
                "description": { "plain": { "value": "", "representation": "plain" } },
                "homepage": { "id": "101" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 98,
                "key": "ENG",
                "name": "Engineering",
                "type": "global",
                "status": "current",
                "description": { "_expandable": { "plain": "" } },
                "_expandable": { "homepage": "/rest/api/content/101" },
                "_links": { "webui": "/spaces/ENG" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        assert!(api
            .plan_space_update("ENG", &SpaceUpdateInput::default(), false)
            .await
            .unwrap_err()
            .to_string()
            .contains("Give at least one field"));

        for (bad_page, expected) in [
            ("404", "does not exist"),
            ("102", "must be a current"),
            ("103", "belongs to another space"),
        ] {
            let err = api
                .plan_space_update(
                    "ENG",
                    &SpaceUpdateInput {
                        homepage_id: Some(bad_page.to_string()),
                        ..Default::default()
                    },
                    false,
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{bad_page}: {err}");
        }

        // Unchanged update is marked `unchanged` unless `allow_unchanged` is set.
        let same = SpaceUpdateInput {
            name: Some("Engineering".to_string()),
            ..Default::default()
        };
        assert!(
            api.plan_space_update("98", &same, false)
                .await
                .unwrap()
                .unchanged
        );
        assert!(
            !api.plan_space_update("98", &same, true)
                .await
                .unwrap()
                .unchanged
        );

        // Clear description and switch homepage while preserving name.
        let plan = api
            .plan_space_update(
                "ENG",
                &SpaceUpdateInput {
                    description: Some(String::new()),
                    homepage_id: Some("101".to_string()),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        assert!(!plan.unchanged);
        let saved = api.send_space_update(&plan).await.unwrap();
        assert_eq!(saved.space.id, "98");
        assert_eq!(saved.space.homepage_id.as_deref(), Some("101"));
        assert_eq!(saved.description, None);
    }

    #[test]
    fn delete_recheck_and_wire_conversions_cover_edge_cases() {
        let public = NewSpace {
            key: "ENG".to_string(),
            name: "Engineering".to_string(),
            description: None,
            private: false,
        };
        assert_eq!(
            public.body(),
            json!({ "key": "ENG", "name": "Engineering" })
        );

        for (input, why) in [
            (
                SpaceUpdateInput {
                    name: Some("   ".to_string()),
                    ..Default::default()
                },
                "must not be blank",
            ),
            (
                SpaceUpdateInput {
                    homepage_id: Some("  ".to_string()),
                    ..Default::default()
                },
                "must not be empty",
            ),
            (
                SpaceUpdateInput {
                    homepage_id: Some("12/34".to_string()),
                    ..Default::default()
                },
                "Nothing was updated",
            ),
        ] {
            let err = format!("{:#}", input.validate().unwrap_err());
            assert!(err.contains(why), "{err}");
        }

        let mut no_home = sample_saved();
        no_home.space.homepage_id = None;
        let plan_no_home = SpaceUpdatePlan {
            current: sample_saved(),
            merged: no_home,
            unchanged: false,
        };
        assert!(plan_no_home.body().get("homepage").is_none());

        let v1_inline: V1UpdatedSpace = serde_json::from_value(json!({
            "homepage": { "id": 202 },
            "description": { "value": "Flat desc" }
        }))
        .unwrap();
        let saved_inline = v1_inline.into_saved("https://site.test", &plan_no_home);
        assert_eq!(saved_inline.space.id, "98");
        assert_eq!(saved_inline.space.key, "ENG");
        assert_eq!(saved_inline.space.name, "Engineering");
        assert_eq!(saved_inline.space.type_, "global");
        assert_eq!(saved_inline.space.status, "current");
        assert_eq!(saved_inline.space.homepage_id.as_deref(), Some("202"));
        assert_eq!(saved_inline.description.as_deref(), Some("Flat desc"));

        let before = SpaceDeletePlan {
            space: sample_saved(),
        };
        before.recheck(Ok(before.clone())).unwrap();

        // Single-field change exercises the 1-item list branch.
        let mut one_diff = before.clone();
        one_diff.space.space.homepage_id = Some("999".to_string());
        let one_err = before.recheck(Ok(one_diff)).unwrap_err().to_string();
        assert!(one_err.contains("its homepage changed"), "{one_err}");

        // Multi-field change exercises every remaining field check.
        let mut all_diff = before.clone();
        all_diff.space.space.id = "99".to_string();
        all_diff.space.space.name = "Renamed".to_string();
        all_diff.space.space.type_ = "personal".to_string();
        all_diff.space.space.status = "archived".to_string();
        all_diff.space.description = None;
        let err = before.recheck(Ok(all_diff)).unwrap_err().to_string();
        for part in [
            "its ID (now 99)",
            "its name (now \"Renamed\")",
            "its type (now personal)",
            "its status (now archived)",
            "and its description changed",
        ] {
            assert!(err.contains(part), "{part} missing in {err}");
        }

        let unread = before
            .recheck(Err(anyhow::anyhow!("HTTP 404")))
            .unwrap_err()
            .to_string();
        assert!(unread.contains(UNREAD_AFTER_ANSWER), "{unread}");

        let from_link: SpaceDeleteTaskResponse = serde_json::from_value(json!({
            "links": { "status": "/wiki/rest/api/longtask/42?expand=messages" }
        }))
        .unwrap();
        assert_eq!(from_link.task_id().as_deref(), Some("42"));

        let from_num: SpaceDeleteTaskResponse =
            serde_json::from_value(json!({ "id": 77 })).unwrap();
        assert_eq!(from_num.task_id().as_deref(), Some("77"));
    }

    #[tokio::test]
    async fn delete_plan_send_and_shortfall_handle_missing_and_leftover_spaces() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "GONE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/999"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "999"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;
        mount_space(&server, "ENG", "98", Some("100")).await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "id": "555",
                "links": { "status": "/wiki/rest/api/longtask/555" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        assert!(api
            .plan_space_delete("   ")
            .await
            .unwrap_err()
            .to_string()
            .contains("must not be empty"));
        let missing = api.plan_space_delete("GONE").await.unwrap_err().to_string();
        assert_eq!(
            missing,
            "Space GONE does not exist, or you cannot see it, so nothing was deleted"
        );
        assert!(api
            .plan_space_delete("999")
            .await
            .unwrap_err()
            .to_string()
            .contains("Space 999 does not exist"));

        let plan = api.plan_space_delete("ENG").await.unwrap();

        // Pre-cancelled delete sends nothing.
        let cancelled_err = interrupt::scope(
            interrupt::test_support::cancelled(),
            api.send_space_delete(&plan),
        )
        .await
        .unwrap_err();
        assert!(cancelled_err.is::<Cancelled>(), "{cancelled_err:#}");

        let task_id = api.send_space_delete(&plan).await.unwrap();
        assert_eq!(task_id, "555");

        // Unreachable server exercises `send_failed` on create and delete.
        let dead = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "token").unwrap(),
        );
        let new_space = NewSpace {
            key: "OPS".to_string(),
            name: "Operations".to_string(),
            description: None,
            private: false,
        };
        assert!(
            format!("{:#}", dead.create_space(&new_space).await.unwrap_err())
                .contains("Failed to send Confluence space create request")
        );
        assert!(
            format!("{:#}", dead.send_space_delete(&plan).await.unwrap_err())
                .contains("Failed to send the Confluence space delete request")
        );
    }

    #[tokio::test]
    async fn create_minimal_response_missing_task_id_and_all_delete_shortfalls_are_handled() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 99 })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({})))
            .mount(&server)
            .await;
        let client = api(&server);
        let created = client
            .create_space(&NewSpace {
                key: "OPS".to_string(),
                name: "Operations".to_string(),
                description: None,
                private: false,
            })
            .await
            .unwrap();
        assert_eq!(created.space.id, "99");
        assert_eq!(created.space.key, "OPS");
        assert_eq!(created.space.name, "Operations");

        let plan = SpaceDeletePlan {
            space: sample_saved(),
        };
        let no_id = client.send_space_delete(&plan).await.unwrap_err();
        assert!(
            format!("{no_id:#}").contains("named no long-running task ID"),
            "{no_id:#}"
        );

        let make_task = |successful: bool| ConfluenceLongTask {
            id: "555".to_string(),
            name: None,
            status: None,
            finished: Some(true),
            successful,
            percentage_complete: 100,
            elapsed_ms: None,
            destination_id: None,
            pages_to_copy: None,
            messages: Vec::new(),
            errors: Vec::new(),
        };
        let dt = Duration::from_millis(1);

        // 1. First read `current`, retry read `"deleted"` -> `None`.
        let s1 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "id": "98", "status": "current" })),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&s1)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "id": "98", "status": "deleted" })),
            )
            .mount(&s1)
            .await;
        assert_eq!(
            api(&s1)
                .check_space_deleted(&plan, &make_task(true), dt)
                .await,
            None
        );

        // 2. Task failed, space gone (404).
        let s2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&s2)
            .await;
        assert!(api(&s2)
            .check_space_deleted(&plan, &make_task(false), dt)
            .await
            .unwrap()
            .contains("nevertheless no longer exists"));

        // 3. Task failed or succeeded while space still exists with empty status (`present`).
        let s3 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "id": "98", "status": "" })),
            )
            .mount(&s3)
            .await;
        assert!(api(&s3)
            .check_space_deleted(&plan, &make_task(false), dt)
            .await
            .unwrap()
            .contains("still reads as present"));
        assert!(api(&s3)
            .check_space_deleted(&plan, &make_task(true), dt)
            .await
            .unwrap()
            .contains("still reads as present"));

        // 4. Task failed or succeeded while GET returns 500.
        let s4 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s4)
            .await;
        assert!(api(&s4)
            .check_space_deleted(&plan, &make_task(false), dt)
            .await
            .unwrap()
            .contains("Confluence task 555 failed"));
        assert!(api(&s4)
            .check_space_deleted(&plan, &make_task(true), dt)
            .await
            .unwrap()
            .contains("checking whether space ENG was deleted failed"));
    }
}
