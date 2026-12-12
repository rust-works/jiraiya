//! MCP tool handlers for Confluence page templates.
//!
//! `confluence_template_list`, `confluence_template_read`,
//! `confluence_template_create`, `confluence_template_update` and
//! `confluence_template_delete` mirror `jiraiya confluence template
//! list|read|create|update|delete`. A page is created from a template by
//! `confluence_create` with `template_id`.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use crate::atlassian::confluence_api::{
    ConfluenceApi, NewTemplate, TemplateUpdateInput, TemplateUpdatePlan,
    TEMPLATE_DELETE_CONSEQUENCES,
};
use crate::atlassian::confluence_media::{check_unknown_media, BodyWrite};
use crate::atlassian::confluence_template::{
    variable_values, TemplateBodyInput, TemplateFormat, TemplateKind,
};
use crate::atlassian::confluence_types::{
    check_page_title, ConfluenceContentType, NewContentOptions, PageStatus,
};
use crate::atlassian::warnings;
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::confluence_tools::{
    confluence_create_dry_run_preview, create_content_with, on_unknown_media,
    ConfluenceCreateParams,
};
use super::content_input::{require_content_input, resolve_content_input};
use super::dry_run::dry_run_outcome_yaml;
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_truncated_result, whole_document_result, write_result};
use super::warnings_yaml::prepend_warnings_key;

/// Parameters for the `confluence_create` tool: those of a page create, and
/// the template to create the page from instead of a body.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCreateToolParams {
    /// The page to create, as for a create without a template.
    #[serde(flatten)]
    pub create: ConfluenceCreateParams,
    /// Creates a private page, which only you can view and edit. This is made
    /// of page restrictions, which Confluence's Free plan does not have.
    /// Defaults to `false`.
    #[serde(default)]
    pub private: bool,
    /// Creates the page at the root level of the space, outside the tree of
    /// its home page. Such a page has no parent: `parent_id` is refused with
    /// it, and a `document`'s `parent_id` is not applied, with a warning.
    /// Defaults to `false`.
    #[serde(default)]
    pub root_level: bool,
    /// Creates a live doc, whose edits Confluence publishes by itself,
    /// instead of a page. A live doc cannot be a draft, so a `document` with
    /// `status: draft` is then refused. Defaults to `false`.
    #[serde(default)]
    pub live: bool,
    /// ID of a template to create the page from (see
    /// `confluence_template_list`), instead of `document` or `content`. Needs
    /// `space_key` and `title`; the page is published and given the
    /// template's labels.
    #[serde(default)]
    pub template_id: Option<String>,
    /// Values of the template's variables, by variable name (e.g.
    /// `{"attendees": "Ann, Bo"}`), each put on the page as text; a newline
    /// starts a new line. A variable given no value shows as `{name}`, with a
    /// warning. Only with `template_id`.
    #[serde(default)]
    pub variables: Option<BTreeMap<String, String>>,
}

impl From<ConfluenceCreateParams> for ConfluenceCreateToolParams {
    fn from(create: ConfluenceCreateParams) -> Self {
        Self {
            create,
            private: false,
            root_level: false,
            live: false,
            template_id: None,
            variables: None,
        }
    }
}

impl ConfluenceCreateToolParams {
    /// What the page is to be created as.
    fn options(&self) -> NewContentOptions {
        NewContentOptions {
            private: self.private,
            root_level: self.root_level,
            live_doc: self.live,
        }
    }
}

/// Runs the `confluence_create` tool: a create from `template_id` when it is
/// given, and the page create otherwise.
pub(super) async fn run_create_tool(params: &ConfluenceCreateToolParams) -> Result<String> {
    match params.template_id.as_deref() {
        Some(template_id) => create_from_template(template_id, params).await,
        None if params.variables.is_some() => anyhow::bail!(
            "`variables` fills the variables of a template: pass `template_id` with it"
        ),
        None => {
            create_content_with(
                ConfluenceContentType::Page,
                &params.create,
                params.options(),
            )
            .await
        }
    }
}

/// Creates a page from template `template_id`, or with `dry_run` returns the
/// request that would create it, with the labels the page would be given.
async fn create_from_template(
    template_id: &str,
    params: &ConfluenceCreateToolParams,
) -> Result<String> {
    let create = &params.create;
    if create.document.is_some()
        || create.document_path.is_some()
        || create.content.is_some()
        || create.content_path.is_some()
        || create.format.is_some()
    {
        anyhow::bail!(
            "`template_id` creates the page from the template's body: leave out `document`, \
             `document_path`, `content`, `content_path` and `format`"
        );
    }
    let space_key = create
        .space_key
        .as_deref()
        .context("`space_key` is required with `template_id`")?;
    let title = create
        .title
        .as_deref()
        .context("`title` is required with `template_id`")?;
    check_page_title(title)?;
    let values = variable_values(params.variables.clone().unwrap_or_default())?;
    let parent_id = create.parent_id.as_deref();
    let options = params.options();
    options.check(ConfluenceContentType::Page, parent_id, PageStatus::Current)?;

    let (client, _url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let page = api.template_page(template_id, &values).await?;
    // The body is the template's, so it can only be checked once that is read.
    let media_warnings = check_unknown_media(
        &page.adf,
        BodyWrite::TemplateCreate,
        ConfluenceContentType::Page,
        title,
        on_unknown_media(create.unlink_media),
    )?;
    if !create.dry_run {
        media_warnings.into_iter().for_each(warnings::report);
        return api
            .create_from_template_with(&page, space_key, title, parent_id, options)
            .await;
    }
    let check = api
        .check_new_content(
            ConfluenceContentType::Page,
            space_key,
            title,
            parent_id,
            PageStatus::Current,
        )
        .await?;
    let mut preview = confluence_create_dry_run_preview(
        ConfluenceContentType::Page,
        ("spaceId", &check.space_id),
        title,
        parent_id,
        PageStatus::Current,
        options,
        &page.adf,
    )?;
    if !page.labels.is_empty() {
        // A key of the preview's mapping, so that it stays one YAML document.
        preview.push_str(
            &serde_norway::to_string(&TemplateLabels {
                template_labels: &page.labels,
            })
            .context("Failed to serialize the template's labels")?,
        );
    }
    let mut dry_run_warnings = media_warnings;
    dry_run_warnings.extend(check.unchecked);
    Ok(prepend_warnings_key(&dry_run_warnings, preview))
}

/// The labels a dry run says the page would be given.
#[derive(serde::Serialize)]
struct TemplateLabels<'a> {
    template_labels: &'a [String],
}

/// Parameters for the `confluence_template_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTemplateListParams {
    /// Space key (e.g. `ENG`) whose templates to list. Omit to list the
    /// global templates.
    #[serde(default)]
    pub space_key: Option<String>,
    /// List blueprint templates (those that come with Confluence and its
    /// apps) instead of content templates. Defaults to false.
    #[serde(default)]
    pub blueprints: bool,
    /// Pagination cursor (use `next_cursor` from a previous call).
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum number of templates per response, 0 for every one. Defaults to
    /// 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_template_read` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTemplateReadParams {
    /// Template ID, as `confluence_template_list` returns it (a number for a
    /// content template, a UUID for a blueprint template).
    pub id: String,
    /// Output format: `"jfm"` (default: the body as markdown, with no
    /// frontmatter), `"adf"` (ADF JSON) or `"storage"` (Confluence storage
    /// format, as Confluence keeps the template).
    #[serde(default)]
    pub format: Option<String>,
}

/// Builds the YAML output for the `confluence_template_list` tool.
async fn list_templates_yaml(params: &ConfluenceTemplateListParams) -> Result<String> {
    let kind = if params.blueprints {
        TemplateKind::Blueprint
    } else {
        TemplateKind::Content
    };
    let (client, _url) = create_client()?;
    let page = ConfluenceApi::new(client)
        .list_templates(
            kind,
            params.space_key.as_deref(),
            params.cursor.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await?;
    to_yaml(&page)
}

/// Parameters for the `confluence_template_create` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTemplateCreateParams {
    /// Display name for the new template.
    pub name: String,
    /// Space key (e.g. `ENG`) for a space template. Omit to create a global
    /// template (requires Confluence Administrator permission).
    #[serde(default)]
    pub space_key: Option<String>,
    /// Optional plain-text description for the template.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional global labels to attach to the template.
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// Template body supplied inline. Mutually exclusive with `content_path`;
    /// exactly one is required.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path to a file containing the template body. Mutually
    /// exclusive with `content`; exactly one is required.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Input format for `content` / `content_path`: `"jfm"` (default:
    /// body-only markdown with no frontmatter), `"adf"` (ADF JSON) or
    /// `"storage"` (Confluence storage format).
    #[serde(default)]
    pub format: Option<String>,
    /// Validate the inputs and return the `POST` request that would be sent
    /// (`outcome`, method, path, body) without creating the template. Defaults
    /// to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_template_update` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTemplateUpdateParams {
    /// Template ID, as `confluence_template_list` returns it.
    pub id: String,
    /// Updated display name. Omit to keep the current name.
    #[serde(default)]
    pub name: Option<String>,
    /// Updated plain-text description; pass `""` to clear it, or omit to keep
    /// the current description.
    #[serde(default)]
    pub description: Option<String>,
    /// Replacement global labels (replaces existing labels). Mutually
    /// exclusive with `clear_labels`; omit both to keep the current labels.
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// Remove all labels from the template. Mutually exclusive with `labels`.
    /// Defaults to `false`.
    #[serde(default)]
    pub clear_labels: bool,
    /// Replacement body supplied inline. Mutually exclusive with
    /// `content_path`; omit both to preserve the current storage body.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path to a file containing the replacement body. Mutually
    /// exclusive with `content`; omit both to preserve the current storage
    /// body.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Input format for `content` / `content_path`: `"jfm"` (default), `"adf"`
    /// or `"storage"`. Only valid when `content` or `content_path` is given.
    #[serde(default)]
    pub format: Option<String>,
    /// Read the template and return the merged `PUT` request that would be
    /// sent (`outcome`, method, path, body) without updating it. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_template_delete` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTemplateDeleteParams {
    /// Template ID to permanently delete, as `confluence_template_list`
    /// returns it.
    pub id: String,
    /// Must be `true` to authorise permanently deleting the template. Not
    /// needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Read the template and return the `DELETE` request that would be sent
    /// (`outcome`, method, path) without deleting anything (and without
    /// requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Result returned by `confluence_template_delete`.
#[derive(Serialize)]
struct TemplateDeleteResult {
    deleted: bool,
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    space_key: Option<String>,
}

/// Reads a template's body for the `confluence_template_read` tool.
async fn read_template_text(params: &ConfluenceTemplateReadParams) -> Result<String> {
    let format = params
        .format
        .as_deref()
        .map_or(Ok(TemplateFormat::Jfm), TemplateFormat::parse)?;
    let (client, _url) = create_client()?;
    ConfluenceApi::new(client)
        .read_template(&params.id, format)
        .await
}

/// Parses and validates `confluence_template_create` inputs.
fn build_template_create(params: &ConfluenceTemplateCreateParams) -> Result<NewTemplate> {
    let format = params
        .format
        .as_deref()
        .map_or(Ok(TemplateFormat::Jfm), TemplateFormat::parse)?;
    let raw = require_content_input(
        params.content.as_deref(),
        params.content_path.as_deref(),
        "content",
    )?;
    let body = TemplateBodyInput::parse(format, &raw)?;
    let labels = params.labels.as_deref().unwrap_or(&[]);
    NewTemplate::new(
        &params.name,
        params.space_key.as_deref(),
        params.description.as_deref(),
        labels,
        body,
    )
}

/// Runs `confluence_template_create`.
async fn run_template_create(
    params: &ConfluenceTemplateCreateParams,
    call: &TaskCall,
) -> Result<String> {
    let new = build_template_create(params)?;
    if params.dry_run {
        let scope = match new.space_key.as_deref() {
            Some(space) => format!("in space {space}"),
            None => "as a global template".to_string(),
        };
        return dry_run_outcome_yaml(
            format!("Would create template {:?} {scope}.", new.name),
            "POST",
            NewTemplate::PATH.to_string(),
            Some(new.body()),
        );
    }
    let (client, _url) = create_client()?;
    let api = ConfluenceApi::new(client);
    call.check_not_cancelled()?;
    let created = api.create_template(&new).await?;
    call.record(format!(
        "Created template {} ({:?})",
        created.id, created.name
    ));
    to_yaml(&created)
}

/// Parses and validates `confluence_template_update` inputs.
fn build_template_update(params: &ConfluenceTemplateUpdateParams) -> Result<TemplateUpdateInput> {
    if params.clear_labels && params.labels.is_some() {
        anyhow::bail!("Provide either `labels` or `clear_labels: true`, not both");
    }
    let raw_body = resolve_content_input(
        params.content.as_deref(),
        params.content_path.as_deref(),
        "content",
    )?;
    if raw_body.is_none() && params.format.is_some() {
        anyhow::bail!("`format` only applies when `content` or `content_path` is provided");
    }
    let body = match raw_body {
        Some(raw) => {
            let format = params
                .format
                .as_deref()
                .map_or(Ok(TemplateFormat::Jfm), TemplateFormat::parse)?;
            Some(TemplateBodyInput::parse(format, &raw)?)
        }
        None => None,
    };
    let labels = if params.clear_labels {
        Some(Vec::new())
    } else {
        params.labels.clone()
    };
    let input = TemplateUpdateInput {
        name: params.name.clone(),
        description: params.description.clone(),
        labels,
        body,
    };
    input.validate()?;
    Ok(input)
}

/// Runs `confluence_template_update`.
async fn run_template_update(
    params: &ConfluenceTemplateUpdateParams,
    call: &TaskCall,
) -> Result<String> {
    let input = build_template_update(params)?;
    let (client, _url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let plan = api.plan_template_update(&params.id, &input).await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!("Would update {}.", plan.named()),
            "PUT",
            TemplateUpdatePlan::PATH.to_string(),
            Some(plan.body()),
        );
    }
    call.check_not_cancelled()?;
    let updated = api.send_template_update(&plan).await?;
    call.record(format!(
        "Updated template {} ({:?})",
        updated.id, updated.name
    ));
    to_yaml(&updated)
}

/// Fails unless `confluence_template_delete` was confirmed or is a dry run.
fn check_template_delete_confirmed(params: &ConfluenceTemplateDeleteParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!(
            "confluence_template_delete permanently deletes a template: pass `confirm: true` to \
             proceed. {TEMPLATE_DELETE_CONSEQUENCES} `dry_run: true` previews what would be \
             deleted."
        );
    }
    Ok(())
}

/// Runs `confluence_template_delete`.
async fn run_template_delete(
    params: &ConfluenceTemplateDeleteParams,
    call: &TaskCall,
) -> Result<String> {
    check_template_delete_confirmed(params)?;
    let (client, _url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let plan = api.plan_template_delete(&params.id).await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!(
                "Would permanently delete {}. {TEMPLATE_DELETE_CONSEQUENCES}",
                plan.named()
            ),
            "DELETE",
            plan.path()?,
            None,
        );
    }
    call.check_not_cancelled()?;
    api.send_template_delete(&plan).await?;
    call.record(format!("Deleted {} permanently", plan.named()));
    to_yaml(&TemplateDeleteResult {
        deleted: true,
        id: plan.template.id,
        name: plan.template.name,
        space_key: plan.template.space_key,
    })
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_template_tool_router` fn.
#[tool_router(router = confluence_template_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list Confluence page templates.
    #[tool(
        description = "List Confluence page templates, one response per call: the global \
                       content templates, or those of space `space_key`; `blueprints: true` \
                       lists blueprint templates (those that come with Confluence and its apps) \
                       instead. Returns YAML: per template its `id`, `name`, `description`, \
                       `template_type` (`page` or `blueprint`), `space_key` (absent for a \
                       global template) and `labels` (a non-global one as `prefix:name`; a \
                       page created from the template is given the global ones); then \
                       `next_cursor` when there are more. Pass `next_cursor` back as `cursor` \
                       for the next response. `limit` defaults to 25; `0` returns every one. \
                       Read a template's body with `confluence_template_read`, and create a \
                       page from one with `confluence_create`'s `template_id`. Confluence \
                       Cloud only. Mirrors `jiraiya confluence template list`.",
        annotations(
            title = "List Confluence templates",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_template_list(
        &self,
        Parameters(params): Parameters<ConfluenceTemplateListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = list_templates_yaml(&params).await.map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read a Confluence template's body.
    #[tool(
        description = "Read the body of a Confluence page template by `id` (from \
                       `confluence_template_list`). Returns JFM markdown by default: the body \
                       alone, with no frontmatter, so it can be edited and passed as \
                       `confluence_create`'s `content` with `space_key` and `title`. A template \
                       variable reads as `:extension[]{type=com.atlassian.confluence.template \
                       key=variable params=...}` and placeholder text as `:placeholder[...]`; \
                       `confluence_create` with `template_id` fills the variables from its \
                       `variables` instead. Pass format=\"adf\" for ADF JSON, or \
                       format=\"storage\" for the Confluence storage format the template is \
                       kept in. Confluence Cloud only. Mirrors \
                       `jiraiya confluence template read`.",
        annotations(
            title = "Read Confluence template",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_template_read(
        &self,
        Parameters(params): Parameters<ConfluenceTemplateReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = read_template_text(&params).await.map_err(tool_error)?;
        Ok(whole_document_result(text))
    }

    /// Tool: create a Confluence content template.
    #[tool(
        description = "Create a Confluence content template (`POST /wiki/rest/api/template`). \
                       Supply the body via `content` (inline) OR `content_path` (a filesystem \
                       path the server reads) — not both. `format` defaults to `\"jfm\"` \
                       (body-only markdown with no frontmatter, matching \
                       `confluence_template_read`); pass `\"adf\"` for ADF JSON or `\"storage\"` \
                       for Confluence storage XHTML. Omit `space_key` to create a global template \
                       (requires Confluence Administrator permission) or pass `space_key` for a \
                       space template (requires space Admin permission). Set `dry_run: true` to \
                       validate and return the request that would be sent without creating the \
                       template. Returns YAML `{id, name, description, template_type, space_key, \
                       labels}`. Confluence Cloud only. Mirrors `jiraiya confluence template \
                       create` (and `--dry-run`).",
        annotations(
            title = "Create Confluence template",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_template_create(
        &self,
        Parameters(params): Parameters<ConfluenceTemplateCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = run_template_create(&params, &TaskCall::current())
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: update a Confluence content template.
    #[tool(
        description = "Update a Confluence content template (`PUT /wiki/rest/api/template`). \
                       Reads the template first so any field omitted (`name`, `description`, \
                       `labels`, `content`/`content_path`) keeps its current value; when no body \
                       is supplied, the existing storage body is kept, and gains a declaration \
                       for each template variable that it uses but does not declare. Pass \
                       `description: \"\"` to clear the description, `labels` to replace all \
                       labels, or `clear_labels: true` to remove them. Refuses blueprint \
                       templates before sending. Set `dry_run: true` to return the merged \
                       request without updating. Returns YAML `{id, name, description, \
                       template_type, space_key, labels}`. Confluence Cloud only. Mirrors \
                       `jiraiya confluence template update` (and `--dry-run`).",
        annotations(
            title = "Update Confluence template",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_template_update(
        &self,
        Parameters(params): Parameters<ConfluenceTemplateUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = run_template_update(&params, &TaskCall::current())
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: permanently delete a Confluence content template.
    #[tool(
        description = "Permanently delete a Confluence content template (`DELETE \
                       /wiki/rest/api/template/{id}`). Templates do not go to the trash and \
                       cannot be restored. Reads the template first and refuses blueprint \
                       templates. Requires `confirm: true` to delete; set `dry_run: true` to \
                       preview the `DELETE` request without deleting or passing `confirm`. \
                       Returns YAML `{deleted, id, name, space_key}`. Confluence Cloud only. \
                       Mirrors `jiraiya confluence template delete` (and `--dry-run`).",
        annotations(
            title = "Delete Confluence template",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_template_delete(
        &self,
        Parameters(params): Parameters<ConfluenceTemplateDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = run_template_delete(&params, &TaskCall::current())
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::mcp::warnings_yaml::parse_with_warnings;

    fn text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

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

    #[tokio::test(flavor = "current_thread")]
    async fn template_list_lists_a_space_s_templates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"templateId": "1", "name": "Notes", "space": {"key": "ENG"},
                             "labels": [{"name": "meeting"}]}],
                "_links": {"next": "/rest/api/template/page?spaceKey=ENG&limit=25&start=25"}
            })))
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let result = JiraiyaServer::new()
            .confluence_template_list(Parameters(ConfluenceTemplateListParams {
                space_key: Some("ENG".to_string()),
                blueprints: false,
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "---\nresults:\n  - id: \"1\"\n    name: Notes\n    description: \"\"\n    \
             template_type: \"\"\n    space_key: ENG\n    labels:\n      - meeting\n\
             next_cursor: \"25\""
        );
        assert_eq!(
            requests(&server).await,
            ["GET /wiki/rest/api/template/page?limit=25&spaceKey=ENG"]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn template_list_lists_every_blueprint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/blueprint"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"templateId": "u-1", "name": "Retro", "templateType": "blueprint"}]
            })))
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let result = JiraiyaServer::new()
            .confluence_template_list(Parameters(ConfluenceTemplateListParams {
                space_key: None,
                blueprints: true,
                cursor: Some("3".to_string()),
                limit: Some(0),
            }))
            .await
            .unwrap();
        assert!(text(&result).contains("template_type: blueprint"));
        assert_eq!(
            requests(&server).await,
            ["GET /wiki/rest/api/template/blueprint?limit=250&start=3"]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn template_read_reads_each_format() {
        let server = MockServer::start().await;
        let adf = json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Hello"}]}
        ]});
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.atlas_doc_format,body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77", "body": {"atlas_doc_format": {"value": adf.to_string()}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77", "body": {"storage": {"value": "<p>Hello</p>"}}
            })))
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let server_ = JiraiyaServer::new();
        let read = |format: Option<&str>| {
            server_.confluence_template_read(Parameters(ConfluenceTemplateReadParams {
                id: "77".to_string(),
                format: format.map(str::to_string),
            }))
        };
        assert_eq!(text(&read(None).await.unwrap()), "Hello\n");
        let json_text = text(&read(Some("ADF")).await.unwrap());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json_text).unwrap(),
            adf
        );
        assert_eq!(text(&read(Some("storage")).await.unwrap()), "<p>Hello</p>");
        let err = read(Some("xml")).await.unwrap_err();
        assert!(err.message.contains("Invalid template format"), "{err:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn template_tools_fail_as_tool_errors() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let err = JiraiyaServer::new()
            .confluence_template_list(Parameters(ConfluenceTemplateListParams {
                space_key: None,
                blueprints: false,
                cursor: Some("x".to_string()),
                limit: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("Invalid cursor"), "{err:?}");
    }

    // ── confluence_create with template_id ─────────────────────────

    fn template_create(variables: Option<&[(&str, &str)]>) -> ConfluenceCreateToolParams {
        ConfluenceCreateToolParams {
            create: ConfluenceCreateParams {
                document: None,
                document_path: None,
                space_key: Some("ENG".to_string()),
                title: Some("From a template".to_string()),
                content: None,
                content_path: None,
                parent_id: None,
                format: None,
                unlink_media: false,
                dry_run: false,
            },
            private: false,
            root_level: false,
            live: false,
            template_id: Some("77".to_string()),
            variables: variables.map(|pairs| {
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect()
            }),
        }
    }

    /// A site with template `77` (variable `who`, label `meeting`) and space
    /// `ENG` (ID `98765`), which accepts a page create (`54321`) and a label
    /// add.
    async fn template_site() -> MockServer {
        let body = json!({"version": 1, "type": "doc", "content": [{"type": "paragraph", "content": [
            {"type": "inlineExtension", "attrs": {
                "extensionType": "com.atlassian.confluence.template", "extensionKey": "variable",
                "parameters": {"name": "who", "type": "text"}
            }}
        ]}]});
        template_site_with(body).await
    }

    /// [`template_site`] with `body` as the template's body.
    async fn template_site_with(body: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77", "name": "Notes", "labels": [{"name": "meeting"}],
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "54321"})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_creates_a_page_from_a_template() {
        let server = template_site().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let result = JiraiyaServer::new()
            .confluence_create(Parameters(template_create(Some(&[(" who ", "Ann")]))))
            .await
            .unwrap();
        assert_eq!(text(&result), "54321");
        let received = server.received_requests().await.unwrap();
        let create = received
            .iter()
            .find(|r| r.method.as_str() == "POST" && r.url.path() == "/wiki/api/v2/pages")
            .unwrap();
        let sent: serde_json::Value = create.body_json().unwrap();
        assert_eq!(sent["title"], "From a template");
        assert!(sent["body"]["value"]
            .as_str()
            .unwrap()
            .contains("\"text\":\"Ann\""));
        let labels = received
            .iter()
            .find(|r| r.url.path() == "/wiki/rest/api/content/54321/label")
            .unwrap();
        assert_eq!(
            labels.body_json::<serde_json::Value>().unwrap(),
            json!([{"prefix": "global", "name": "meeting"}])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_dry_run_previews_a_page_from_a_template() {
        let server = template_site().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let mut params = template_create(None);
        params.create.dry_run = true;
        let (yaml, warnings) = crate::atlassian::warnings::collect(run_create_tool(&params)).await;
        let yaml = yaml.unwrap();
        assert!(
            yaml.starts_with("dry_run: true\nmethod: POST\npath: /wiki/api/v2/pages\n"),
            "{yaml}"
        );
        assert!(yaml.contains("- text: '{who}'"), "{yaml}");
        assert!(
            yaml.ends_with("title: From a template\ntemplate_labels:\n- meeting\n"),
            "{yaml}"
        );
        assert_eq!(
            warnings,
            ["template variable \"who\" was given no value, so the page shows {who} in its place"]
        );
        assert!(!server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method.as_str() == "POST"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_refuses_a_template_holding_media_confluence_cannot_find_unless_asked() {
        // Issue rust-works/jiraiya#530.
        let body = json!({"version": 1, "type": "doc", "content": [{"type": "mediaSingle", "content": [
            {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID", "collection": ""}}
        ]}]});
        let warning = "Confluence stores an image whose attachment it cannot find as \
                       `UNKNOWN_ATTACHMENT`, leaving a broken reference";
        for dry_run in [false, true] {
            let server = template_site_with(body.clone()).await;
            let guard = EnvGuard::take();
            let _home = guard.set_credentials(&server.uri());
            let mut params = template_create(None);
            params.create.dry_run = dry_run;
            let err = run_create_tool(&params).await.unwrap_err().to_string();
            assert!(
                err.starts_with(
                    "Refusing to create page \"From a template\": its body holds an image whose"
                ),
                "{err}"
            );
            assert!(
                err.ends_with(
                    "Remove it from the template. To unlink it anyway, set `unlink_media: true`"
                ),
                "{err}"
            );
            // Only the template was read.
            assert_eq!(server.received_requests().await.unwrap().len(), 1);

            params.create.unlink_media = true;
            let (result, reported) =
                crate::atlassian::warnings::collect(run_create_tool(&params)).await;
            let text = result.unwrap();
            let created = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.method.as_str() == "POST" && r.url.path() == "/wiki/api/v2/pages");
            assert_eq!(created, !dry_run);
            if dry_run {
                let (_, listed) = parse_with_warnings(&text);
                assert_eq!(listed, [warning]);
                assert!(reported.is_empty(), "{reported:?}");
            } else {
                assert_eq!(text, "54321");
                assert_eq!(reported, [warning]);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_dry_run_of_a_template_without_labels_lists_none() {
        let server = MockServer::start().await;
        let body = json!({"version": 1, "type": "doc", "content": []});
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77", "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let mut params = template_create(None);
        params.create.dry_run = true;
        let yaml = run_create_tool(&params).await.unwrap();
        assert!(!yaml.contains("template_labels"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_refuses_bad_template_arguments_before_sending() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let err = |params: ConfluenceCreateToolParams| async move {
            run_create_tool(&params).await.unwrap_err().to_string()
        };
        let mut no_template = template_create(Some(&[("who", "Ann")]));
        no_template.template_id = None;
        assert_eq!(
            err(no_template).await,
            "`variables` fills the variables of a template: pass `template_id` with it"
        );
        let mut with_content = template_create(None);
        with_content.create.content = Some("Body".to_string());
        assert!(err(with_content)
            .await
            .starts_with("`template_id` creates the page from the template's body"));
        let mut with_format = template_create(None);
        with_format.create.format = Some("adf".to_string());
        assert!(err(with_format).await.starts_with("`template_id` creates"));
        let mut no_space = template_create(None);
        no_space.create.space_key = None;
        assert_eq!(
            err(no_space).await,
            "`space_key` is required with `template_id`"
        );
        let mut no_title = template_create(None);
        no_title.create.title = None;
        assert_eq!(
            err(no_title).await,
            "`title` is required with `template_id`"
        );
        assert_eq!(
            err(template_create(Some(&[("who", "a"), (" who", "b")]))).await,
            "Template variable \"who\" is given more than once"
        );
        let mut long_title = template_create(None);
        long_title.create.title = Some("x".repeat(300));
        assert!(err(long_title).await.starts_with("The title is too long"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn create_tool_params_take_the_page_create_s_fields_flat() {
        let params: ConfluenceCreateToolParams = serde_json::from_value(json!({
            "space_key": "ENG", "title": "T", "template_id": "77",
            "variables": {"who": "Ann"}
        }))
        .unwrap();
        assert_eq!(params.create.space_key.as_deref(), Some("ENG"));
        assert_eq!(params.template_id.as_deref(), Some("77"));
        let schema =
            serde_json::to_value(schemars::schema_for!(ConfluenceCreateToolParams)).unwrap();
        for name in [
            "document",
            "content",
            "space_key",
            "template_id",
            "variables",
        ] {
            assert!(schema["properties"].get(name).is_some(), "{name}: {schema}");
        }
    }

    // ── private, root_level and live (rust-works/jiraiya#764) ──────

    /// A create from `document`, as a private live doc at the root level.
    fn create_as_everything(document: &str) -> ConfluenceCreateToolParams {
        let mut params = template_create(None);
        params.template_id = None;
        params.create.title = None;
        params.create.document = Some(document.to_string());
        params.private = true;
        params.root_level = true;
        params.live = true;
        params
    }

    const CHILD: &str = "---\ntype: confluence\ntitle: T\nparent_id: '11111'\n---\n\nBody\n";

    const NOT_APPLIED: &str = "frontmatter `parent_id` (\"11111\") was not applied: the page is \
         created at the root level of the space";

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_creates_a_page_as_its_parameters_say() {
        let server = template_site().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let mut params = create_as_everything(CHILD);
        params.create.dry_run = true;
        let yaml = run_create_tool(&params).await.unwrap();
        assert!(
            yaml.contains("path: /wiki/api/v2/pages?private=true&root-level=true\n"),
            "{yaml}"
        );
        assert!(yaml.contains("subtype: live"), "{yaml}");
        assert!(yaml.contains("was not applied"), "{yaml}");
        assert!(!yaml.contains("parentId"), "{yaml}");

        params.create.dry_run = false;
        let (id, warnings) = crate::atlassian::warnings::collect(run_create_tool(&params)).await;
        assert_eq!(id.unwrap(), "54321");
        assert_eq!(warnings, [NOT_APPLIED]);

        // From `content`, and from a template.
        let mut from_content = template_create(None);
        from_content.template_id = None;
        from_content.create.content = Some("Body".to_string());
        from_content.private = true;
        run_create_tool(&from_content).await.unwrap();
        let mut from_template = template_create(Some(&[("who", "Ann")]));
        from_template.live = true;
        run_create_tool(&from_template).await.unwrap();
        from_template.create.dry_run = true;
        let yaml = run_create_tool(&from_template).await.unwrap();
        assert!(yaml.contains("subtype: live"), "{yaml}");

        let posts: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/wiki/api/v2/pages")
            .map(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                (
                    r.url.query().map(str::to_string),
                    body["subtype"].as_str().map(str::to_string),
                )
            })
            .collect();
        let live = Some("live".to_string());
        assert_eq!(
            posts,
            [
                (
                    Some("private=true&root-level=true".to_string()),
                    live.clone()
                ),
                (Some("private=true".to_string()), None),
                (None, live),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_refuses_a_draft_live_doc() {
        const DRAFT: &str =
            "---\ntype: confluence\ntitle: T\nspace_key: ENG\nstatus: draft\n---\n\nBody\n";
        for dry_run in [false, true] {
            let mut params = create_as_everything(DRAFT);
            params.create.space_key = None;
            params.create.dry_run = dry_run;
            let error = run_create_tool(&params).await.unwrap_err().to_string();
            assert!(error.contains("cannot be created as a draft"), "{error}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_tool_refuses_a_parent_at_the_root_level() {
        for template_id in [None, Some("77".to_string())] {
            let mut params = template_create(None);
            params.template_id = template_id;
            params.create.parent_id = Some("11111".to_string());
            params.root_level = true;
            let error = run_create_tool(&params).await.unwrap_err().to_string();
            assert!(error.contains("has no parent"), "{error}");
        }
    }

    #[test]
    fn create_tool_reads_the_new_parameters() {
        let params: ConfluenceCreateToolParams = serde_json::from_value(json!({
            "space_key": "ENG", "title": "T", "content": "Body",
            "private": true, "root_level": true, "live": true
        }))
        .unwrap();
        assert_eq!(
            params.options(),
            NewContentOptions {
                private: true,
                root_level: true,
                live_doc: true,
            }
        );
    }

    // ── confluence_template_create / update / delete ───────────────

    #[tokio::test(flavor = "current_thread")]
    async fn template_create_tool_supports_dry_run_and_create() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "99",
                "name": "Notes",
                "description": "Weekly",
                "templateType": "page",
                "space": {"key": "ENG"},
                "labels": [{"prefix": "global", "name": "meeting"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        let dry = srv
            .confluence_template_create(Parameters(ConfluenceTemplateCreateParams {
                name: "Notes".to_string(),
                space_key: Some("ENG".to_string()),
                description: Some("Weekly".to_string()),
                labels: Some(vec!["meeting".to_string()]),
                content: Some("## Agenda\n".to_string()),
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        let dry_text = text(&dry);
        assert!(dry_text.contains("dry_run: true"), "{dry_text}");
        assert!(
            dry_text.contains("path: /wiki/rest/api/template"),
            "{dry_text}"
        );
        let global_dry = srv
            .confluence_template_create(Parameters(ConfluenceTemplateCreateParams {
                name: "Global".to_string(),
                content: Some("<p>Hi</p>".to_string()),
                format: Some("storage".to_string()),
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(
            text(&global_dry).contains("as a global template"),
            "{}",
            text(&global_dry)
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        let created = srv
            .confluence_template_create(Parameters(ConfluenceTemplateCreateParams {
                name: "Notes".to_string(),
                space_key: Some("ENG".to_string()),
                description: Some("Weekly".to_string()),
                labels: Some(vec!["meeting".to_string()]),
                content: Some("## Agenda\n".to_string()),
                ..Default::default()
            }))
            .await
            .unwrap();
        let out = text(&created);
        assert!(out.contains("id: \"99\""), "{out}");
        assert!(out.contains("space_key: ENG"), "{out}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn template_update_tool_supports_dry_run_and_update() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "Old",
                "description": "Desc",
                "templateType": "page",
                "space": {"key": "ENG"},
                "labels": [{"prefix": "global", "name": "old"}],
                "body": {"storage": {"value": "<p>Keep</p>"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "New",
                "description": "",
                "templateType": "page",
                "space": {"key": "ENG"},
                "labels": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        // Validation errors before HTTP
        let err = srv
            .confluence_template_update(Parameters(ConfluenceTemplateUpdateParams {
                id: "77".to_string(),
                labels: Some(vec!["a".to_string()]),
                clear_labels: true,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("not both"), "{err:?}");

        let err = srv
            .confluence_template_update(Parameters(ConfluenceTemplateUpdateParams {
                id: "77".to_string(),
                name: Some("New".to_string()),
                format: Some("adf".to_string()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("`format` only applies"), "{err:?}");

        let dry = srv
            .confluence_template_update(Parameters(ConfluenceTemplateUpdateParams {
                id: "77".to_string(),
                name: Some("New".to_string()),
                description: Some(String::new()),
                clear_labels: true,
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(text(&dry).contains("method: PUT"));

        let updated = srv
            .confluence_template_update(Parameters(ConfluenceTemplateUpdateParams {
                id: "77".to_string(),
                name: Some("New".to_string()),
                description: Some(String::new()),
                clear_labels: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(text(&updated).contains("name: New"));

        // Verify body + format + labels path in build_template_update.
        let with_body = build_template_update(&ConfluenceTemplateUpdateParams {
            id: "77".to_string(),
            labels: Some(vec!["retro".to_string()]),
            content: Some("<p>Updated</p>".to_string()),
            format: Some("storage".to_string()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(with_body.labels, Some(vec!["retro".to_string()]));
        assert_eq!(with_body.body.unwrap().value, "<p>Updated</p>");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn template_delete_tool_requires_confirm_and_supports_dry_run() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "Notes",
                "templateType": "page",
                "space": {"key": "ENG"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        let err = srv
            .confluence_template_delete(Parameters(ConfluenceTemplateDeleteParams {
                id: "77".to_string(),
                confirm: false,
                dry_run: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("pass `confirm: true`"), "{err:?}");
        assert!(server.received_requests().await.unwrap().is_empty());

        let dry = srv
            .confluence_template_delete(Parameters(ConfluenceTemplateDeleteParams {
                id: "77".to_string(),
                confirm: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert!(text(&dry).contains("method: DELETE"));
        assert!(text(&dry).contains("/wiki/rest/api/template/77"));

        let deleted = srv
            .confluence_template_delete(Parameters(ConfluenceTemplateDeleteParams {
                id: "77".to_string(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap();
        let out = text(&deleted);
        assert!(out.contains("deleted: true"), "{out}");
        assert!(out.contains("id: \"77\""), "{out}");
    }
}
