//! Confluence page templates: listing and reading them, and creating a page
//! from one.
//!
//! Confluence REST API v2 has no template API, so these use v1:
//! `GET /wiki/rest/api/template/page` (content templates),
//! `GET /wiki/rest/api/template/blueprint` (blueprint templates) and
//! `GET /wiki/rest/api/template/{id}`. A page is created from a template's
//! body as ADF, through [`ConfluenceApi::create_content`], and then given the
//! template's labels. See [`crate::atlassian::confluence_template`].
//!
//! Server and Data Center serve templates at another, experimental endpoint
//! and only in storage format, so under a personal access token each of these
//! is refused before anything is sent.

use std::collections::BTreeMap;

use anyhow::{Context, Result};

use super::server_dc::next_cursor;
use super::{check_labels_can_be_added, label_names, page_limit, ConfluenceApi, Gap};
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::attachment_refs::{refused_by, AttachmentRefs, RefusedBy};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_links::{check_body, LinkWrite};
use crate::atlassian::confluence_template::{
    declare_hint, fill_variables, render_template, undeclared_variables, undeclared_warning,
    ConfluenceTemplate, ConfluenceTemplatePage, TemplateBody, TemplateBodyEntry, TemplateBodyInput,
    TemplateEntry, TemplateFormat, TemplateKind,
};
use crate::atlassian::confluence_types::{
    ConfluenceContentType, ConfluenceListing, NewContentOptions, PageStatus,
};
use crate::atlassian::interrupt;
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::warnings;

/// Explains why deleting a template is permanent, shared by CLI prompts,
/// dry-run previews and MCP errors.
pub const TEMPLATE_DELETE_CONSEQUENCES: &str =
    "Templates do not go to the trash and cannot be restored.";

/// A validated request to create a Confluence content template
/// (`POST /wiki/rest/api/template`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTemplate {
    /// Display name of the new template.
    pub name: String,
    /// Optional description of the template.
    pub description: Option<String>,
    /// Space key for a space template, or `None` for a global template.
    pub space_key: Option<String>,
    /// Validated global labels to attach to the template.
    pub labels: Vec<String>,
    /// Validated body (`atlas_doc_format` or `storage`).
    pub body: TemplateBodyInput,
}

impl NewTemplate {
    /// API path for creating a content template.
    pub const PATH: &'static str = "/wiki/rest/api/template";

    /// Validates the inputs for creating a Confluence content template.
    ///
    /// # Errors
    ///
    /// Fails when `name` is empty, `space_key` is blank, any label cannot be
    /// added to Confluence, `body` holds an `attachment:` image, or `body`
    /// cannot be
    /// [prepared](TemplateBodyInput::prepared), which is done here so that
    /// a body built by hand is sent as one from [`TemplateBodyInput::parse`]
    /// is.
    pub fn new(
        name: &str,
        space_key: Option<&str>,
        description: Option<&str>,
        labels: &[String],
        body: TemplateBodyInput,
    ) -> Result<Self> {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("Template name must not be empty");
        }
        let space_key = match space_key {
            Some(key) => {
                let trimmed = key.trim();
                if trimmed.is_empty() {
                    anyhow::bail!("Space key must not be empty");
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let labels = validate_template_labels(labels)?;
        let body = body.prepared()?;
        body.attachment_refs()
            .check(&AttachmentRefs::default())
            .map_err(|err| refused_by(err.into(), RefusedBy::Template))?;
        Ok(Self {
            name: name.to_string(),
            description: description.map(str::to_string),
            space_key,
            labels,
            body,
        })
    }

    /// Serializes the `ContentTemplateCreate` JSON body.
    pub fn body(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "name": self.name,
            "templateType": "page",
            "body": self.body.to_json(),
        });
        if let Some(description) = &self.description {
            payload["description"] = serde_json::json!(description);
        }
        if !self.labels.is_empty() {
            payload["labels"] = serde_json::json!(serialize_template_labels(&self.labels));
        }
        if let Some(space_key) = &self.space_key {
            payload["space"] = serde_json::json!({"key": space_key});
        }
        payload
    }
}

/// Caller-supplied overrides for updating a Confluence content template.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TemplateUpdateInput {
    /// New template name. `None` keeps the current name.
    pub name: Option<String>,
    /// New template description (`Some("")` clears it). `None` keeps the
    /// current description.
    pub description: Option<String>,
    /// Replacement global labels (`Some(vec![])` clears labels). `None` keeps
    /// the current labels.
    pub labels: Option<Vec<String>>,
    /// New template body. `None` keeps the current body (in storage format).
    pub body: Option<TemplateBodyInput>,
}

impl TemplateUpdateInput {
    /// Validates the update inputs before any HTTP call is made.
    ///
    /// # Errors
    ///
    /// Fails when no field is set, when `name` is empty, or when any label
    /// cannot be added to Confluence.
    pub fn validate(&self) -> Result<()> {
        if self.name.is_none()
            && self.description.is_none()
            && self.labels.is_none()
            && self.body.is_none()
        {
            anyhow::bail!(
                "Provide at least one field to update: name, description, labels or body"
            );
        }
        if let Some(name) = &self.name {
            if name.trim().is_empty() {
                anyhow::bail!("Template name must not be empty");
            }
        }
        if let Some(labels) = &self.labels {
            validate_template_labels(labels)?;
        }
        Ok(())
    }
}

/// A merged, validated plan to update an existing Confluence content template
/// (`PUT /wiki/rest/api/template`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateUpdatePlan {
    /// The template as currently stored in Confluence.
    pub current: ConfluenceTemplate,
    /// Merged template name.
    pub name: String,
    /// Merged template description.
    pub description: String,
    /// Template type (`"page"`).
    pub template_type: String,
    /// Preserved space key (`None` for a global template).
    pub space_key: Option<String>,
    /// Merged labels (global as `"name"`, non-global as `"prefix:name"`).
    pub labels: Vec<String>,
    /// Merged body (`atlas_doc_format` or `storage`).
    pub body: TemplateBodyInput,
}

impl TemplateUpdatePlan {
    /// API path for updating a content template.
    pub const PATH: &'static str = "/wiki/rest/api/template";

    /// Serializes the `ContentTemplateUpdate` JSON body.
    pub fn body(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "templateId": self.current.id,
            "name": self.name,
            "templateType": self.template_type,
            "description": self.description,
            "labels": serialize_template_labels(&self.labels),
            "body": self.body.to_json(),
        });
        if let Some(space_key) = &self.space_key {
            payload["space"] = serde_json::json!({"key": space_key});
        }
        payload
    }

    /// Human-readable description of the template being updated.
    pub fn named(&self) -> String {
        format_template_target(&self.current)
    }
}

/// A validated plan to permanently delete a Confluence content template
/// (`DELETE /wiki/rest/api/template/{contentTemplateId}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateDeletePlan {
    /// The template that will be deleted.
    pub template: ConfluenceTemplate,
}

impl TemplateDeletePlan {
    /// Human-readable description of the template being deleted.
    pub fn named(&self) -> String {
        format_template_target(&self.template)
    }

    /// API path for deleting this template.
    ///
    /// # Errors
    ///
    /// Fails if the template ID cannot be encoded as a single path segment.
    pub fn path(&self) -> Result<String> {
        Ok(format!(
            "/wiki/rest/api/template/{}",
            path_segment("template ID", &self.template.id)?
        ))
    }

    /// Verifies that the template did not change or disappear while a
    /// confirmation prompt was waiting.
    ///
    /// # Errors
    ///
    /// Fails when the re-read failed or the template's name or space changed.
    pub fn recheck(&self, again: Result<Self>) -> Result<()> {
        let again = again.with_context(|| {
            format!(
                "{} could not be re-read after confirmation; refusing to delete",
                self.named()
            )
        })?;
        if again.template.name != self.template.name
            || again.template.space_key != self.template.space_key
        {
            anyhow::bail!(
                "Template {} changed while waiting for confirmation (now {}); refusing to delete",
                self.template.id,
                again.named()
            );
        }
        Ok(())
    }
}

/// Formats a template for prompts, dry runs and status messages.
fn format_template_target(template: &ConfluenceTemplate) -> String {
    match template.space_key.as_deref() {
        Some(space) => format!(
            "template {} ({:?}, space {space})",
            template.id, template.name
        ),
        None => format!("global template {} ({:?})", template.id, template.name),
    }
}

/// Validates user-supplied global template labels.
fn validate_template_labels(labels: &[String]) -> Result<Vec<String>> {
    if labels.is_empty() {
        return Ok(Vec::new());
    }
    let names = label_names(labels)?;
    check_labels_can_be_added(&names)?;
    Ok(names)
}

/// Serializes listed template labels (`"name"` or `"prefix:name"`) into the
/// JSON array expected by `POST`/`PUT /wiki/rest/api/template`.
fn serialize_template_labels(labels: &[String]) -> Vec<serde_json::Value> {
    labels
        .iter()
        .map(|label| match label.split_once(':') {
            Some((prefix, name)) => serde_json::json!({"prefix": prefix, "name": name}),
            None => serde_json::json!({"prefix": "global", "name": label}),
        })
        .collect()
}

/// Refuses blueprint templates on write operations (`PUT`/`DELETE`), which
/// Confluence REST API v1 does not allow.
fn refuse_blueprint(template: &ConfluenceTemplate, verb: &str) -> Result<()> {
    if template.template_type.eq_ignore_ascii_case("blueprint") {
        anyhow::bail!(
            "Cannot {verb} blueprint template {} ({:?}): Confluence only allows modifying \
             content templates",
            template.id,
            template.name
        );
    }
    Ok(())
}

/// A page about to be created from a template: the template, and its body
/// with its variables filled. Made by [`ConfluenceApi::template_page`].
#[derive(Debug)]
pub struct TemplatePage {
    /// The template.
    pub template: ConfluenceTemplate,
    /// The body of the page.
    pub adf: ValidatedAdfDocument,
    /// The variables given no value, which show as their names in braces.
    pub unfilled: Vec<String>,
    /// The template's global labels, which the page is given, checked as a
    /// label add checks them.
    pub labels: Vec<String>,
}

/// The offset a template listing's cursor names.
fn template_cursor_offset(cursor: Option<&str>) -> Result<u64> {
    let Some(cursor) = cursor.filter(|cursor| !cursor.trim().is_empty()) else {
        return Ok(0);
    };
    cursor.trim().parse::<u64>().map_err(|_| {
        anyhow::anyhow!(
            "Invalid cursor {cursor:?}: a template listing's cursor is the offset (a number) \
             that the previous listing returned"
        )
    })
}

/// The warning for a template label that is not global, which a page
/// created from the template is not given.
pub(crate) fn personal_label_warning(label: &str) -> String {
    format!("template label \"{label}\" is not a global label, so the page is not given it")
}

/// The warning for a template variable given no value.
pub(crate) fn unfilled_warning(name: &str) -> String {
    format!(
        "template variable \"{name}\" was given no value, so the page shows {{{name}}} in its \
         place"
    )
}

impl ConfluenceApi {
    /// Lists one page of `kind` templates: the global ones, or those of
    /// space `space_key`. `cursor` is the offset a previous page returned;
    /// `limit` is the most to return, `0` for every one.
    ///
    /// `GET /wiki/rest/api/template/page` or `.../template/blueprint`, with
    /// `spaceKey` for a space's.
    pub async fn list_templates(
        &self,
        kind: TemplateKind,
        space_key: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceTemplatePage> {
        self.require_cloud("Listing Confluence templates", Gap::ResponseShape)?;
        let start = template_cursor_offset(cursor)?;
        let mut url = self.client.confluence_rest_url(&format!(
            "{}?limit={}",
            kind.listing_path(),
            page_limit(limit)
        ));
        if let Some(space_key) = space_key {
            let space_key = space_key.trim();
            if space_key.is_empty() {
                anyhow::bail!("Space key must not be empty");
            }
            url.push_str("&spaceKey=");
            url.push_str(&query_value(space_key));
        }
        if start > 0 {
            url.push_str(&format!("&start={start}"));
        }

        if limit == 0 {
            let entries: Vec<TemplateEntry> = self.drain_listing(url, kind.noun()).await?;
            return Ok(ConfluenceTemplatePage {
                results: entries.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }
        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch {}", kind.noun()))?;
        let listing: ConfluenceListing<TemplateEntry> = AtlassianClient::ensure_success(response)
            .await?
            .json()
            .await
            .with_context(|| format!("Failed to parse the {} response", kind.noun()))?;
        let next = listing.links.and_then(|links| links.next);
        let next_cursor = next_cursor(next.as_deref(), start, listing.results.len());
        Ok(ConfluenceTemplatePage {
            results: listing.results.into_iter().map(Into::into).collect(),
            next_cursor,
        })
    }

    /// Reads template `id` with its body in `representation`.
    ///
    /// `GET /wiki/rest/api/template/{id}?expand=body.{representation}`.
    pub async fn get_template(
        &self,
        id: &str,
        representation: TemplateBody,
    ) -> Result<(ConfluenceTemplate, String)> {
        let gap = match representation {
            TemplateBody::Adf => Gap::RichText,
            TemplateBody::Storage => Gap::ResponseShape,
        };
        self.require_cloud("Reading a Confluence template", gap)?;
        let mut entry = self.fetch_template(id, representation.as_str()).await?;
        let body = entry
            .body
            .take()
            .and_then(|body| body.value(representation))
            .with_context(|| {
                format!(
                    "Confluence returned template {id} without its body in {}",
                    representation.as_str()
                )
            })?;
        Ok((entry.into(), body))
    }

    /// Reads template `id` with its ADF body, and the names of the variables
    /// its storage body uses without declaring (see [`undeclared_variables`]),
    /// which Confluence leaves out of the ADF.
    ///
    /// `GET /wiki/rest/api/template/{id}?expand=body.atlas_doc_format,body.storage`.
    pub async fn get_template_adf(
        &self,
        id: &str,
    ) -> Result<(ConfluenceTemplate, String, Vec<String>)> {
        self.require_cloud("Reading a Confluence template", Gap::RichText)?;
        let expand = format!(
            "{},{}",
            TemplateBody::Adf.as_str(),
            TemplateBody::Storage.as_str()
        );
        let mut entry = self.fetch_template(id, &expand).await?;
        let (adf, storage) = entry
            .body
            .take()
            .map(TemplateBodyEntry::adf_and_storage)
            .unwrap_or_default();
        let adf = adf.with_context(|| {
            format!(
                "Confluence returned template {id} without its body in {}",
                TemplateBody::Adf.as_str()
            )
        })?;
        let undeclared = storage
            .as_deref()
            .map(undeclared_variables)
            .unwrap_or_default();
        Ok((entry.into(), adf, undeclared))
    }

    /// `GET /wiki/rest/api/template/{id}` expanding `body.{bodies}`, a
    /// comma-separated list of representations.
    async fn fetch_template(&self, id: &str, bodies: &str) -> Result<TemplateEntry> {
        let expand = bodies
            .split(',')
            .map(|body| format!("body.{body}"))
            .collect::<Vec<_>>()
            .join(",");
        let url = self.client.confluence_rest_url(&format!(
            "template/{}?expand={expand}",
            path_segment("template ID", id)?,
        ));
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the Confluence template")?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to read Confluence template {id}"))?;
        AtlassianClient::parse_json(response, "Failed to parse the Confluence template").await
    }

    /// Reads template `id` and renders its body in `format` (see
    /// [`render_template`]). A variable the template's storage body uses
    /// without declaring, which Confluence leaves out of the ADF, is reported
    /// through [`warnings::report`] when `format` is JFM or ADF.
    pub async fn read_template(&self, id: &str, format: TemplateFormat) -> Result<String> {
        let body = match format.representation() {
            TemplateBody::Adf => {
                let (template, body, undeclared) = self.get_template_adf(id).await?;
                if !undeclared.is_empty() {
                    warnings::report(undeclared_warning(id, &template.name, &undeclared));
                }
                body
            }
            TemplateBody::Storage => self.get_template(id, TemplateBody::Storage).await?.1,
        };
        render_template(format, &body)
    }

    /// Reads template `id`'s metadata without expanding its body.
    ///
    /// `GET /wiki/rest/api/template/{id}`.
    async fn get_template_metadata(&self, id: &str) -> Result<ConfluenceTemplate> {
        let url = self
            .client
            .confluence_rest_url(&format!("template/{}", path_segment("template ID", id)?));
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the Confluence template")?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to read Confluence template {id}"))?;
        let entry: TemplateEntry =
            AtlassianClient::parse_json(response, "Failed to parse the Confluence template")
                .await?;
        Ok(entry.into())
    }

    /// Creates a new Confluence content template (`POST /wiki/rest/api/template`).
    ///
    /// # Errors
    ///
    /// Refused under a personal access token (Server/DC), or fails if
    /// Confluence rejects the request.
    pub async fn create_template(&self, new: &NewTemplate) -> Result<ConfluenceTemplate> {
        let gap = match new.body.representation {
            TemplateBody::Adf => Gap::RichText,
            TemplateBody::Storage => Gap::ResponseShape,
        };
        self.require_cloud("Creating a Confluence template", gap)?;
        let url = self.client.confluence_rest_url("template");
        let response = self
            .client
            .post_json(&url, &new.body())
            .await
            .context("Failed to send the create Confluence template request")?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to create Confluence template {:?}", new.name))?;
        let entry: TemplateEntry = AtlassianClient::parse_json(
            response,
            "Failed to parse the created Confluence template",
        )
        .await?;
        Ok(entry.into())
    }

    /// Reads template `id` and merges `input` onto it, producing a
    /// [`TemplateUpdatePlan`] ready for dry-run inspection or
    /// [`Self::send_template_update`].
    ///
    /// When `input.body` is `None`, the current template's body is read in
    /// `storage` format so macros and template variables are kept, with the
    /// declarations of the variables it uses without declaring added (see
    /// [`declare_variables`](crate::atlassian::confluence_template::declare_variables)).
    /// A given body is [prepared](TemplateBodyInput::prepared) too.
    ///
    /// # Errors
    ///
    /// Refused under a personal access token (Server/DC), when `input` is
    /// invalid, when `id` is a blueprint template, or when reading the template
    /// fails.
    pub async fn plan_template_update(
        &self,
        id: &str,
        input: &TemplateUpdateInput,
    ) -> Result<TemplateUpdatePlan> {
        let gap = match input.body.as_ref().map(|b| b.representation) {
            Some(TemplateBody::Adf) => Gap::RichText,
            Some(TemplateBody::Storage) | None => Gap::ResponseShape,
        };
        self.require_cloud("Updating a Confluence template", gap)?;
        input.validate()?;
        let (current, body) = if let Some(new_body) = &input.body {
            let new_body = new_body.clone().prepared()?;
            // An `attachment:` image the template holds may be written back.
            let refs = new_body.attachment_refs();
            if !refs.is_empty() {
                let (_, held) = self.get_template(id, new_body.representation).await?;
                let held = TemplateBodyInput {
                    representation: new_body.representation,
                    value: held,
                };
                refs.check(&held.attachment_refs())
                    .map_err(|err| refused_by(err.into(), RefusedBy::Template))?;
            }
            (self.get_template_metadata(id).await?, new_body)
        } else {
            let (template, storage) = self.get_template(id, TemplateBody::Storage).await?;
            (template, TemplateBodyInput::storage(storage).prepared()?)
        };
        refuse_blueprint(&current, "update")?;
        let name = input
            .name
            .as_deref()
            .map_or_else(|| current.name.clone(), |n| n.trim().to_string());
        let description = input
            .description
            .clone()
            .unwrap_or_else(|| current.description.clone());
        let labels = match &input.labels {
            Some(labels) => validate_template_labels(labels)?,
            None => current.labels.clone(),
        };
        let template_type = if current.template_type.is_empty() {
            "page".to_string()
        } else {
            current.template_type.clone()
        };
        let space_key = current.space_key.clone();
        Ok(TemplateUpdatePlan {
            current,
            name,
            description,
            template_type,
            space_key,
            labels,
            body,
        })
    }

    /// Sends a [`TemplateUpdatePlan`] via `PUT /wiki/rest/api/template`.
    ///
    /// # Errors
    ///
    /// Refused under a personal access token (Server/DC), or fails if
    /// Confluence rejects the update.
    pub async fn send_template_update(
        &self,
        plan: &TemplateUpdatePlan,
    ) -> Result<ConfluenceTemplate> {
        let gap = match plan.body.representation {
            TemplateBody::Adf => Gap::RichText,
            TemplateBody::Storage => Gap::ResponseShape,
        };
        self.require_cloud("Updating a Confluence template", gap)?;
        let url = self.client.confluence_rest_url("template");
        let response = self
            .client
            .put_json(&url, &plan.body())
            .await
            .context("Failed to send the update Confluence template request")?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to update Confluence template {}", plan.current.id))?;
        let entry: TemplateEntry = AtlassianClient::parse_json(
            response,
            "Failed to parse the updated Confluence template",
        )
        .await?;
        Ok(entry.into())
    }

    /// Reads template `id` and prepares a [`TemplateDeletePlan`], refusing
    /// blueprint templates before anything is deleted.
    ///
    /// # Errors
    ///
    /// Refused under a personal access token (Server/DC), when `id` is invalid
    /// or not found, or when `id` is a blueprint template.
    pub async fn plan_template_delete(&self, id: &str) -> Result<TemplateDeletePlan> {
        self.require_cloud("Deleting a Confluence template", Gap::ResponseShape)?;
        let template = self.get_template_metadata(id).await?;
        refuse_blueprint(&template, "delete")?;
        Ok(TemplateDeletePlan { template })
    }

    /// Permanently deletes the template in `plan` via
    /// `DELETE /wiki/rest/api/template/{contentTemplateId}`.
    ///
    /// # Errors
    ///
    /// Refused under a personal access token (Server/DC), or fails if
    /// Confluence rejects the deletion.
    pub async fn send_template_delete(&self, plan: &TemplateDeletePlan) -> Result<()> {
        self.require_cloud("Deleting a Confluence template", Gap::ResponseShape)?;
        let url = self.client.confluence_rest_url(&format!(
            "template/{}",
            path_segment("template ID", &plan.template.id)?
        ));
        let response = self
            .client
            .delete(&url)
            .await
            .context("Failed to send the delete Confluence template request")?;
        AtlassianClient::ensure_success(response)
            .await
            .with_context(|| {
                format!("Failed to delete Confluence template {}", plan.template.id)
            })?;
        Ok(())
    }

    /// Reads template `id` and fills its variables with `values`, ready for
    /// [`Self::create_from_template`]. Each variable given no value is
    /// reported through [`warnings::report`].
    ///
    /// Its global labels are checked as a label add checks them, so that a
    /// label Confluence would refuse or split stops the create before the
    /// page is made. Each other label (such as a personal `my` label) is left
    /// off the page, with a warning.
    ///
    /// # Errors
    ///
    /// Fails when `values` names a variable the template does not have, when
    /// its body is not valid ADF or holds a link a create would store wrongly,
    /// and when a global label cannot be added.
    pub async fn template_page(
        &self,
        id: &str,
        values: &BTreeMap<String, String>,
    ) -> Result<TemplatePage> {
        self.require_cloud("Creating a page from a Confluence template", Gap::RichText)?;
        let (template, body, undeclared) = self.get_template_adf(id).await?;
        let doc = AdfDocument::from_json_str(&body)
            .with_context(|| format!("Failed to parse the body of template {id}"))?;
        if let Some(name) = values.keys().find(|name| undeclared.contains(name)) {
            anyhow::bail!(
                "Template variable \"{name}\" cannot be filled: template {id}'s storage body uses \
                 it without declaring it, so Confluence leaves it out of the template's ADF. \
                 {}; then try again",
                declare_hint(id, &template.name)
            );
        }
        let filled = fill_variables(doc, values)?;
        let adf = ValidatedAdfDocument::try_new(filled.doc)
            .map_err(|err| refused_by(err.into(), RefusedBy::Template))
            .with_context(|| format!("The body of template {id} is not valid ADF"))?;
        check_body(&adf, LinkWrite::Create)?;
        let (global, other): (Vec<String>, Vec<String>) = template
            .labels
            .iter()
            .cloned()
            .partition(|label| !label.contains(':'));
        let labels = label_names(&global)
            .and_then(|names| check_labels_can_be_added(&names).map(|()| names))
            .with_context(|| format!("The labels of template {id} cannot be given to a page"))?;
        for label in &other {
            warnings::report(personal_label_warning(label));
        }
        if !undeclared.is_empty() {
            warnings::report(undeclared_warning(id, &template.name, &undeclared));
        }
        for name in &filled.unfilled {
            warnings::report(unfilled_warning(name));
        }
        Ok(TemplatePage {
            template,
            adf,
            unfilled: filled.unfilled,
            labels,
        })
    }

    /// Creates a published page in space `space_key` titled `title` (under
    /// `parent_id`, when given) with `page`'s body, then adds the template's
    /// labels to it. Returns the new page's ID. A cancel does not stop the
    /// labels, which would leave the new page without them.
    /// [`Self::create_from_template_with`] creates a private page, a page at
    /// the root level of its space, or a live doc.
    ///
    /// # Errors
    ///
    /// When the labels cannot be added, the error names the page, which was
    /// created.
    pub async fn create_from_template(
        &self,
        page: &TemplatePage,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
    ) -> Result<String> {
        self.create_from_template_with(
            page,
            space_key,
            title,
            parent_id,
            NewContentOptions::default(),
        )
        .await
    }

    /// [`Self::create_from_template`] for a page created with `options`.
    ///
    /// # Errors
    ///
    /// As [`Self::create_from_template`].
    pub async fn create_from_template_with(
        &self,
        page: &TemplatePage,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
        options: NewContentOptions,
    ) -> Result<String> {
        let id = self
            .create_content_with(
                ConfluenceContentType::Page,
                space_key,
                title,
                &page.adf,
                parent_id,
                PageStatus::Current,
                options,
            )
            .await?;
        if !page.labels.is_empty() {
            let labelled = interrupt::run_to_end(self.add_labels(&id, &page.labels)).await;
            labelled.with_context(|| {
                format!(
                    "Created page {id} from template {}, but failed to add the template's \
                         labels to it",
                    page.template.id
                )
            })?;
        }
        Ok(id)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::confluence_deployment::ConfluenceServerDcUnsupported;
    use crate::atlassian::confluence_template::{
        declared_warning, TEMPLATE_EXTENSION_TYPE, VARIABLE_EXTENSION_KEY,
    };
    use crate::atlassian::interrupt::test_support::cancelled;

    fn cloud(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    fn pat(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::with_auth(
                &server.uri(),
                &AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap(),
        )
    }

    fn entry(id: &str, space: Option<&str>) -> Value {
        let mut entry = json!({
            "templateId": id,
            "name": format!("Template {id}"),
            "description": "About it",
            "templateType": "page",
            "labels": [{"prefix": "global", "name": "meeting", "id": "1"}]
        });
        if let Some(key) = space {
            entry["space"] = json!({"id": 1, "key": key});
        }
        entry
    }

    fn adf_body(content: &Value) -> String {
        json!({"type": "doc", "version": 1, "content": content}).to_string()
    }

    fn variable(name: &str) -> Value {
        json!({"type": "inlineExtension", "attrs": {
            "extensionType": TEMPLATE_EXTENSION_TYPE,
            "extensionKey": VARIABLE_EXTENSION_KEY,
            "parameters": {"name": name, "type": "text"}
        }})
    }

    async fn mount_template(server: &MockServer, id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/rest/api/template/{id}")))
            .and(query_param("expand", "body.atlas_doc_format,body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn template_with(content: &Value, labels: Value) -> Value {
        let mut template = entry("77", Some("ENG"));
        template["labels"] = labels;
        template["body"] = json!({"atlas_doc_format": {
            "value": adf_body(content), "representation": "atlas_doc_format"
        }});
        template
    }

    /// Every request the server received, as `METHOD path?query`.
    async fn requests(server: &MockServer) -> Vec<String> {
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

    #[tokio::test]
    async fn list_templates_lists_one_page_of_global_content_templates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param("limit", "2"))
            .and(query_param_is_missing("spaceKey"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("1", None), entry("2", None)],
                "start": 0, "limit": 2, "size": 2,
                "_links": {"next": "/rest/api/template/page?limit=2&start=2"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Content, None, None, 2)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 2);
        assert_eq!(page.results[0].id, "1");
        assert_eq!(page.results[0].space_key, None);
        assert_eq!(page.results[0].labels, ["meeting"]);
        assert_eq!(page.next_cursor.as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn list_templates_lists_a_space_s_blueprints_from_a_cursor() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/blueprint"))
            .and(query_param("spaceKey", "A&B"))
            .and(query_param("start", "5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("u-1", Some("A&B"))],
                "_links": {}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Blueprint, Some(" A&B "), Some("5"), 25)
            .await
            .unwrap();
        assert_eq!(page.results[0].space_key.as_deref(), Some("A&B"));
        assert_eq!(page.next_cursor, None);
        assert_eq!(
            requests(&server).await,
            ["GET /wiki/rest/api/template/blueprint?limit=25&spaceKey=A%26B&start=5"]
        );
    }

    #[tokio::test]
    async fn list_templates_with_limit_zero_follows_every_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("1", Some("ENG"))],
                "_links": {"next": "/rest/api/template/page?spaceKey=ENG&limit=250&start=1"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param("start", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("2", Some("ENG"))],
                "_links": {}
            })))
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Content, Some("ENG"), None, 0)
            .await
            .unwrap();
        let ids: Vec<&str> = page.results.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert_eq!(page.next_cursor, None);
        assert_eq!(
            requests(&server).await,
            [
                "GET /wiki/rest/api/template/page?limit=250&spaceKey=ENG",
                "GET /wiki/rest/api/template/page?spaceKey=ENG&limit=250&start=1"
            ]
        );
    }

    #[tokio::test]
    async fn list_templates_reads_an_empty_cursor_as_the_start() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Content, None, Some(" "), 25)
            .await
            .unwrap();
        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn template_page_gives_only_the_global_labels() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]);
        mount_template(
            &server,
            "77",
            template_with(
                &content,
                json!([
                    {"prefix": "global", "name": "meeting"},
                    {"prefix": "my", "name": "todo"},
                    {"prefix": "global", "name": "Meeting"}
                ]),
            ),
        )
        .await;
        let (page, reported) =
            warnings::collect(cloud(&server).template_page("77", &BTreeMap::new())).await;
        let page = page.unwrap();
        assert_eq!(page.template.labels, ["meeting", "my:todo", "Meeting"]);
        assert_eq!(page.labels, ["meeting"]);
        assert_eq!(reported, [personal_label_warning("my:todo")]);
        assert_eq!(
            reported[0],
            "template label \"my:todo\" is not a global label, so the page is not given it"
        );
    }

    #[tokio::test]
    async fn template_page_refuses_a_label_confluence_would_not_add() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]);
        mount_template(
            &server,
            "77",
            template_with(&content, json!([{"prefix": "global", "name": "two words"}])),
        )
        .await;
        let err = cloud(&server)
            .template_page("77", &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "The labels of template 77 cannot be given to a page"
        );
        assert!(format!("{err:#}").contains("\"two words\""), "{err:#}");
        assert_eq!(requests(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn list_templates_refuses_bad_input_before_sending() {
        let server = MockServer::start().await;
        let api = cloud(&server);
        let err = api
            .list_templates(TemplateKind::Content, None, Some("abc"), 25)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Invalid cursor \"abc\": a template listing's cursor is the offset (a number) that \
             the previous listing returned"
        );
        let err = api
            .list_templates(TemplateKind::Content, Some("  "), None, 25)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Space key must not be empty");
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn list_templates_reports_a_failed_or_unreadable_listing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/blueprint"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let api = cloud(&server);
        let err = api
            .list_templates(TemplateKind::Content, None, None, 25)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to parse the Confluence content templates response"
        );
        let err = api
            .list_templates(TemplateKind::Blueprint, None, None, 25)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("500"), "{err:#}");
    }

    #[tokio::test]
    async fn get_template_reads_the_body_asked_for() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut template = entry("77", Some("ENG"));
                template["body"] =
                    json!({"storage": {"value": "<p>Hi</p>", "representation": "storage"}});
                template
            }))
            .expect(1)
            .mount(&server)
            .await;
        let (template, body) = cloud(&server)
            .get_template("77", TemplateBody::Storage)
            .await
            .unwrap();
        assert_eq!(template.name, "Template 77");
        assert_eq!(template.space_key.as_deref(), Some("ENG"));
        assert_eq!(body, "<p>Hi</p>");
    }

    #[tokio::test]
    async fn get_template_fails_without_the_body_or_the_template() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.atlas_doc_format"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry("77", None)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/404"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;
        let api = cloud(&server);
        let err = api.get_template("77", TemplateBody::Adf).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Confluence returned template 77 without its body in atlas_doc_format"
        );
        let err = api
            .get_template("404", TemplateBody::Adf)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to read Confluence template 404");
        let err = api
            .get_template("a/b", TemplateBody::Adf)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Invalid template ID"), "{err}");
    }

    #[tokio::test]
    async fn template_calls_are_refused_under_a_personal_access_token() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let refused =
            |err: anyhow::Error| *err.downcast_ref::<ConfluenceServerDcUnsupported>().unwrap();
        let err = api
            .list_templates(TemplateKind::Content, None, None, 25)
            .await
            .unwrap_err();
        assert_eq!(refused(err).what, "Listing Confluence templates");
        assert_eq!(
            refused(
                api.list_templates(TemplateKind::Blueprint, None, None, 0)
                    .await
                    .unwrap_err()
            )
            .gap,
            Gap::ResponseShape
        );
        let err = api.get_template("77", TemplateBody::Adf).await.unwrap_err();
        assert_eq!(refused(err).gap, Gap::RichText);
        let err = api
            .get_template("77", TemplateBody::Storage)
            .await
            .unwrap_err();
        assert_eq!(refused(err).what, "Reading a Confluence template");
        let err = api.template_page("77", &BTreeMap::new()).await.unwrap_err();
        assert_eq!(
            refused(err).what,
            "Creating a page from a Confluence template"
        );
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn template_page_fills_the_body_and_reports_what_is_left() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "By "}, variable("who"), variable("when")
        ]}]);
        mount_template(&server, "77", template_with(&content, json!([]))).await;
        let values = BTreeMap::from([("who".to_string(), "Ann".to_string())]);
        let (page, reported) = warnings::collect(cloud(&server).template_page("77", &values)).await;
        let page = page.unwrap();
        assert_eq!(page.unfilled, ["when"]);
        assert_eq!(reported, [unfilled_warning("when")]);
        assert_eq!(
            reported[0],
            "template variable \"when\" was given no value, so the page shows {when} in its place"
        );
        assert_eq!(
            serde_json::to_value(&*page.adf).unwrap()["content"][0]["content"],
            json!([
                {"type": "text", "text": "By "},
                {"type": "text", "text": "Ann"},
                {"type": "text", "text": "{when}"}
            ])
        );
    }

    /// A template as Confluence serves a REST-created one: its storage body
    /// uses `<at:var>` with no declaration, and its ADF has no variable.
    fn undeclared_template() -> Value {
        let content =
            json!([{"type": "paragraph", "content": [{"type": "text", "text": "Date: "}]}]);
        let mut template = template_with(&content, json!([]));
        template["body"]["storage"] = json!({
            "value": "<p>Date: <at:var at:name=\"date\" /></p>", "representation": "storage"
        });
        template
    }

    #[tokio::test]
    async fn template_page_refuses_a_value_for_an_undeclared_variable() {
        let server = MockServer::start().await;
        mount_template(&server, "77", undeclared_template()).await;
        let values = BTreeMap::from([("date".to_string(), "1".to_string())]);
        let err = cloud(&server)
            .template_page("77", &values)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.starts_with("Template variable \"date\" cannot be filled: template 77's"),
            "{message}"
        );
        assert!(message.contains("without declaring it"), "{message}");
        assert!(
            message.contains("`confluence template update 77 --name 'Template 77'`"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn template_page_warns_that_an_undeclared_variable_is_blank() {
        let server = MockServer::start().await;
        mount_template(&server, "77", undeclared_template()).await;
        let (page, reported) =
            warnings::collect(cloud(&server).template_page("77", &BTreeMap::new())).await;
        assert!(page.unwrap().unfilled.is_empty());
        assert_eq!(
            reported,
            [undeclared_warning(
                "77",
                "Template 77",
                &["date".to_string()]
            )]
        );
        assert!(reported[0].starts_with(
            "template variable date is used but not declared in template 77's storage body"
        ));
    }

    #[tokio::test]
    async fn read_template_warns_that_an_undeclared_variable_is_missing() {
        let server = MockServer::start().await;
        mount_template(&server, "77", undeclared_template()).await;
        let api = cloud(&server);
        for format in [TemplateFormat::Jfm, TemplateFormat::Adf] {
            let (rendered, reported) = warnings::collect(api.read_template("77", format)).await;
            assert!(rendered.unwrap().contains("Date: "));
            assert_eq!(
                reported,
                [undeclared_warning(
                    "77",
                    "Template 77",
                    &["date".to_string()]
                )]
            );
        }
    }

    #[tokio::test]
    async fn read_template_keeps_a_declared_variable_without_a_warning() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "Date: "}, variable("date")
        ]}]);
        let mut template = template_with(&content, json!([]));
        template["body"]["storage"] = json!({
            "value": "<at:declarations><at:string at:name=\"date\" /></at:declarations>\
                      <p>Date: <at:var at:name=\"date\" /></p>",
            "representation": "storage"
        });
        mount_template(&server, "77", template).await;
        let (rendered, reported) =
            warnings::collect(cloud(&server).read_template("77", TemplateFormat::Jfm)).await;
        assert!(rendered.unwrap().contains("key=variable"));
        assert!(reported.is_empty(), "{reported:?}");
        let values = BTreeMap::from([("date".to_string(), "1".to_string())]);
        let page = cloud(&server).template_page("77", &values).await.unwrap();
        assert!(page.unfilled.is_empty());
    }

    #[tokio::test]
    async fn get_template_adf_needs_the_adf_body_but_not_the_storage_body() {
        let server = MockServer::start().await;
        mount_template(&server, "77", entry("77", None)).await;
        let err = cloud(&server).get_template_adf("77").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Confluence returned template 77 without its body in atlas_doc_format"
        );
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph"}]);
        mount_template(&server, "77", template_with(&content, json!([]))).await;
        let (_, _, undeclared) = cloud(&server).get_template_adf("77").await.unwrap();
        assert!(undeclared.is_empty());
    }

    #[tokio::test]
    async fn a_metadata_only_update_declares_the_variables_of_the_stored_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut template = entry("77", Some("ENG"));
                template["body"] = json!({"storage": {
                    "value": "<p><at:var at:name=\"date\" /></p>", "representation": "storage"
                }});
                template
            }))
            .mount(&server)
            .await;
        let input = TemplateUpdateInput {
            description: Some("new".to_string()),
            ..TemplateUpdateInput::default()
        };
        let (plan, reported) =
            warnings::collect(cloud(&server).plan_template_update("77", &input)).await;
        assert_eq!(
            plan.unwrap().body.value,
            "<at:declarations><at:string at:name=\"date\" /></at:declarations>\
             <p><at:var at:name=\"date\" /></p>"
        );
        assert_eq!(reported, [declared_warning(&["date".to_string()])]);
    }

    #[test]
    fn a_template_built_by_hand_is_prepared_like_a_parsed_one() {
        let by_hand = |representation, value: &str| TemplateBodyInput {
            representation,
            value: value.to_string(),
        };
        let storage = by_hand(TemplateBody::Storage, "<p><at:var at:name=\"a\" /></p>");
        let new = NewTemplate::new("T", None, None, &[], storage).unwrap();
        assert_eq!(
            new.body.value,
            "<at:declarations><at:string at:name=\"a\" /></at:declarations>\
             <p><at:var at:name=\"a\" /></p>"
        );
        assert_eq!(
            new.body()["body"]["storage"]["value"],
            Value::String(new.body.value)
        );
        let mut untyped = variable("who");
        untyped["attrs"]["parameters"] = json!({"name": "who"});
        let adf = by_hand(
            TemplateBody::Adf,
            &adf_body(&json!([{"type": "paragraph", "content": [untyped]}])),
        );
        let new = NewTemplate::new("T", None, None, &[], adf).unwrap();
        assert!(
            new.body.value.contains("\"type\":\"text\""),
            "{}",
            new.body.value
        );
        let nameless = json!([{"type": "paragraph", "content": [{"type": "inlineExtension", "attrs": {
            "extensionType": TEMPLATE_EXTENSION_TYPE,
            "extensionKey": VARIABLE_EXTENSION_KEY
        }}]}]);
        let err = NewTemplate::new(
            "T",
            None,
            None,
            &[],
            by_hand(TemplateBody::Adf, &adf_body(&nameless)),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("with no `parameters.name`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_update_prepares_the_body_it_is_given() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param_is_missing("expand"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry("77", None)))
            .mount(&server)
            .await;
        let input = TemplateUpdateInput {
            body: Some(TemplateBodyInput {
                representation: TemplateBody::Storage,
                value: "<p><at:var at:name=\"d\" /></p>".to_string(),
            }),
            ..TemplateUpdateInput::default()
        };
        let plan = cloud(&server)
            .plan_template_update("77", &input)
            .await
            .unwrap();
        assert!(
            plan.body.value.starts_with("<at:declarations>"),
            "{}",
            plan.body.value
        );
        assert_eq!(
            plan.body()["body"]["storage"]["value"],
            Value::String(plan.body.value)
        );
    }

    #[tokio::test]
    async fn template_page_refuses_an_unusable_body() {
        let server = MockServer::start().await;
        let mut not_json = entry("1", None);
        not_json["body"] = json!({"atlas_doc_format": {"value": "nope"}});
        mount_template(&server, "1", not_json).await;
        let invalid = json!([{"type": "panel", "attrs": {"panelType": "info"}, "content": [
            {"type": "expand", "content": [{"type": "paragraph"}]}
        ]}]);
        mount_template(&server, "2", template_with(&invalid, json!([]))).await;
        let plain = json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]);
        mount_template(&server, "3", template_with(&plain, json!([]))).await;
        let api = cloud(&server);
        let none = BTreeMap::new();
        let err = api.template_page("1", &none).await.unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse the body of template 1");
        let err = api.template_page("2", &none).await.unwrap_err();
        assert_eq!(err.to_string(), "The body of template 2 is not valid ADF");
        let values = BTreeMap::from([("x".to_string(), "y".to_string())]);
        let err = api.template_page("3", &values).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "The template has no variable named x: the template has no variables"
        );
    }

    /// Mocks a page create in space `ENG` (ID `98765`) answering `54321`.
    async fn mount_create(server: &MockServer) {
        crate::test_support::mount_title_lookup(server, "98765", json!([])).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "54321"})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn create_from_template_creates_the_page_and_adds_the_labels() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        mount_template(
            &server,
            "77",
            template_with(
                &content,
                json!([{"prefix": "global", "name": "meeting"}, {"prefix": "global", "name": "notes"}]),
            ),
        )
        .await;
        mount_create(&server).await;
        crate::test_support::mount_parent(&server, "11111", "current", 98765, "ENG").await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .and(body_json(json!([
                {"prefix": "global", "name": "meeting"},
                {"prefix": "global", "name": "notes"}
            ])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let id = api
            .create_from_template(&page, "ENG", "From a template", Some("11111"))
            .await
            .unwrap();
        assert_eq!(id, "54321");
        let received = server.received_requests().await.unwrap();
        let create = received
            .iter()
            .find(|r| r.url.path() == "/wiki/api/v2/pages")
            .unwrap();
        let sent: Value = serde_json::from_slice(&create.body).unwrap();
        assert_eq!(sent["spaceId"], "98765");
        assert_eq!(sent["title"], "From a template");
        assert_eq!(sent["parentId"], "11111");
        assert_eq!(sent["status"], "current");
        assert_eq!(sent["body"]["representation"], "atlas_doc_format");
        let body: Value = serde_json::from_str(sent["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(body["content"], content);
    }

    /// rust-works/jiraiya#582: labelling the new page is the second step of
    /// one change, so a cancel does not leave labels off it, even those that
    /// take more than one request.
    #[tokio::test]
    async fn a_cancelled_create_from_template_still_adds_every_label() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        let labels: Vec<Value> = (1..=25)
            .map(|n| json!({"prefix": "global", "name": format!("l{n}")}))
            .collect();
        mount_template(&server, "77", template_with(&content, json!(labels))).await;
        mount_create(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(2)
            .mount(&server)
            .await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();

        let id = interrupt::scope(
            cancelled(),
            api.create_from_template(&page, "ENG", "From a template", None),
        )
        .await
        .unwrap();

        assert_eq!(id, "54321");
    }

    #[tokio::test]
    async fn create_from_template_without_labels_adds_none() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        mount_template(&server, "77", template_with(&content, json!([]))).await;
        mount_create(&server).await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let id = api
            .create_from_template(&page, "ENG", "From a template", None)
            .await
            .unwrap();
        assert_eq!(id, "54321");
        assert!(!requests(&server).await.iter().any(|r| r.contains("/label")));
    }

    #[tokio::test]
    async fn create_from_template_names_the_page_when_the_labels_fail() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        mount_template(
            &server,
            "77",
            template_with(&content, json!([{"prefix": "global", "name": "meeting"}])),
        )
        .await;
        mount_create(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .respond_with(ResponseTemplate::new(403).set_body_string("{}"))
            .mount(&server)
            .await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let err = api
            .create_from_template(&page, "ENG", "From a template", None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Created page 54321 from template 77, but failed to add the template's labels to it"
        );
    }

    #[tokio::test]
    async fn create_template_posts_space_and_global_templates() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry("99", Some("ENG"))))
            .expect(1)
            .mount(&server)
            .await;

        let body = TemplateBodyInput::parse(TemplateFormat::Jfm, "## Agenda\n\nNotes\n").unwrap();
        let new = NewTemplate::new(
            " Meeting notes ",
            Some(" ENG "),
            Some("Weekly sync"),
            &["meeting".to_string()],
            body,
        )
        .unwrap();
        let created = cloud(&server).create_template(&new).await.unwrap();
        assert_eq!(created.id, "99");
        assert_eq!(created.space_key.as_deref(), Some("ENG"));

        let received = server.received_requests().await.unwrap();
        let sent: Value = received[0].body_json().unwrap();
        assert_eq!(sent["name"], "Meeting notes");
        assert_eq!(sent["templateType"], "page");
        assert_eq!(sent["description"], "Weekly sync");
        assert_eq!(sent["space"], json!({"key": "ENG"}));
        assert_eq!(
            sent["labels"],
            json!([{"prefix": "global", "name": "meeting"}])
        );
        assert_eq!(
            sent["body"]["atlas_doc_format"]["representation"],
            "atlas_doc_format"
        );

        // Global template with storage format and no description or labels.
        let global_body = TemplateBodyInput::parse(TemplateFormat::Storage, "<p>Hi</p>").unwrap();
        let global = NewTemplate::new("Global", None, None, &[], global_body).unwrap();
        let payload = global.body();
        assert!(payload.get("space").is_none());
        assert!(payload.get("description").is_none());
        assert!(payload.get("labels").is_none());
        assert_eq!(
            payload["body"],
            json!({"storage": {"value": "<p>Hi</p>", "representation": "storage"}})
        );
    }

    #[test]
    fn new_template_refuses_bad_input() {
        let body = TemplateBodyInput::parse(TemplateFormat::Storage, "<p>x</p>").unwrap();
        assert_eq!(
            NewTemplate::new("  ", None, None, &[], body.clone())
                .unwrap_err()
                .to_string(),
            "Template name must not be empty"
        );
        assert_eq!(
            NewTemplate::new("Ok", Some("  "), None, &[], body.clone())
                .unwrap_err()
                .to_string(),
            "Space key must not be empty"
        );
        assert!(NewTemplate::new("Ok", None, None, &["two words".to_string()], body).is_err());
    }

    #[tokio::test]
    async fn update_template_metadata_only_preserves_storage_body_and_labels() {
        let server = MockServer::start().await;
        let mut existing = entry("77", Some("ENG"));
        existing["labels"] = json!([
            {"prefix": "global", "name": "meeting"},
            {"prefix": "my", "name": "todo"}
        ]);
        existing["body"] =
            json!({"storage": {"value": "<p>Keep me</p>", "representation": "storage"}});
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(existing))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut updated = entry("77", Some("ENG"));
                updated["name"] = json!("Renamed");
                updated
            }))
            .expect(1)
            .mount(&server)
            .await;

        let api = cloud(&server);
        let input = TemplateUpdateInput {
            name: Some(" Renamed ".to_string()),
            ..Default::default()
        };
        let plan = api.plan_template_update("77", &input).await.unwrap();
        assert_eq!(plan.named(), "template 77 (\"Template 77\", space ENG)");
        let updated = api.send_template_update(&plan).await.unwrap();
        assert_eq!(updated.name, "Renamed");

        let received = server.received_requests().await.unwrap();
        let put = received
            .iter()
            .find(|r| r.method.as_str() == "PUT")
            .unwrap();
        let sent: Value = put.body_json().unwrap();
        assert_eq!(sent["templateId"], "77");
        assert_eq!(sent["name"], "Renamed");
        assert_eq!(sent["description"], "About it");
        assert_eq!(sent["templateType"], "page");
        assert_eq!(sent["space"], json!({"key": "ENG"}));
        assert_eq!(
            sent["labels"],
            json!([
                {"prefix": "global", "name": "meeting"},
                {"prefix": "my", "name": "todo"}
            ])
        );
        assert_eq!(
            sent["body"],
            json!({"storage": {"value": "<p>Keep me</p>", "representation": "storage"}})
        );
    }

    #[tokio::test]
    async fn update_template_body_and_clear_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param_is_missing("expand"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry("77", None)))
            .expect(1)
            .mount(&server)
            .await;

        let body = TemplateBodyInput::parse(TemplateFormat::Jfm, "Updated body\n").unwrap();
        let input = TemplateUpdateInput {
            name: None,
            description: Some(String::new()),
            labels: Some(vec![]),
            body: Some(body),
        };
        let plan = cloud(&server)
            .plan_template_update("77", &input)
            .await
            .unwrap();
        assert_eq!(plan.named(), "global template 77 (\"Template 77\")");
        let payload = plan.body();
        assert_eq!(payload["templateId"], "77");
        assert_eq!(payload["name"], "Template 77");
        assert_eq!(payload["description"], "");
        assert_eq!(payload["labels"], json!([]));
        assert!(payload.get("space").is_none());
        assert_eq!(
            payload["body"]["atlas_doc_format"]["representation"],
            "atlas_doc_format"
        );
    }

    #[tokio::test]
    async fn update_and_delete_refuse_blueprints_and_bad_input() {
        let server = MockServer::start().await;
        let mut bp = entry("bp-1", None);
        bp["templateType"] = json!("blueprint");
        bp["body"] = json!({"storage": {"value": "<p>bp</p>"}});
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/bp-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(bp))
            .mount(&server)
            .await;

        let api = cloud(&server);
        assert_eq!(
            TemplateUpdateInput::default()
                .validate()
                .unwrap_err()
                .to_string(),
            "Provide at least one field to update: name, description, labels or body"
        );
        assert_eq!(
            TemplateUpdateInput {
                name: Some("  ".to_string()),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .to_string(),
            "Template name must not be empty"
        );

        let err = api
            .plan_template_update(
                "bp-1",
                &TemplateUpdateInput {
                    name: Some("New".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Cannot update blueprint template bp-1"),
            "{err}"
        );

        let err = api.plan_template_delete("bp-1").await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Cannot delete blueprint template bp-1"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn delete_template_plans_rechecks_and_sends_delete() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry("77", Some("ENG"))))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let api = cloud(&server);
        let plan = api.plan_template_delete("77").await.unwrap();
        assert_eq!(plan.path().unwrap(), "/wiki/rest/api/template/77");
        assert_eq!(plan.named(), "template 77 (\"Template 77\", space ENG)");

        // Recheck succeeds when unchanged, fails when changed or missing.
        plan.recheck(Ok(plan.clone())).unwrap();
        let mut changed = plan.clone();
        changed.template.name = "Other".to_string();
        assert!(plan
            .recheck(Ok(changed))
            .unwrap_err()
            .to_string()
            .contains("changed while waiting for confirmation"));
        assert!(plan
            .recheck(Err(anyhow::anyhow!("404")))
            .unwrap_err()
            .to_string()
            .contains("could not be re-read after confirmation"));

        api.send_template_delete(&plan).await.unwrap();
    }

    #[tokio::test]
    async fn template_write_calls_are_refused_under_a_personal_access_token() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let refused =
            |err: anyhow::Error| *err.downcast_ref::<ConfluenceServerDcUnsupported>().unwrap();

        let adf_body = TemplateBodyInput::parse(TemplateFormat::Jfm, "Hi\n").unwrap();
        let new = NewTemplate::new("T", None, None, &[], adf_body).unwrap();
        let err = api.create_template(&new).await.unwrap_err();
        assert_eq!(refused(err).what, "Creating a Confluence template");
        assert_eq!(
            refused(api.create_template(&new).await.unwrap_err()).gap,
            Gap::RichText
        );

        let err = api
            .plan_template_update(
                "77",
                &TemplateUpdateInput {
                    name: Some("New".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused(err).what, "Updating a Confluence template");
        let dummy_template = ConfluenceTemplate {
            id: "77".to_string(),
            name: "T".to_string(),
            description: String::new(),
            template_type: "page".to_string(),
            space_key: None,
            labels: vec![],
        };
        let update_plan = TemplateUpdatePlan {
            current: dummy_template.clone(),
            name: "T".to_string(),
            description: String::new(),
            template_type: "page".to_string(),
            space_key: None,
            labels: vec![],
            body: TemplateBodyInput::parse(TemplateFormat::Storage, "<p>x</p>").unwrap(),
        };
        assert_eq!(
            refused(api.send_template_update(&update_plan).await.unwrap_err()).what,
            "Updating a Confluence template"
        );
        assert_eq!(
            refused(api.plan_template_delete("77").await.unwrap_err()).what,
            "Deleting a Confluence template"
        );
        let delete_plan = TemplateDeletePlan {
            template: dummy_template,
        };
        assert_eq!(
            refused(api.send_template_delete(&delete_plan).await.unwrap_err()).what,
            "Deleting a Confluence template"
        );
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn template_write_methods_report_http_errors_and_default_type() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(403).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "NoType",
                "body": {"storage": {"value": "<p>x</p>"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(500).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(403).set_body_string("{}"))
            .mount(&server)
            .await;

        let api = cloud(&server);
        let storage_body = TemplateBodyInput::parse(TemplateFormat::Storage, "<p>x</p>").unwrap();
        let new = NewTemplate::new("T", None, None, &[], storage_body).unwrap();
        assert!(api
            .create_template(&new)
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to create Confluence template"));

        let adf_body = TemplateBodyInput::parse(TemplateFormat::Jfm, "Hi\n").unwrap();
        let plan = api
            .plan_template_update(
                "77",
                &TemplateUpdateInput {
                    body: Some(adf_body),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(plan.template_type, "page");
        assert!(api
            .send_template_update(&plan)
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to update Confluence template 77"));

        let del = api.plan_template_delete("77").await.unwrap();
        assert!(api
            .send_template_delete(&del)
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to delete Confluence template 77"));
    }

    /// Issue rust-works/jiraiya#915.
    #[tokio::test]
    async fn a_template_adds_no_attachment_image_but_keeps_the_one_held() {
        const IMAGE: &str = "<ac:image><ri:url ri:value=\"attachment:a.png\" /></ac:image>";
        let adf = crate::test_support::broken_image_body().to_string();
        for (format, raw) in [
            (TemplateFormat::Storage, IMAGE),
            (TemplateFormat::Jfm, "![a](attachment:a.png)\n"),
            (TemplateFormat::Adf, adf.as_str()),
        ] {
            let body = TemplateBodyInput::parse(format, raw).unwrap();
            let err = NewTemplate::new("T", None, None, &[], body).unwrap_err();
            assert_template_refusal(&err);
        }

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut template = entry("77", None);
                template["body"] = json!({"storage": {
                    "value": IMAGE, "representation": "storage"
                }});
                template
            }))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param_is_missing("expand"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry("77", None)))
            .mount(&server)
            .await;
        let update = |value: String| TemplateUpdateInput {
            body: Some(TemplateBodyInput {
                representation: TemplateBody::Storage,
                value,
            }),
            ..TemplateUpdateInput::default()
        };

        let err = cloud(&server)
            .plan_template_update("77", &update(format!("{IMAGE}{IMAGE}")))
            .await
            .unwrap_err();
        assert_template_refusal(&err);
        let plan = cloud(&server)
            .plan_template_update("77", &update(format!("{IMAGE}<p>More</p>")))
            .await
            .unwrap();
        assert!(plan.body.value.contains("attachment:a.png"));
        // A change of metadata alone writes the body back as it is.
        let renamed = TemplateUpdateInput {
            name: Some("Renamed".to_string()),
            ..TemplateUpdateInput::default()
        };
        let plan = cloud(&server)
            .plan_template_update("77", &renamed)
            .await
            .unwrap();
        assert!(plan.body.value.contains("attachment:a.png"));

        // A page made from a template that holds one.
        let body = crate::test_support::broken_image_body();
        mount_template(&server, "88", template_with(&body["content"], json!([]))).await;
        let err = cloud(&server)
            .template_page("88", &BTreeMap::new())
            .await
            .unwrap_err();
        assert_template_refusal(&err);
    }

    /// `err` refuses `attachment:a.png` with a template's advice.
    fn assert_template_refusal(err: &anyhow::Error) {
        let message = format!("{err:#}");
        assert!(message.contains("`attachment:a.png`"), "{message}");
        assert!(message.contains("a template cannot embed"), "{message}");
        assert!(!message.contains("jira write"), "{message}");
    }
}
