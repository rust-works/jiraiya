//! Bodies of Confluence Server and Data Center pages, blog posts and comments,
//! read and written in storage format as they are
//! ([ADR-0012](../../../docs/adrs/adr-0012.md)).
//!
//! Server and Data Center serve only REST API v1, at `/rest/api/content`,
//! with every page, blog post and comment a "content" of one `type`. Nothing
//! here converts a body: what a read gives is the `body.storage.value`
//! Confluence holds, and what a write sends is the caller's bytes. Cloud keeps
//! its own v2 path (see [`ConfluenceApi::require_server_dc_storage`]).
//!
//! An update of content names the version it makes, one more than the version
//! it replaces, so Confluence refuses it when another edit came first.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::debug;

use super::{is_version_conflict, ConfluenceApi};
use crate::atlassian::api::UpdateOutcome;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{check_page_title, CommentKind, ConfluenceContentType};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::raw_body::{check_raw_body, RawFormat};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

/// Why Cloud is not given a body in storage format.
const CLOUD_TAKES_ADF: &str = "Confluence Cloud takes JFM or ADF: `--format storage` (MCP \
    `format: \"storage\"`) only reads a page or blog post there, and everything else it does \
    is for Server and Data Center, so nothing was sent";

/// What every read of content asks for, beside the content itself.
const CONTENT_EXPAND: &str = "body.storage,version,space";

/// What a listing of comments asks for.
const COMMENT_EXPAND: &str = "body.storage,version,history,ancestors,extensions.inlineProperties,\
     extensions.resolution";

/// A page, blog post or comment with its storage body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageContent {
    /// Content ID.
    pub id: String,
    /// `page`, `blogpost` or `comment`.
    pub content_type: String,
    /// Title.
    pub title: String,
    /// Version number.
    pub version: u32,
    /// The body in storage format, as Confluence holds it.
    pub body: String,
}

/// The version a write of a page or blog post may replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageVersionCheck {
    /// The version the new body was written from.
    Expected(u32),
    /// Whatever the current version is.
    Overwrite,
}

impl StorageVersionCheck {
    /// The check the caller asked for. A body in storage format carries no
    /// version, so one of the two has to be chosen.
    ///
    /// `expected` and `overwrite` name the options, for the message.
    ///
    /// # Errors
    ///
    /// When neither or both are given.
    pub(crate) fn choose(
        expected_version: Option<u32>,
        ignore_version: bool,
        expected: &str,
        overwrite: &str,
    ) -> Result<Self> {
        match (expected_version, ignore_version) {
            (Some(version), false) => Ok(Self::Expected(version)),
            (None, true) => Ok(Self::Overwrite),
            (Some(_), true) => bail!("Give {expected} or {overwrite}, not both"),
            (None, false) => bail!(
                "A write in storage format needs {expected}, the version a read with format \
                 storage reported, so that another edit is not lost ({overwrite} replaces \
                 whatever is there). Nothing was sent"
            ),
        }
    }
}

/// A planned write of a page or blog post's body.
#[derive(Debug, Clone)]
pub struct StorageWrite {
    /// Whether it is a page or a blog post.
    pub content_type: ConfluenceContentType,
    /// Content ID.
    pub id: String,
    /// The version it replaces.
    pub based_on: u32,
    /// The body of the `PUT`.
    pub request: Value,
    /// The body is the one Confluence holds, and no message was given, so
    /// there is nothing to send.
    pub unchanged: bool,
}

impl StorageWrite {
    /// The version the write is sent as.
    pub(crate) fn next_version(&self) -> u32 {
        self.based_on.saturating_add(1)
    }

    /// The path of the `PUT`, for a dry run.
    pub(crate) fn path(&self) -> String {
        format!("/rest/api/content/{}", self.id)
    }
}

/// A page or blog post to create with a storage body.
#[derive(Debug, Clone, Copy)]
pub struct NewStorageContent<'a> {
    /// Whether to make a page or a blog post.
    pub content_type: ConfluenceContentType,
    /// Space key.
    pub space: &'a str,
    /// Title.
    pub title: &'a str,
    /// The page to create it under.
    pub parent_id: Option<&'a str>,
    /// The body, as it is.
    pub body: &'a str,
}

impl NewStorageContent<'_> {
    /// The body of the `POST`, after every check that needs no request.
    ///
    /// # Errors
    ///
    /// When the body is not one to send as storage format, the space or title
    /// is blank or too long, or a blog post is given a parent.
    pub(crate) fn request(&self) -> Result<Value> {
        check_raw_body(self.body, RawFormat::Storage)?;
        if self.space.trim().is_empty() {
            bail!("Space key must not be empty");
        }
        if self.title.trim().is_empty() {
            bail!("Title must not be empty");
        }
        check_page_title(self.title)?;
        let mut request = json!({
            "type": self.content_type.as_str(),
            "title": self.title,
            "space": {"key": self.space},
            "body": storage_body(self.body),
        });
        if let Some(parent) = self.parent_id {
            if self.content_type == ConfluenceContentType::BlogPost {
                bail!("A blog post has no parent page");
            }
            request["ancestors"] = json!([{"id": parent}]);
        }
        Ok(request)
    }
}

/// A comment as a listing gives it, with its body in storage format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageComment {
    /// Comment ID.
    pub id: String,
    /// `footer` or `inline`.
    #[serde(serialize_with = "kind_name")]
    pub kind: CommentKind,
    /// The user name (or user key) of who wrote it.
    pub author: String,
    /// Their display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    /// When it was written.
    pub created: String,
    /// Version number.
    pub version: u32,
    /// When it was last edited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// The comment it answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_comment_id: Option<String>,
    /// Whether an inline thread is open or resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_status: Option<String>,
    /// The text an inline comment is anchored to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_original_selection: Option<String>,
    /// The body in storage format, as Confluence holds it.
    pub body_storage: String,
}

/// Serializes a [`CommentKind`] by its name.
#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a field by reference
fn kind_name<S: serde::Serializer>(kind: &CommentKind, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(kind)
}

/// What an edit of a comment did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCommentEdit {
    /// The new body was sent, and made this version.
    Edited(u32),
    /// The comment already had that body, at this version.
    Unchanged(u32),
}

#[derive(Deserialize)]
struct Wire {
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    title: String,
    version: Option<WireVersion>,
    body: Option<WireBody>,
    container: Option<WireContainer>,
    history: Option<WireHistory>,
    #[serde(default)]
    ancestors: Vec<WireRef>,
    extensions: Option<WireExtensions>,
}

#[derive(Deserialize)]
struct WireVersion {
    number: u32,
    when: Option<String>,
}

#[derive(Deserialize)]
struct WireBody {
    storage: Option<WireValue>,
}

#[derive(Deserialize)]
struct WireValue {
    value: String,
}

#[derive(Deserialize)]
struct WireRef {
    id: String,
}

#[derive(Deserialize)]
struct WireContainer {
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireHistory {
    created_by: Option<WireUser>,
    created_date: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireUser {
    username: Option<String>,
    user_key: Option<String>,
    display_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireExtensions {
    location: Option<String>,
    resolution: Option<WireResolution>,
    inline_properties: Option<WireInline>,
}

#[derive(Deserialize)]
struct WireResolution {
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireInline {
    original_selection: Option<String>,
}

impl Wire {
    /// The version and storage body, neither of which is ever assumed: a
    /// response without a body is not an empty body, and one without a
    /// version cannot be written back.
    fn version_and_body(&self) -> Result<(u32, &str)> {
        let version = self
            .version
            .as_ref()
            .map(|version| version.number)
            .with_context(|| format!("Confluence returned no version for content {}", self.id))?;
        let body = self
            .body
            .as_ref()
            .and_then(|body| body.storage.as_ref())
            .map(|storage| storage.value.as_str())
            .with_context(|| {
                format!(
                    "Confluence returned no storage body for content {}",
                    self.id
                )
            })?;
        Ok((version, body))
    }

    fn into_content(self) -> Result<StorageContent> {
        let (version, body) = self.version_and_body()?;
        let body = body.to_string();
        Ok(StorageContent {
            id: self.id,
            content_type: self.kind,
            title: self.title,
            version,
            body,
        })
    }

    /// Where a comment sits: inline, unless Confluence says otherwise.
    fn comment_kind(&self) -> CommentKind {
        let location = self
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.location.as_deref());
        match location {
            None | Some("footer") => CommentKind::Footer,
            Some(_) => CommentKind::Inline,
        }
    }

    fn into_comment(self) -> Result<StorageComment> {
        let kind = self.comment_kind();
        let (version, body) = self.version_and_body()?;
        let body_storage = body.to_string();
        let edited = version > 1;
        let updated = self.version.and_then(|v| v.when).filter(|_| edited);
        let (author, author_name, created) = match self.history {
            Some(history) => {
                let (author, name) = history
                    .created_by
                    .map(|user| (user.username.or(user.user_key), user.display_name))
                    .unwrap_or_default();
                (author, name, history.created_date)
            }
            None => (None, None, None),
        };
        let (resolution_status, inline_original_selection) = match self.extensions {
            Some(extensions) => (
                extensions.resolution.and_then(|r| r.status),
                extensions
                    .inline_properties
                    .and_then(|p| p.original_selection),
            ),
            None => (None, None),
        };
        Ok(StorageComment {
            id: self.id,
            kind,
            author: author.unwrap_or_default(),
            author_name,
            created: created.unwrap_or_default(),
            version,
            updated,
            parent_comment_id: self.ancestors.into_iter().next_back().map(|a| a.id),
            resolution_status,
            inline_original_selection,
            body_storage,
        })
    }
}

/// The `body` of a request, holding `value` as it is.
fn storage_body(value: &str) -> Value {
    json!({"storage": {"value": value, "representation": "storage"}})
}

/// How to look for a comment on content `id` that may have been added.
fn comment_list_hint(blog: bool, id: &str) -> String {
    let (flag, param) = if blog {
        (" --blog", ", `blog: true`")
    } else {
        ("", "")
    };
    format!(
        "with `confluence comment list {id}{flag} --format storage --limit 0` (MCP: \
         `confluence_comment_list` with `format: \"storage\"`{param} and `limit: 0`)"
    )
}

/// Refuses content of another type than the command or tool reads.
fn check_type(id: &str, found: &str, wanted: ConfluenceContentType) -> Result<()> {
    if found == wanted.as_str() {
        return Ok(());
    }
    let hint = match found {
        "blogpost" => {
            ": use `confluence blog`, or `--blog` (MCP: `confluence_blog_*`, or `blog: true`)"
        }
        "page" => {
            ": use `confluence` without `blog`, or leave out `--blog` (MCP: `confluence_*`, \
             without `blog: true`)"
        }
        _ => "",
    };
    bail!(
        "Content {id} is of type \"{found}\", not a {}, so nothing was sent{hint}",
        wanted.noun()
    )
}

impl ConfluenceApi {
    /// Whether the client talks to Confluence Server or Data Center.
    pub(crate) fn is_server_dc(&self) -> bool {
        self.client.is_confluence_server_dc()
    }

    /// Fails on Cloud, which is not given bodies in storage format.
    pub(crate) fn require_server_dc_storage(&self) -> Result<()> {
        if !self.is_server_dc() {
            bail!(CLOUD_TAKES_ADF);
        }
        Ok(())
    }

    /// One content of any type, with `query` appended to the usual expansion.
    async fn fetch_storage_wire(&self, id: &str, expand: &str, query: &str) -> Result<Wire> {
        let url = format!("{}?expand={expand}{query}", self.content_url(id)?);
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence content")?;
        AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to read content {id}"))?
            .json()
            .await
            .context("Failed to parse the Confluence content response")
    }

    /// The current page or blog post `id` with its storage body.
    async fn current_storage(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<StorageContent> {
        let wire = self.fetch_storage_wire(id, CONTENT_EXPAND, "").await?;
        check_type(id, &wire.kind, content_type)?;
        wire.into_content()
    }

    /// The page or blog post `id` with its storage body, at historical
    /// `version` if one is given.
    pub async fn read_storage_body(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        version: Option<u32>,
    ) -> Result<StorageContent> {
        self.require_server_dc_storage()?;
        let current = self.current_storage(content_type, id).await?;
        let Some(version) = version.filter(|&version| version != current.version) else {
            return Ok(current);
        };
        let query = format!("&status=historical&version={version}");
        let held = self
            .fetch_storage_wire(id, CONTENT_EXPAND, &query)
            .await?
            .into_content()?;
        // A server that ignored the parameters would give the current body as
        // the old one.
        if held.version != version {
            bail!(
                "Confluence gave version {} of content {id} when asked for version {version}",
                held.version
            );
        }
        Ok(held)
    }

    /// Reads the page or blog post and plans the write of `body` over it,
    /// sending nothing.
    ///
    /// # Errors
    ///
    /// When `body` is not one to send as storage format, the content is of
    /// another type, it changed since the version `check` expects, or `body`
    /// is blank and the content's is not.
    pub async fn plan_storage_write(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        body: &str,
        check: StorageVersionCheck,
        message: Option<&str>,
    ) -> Result<StorageWrite> {
        check_raw_body(body, RawFormat::Storage)?;
        self.require_server_dc_storage()?;
        let current = self.current_storage(content_type, id).await?;
        if let StorageVersionCheck::Expected(based_on) = check {
            if based_on != current.version {
                return Err(AtlassianError::VersionConflict {
                    content_type,
                    page_id: id.to_string(),
                    based_on,
                    current: Some(current.version),
                }
                .into());
            }
        }
        if body.trim().is_empty() && !current.body.trim().is_empty() {
            bail!(
                "The new body is blank, and would erase the body of {content_type} {id}, so \
                 nothing was sent"
            );
        }
        let mut version = json!({"number": current.version.saturating_add(1)});
        if let Some(message) = message {
            version["message"] = json!(message);
        }
        Ok(StorageWrite {
            content_type,
            id: id.to_string(),
            based_on: current.version,
            unchanged: message.is_none() && body == current.body,
            request: json!({
                "id": id,
                "type": content_type.as_str(),
                "title": current.title,
                "version": version,
                "body": storage_body(body),
            }),
        })
    }

    /// Sends a planned write, and gives what the answer says became of the
    /// version.
    pub async fn send_storage_write(&self, write: &StorageWrite) -> Result<UpdateOutcome> {
        let response = self
            .put_storage(
                write.content_type,
                &write.id,
                write.based_on,
                &write.request,
            )
            .await?;
        // An answer that cannot be read does not undo the update.
        let held = response
            .json::<Value>()
            .await
            .ok()
            .and_then(|answer| answer["version"]["number"].as_u64())
            .and_then(|number| u32::try_from(number).ok());
        Ok(UpdateOutcome::from_answer(
            held,
            write.based_on,
            write.next_version(),
        ))
    }

    async fn put_storage(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        based_on: u32,
        request: &Value,
    ) -> Result<reqwest::Response> {
        let url = self.content_url(id)?;
        let response = self
            .client
            .put_json(&url, request)
            .await
            .with_context(|| format!("Failed to update content {id}"))?;
        if response.status().as_u16() == 409 {
            let body = response.text().await.unwrap_or_default();
            debug!(body = %body, "Confluence content update conflict");
            if is_version_conflict(409, &body) {
                return Err(AtlassianError::VersionConflict {
                    content_type,
                    page_id: id.to_string(),
                    based_on,
                    current: None,
                }
                .into());
            }
            return Err(AtlassianError::ApiRequestFailed { status: 409, body }.into());
        }
        AtlassianClient::ensure_success(response).await
    }

    /// Sends `request`, a `POST` of new content, and gives the new ID, `None`
    /// when the answer does not name it.
    async fn post_storage(&self, request: &Value, create: &Create) -> Result<Option<String>> {
        let url = self.client.confluence_rest_url("content");
        let response = self
            .client
            .post_json(&url, request)
            .await
            .map_err(|error| {
                create.send_failed(error.context("Failed to create Confluence content"))
            })?;
        let response = AtlassianClient::ensure_created(response, create).await?;
        // The content was made either way, so a missing ID must not read as a
        // failure that invites a retry.
        Ok(response.json::<WireRef>().await.ok().map(|made| made.id))
    }

    /// Creates a page or blog post and gives its ID.
    pub async fn create_storage_content(&self, new: &NewStorageContent<'_>) -> Result<String> {
        let request = new.request()?;
        self.require_server_dc_storage()?;
        let noun = new.content_type.noun();
        let create = Create::new(
            format!(
                "The {noun} {:?} may have been created in space {}",
                new.title, new.space
            ),
            format!(
                "with `confluence search --cql 'space = \"{}\" AND type = {}'` (MCP: \
                 `confluence_search`)",
                new.space,
                new.content_type.as_str()
            ),
        );
        self.post_storage(&request, &create)
            .await?
            .with_context(|| {
                format!(
                "Confluence created the {noun} but did not name its ID. Look for it in space {} \
                 before trying again",
                new.space
            )
            })
    }

    /// Fails unless `id` is a current page or blog post, as `content_type`
    /// says.
    async fn check_container(&self, content_type: ConfluenceContentType, id: &str) -> Result<()> {
        let wire = self.fetch_storage_wire(id, "version", "").await?;
        check_type(id, &wire.kind, content_type)
    }

    /// Every comment of a page or blog post, at every depth, with its storage
    /// body.
    pub async fn list_storage_comments(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<Vec<StorageComment>> {
        self.require_server_dc_storage()?;
        self.check_container(content_type, id).await?;
        let url = format!(
            "{}/child/comment?depth=all&limit=100&expand={COMMENT_EXPAND}",
            self.content_url(id)?
        );
        self.drain_listing::<Wire>(url, "Confluence comments")
            .await?
            .into_iter()
            .map(Wire::into_comment)
            .collect()
    }

    /// Adds a footer comment and gives its ID, if the answer names it.
    pub async fn add_storage_comment(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        body: &str,
    ) -> Result<Option<String>> {
        check_comment_body_storage(body)?;
        self.require_server_dc_storage()?;
        self.check_container(content_type, id).await?;
        let request = json!({
            "type": "comment",
            "container": {"id": id, "type": content_type.as_str()},
            "body": storage_body(body),
        });
        let create = Create::new(
            format!(
                "The comment may have been added to {} {id}",
                content_type.noun()
            ),
            comment_list_hint(content_type == ConfluenceContentType::BlogPost, id),
        );
        self.post_storage(&request, &create).await
    }

    /// The comment `comment_id`, refused unless it is a comment of `kind`,
    /// with what it is on.
    async fn storage_comment(&self, comment_id: &str, kind: CommentKind) -> Result<Wire> {
        path_segment("comment ID", comment_id)?;
        let wire = self
            .fetch_storage_wire(
                comment_id,
                "body.storage,version,container,extensions.inlineProperties",
                "",
            )
            .await?;
        if wire.kind != "comment" {
            bail!(
                "Content {comment_id} is of type \"{}\", not a comment, so nothing was sent",
                wire.kind
            );
        }
        let found = wire.comment_kind();
        if found != kind {
            bail!("The kind of comment {comment_id} is {found}, not {kind}, so nothing was sent");
        }
        Ok(wire)
    }

    /// Replies to a footer comment and gives the reply's ID, if the answer
    /// names it.
    pub async fn reply_storage_comment(
        &self,
        comment_id: &str,
        kind: CommentKind,
        body: &str,
    ) -> Result<Option<String>> {
        check_comment_body_storage(body)?;
        self.require_server_dc_storage()?;
        if kind == CommentKind::Inline {
            bail!(
                "Replying to an inline comment is not supported on Confluence Server/Data \
                 Center: its REST API reference does not describe it, so nothing was sent"
            );
        }
        let parent = self.storage_comment(comment_id, kind).await?;
        let container = parent.container.with_context(|| {
            format!("Confluence did not say what comment {comment_id} is on, so nothing was sent")
        })?;
        let request = json!({
            "type": "comment",
            "container": {"id": container.id, "type": container.kind},
            "ancestors": [{"id": comment_id}],
            "body": storage_body(body),
        });
        let create = Create::new(
            format!("The reply to comment {comment_id} may have been added"),
            comment_list_hint(
                container.kind == ConfluenceContentType::BlogPost.as_str(),
                &container.id,
            ),
        );
        self.post_storage(&request, &create).await
    }

    /// Replaces the body of a comment, refused when it is not at
    /// `expected_version`.
    pub async fn edit_storage_comment(
        &self,
        comment_id: &str,
        kind: CommentKind,
        body: &str,
        expected_version: Option<u32>,
    ) -> Result<StorageCommentEdit> {
        check_comment_body_storage(body)?;
        self.require_server_dc_storage()?;
        let current = self.storage_comment(comment_id, kind).await?;
        let (version, held) = current.version_and_body()?;
        if let Some(expected) = expected_version.filter(|&expected| expected != version) {
            bail!(
                "Comment {comment_id} is at version {version}, not {expected}: it changed after \
                 the new body was written from it. Nothing was sent"
            );
        }
        if held == body {
            return Ok(StorageCommentEdit::Unchanged(version));
        }
        let request = json!({
            "id": comment_id,
            "type": "comment",
            "title": current.title,
            "version": {"number": version + 1},
            "body": storage_body(body),
        });
        let url = self.content_url(comment_id)?;
        let response = self
            .client
            .put_json(&url, &request)
            .await
            .with_context(|| format!("Failed to edit comment {comment_id}"))?;
        AtlassianClient::ensure_success(response).await?;
        Ok(StorageCommentEdit::Edited(version + 1))
    }
}

/// [`check_raw_body`] for a comment, which may not be blank either.
pub(crate) fn check_comment_body_storage(body: &str) -> Result<()> {
    check_raw_body(body, RawFormat::Storage)?;
    if body.trim().is_empty() {
        bail!("The comment is blank, so nothing was sent");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::unconfirmed_create::is_unconfirmed;
    use crate::test_support::pat_client;
    use crate::test_support::wiki::{content_json, mount_content, STORAGE_BODY};

    use ConfluenceContentType::{BlogPost, Page};

    fn dc(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(pat_client(&server.uri()))
    }

    async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| format!("{} {}", request.method, request.url.path()))
            .collect()
    }

    async fn writes(server: &MockServer) -> usize {
        sent(server)
            .await
            .iter()
            .filter(|request| !request.starts_with("GET"))
            .count()
    }

    fn ok(value: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(value)
    }

    #[tokio::test]
    async fn a_read_gives_the_body_byte_for_byte() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12"))
            .and(query_param("expand", "body.storage,version,space"))
            .respond_with(ok(content_json("12", "page", 7, STORAGE_BODY)))
            .expect(2)
            .mount(&server)
            .await;
        for version in [None, Some(7)] {
            let content = dc(&server)
                .read_storage_body(Page, "12", version)
                .await
                .unwrap();
            assert_eq!(content.body, STORAGE_BODY);
            assert_eq!(content.version, 7);
        }
    }

    #[tokio::test]
    async fn an_old_version_is_asked_for_and_checked() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12"))
            .and(query_param("status", "historical"))
            .and(query_param("version", "3"))
            .respond_with(ok(content_json("12", "page", 3, "<p>old</p>")))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_content(&server, "12", "page", 7, "<p>new</p>").await;
        let api = dc(&server);
        let old = api.read_storage_body(Page, "12", Some(3)).await.unwrap();
        assert_eq!(old.body, "<p>old</p>");
        // A server that ignores the parameters answers with the current one.
        let error = api
            .read_storage_body(Page, "12", Some(2))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("gave version 7"), "{error}");
    }

    #[tokio::test]
    async fn a_response_without_a_body_or_version_is_not_an_empty_one() {
        for content in [
            json!({"id": "12", "type": "page", "version": {"number": 1}}),
            json!({"id": "12", "type": "page", "version": {"number": 1}, "body": {}}),
            json!({"id": "12", "type": "page", "body": {"storage": {"value": "x"}}}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ok(content))
                .mount(&server)
                .await;
            let api = dc(&server);
            api.read_storage_body(Page, "12", None).await.unwrap_err();
            api.plan_storage_write(Page, "12", "<p/>", StorageVersionCheck::Overwrite, None)
                .await
                .unwrap_err();
            assert_eq!(writes(&server).await, 0);
        }
    }

    #[tokio::test]
    async fn content_of_another_type_is_refused() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "blogpost", 1, "<p/>").await;
        let api = dc(&server);
        for error in [
            api.read_storage_body(Page, "12", None)
                .await
                .unwrap_err()
                .to_string(),
            api.plan_storage_write(Page, "12", "<p/>", StorageVersionCheck::Overwrite, None)
                .await
                .unwrap_err()
                .to_string(),
            api.add_storage_comment(Page, "12", "<p>c</p>")
                .await
                .unwrap_err()
                .to_string(),
            api.list_storage_comments(Page, "12")
                .await
                .unwrap_err()
                .to_string(),
        ] {
            assert!(error.contains("of type \"blogpost\""), "{error}");
            assert!(error.contains("--blog"), "{error}");
        }

        // The other way round: a page asked for as a blog post.
        mount_content(&server, "13", "page", 1, "<p/>").await;
        let error = api
            .read_storage_body(BlogPost, "13", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("leave out `--blog`"), "{error}");
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn a_read_that_fails_or_has_no_old_body_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12"))
            .and(query_param("status", "historical"))
            .respond_with(ok(json!({"id": "12", "type": "page", "title": "Title"})))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_content(&server, "12", "page", 7, "<p/>").await;
        let api = dc(&server);
        // An old version without a body is not an empty one.
        api.read_storage_body(Page, "12", Some(3))
            .await
            .unwrap_err();

        let error = api.read_storage_body(Page, "99", None).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to read content 99"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_reply_that_may_have_been_added_says_where_to_look() {
        for (kind, flag, param) in [("page", "", ""), ("blogpost", " --blog", ", `blog: true`")] {
            let server = MockServer::start().await;
            let mut parent = comment("7", None, &[]);
            parent["container"] = json!({"id": "12", "type": kind});
            Mock::given(method("GET"))
                .and(path("/rest/api/content/7"))
                .respond_with(ok(parent))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(502))
                .mount(&server)
                .await;
            let error = dc(&server)
                .reply_storage_comment("7", CommentKind::Footer, "<p>r</p>")
                .await
                .unwrap_err();
            let error = format!("{error:#}");
            let command = format!("comment list 12{flag} --format storage");
            let tool = format!("`format: \"storage\"`{param} and `limit: 0`");
            assert!(error.contains(&command), "{error}");
            assert!(error.contains(&tool), "{error}");
        }
    }

    #[tokio::test]
    async fn a_reply_to_a_comment_on_nothing_known_is_not_sent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/7"))
            .respond_with(ok(comment("7", None, &[])))
            .mount(&server)
            .await;
        let error = dc(&server)
            .reply_storage_comment("7", CommentKind::Footer, "<p>r</p>")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("nothing was sent"), "{error}");
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn a_write_reports_only_the_version_the_answer_names() {
        for (answer, outcome) in [
            (
                json!({"version": {"number": 8}}),
                UpdateOutcome::NewVersion(8),
            ),
            (
                json!({"version": {"number": 7}}),
                UpdateOutcome::KeptVersion(7),
            ),
            (
                json!({"version": {"number": 12}}),
                UpdateOutcome::Unreported,
            ),
            (json!({}), UpdateOutcome::Unreported),
        ] {
            let server = MockServer::start().await;
            mount_content(&server, "12", "page", 7, "<p>old</p>").await;
            Mock::given(method("PUT"))
                .and(path("/rest/api/content/12"))
                .respond_with(ok(answer))
                .mount(&server)
                .await;
            let api = dc(&server);
            let plan = api
                .plan_storage_write(
                    Page,
                    "12",
                    STORAGE_BODY,
                    StorageVersionCheck::Expected(7),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(api.send_storage_write(&plan).await.unwrap(), outcome);
        }
    }

    #[tokio::test]
    async fn a_write_sends_the_body_as_it_is_over_the_next_version() {
        for (content_type, kind) in [(Page, "page"), (BlogPost, "blogpost")] {
            let server = MockServer::start().await;
            mount_content(&server, "12", kind, 7, "<p>old</p>").await;
            Mock::given(method("PUT"))
                .and(path("/rest/api/content/12"))
                .and(body_json(json!({
                    "id": "12",
                    "type": kind,
                    "title": "Title",
                    "version": {"number": 8, "message": "why"},
                    "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
                })))
                .respond_with(ok(json!({})))
                .expect(1)
                .mount(&server)
                .await;
            let api = dc(&server);
            let plan = api
                .plan_storage_write(
                    content_type,
                    "12",
                    STORAGE_BODY,
                    StorageVersionCheck::Expected(7),
                    Some("why"),
                )
                .await
                .unwrap();
            assert!(!plan.unchanged);
            assert_eq!(plan.based_on, 7);
            assert_eq!(writes(&server).await, 0);
            api.send_storage_write(&plan).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_stale_blank_or_document_body_is_not_written() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, "<p>old</p>").await;
        let api = dc(&server);
        for (body, check, wanted) in [
            ("<p/>", StorageVersionCheck::Expected(6), "Version conflict"),
            ("", StorageVersionCheck::Expected(7), "blank"),
            (" \r\n", StorageVersionCheck::Overwrite, "blank"),
            (
                "---\ntype: confluence\n---\n\nBody\n",
                StorageVersionCheck::Overwrite,
                "JFM document",
            ),
            (
                "{\"type\":\"doc\",\"version\":1,\"content\":[]}",
                StorageVersionCheck::Overwrite,
                "ADF document",
            ),
        ] {
            let error = api
                .plan_storage_write(Page, "12", body, check, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(wanted), "{body:?}: {error}");
        }
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn the_body_already_held_is_unchanged_unless_a_message_is_given() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, STORAGE_BODY).await;
        let api = dc(&server);
        let check = StorageVersionCheck::Expected(7);
        for (body, message, unchanged) in [
            (STORAGE_BODY, None, true),
            (STORAGE_BODY, Some("m"), false),
            // One newline fewer is another body.
            (&STORAGE_BODY[..STORAGE_BODY.len() - 1], None, false),
        ] {
            let plan = api
                .plan_storage_write(Page, "12", body, check, message)
                .await
                .unwrap();
            assert_eq!(plan.unchanged, unchanged, "{message:?}");
        }
    }

    #[tokio::test]
    async fn a_conflict_from_confluence_is_a_version_conflict() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, "<p>old</p>").await;
        Mock::given(method("PUT"))
            .respond_with(
                ResponseTemplate::new(409)
                    .set_body_string("{\"message\":\"Version must be incremented\"}"),
            )
            .mount(&server)
            .await;
        let api = dc(&server);
        let plan = api
            .plan_storage_write(Page, "12", "<p/>", StorageVersionCheck::Overwrite, None)
            .await
            .unwrap();
        let error = api.send_storage_write(&plan).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::VersionConflict { based_on: 7, .. })
        ));

        // Another 409, such as for a title in use, is not one.
        server.reset().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(409).set_body_string("title in use"))
            .mount(&server)
            .await;
        let error = api.send_storage_write(&plan).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::ApiRequestFailed { status: 409, .. })
        ));
    }

    #[test]
    fn the_version_check_is_one_of_the_two_options() {
        let choose = |expected, ignore| StorageVersionCheck::choose(expected, ignore, "-e", "-i");
        assert_eq!(
            choose(Some(2), false).unwrap(),
            StorageVersionCheck::Expected(2)
        );
        assert_eq!(choose(None, true).unwrap(), StorageVersionCheck::Overwrite);
        assert!(choose(Some(2), true)
            .unwrap_err()
            .to_string()
            .contains("not both"));
        assert!(choose(None, false).unwrap_err().to_string().contains("-e"));
    }

    #[tokio::test]
    async fn a_create_posts_the_body_as_it_is() {
        for (content_type, parent, expected) in [
            (
                Page,
                Some("5"),
                json!({
                    "type": "page",
                    "title": "New",
                    "space": {"key": "ENG"},
                    "ancestors": [{"id": "5"}],
                    "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
                }),
            ),
            (
                BlogPost,
                None,
                json!({
                    "type": "blogpost",
                    "title": "New",
                    "space": {"key": "ENG"},
                    "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
                }),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/rest/api/content"))
                .and(body_json(expected))
                .respond_with(ok(json!({"id": "99"})))
                .expect(1)
                .mount(&server)
                .await;
            let new = NewStorageContent {
                content_type,
                space: "ENG",
                title: "New",
                parent_id: parent,
                body: STORAGE_BODY,
            };
            assert_eq!(
                dc(&server).create_storage_content(&new).await.unwrap(),
                "99"
            );
        }
    }

    #[tokio::test]
    async fn a_create_is_checked_before_it_is_sent() {
        let server = MockServer::start().await;
        let new = NewStorageContent {
            content_type: Page,
            space: "ENG",
            title: "New",
            parent_id: None,
            body: "",
        };
        for (new, wanted) in [
            (NewStorageContent { space: " ", ..new }, "Space key"),
            (NewStorageContent { title: "", ..new }, "Title"),
            (
                NewStorageContent {
                    content_type: BlogPost,
                    parent_id: Some("5"),
                    ..new
                },
                "no parent",
            ),
            (
                NewStorageContent {
                    body: "---\ntitle: T\nspace_key: S\n---\n",
                    ..new
                },
                "JFM document",
            ),
        ] {
            let error = dc(&server)
                .create_storage_content(&new)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(wanted), "{error}");
        }
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_create_that_may_have_happened_says_so() {
        for response in [
            ResponseTemplate::new(502),
            ResponseTemplate::new(200).set_body_string("not json"),
        ] {
            let server = MockServer::start().await;
            let unnamed = response.clone();
            Mock::given(method("POST"))
                .respond_with(unnamed)
                .mount(&server)
                .await;
            let new = NewStorageContent {
                content_type: Page,
                space: "ENG",
                title: "New",
                parent_id: None,
                body: "<p/>",
            };
            let error = dc(&server).create_storage_content(&new).await.unwrap_err();
            let text = format!("{error:#}");
            assert!(
                is_unconfirmed(&error) || text.contains("did not name its ID"),
                "{text}"
            );
        }
    }

    fn comment(id: &str, location: Option<&str>, parents: &[&str]) -> serde_json::Value {
        let mut value = content_json(id, "comment", 1, "<p>c</p>");
        value["history"] = json!({
            "createdBy": {"username": "jdoe", "displayName": "J Doe"},
            "createdDate": "2026-01-02T03:04:05.000Z",
        });
        value["ancestors"] = parents.iter().map(|id| json!({"id": id})).collect();
        if let Some(location) = location {
            value["extensions"] = json!({"location": location});
        }
        value
    }

    #[tokio::test]
    async fn comments_are_listed_at_every_depth_over_every_page() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 1, "<p/>").await;
        let mut inline = comment("3", Some("inline"), &[]);
        inline["version"] = json!({"number": 2, "when": "2026-02-02T00:00:00.000Z"});
        inline["extensions"] = json!({
            "location": "inline",
            "resolution": {"status": "open"},
            "inlineProperties": {"originalSelection": "the text"},
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12/child/comment"))
            .and(query_param("depth", "all"))
            .and(query_param("start", "2"))
            .respond_with(ok(json!({"results": [inline], "_links": {}})))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12/child/comment"))
            .and(query_param("depth", "all"))
            .respond_with(ok(json!({
                "results": [comment("1", Some("footer"), &[]), comment("2", None, &["1"])],
                "_links": {"next": "/rest/api/content/12/child/comment?depth=all&start=2"},
            })))
            .mount(&server)
            .await;
        let comments = dc(&server).list_storage_comments(Page, "12").await.unwrap();
        let summary: Vec<_> = comments
            .iter()
            .map(|c| (c.id.as_str(), c.kind, c.parent_comment_id.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                ("1", CommentKind::Footer, None),
                ("2", CommentKind::Footer, Some("1")),
                ("3", CommentKind::Inline, None),
            ]
        );
        assert_eq!(comments[0].author, "jdoe");
        assert_eq!(comments[0].body_storage, "<p>c</p>");
        assert_eq!(comments[0].updated, None);
        assert_eq!(comments[2].resolution_status.as_deref(), Some("open"));
        assert_eq!(
            comments[2].inline_original_selection.as_deref(),
            Some("the text")
        );
        assert!(comments[2].updated.is_some());
        let yaml = crate::data::yaml::to_yaml(&comments).unwrap();
        assert!(yaml.contains("kind: inline"), "{yaml}");
    }

    #[tokio::test]
    async fn a_comment_and_a_reply_name_what_they_are_on() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "blogpost", 1, "<p/>").await;
        let mut parent = comment("7", Some("footer"), &[]);
        parent["container"] = json!({"id": "12", "type": "blogpost"});
        Mock::given(method("GET"))
            .and(path("/rest/api/content/7"))
            .respond_with(ok(parent))
            .mount(&server)
            .await;
        for request in [
            json!({
                "type": "comment",
                "container": {"id": "12", "type": "blogpost"},
                "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
            }),
            json!({
                "type": "comment",
                "container": {"id": "12", "type": "blogpost"},
                "ancestors": [{"id": "7"}],
                "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
            }),
        ] {
            Mock::given(method("POST"))
                .and(path("/rest/api/content"))
                .and(body_json(request))
                .respond_with(ok(json!({"id": "8"})))
                .expect(1)
                .mount(&server)
                .await;
        }
        let api = dc(&server);
        let added = api
            .add_storage_comment(BlogPost, "12", STORAGE_BODY)
            .await
            .unwrap();
        assert_eq!(added.as_deref(), Some("8"));
        let reply = api
            .reply_storage_comment("7", CommentKind::Footer, STORAGE_BODY)
            .await
            .unwrap();
        assert_eq!(reply.as_deref(), Some("8"));
    }

    #[tokio::test]
    async fn an_inline_reply_a_blank_comment_and_the_wrong_kind_are_refused() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/7"))
            .respond_with(ok(comment("7", Some("inline"), &[])))
            .mount(&server)
            .await;
        mount_content(&server, "12", "page", 1, "<p/>").await;
        let api = dc(&server);
        for (error, wanted) in [
            (
                api.reply_storage_comment("7", CommentKind::Inline, "<p>r</p>")
                    .await
                    .unwrap_err(),
                "inline comment is not supported",
            ),
            (
                api.reply_storage_comment("7", CommentKind::Footer, "<p>r</p>")
                    .await
                    .unwrap_err(),
                "is inline, not footer",
            ),
            (
                api.edit_storage_comment("12", CommentKind::Footer, "<p>r</p>", None)
                    .await
                    .unwrap_err(),
                "not a comment",
            ),
            (
                api.add_storage_comment(Page, "12", "  \n")
                    .await
                    .unwrap_err(),
                "blank",
            ),
            (
                api.edit_storage_comment("7", CommentKind::Inline, "", None)
                    .await
                    .unwrap_err(),
                "blank",
            ),
        ] {
            let error = error.to_string();
            assert!(error.contains(wanted), "{error}");
        }
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn an_edit_replaces_the_body_over_the_next_version() {
        let server = MockServer::start().await;
        mount_content(&server, "7", "comment", 4, "<p>old</p>").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/content/7"))
            .and(body_json(json!({
                "id": "7",
                "type": "comment",
                "title": "Title",
                "version": {"number": 5},
                "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
            })))
            .respond_with(ok(json!({})))
            .expect(2)
            .mount(&server)
            .await;
        let api = dc(&server);
        let footer = CommentKind::Footer;
        for expected in [None, Some(4)] {
            let edit = api
                .edit_storage_comment("7", footer, STORAGE_BODY, expected)
                .await
                .unwrap();
            assert_eq!(edit, StorageCommentEdit::Edited(5));
        }
        let same = api
            .edit_storage_comment("7", footer, "<p>old</p>", None)
            .await
            .unwrap();
        assert_eq!(same, StorageCommentEdit::Unchanged(4));
        let stale = api
            .edit_storage_comment("7", footer, STORAGE_BODY, Some(3))
            .await
            .unwrap_err()
            .to_string();
        assert!(stale.contains("is at version 4, not 3"), "{stale}");
        assert_eq!(writes(&server).await, 2);
    }

    #[tokio::test]
    async fn cloud_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let api = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        );
        let new = NewStorageContent {
            content_type: Page,
            space: "ENG",
            title: "New",
            parent_id: None,
            body: "<p/>",
        };
        for error in [
            api.read_storage_body(Page, "12", None).await.unwrap_err(),
            api.plan_storage_write(Page, "12", "<p/>", StorageVersionCheck::Overwrite, None)
                .await
                .unwrap_err(),
            api.create_storage_content(&new).await.unwrap_err(),
            api.list_storage_comments(Page, "12").await.unwrap_err(),
            api.add_storage_comment(Page, "12", "<p/>")
                .await
                .unwrap_err(),
            api.reply_storage_comment("7", CommentKind::Footer, "<p/>")
                .await
                .unwrap_err(),
            api.edit_storage_comment("7", CommentKind::Footer, "<p/>", None)
                .await
                .unwrap_err(),
        ] {
            assert!(error.to_string().contains("Cloud takes JFM"), "{error}");
        }
        assert!(sent(&server).await.is_empty());
    }
}
