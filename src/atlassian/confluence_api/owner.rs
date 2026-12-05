//! Changing the owner of a Confluence page.
//!
//! Only `PUT /wiki/api/v2/pages/{id}` takes an `ownerId`, and it requires the
//! page's title and body with it, so a change reads the page and sends both
//! back as stored, as the next version. A blog post's update has no such
//! field.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tracing::debug;

use super::{is_version_conflict, ConfluenceApi, ContentTypeHint, Gap};
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_media::{check_unknown_media, BodyWrite, OnUnknownMedia};
use crate::atlassian::confluence_types::{
    ConfluenceContentType, ConfluenceUpdateBody, ConfluenceUpdateRequest, ConfluenceUpdateVersion,
    ConfluenceVersion, PageStatus,
};
use crate::atlassian::editor_draft::{check_resend_draft, OnEditorDraft};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::request_url::path_segment;

/// How to change the owner of a page whose body holds media Confluence cannot
/// find, which sending the body back would unlink.
const MEDIA_FIRST: &str = "write the page with `--unlink-media` (`unlink_media: true` over MCP) \
     first, then change its owner";

/// What Confluence asks of an owner change, said when it refuses one.
const OWNER_RULES: &str = "Only the page's owner or an administrator of its space or of \
     Confluence can change its owner, the new owner needs access to the space and permission to \
     edit the page, and the owner of a space's home page cannot be changed";

/// A change of a page's owner, checked against the page and ready to send.
///
/// Made by [`ConfluenceApi::plan_owner_change`] and sent by
/// [`ConfluenceApi::send_owner_change`].
#[derive(Debug, Clone)]
pub struct OwnerChange {
    /// Page ID.
    pub page_id: String,
    /// The page's title, which the change keeps.
    pub title: String,
    /// The account that owned the page when the change was planned; `None`
    /// when Confluence named none.
    pub previous_owner: Option<String>,
    /// The account the page is to be given to.
    pub owner: String,
    /// What the change goes ahead despite, to be shown with it.
    pub warnings: Vec<String>,
    /// The page's version when the change was planned.
    based_on: u32,
    /// The request body.
    request: ConfluenceUpdateRequest,
}

impl OwnerChange {
    /// Whether the account the page is to be given to already owns it.
    pub fn keeps_owner(&self) -> bool {
        self.previous_owner.as_deref() == Some(self.owner.as_str())
    }

    /// The change as a phrase: `the owner of page 12345 (Plan) from A to B`,
    /// or `to A, which already owns it` when it [keeps the
    /// owner](Self::keeps_owner).
    pub fn describe(&self) -> String {
        if self.keeps_owner() {
            return format!(
                "the owner of page {} ({}) to {}, which already owns it",
                self.page_id, self.title, self.owner
            );
        }
        let from = self
            .previous_owner
            .as_ref()
            .map(|previous| format!(" from {previous}"))
            .unwrap_or_default();
        format!(
            "the owner of page {} ({}){from} to {}",
            self.page_id, self.title, self.owner
        )
    }

    /// What to say once the change is sent, with the version the page was
    /// `kept` at, as [`ConfluenceApi::send_owner_change`] returns it.
    pub fn done_message(&self, kept: Option<u32>) -> String {
        let done = if self.keeps_owner() {
            format!(
                "Sent page {} ({}) with its owner, {}, as before.",
                self.page_id, self.title, self.owner
            )
        } else {
            format!("Changed {}.", self.describe())
        };
        match kept {
            Some(version) => format!(
                "{done} Confluence made no new version: the page is still at version {version}."
            ),
            None => done,
        }
    }

    /// The path of the request, for a dry-run preview.
    ///
    /// # Errors
    ///
    /// When the page ID cannot be part of a path.
    pub fn path(&self) -> Result<String> {
        Ok(format!(
            "/wiki/api/v2/pages/{}",
            path_segment("page ID", &self.page_id)?
        ))
    }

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

/// Says that nothing was changed because `owner` already owns page `id`, and
/// how to send the change anyway with `force_hint` (such as `pass
/// --allow-unchanged`).
pub fn owner_unchanged_message(id: &str, owner: &str, force_hint: &str) -> String {
    format!(
        "Page {id} is already owned by {owner}, so nothing was changed. To send the change \
         anyway, {force_hint}"
    )
}

/// The part of the answer to an owner change that is read.
#[derive(Deserialize)]
struct OwnerAnswer {
    #[serde(rename = "ownerId", default)]
    owner_id: Option<String>,
    #[serde(default)]
    version: Option<ConfluenceVersion>,
}

impl ConfluenceApi {
    /// Plans giving published page `page_id` to the account `owner`; `None`
    /// when that account already owns it and `resend_unchanged` is false.
    ///
    /// The change sends the page's title and body back as read, so it is
    /// refused when the page is not published; when its body holds media
    /// Confluence cannot find, which sending it would unlink; and when its
    /// draft in the Confluence editor differs from it, unless `on_draft`
    /// allows that. `owner` must have the shape of an account ID. `hint` says
    /// what to do with an ID that is not a page's.
    pub async fn plan_owner_change(
        &self,
        page_id: &str,
        owner: &str,
        resend_unchanged: bool,
        on_draft: OnEditorDraft,
        hint: Option<ContentTypeHint>,
    ) -> Result<Option<OwnerChange>> {
        self.require_cloud("Changing the owner of a Confluence page", Gap::AccountIds)?;
        self.client.require_account_id("The new owner", owner)?;
        let page = self
            .fetch_content(
                ConfluenceContentType::Page,
                page_id,
                "?body-format=atlas_doc_format",
            )
            .await;
        let page = self
            .hint_first_read(page, ConfluenceContentType::Page, page_id, hint)
            .await?;
        if page.status != PageStatus::Current.as_str() {
            let remedy = if page.status == PageStatus::Draft.as_str() {
                ": publish the draft first"
            } else {
                ""
            };
            bail!(
                "Page {page_id} is {}, and only a published page's owner is changed{remedy}",
                page.status
            );
        }
        if !resend_unchanged && page.owner_id.as_deref() == Some(owner) {
            return Ok(None);
        }
        let live_doc = page.is_live_doc();
        let body = page
            .body
            .and_then(|body| body.atlas_doc_format)
            .map(|adf| adf.value)
            .with_context(|| format!("Confluence returned no body for page {page_id}"))?;
        // The body goes back as read. One that cannot be parsed is sent
        // unchecked, as a publish does.
        if let Ok(adf) = AdfDocument::from_json_str(&body) {
            check_unknown_media(
                &adf,
                BodyWrite::Reanchor,
                ConfluenceContentType::Page,
                page_id,
                OnUnknownMedia::Refuse(Some(MEDIA_FIRST)),
            )?;
        }
        let warnings =
            check_resend_draft(self, page_id, &page.title, &body, live_doc, on_draft).await?;
        let based_on = page.version.map_or(1, |version| version.number);

        Ok(Some(OwnerChange {
            page_id: page_id.to_string(),
            title: page.title.clone(),
            previous_owner: page.owner_id,
            owner: owner.to_string(),
            warnings,
            based_on,
            request: ConfluenceUpdateRequest {
                id: page_id.to_string(),
                status: PageStatus::Current.as_str().to_string(),
                title: page.title,
                body: ConfluenceUpdateBody {
                    representation: "atlas_doc_format".to_string(),
                    value: body,
                },
                version: ConfluenceUpdateVersion {
                    number: based_on.saturating_add(1),
                    message: None,
                },
                owner_id: Some(owner.to_string()),
            },
        }))
    }

    /// Plans `asked` again, some time after it was planned (after a
    /// confirmation prompt), so that the page is sent back as it is now.
    ///
    /// # Errors
    ///
    /// As [`Self::plan_owner_change`], and when the page's owner is no longer
    /// the one `asked` names.
    pub async fn replan_owner_change(
        &self,
        asked: &OwnerChange,
        on_draft: OnEditorDraft,
    ) -> Result<OwnerChange> {
        let now = self
            .plan_owner_change(&asked.page_id, &asked.owner, true, on_draft, None)
            .await?;
        match now {
            Some(now) if now.previous_owner == asked.previous_owner => Ok(now),
            _ => bail!(
                "The owner of page {} changed while the question waited, so nothing was changed: \
                 run the command again",
                asked.page_id
            ),
        }
    }

    /// Sends a planned owner change. Returns the version the page is still at
    /// when Confluence accepts the change without making a new one.
    ///
    /// # Errors
    ///
    /// When the page has another version than the change was planned on, when
    /// Confluence refuses the change, and when its answer names another owner
    /// than the one asked for.
    pub async fn send_owner_change(&self, change: &OwnerChange) -> Result<Option<u32>> {
        self.require_cloud("Changing the owner of a Confluence page", Gap::AccountIds)?;
        let id = &change.page_id;
        let url = self.page_url(id)?;
        let response = self
            .client
            .put_json(&url, &change.request)
            .await
            .context("Failed to change the owner of the Confluence page")?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence owner change non-success");
            // The page moved on between the read and this request.
            if is_version_conflict(status, &body) {
                return Err(AtlassianError::VersionConflict {
                    content_type: ConfluenceContentType::Page,
                    page_id: id.clone(),
                    based_on: change.based_on,
                    current: None,
                }
                .into());
            }
            return Err(
                anyhow::Error::new(AtlassianError::ApiRequestFailed { status, body }).context(
                    format!("Confluence did not change the owner of page {id}. {OWNER_RULES}"),
                ),
            );
        }

        // An answer that cannot be read does not undo the change.
        let Ok(answer) = AtlassianClient::parse_json::<OwnerAnswer>(
            response,
            "Failed to parse the answer to the owner change",
        )
        .await
        else {
            return Ok(None);
        };
        if let Some(named) = answer.owner_id.filter(|named| *named != change.owner) {
            bail!(
                "Confluence accepted the update of page {id}, but its answer names {named} as \
                 the owner, not {}: check the page's owner in Confluence. {OWNER_RULES}",
                change.owner
            );
        }
        Ok(answer
            .version
            .map(|held| held.number)
            .filter(|&held| held == change.based_on))
    }
}
