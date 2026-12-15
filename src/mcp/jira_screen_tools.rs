//! MCP tool handlers that change JIRA Cloud screen configuration.
//!
//! They cover screens, screen schemes and issue type screen schemes, and read
//! what those writes name. `jira_screen_list` and `jira_screen_get` are in
//! [`super::jira_workflow_screen_tools`].
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server. Every write is one `ScreenChange`, handled by
//! `screen_change_yaml`.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::dry_run::dry_run_checked_yaml;
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_truncated_result, write_result};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_screen_write::{FieldPlacement, ScreenChange, ScreenSlot};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_screen_available_fields` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenAvailableFieldsParams {
    /// Screen ID, e.g. `10001` (from `jira_screen_list`).
    pub screen_id: u64,
}

/// Parameters for the `jira_screen_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenCreateParams {
    /// Name of the new screen, e.g. `PROJ bug screen`.
    pub name: String,
    /// Screen description.
    #[serde(default)]
    pub description: Option<String>,
    /// Return the request that would be sent without creating the screen.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_copy` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenCopyParams {
    /// ID of the screen to copy, e.g. `10001` (from `jira_screen_list`).
    pub screen_id: u64,
    /// Name of the new screen, e.g. `PROJ bug screen`.
    pub name: String,
    /// Description of the new screen. Defaults to the source's.
    #[serde(default)]
    pub description: Option<String>,
    /// Return the plan and the requests that would be sent, without creating
    /// anything. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenUpdateParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description; `""` clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenDeleteParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// Must be `true` to delete. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what would be lost, without
    /// deleting. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_tab_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenTabAddParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// Name of the new tab, e.g. `Details`.
    pub name: String,
    /// Must be `true` where the screen reaches more than one project, is the
    /// Default Screen, or what it reaches is not known. Defaults to `false`.
    #[serde(default)]
    pub allow_broad_reach: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_tab_rename` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenTabRenameParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// The tab, by ID or name, e.g. `Field Tab`.
    pub tab: String,
    /// New tab name.
    pub name: String,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_tab_move` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenTabMoveParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// The tab, by ID or name, e.g. `Details`.
    pub tab: String,
    /// New position, `0` being the first.
    pub position: u32,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_tab_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenTabDeleteParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// The tab, by ID or name, e.g. `Details`.
    pub tab: String,
    /// Must be `true` to delete. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the fields that would come
    /// off the screen, without deleting. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_field_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenFieldAddParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// Field ID, e.g. `duedate` or `customfield_10001`.
    pub field_id: String,
    /// The tab, by ID or name, e.g. `Field Tab`. May be omitted when the
    /// screen has one tab.
    #[serde(default)]
    pub tab: Option<String>,
    /// Must be `true` where the screen reaches more than one project, is the
    /// Default Screen, or what it reaches is not known. Defaults to `false`.
    #[serde(default)]
    pub allow_broad_reach: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_field_remove` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenFieldRemoveParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// Field ID, e.g. `duedate` or `customfield_10001`.
    pub field_id: String,
    /// The tab to look on, by ID or name. Omit for whichever holds the field.
    #[serde(default)]
    pub tab: Option<String>,
    /// Must be `true` to remove. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// removing. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Where `jira_screen_field_move` puts a field.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScreenFieldPosition {
    /// The top of the tab.
    First,
    /// The bottom of the tab.
    Last,
    /// One place up.
    Earlier,
    /// One place down.
    Later,
}

/// Parameters for the `jira_screen_field_move` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenFieldMoveParams {
    /// Screen ID, e.g. `10001`.
    pub screen_id: u64,
    /// Field ID, e.g. `duedate`.
    pub field_id: String,
    /// One of `first`, `last`, `earlier`, `later`. Give this or
    /// `after_field_id`.
    #[serde(default)]
    pub to: Option<ScreenFieldPosition>,
    /// Field of the same tab to put it directly after, e.g. `summary`.
    #[serde(default)]
    pub after_field_id: Option<String>,
    /// The tab to look on, by ID or name. Omit for whichever holds the field.
    #[serde(default)]
    pub tab: Option<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_scheme_list` and
/// `jira_issue_type_screen_scheme_list` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SchemeQueryParams {
    /// Substring of the scheme name, ignoring case, e.g. `PROJ`. Omit for all.
    #[serde(default)]
    pub query: Option<String>,
}

/// Parameters for the `jira_screen_scheme_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenSchemeCreateParams {
    /// Name of the new screen scheme, e.g. `PROJ bug screen scheme`.
    pub name: String,
    /// Scheme description.
    #[serde(default)]
    pub description: Option<String>,
    /// Screen ID of the default screen, e.g. `10001`.
    pub default_screen_id: u64,
    /// Screen ID of the create screen. Omit to use the default screen.
    #[serde(default)]
    pub create_screen_id: Option<u64>,
    /// Screen ID of the edit screen. Omit to use the default screen.
    #[serde(default)]
    pub edit_screen_id: Option<u64>,
    /// Screen ID of the view screen. Omit to use the default screen.
    #[serde(default)]
    pub view_screen_id: Option<u64>,
    /// Return the request that would be sent without creating the scheme.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// An operation of a screen scheme that can have a screen of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScreenOperation {
    /// Creating an issue.
    Create,
    /// Editing an issue.
    Edit,
    /// Viewing an issue.
    View,
}

/// Parameters for the `jira_screen_scheme_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenSchemeUpdateParams {
    /// Screen scheme ID, e.g. `10001` (from `jira_screen_scheme_list`).
    pub scheme_id: u64,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description; `""` clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Screen ID of the new default screen. Omit to leave unchanged.
    #[serde(default)]
    pub default_screen_id: Option<u64>,
    /// Screen ID of the new create screen. Omit to leave unchanged.
    #[serde(default)]
    pub create_screen_id: Option<u64>,
    /// Screen ID of the new edit screen. Omit to leave unchanged.
    #[serde(default)]
    pub edit_screen_id: Option<u64>,
    /// Screen ID of the new view screen. Omit to leave unchanged.
    #[serde(default)]
    pub view_screen_id: Option<u64>,
    /// Operations that lose their own screen and use the default one: any of
    /// `create`, `edit`, `view`.
    #[serde(default)]
    pub use_default_for: Vec<ScreenOperation>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_screen_scheme_delete` and
/// `jira_issue_type_screen_scheme_delete` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SchemeDeleteParams {
    /// Scheme ID, e.g. `10001`.
    pub scheme_id: u64,
    /// Must be `true` to delete. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent without deleting. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_issue_type_screen_scheme_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeGetParams {
    /// Issue type screen scheme ID, e.g. `10001`.
    pub scheme_id: u64,
}

/// Parameters for the `jira_issue_type_screen_scheme_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeCreateParams {
    /// Name of the new scheme, e.g. `PROJ issue type screen scheme`.
    pub name: String,
    /// Scheme description.
    #[serde(default)]
    pub description: Option<String>,
    /// Screen scheme ID for the issue types not mapped, e.g. `10001`.
    pub default_screen_scheme_id: u64,
    /// Issue types with a screen scheme of their own, as issue type ID to
    /// screen scheme ID, e.g. `{"10001": 10002}`. Omit for none.
    #[serde(default)]
    pub mappings: BTreeMap<String, u64>,
    /// Return the request that would be sent without creating the scheme.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_issue_type_screen_scheme_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeUpdateParams {
    /// Issue type screen scheme ID, e.g. `10001`.
    pub scheme_id: u64,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description; `""` clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_issue_type_screen_scheme_set_default` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeSetDefaultParams {
    /// Issue type screen scheme ID, e.g. `10001`.
    pub scheme_id: u64,
    /// Screen scheme ID for the issue types not mapped, e.g. `10002`.
    pub screen_scheme_id: u64,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_issue_type_screen_scheme_map` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeMapParams {
    /// Issue type screen scheme ID, e.g. `10001`.
    pub scheme_id: u64,
    /// The screen scheme each issue type gets, as issue type ID to screen
    /// scheme ID, e.g. `{"10001": 10002}`.
    pub mappings: BTreeMap<String, u64>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_issue_type_screen_scheme_unmap` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeUnmapParams {
    /// Issue type screen scheme ID, e.g. `10001`.
    pub scheme_id: u64,
    /// Issue type IDs that return to the default screen scheme, e.g.
    /// `["10001"]`.
    pub issue_type_ids: Vec<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it reaches, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_issue_type_screen_scheme_assign` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IssueTypeScreenSchemeAssignParams {
    /// Issue type screen scheme ID, e.g. `10001`.
    pub scheme_id: u64,
    /// Company-managed project key or ID, e.g. `PROJ`.
    pub project: String,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the scheme it replaces,
    /// without sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// What a write answers.
#[derive(Serialize)]
struct Written<'a> {
    status: &'static str,
    done: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    notes: &'a [String],
}

/// What a tool was given to let a write through.
#[derive(Debug, Clone, Copy)]
enum Consent {
    /// A creation, which asks for none.
    NotAsked,
    /// `confirm`: refused without it before anything is read.
    Confirm(bool),
    /// `allow_broad_reach`: refused without it where the plan finds that the
    /// screen reaches more than one project can have been meant.
    BroadReach(bool),
}

/// Plans `change`, then returns it (`dry_run`), refuses it where `consent` is
/// missing, or sends it.
async fn screen_change_yaml(
    client: &AtlassianClient,
    change: Result<ScreenChange>,
    consent: Consent,
    dry_run: bool,
) -> Result<String> {
    if !dry_run && matches!(consent, Consent::Confirm(false)) {
        bail!(
            "Refusing without `confirm: true`. Nothing was read or changed. Run the call with \
             `dry_run: true` first, which names what it reaches, replaces or removes; tell the \
             user, and pass `confirm: true` once they agree."
        );
    }
    let plan = client.plan_screen_change(&change?).await?;
    if dry_run {
        return dry_run_checked_yaml(
            format!("Would {}.", plan.action),
            plan.method,
            plan.path,
            plan.body,
            plan.notes,
            vec!["that Jira accepts the request, and that you may make it".to_string()],
        );
    }
    if plan.confirm && matches!(consent, Consent::BroadReach(false)) {
        bail!(
            "Refusing without `allow_broad_reach: true` to {}. Nothing was changed.\n{}\nTell \
             the user, and pass `allow_broad_reach: true` only once they agree.",
            plan.action,
            plan.notes.join("\n")
        );
    }
    let written = client.send_screen_write(&plan).await?;
    Ok(serde_norway::to_string(&Written {
        status: "ok",
        done: &plan.done,
        id: written.id,
        notes: &plan.notes,
    })?)
}

/// [`screen_change_yaml`] as a tool's answer.
async fn screen_change_result(
    change: Result<ScreenChange>,
    consent: Consent,
    dry_run: bool,
) -> Result<CallToolResult, McpError> {
    let (client, _) = create_client().map_err(tool_error)?;
    let yaml = screen_change_yaml(&client, change, consent, dry_run)
        .await
        .map_err(tool_error)?;
    Ok(write_result(dry_run, yaml))
}

/// Copies a screen, or (`dry_run`) returns what the copy would do.
async fn screen_copy_yaml(client: &AtlassianClient, params: &ScreenCopyParams) -> Result<String> {
    let plan = client
        .plan_screen_copy(
            params.screen_id,
            &params.name,
            params.description.as_deref(),
        )
        .await?;
    if params.dry_run {
        let mut notes = plan.notes();
        notes.push("Then, with the new screen's ID for <new screen ID>:".to_string());
        notes.extend(plan.step_lines());
        return dry_run_checked_yaml(
            format!("Would {}.", plan.action()),
            plan.create.method,
            plan.create.path.clone(),
            plan.create.body.clone(),
            notes,
            vec!["that Jira accepts the requests, and that you may make them".to_string()],
        );
    }
    let copied = client.send_screen_copy(&plan).await?;
    let done = format!(
        "Copied screen {} {:?} to screen {} {:?}: {} tab(s), {} field(s)",
        plan.source, plan.source_name, copied.id, copied.name, copied.tabs, copied.fields
    );
    Ok(serde_norway::to_string(&Written {
        status: "ok",
        done: &done,
        id: Some(copied.id.to_string()),
        notes: &copied.warnings,
    })?)
}

/// The change `jira_screen_field_move` asks for.
fn field_move(params: ScreenFieldMoveParams) -> Result<ScreenChange> {
    let to = match (params.to, params.after_field_id) {
        (Some(ScreenFieldPosition::First), None) => FieldPlacement::First,
        (Some(ScreenFieldPosition::Last), None) => FieldPlacement::Last,
        (Some(ScreenFieldPosition::Earlier), None) => FieldPlacement::Earlier,
        (Some(ScreenFieldPosition::Later), None) => FieldPlacement::Later,
        (None, Some(after)) => FieldPlacement::After(after),
        _ => bail!("Give exactly one of `to` and `after_field_id`."),
    };
    Ok(ScreenChange::MoveField {
        screen: params.screen_id,
        tab: params.tab,
        field: params.field_id,
        to,
    })
}

/// The change `jira_screen_scheme_update` asks for.
fn scheme_update(params: ScreenSchemeUpdateParams) -> Result<ScreenChange> {
    let slot = |operation: ScreenOperation, screen: Option<u64>| {
        let cleared = params.use_default_for.contains(&operation);
        match (screen, cleared) {
            (Some(_), true) => {
                bail!("An operation cannot both get a screen and be named in `use_default_for`.")
            }
            (Some(id), false) => Ok(Some(ScreenSlot::Screen(id))),
            (None, true) => Ok(Some(ScreenSlot::Default)),
            (None, false) => Ok(None),
        }
    };
    let create = slot(ScreenOperation::Create, params.create_screen_id)?;
    let edit = slot(ScreenOperation::Edit, params.edit_screen_id)?;
    let view = slot(ScreenOperation::View, params.view_screen_id)?;
    Ok(ScreenChange::UpdateScreenScheme {
        scheme: params.scheme_id,
        name: params.name,
        description: params.description,
        default: params.default_screen_id,
        create,
        edit,
        view,
    })
}

async fn available_fields_yaml(client: &AtlassianClient, screen: u64) -> Result<String> {
    let fields = client.get_jira_screen_available_fields(screen).await?;
    Ok(serde_norway::to_string(&fields)?)
}

async fn screen_scheme_list_yaml(
    client: &AtlassianClient,
    params: &SchemeQueryParams,
) -> Result<String> {
    let list = client
        .list_jira_screen_schemes(params.query.as_deref())
        .await?;
    Ok(serde_norway::to_string(&list)?)
}

async fn itss_list_yaml(client: &AtlassianClient, params: &SchemeQueryParams) -> Result<String> {
    let list = client
        .list_jira_issue_type_screen_schemes(params.query.as_deref())
        .await?;
    Ok(serde_norway::to_string(&list)?)
}

async fn itss_get_yaml(client: &AtlassianClient, id: u64) -> Result<String> {
    let detail = client.get_jira_issue_type_screen_scheme(id).await?;
    Ok(serde_norway::to_string(&detail)?)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_screen_tool_router` fn.
#[tool_router(router = jira_screen_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list the fields that can be added to a screen.
    #[tool(
        description = "List the fields that can still be added to a JIRA screen (`screen_id: \
                       10001`): their `id` and `name`. For the fields already on it use \
                       `jira_screen_get`. Requires Administer Jira. Jira Cloud only. Returns \
                       YAML. Mirrors `jiraiya jira screen field available`.",
        annotations(
            title = "List fields that can be added to a Jira screen",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_available_fields(
        &self,
        Parameters(params): Parameters<ScreenAvailableFieldsParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = available_fields_yaml(&client, params.screen_id)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a screen.
    #[tool(
        description = "Create a JIRA screen (`name`, optional `description`), with one empty tab. \
                       Nothing uses it until `jira_screen_scheme_create` or a workflow does; add \
                       fields with `jira_screen_field_add`. Requires Administer Jira. Set \
                       `dry_run: true` to return the request without creating. Jira Cloud only. \
                       Mirrors `jiraiya jira screen create`.",
        annotations(
            title = "Create Jira screen",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_create(
        &self,
        Parameters(params): Parameters<ScreenCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::CreateScreen {
            name: params.name,
            description: params.description,
        };
        screen_change_result(Ok(change), Consent::NotAsked, params.dry_run).await
    }

    /// Tool: copy a screen.
    #[tool(
        description = "Copy a JIRA screen (`screen_id`) with its tabs and fields, in order, to a \
                       new screen `name` (`description` defaults to the source's). Jira has no \
                       copy call, so it is made with several requests; the source is only read, \
                       and the new screen is used by nothing. If one fails part-way, the error \
                       names what was made and how to remove it (`jira_screen_delete`); nothing \
                       is deleted for you. Fields go on the screen only, so one a project's \
                       field configuration lacks stays hidden there, as on the source. Use it to \
                       give a copied workflow's transition screens of their own. Requires \
                       Administer Jira. `dry_run: true` returns the plan and requests. Jira Cloud \
                       only. Mirrors `jiraiya jira screen copy`.",
        annotations(
            title = "Copy Jira screen",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_copy(
        &self,
        Parameters(params): Parameters<ScreenCopyParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = screen_copy_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: change a screen's name or description.
    #[tool(
        description = "Change a JIRA screen's `name` or `description`; supply at least one. A \
                       screen may serve several projects: ask the user first. Requires `confirm: \
                       true`; `dry_run: true` first names the schemes, workflows and projects it \
                       reaches. Requires Administer Jira. Jira Cloud only. Mirrors `jiraiya jira \
                       screen update`.",
        annotations(
            title = "Update Jira screen",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_update(
        &self,
        Parameters(params): Parameters<ScreenUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::UpdateScreen {
            screen: params.screen_id,
            name: params.name,
            description: params.description,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: delete a screen.
    #[tool(
        description = "Delete a JIRA screen that no screen scheme or workflow uses, with its \
                       tabs. It cannot be restored: ask the user first. Requires `confirm: \
                       true`; `dry_run: true` first lists what would be lost. Requires \
                       Administer Jira. Jira Cloud only. Mirrors `jiraiya jira screen delete`.",
        annotations(
            title = "Delete Jira screen",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_delete(
        &self,
        Parameters(params): Parameters<ScreenDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::DeleteScreen {
            screen: params.screen_id,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: add a tab to a screen.
    #[tool(
        description = "Add a tab (`name`) to a JIRA screen. Where the screen reaches more than one \
                       project, or is the Default Screen, this is refused without \
                       `allow_broad_reach: true`, naming what it reaches: ask the user first. \
                       Requires Administer Jira. `dry_run: true` previews. Jira Cloud only. Mirrors \
                       `jiraiya jira screen tab add`.",
        annotations(
            title = "Add Jira screen tab",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_tab_add(
        &self,
        Parameters(params): Parameters<ScreenTabAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::AddTab {
            screen: params.screen_id,
            name: params.name,
        };
        let consent = Consent::BroadReach(params.allow_broad_reach);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: rename a screen tab.
    #[tool(
        description = "Rename a tab of a JIRA screen (`tab` by ID or name, `name` the new one), \
                       in every project the screen serves. Requires `confirm: true`; `dry_run: \
                       true` first names those projects. Requires Administer Jira. Jira Cloud \
                       only. Mirrors `jiraiya jira screen tab rename`.",
        annotations(
            title = "Rename Jira screen tab",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_tab_rename(
        &self,
        Parameters(params): Parameters<ScreenTabRenameParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::RenameTab {
            screen: params.screen_id,
            tab: params.tab,
            name: params.name,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: move a screen tab.
    #[tool(
        description = "Move a tab of a JIRA screen to `position` (`0` is the first), in every \
                       project the screen serves. Requires `confirm: true`; `dry_run: true` \
                       first shows the current order and those projects. Requires Administer \
                       Jira. Jira Cloud only. Mirrors `jiraiya jira screen tab move`.",
        annotations(
            title = "Move Jira screen tab",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_tab_move(
        &self,
        Parameters(params): Parameters<ScreenTabMoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::MoveTab {
            screen: params.screen_id,
            tab: params.tab,
            position: params.position,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: delete a screen tab.
    #[tool(
        description = "Delete a tab of a JIRA screen (`tab` by ID or name): its fields come off \
                       the screen in every project it serves. Ask the user first. Requires \
                       `confirm: true`; `dry_run: true` first lists the fields and projects. \
                       Requires Administer Jira. Jira Cloud \
                       only. Mirrors `jiraiya jira screen tab delete`.",
        annotations(
            title = "Delete Jira screen tab",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_tab_delete(
        &self,
        Parameters(params): Parameters<ScreenTabDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::DeleteTab {
            screen: params.screen_id,
            tab: params.tab,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: put a field on a screen.
    #[tool(
        description = "Add a field (`field_id`, e.g. `duedate` or `customfield_10001`) to a tab of \
                       a JIRA screen. It goes on the screen only: no project's field configuration \
                       is changed, so issue views do not show it until it is associated there. \
                       Where the screen reaches more than one project, or is the Default Screen, \
                       this is refused without `allow_broad_reach: true`, naming what it reaches: \
                       ask the user first. Requires Administer Jira. `dry_run: true` previews. Jira \
                       Cloud only. Mirrors `jiraiya jira screen field add`.",
        annotations(
            title = "Add field to Jira screen",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_field_add(
        &self,
        Parameters(params): Parameters<ScreenFieldAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::AddField {
            screen: params.screen_id,
            tab: params.tab,
            field: params.field_id,
        };
        let consent = Consent::BroadReach(params.allow_broad_reach);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: take a field off a screen.
    #[tool(
        description = "Remove a field (`field_id`) from a JIRA screen, in every project the \
                       screen serves; issues keep their values. Ask the user first. Requires \
                       `confirm: true`; `dry_run: true` first names what it reaches. Requires \
                       Administer Jira. Jira Cloud only. Mirrors `jiraiya jira screen field \
                       remove`.",
        annotations(
            title = "Remove field from Jira screen",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_field_remove(
        &self,
        Parameters(params): Parameters<ScreenFieldRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::RemoveField {
            screen: params.screen_id,
            tab: params.tab,
            field: params.field_id,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: move a field within its tab.
    #[tool(
        description = "Move a field within its tab of a JIRA screen: `to` one of `first`, \
                       `last`, `earlier`, `later`, or `after_field_id`. Requires `confirm: \
                       true`; `dry_run: true` first shows the current order and what it reaches. \
                       Requires Administer Jira. Jira Cloud only. Mirrors `jiraiya jira screen \
                       field move`.",
        annotations(
            title = "Move field on Jira screen",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_field_move(
        &self,
        Parameters(params): Parameters<ScreenFieldMoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let (consent, dry_run) = (Consent::Confirm(params.confirm), params.dry_run);
        screen_change_result(field_move(params), consent, dry_run).await
    }

    /// Tool: list screen schemes.
    #[tool(
        description = "List the screen schemes of company-managed JIRA projects with the \
                       default, create, edit and view screen of each (`query` filters by name, \
                       e.g. `PROJ`). Requires Administer Jira. Jira Cloud only. Returns YAML. \
                       Mirrors `jiraiya jira screen-scheme list`.",
        annotations(
            title = "List Jira screen schemes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_scheme_list(
        &self,
        Parameters(params): Parameters<SchemeQueryParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = screen_scheme_list_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a screen scheme.
    #[tool(
        description = "Create a JIRA screen scheme: `name`, `default_screen_id`, and optionally \
                       a screen for create, edit or view. No project uses it until \
                       `jira_issue_type_screen_scheme_create` or `_map` does. Requires \
                       Administer Jira. `dry_run: true` previews. Jira Cloud only. Mirrors \
                       `jiraiya jira screen-scheme create`.",
        annotations(
            title = "Create Jira screen scheme",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_scheme_create(
        &self,
        Parameters(params): Parameters<ScreenSchemeCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::CreateScreenScheme {
            name: params.name,
            description: params.description,
            default: params.default_screen_id,
            create: params.create_screen_id,
            edit: params.edit_screen_id,
            view: params.view_screen_id,
        };
        screen_change_result(Ok(change), Consent::NotAsked, params.dry_run).await
    }

    /// Tool: change a screen scheme.
    #[tool(
        description = "Change a JIRA screen scheme's name, description or screens; \
                       `use_default_for` returns create, edit or view to the default screen. It \
                       changes every project the scheme reaches: ask the user first. Requires \
                       `confirm: true`; `dry_run: true` first names those projects. Requires \
                       Administer Jira. Jira Cloud only. Mirrors `jiraiya jira screen-scheme \
                       update`.",
        annotations(
            title = "Update Jira screen scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_scheme_update(
        &self,
        Parameters(params): Parameters<ScreenSchemeUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (consent, dry_run) = (Consent::Confirm(params.confirm), params.dry_run);
        screen_change_result(scheme_update(params), consent, dry_run).await
    }

    /// Tool: delete a screen scheme.
    #[tool(
        description = "Delete a JIRA screen scheme that no issue type screen scheme maps; its \
                       screens are kept. It cannot be restored: ask the user first. Requires \
                       `confirm: true`; `dry_run: true` previews. Requires Administer Jira. Jira \
                       Cloud only. Mirrors `jiraiya jira screen-scheme delete`.",
        annotations(
            title = "Delete Jira screen scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_scheme_delete(
        &self,
        Parameters(params): Parameters<SchemeDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::DeleteScreenScheme {
            scheme: params.scheme_id,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: list issue type screen schemes.
    #[tool(
        description = "List the issue type screen schemes of company-managed JIRA projects \
                       (`query` filters by name, e.g. `PROJ`). \
                       `jira_issue_type_screen_scheme_get` shows one's mappings and projects, \
                       `jira_project_schemes` the one a project uses. Requires Administer Jira. \
                       Jira Cloud only. Returns YAML. Mirrors `jiraiya jira \
                       issue-type-screen-scheme list`.",
        annotations(
            title = "List Jira issue type screen schemes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_list(
        &self,
        Parameters(params): Parameters<SchemeQueryParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = itss_list_yaml(&client, &params).await.map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read one issue type screen scheme.
    #[tool(
        description = "Read one JIRA issue type screen scheme (`scheme_id: 10001`): the screen \
                       scheme of each issue type (`default` for the rest) and the projects that \
                       use it. Requires Administer Jira. Jira Cloud only. Returns YAML. Mirrors \
                       `jiraiya jira issue-type-screen-scheme show`.",
        annotations(
            title = "Get Jira issue type screen scheme",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_get(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = itss_get_yaml(&client, params.scheme_id)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create an issue type screen scheme.
    #[tool(
        description = "Create a JIRA issue type screen scheme: `name`, `default_screen_scheme_id`, \
                       and `mappings` (`{\"10001\": 10002}`: issue type ID to screen scheme ID) for \
                       issue types with a screen scheme of their own. No project uses it until \
                       `jira_issue_type_screen_scheme_assign`. Requires Administer Jira. `dry_run: \
                       true` previews. Jira Cloud only. Mirrors `jiraiya jira \
                       issue-type-screen-scheme create`.",
        annotations(
            title = "Create Jira issue type screen scheme",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_create(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::CreateIssueTypeScreenScheme {
            name: params.name,
            description: params.description,
            default: params.default_screen_scheme_id,
            mappings: params.mappings.into_iter().collect(),
        };
        screen_change_result(Ok(change), Consent::NotAsked, params.dry_run).await
    }

    /// Tool: change an issue type screen scheme's name or description.
    #[tool(
        description = "Change a JIRA issue type screen scheme's `name` or `description`. Requires \
                       `confirm: true`; `dry_run: true` first shows old and new, and its \
                       projects. Requires Administer Jira. Jira Cloud only. Mirrors `jiraiya \
                       jira issue-type-screen-scheme update`.",
        annotations(
            title = "Update Jira issue type screen scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_update(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::UpdateIssueTypeScreenScheme {
            scheme: params.scheme_id,
            name: params.name,
            description: params.description,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: change the default screen scheme of an issue type screen scheme.
    #[tool(
        description = "Change the screen scheme that the unmapped issue types of a JIRA issue \
                       type screen scheme use, in every project it serves: ask the user first. \
                       Requires `confirm: true`; `dry_run: true` first names those projects. \
                       Requires Administer Jira. Jira Cloud only. Mirrors `jiraiya jira \
                       issue-type-screen-scheme set-default`.",
        annotations(
            title = "Set default screen scheme of Jira issue type screen scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_set_default(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeSetDefaultParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::SetDefaultScreenScheme {
            scheme: params.scheme_id,
            screen_scheme: params.screen_scheme_id,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: give issue types screen schemes of their own.
    #[tool(
        description = "Give issue types screen schemes of their own in a JIRA issue type screen \
                       scheme (`mappings: {\"10001\": 10002}`, issue type ID to screen scheme ID), \
                       in every project it serves: ask the user first. A type already mapped is \
                       refused: unmap it first. Requires `confirm: true`; `dry_run: true` first \
                       names the projects. Requires Administer Jira. Jira Cloud only. Mirrors \
                       `jiraiya jira issue-type-screen-scheme map`.",
        annotations(
            title = "Map issue types to Jira screen schemes",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_map(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeMapParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::MapIssueTypes {
            scheme: params.scheme_id,
            mappings: params.mappings.into_iter().collect(),
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: return issue types to the default screen scheme.
    #[tool(
        description = "Return issue types to the default screen scheme of a JIRA issue type \
                       screen scheme (`issue_type_ids`), in every project it serves: ask the \
                       user first. Requires `confirm: true`; `dry_run: true` first names the \
                       projects. Requires Administer Jira. Jira Cloud only. Mirrors `jiraiya \
                       jira issue-type-screen-scheme unmap`.",
        annotations(
            title = "Unmap issue types from Jira screen schemes",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_unmap(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeUnmapParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::UnmapIssueTypes {
            scheme: params.scheme_id,
            issue_types: params.issue_type_ids,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: delete an issue type screen scheme.
    #[tool(
        description = "Delete a JIRA issue type screen scheme that no project uses; its screen \
                       schemes are kept. It cannot be restored: ask the user first. Requires \
                       `confirm: true`; `dry_run: true` previews. Requires Administer Jira. Jira \
                       Cloud only. Mirrors `jiraiya jira issue-type-screen-scheme delete`.",
        annotations(
            title = "Delete Jira issue type screen scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_delete(
        &self,
        Parameters(params): Parameters<SchemeDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::DeleteIssueTypeScreenScheme {
            scheme: params.scheme_id,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }

    /// Tool: give a project an issue type screen scheme.
    #[tool(
        description = "Give a company-managed JIRA project (`project: PROJ`) an issue type screen \
                       scheme (`scheme_id`): its create, edit and view screens become those of \
                       the scheme. Ask the user first. Requires `confirm: true`; `dry_run: true` \
                       first names the scheme it replaces. Requires Administer Jira. Jira Cloud \
                       only. Mirrors `jiraiya jira issue-type-screen-scheme assign`.",
        annotations(
            title = "Assign Jira issue type screen scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_issue_type_screen_scheme_assign(
        &self,
        Parameters(params): Parameters<IssueTypeScreenSchemeAssignParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = ScreenChange::AssignIssueTypeScreenScheme {
            scheme: params.scheme_id,
            project: params.project,
        };
        let consent = Consent::Confirm(params.confirm);
        screen_change_result(Ok(change), consent, params.dry_run).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_screen_reach::tests::{client, site};
    use crate::test_support::atlassian_env::AtlassianEnvGuard;

    fn params<T: for<'de> Deserialize<'de>>(value: serde_json::Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    fn remove() -> ScreenChange {
        ScreenChange::RemoveField {
            screen: 10,
            tab: None,
            field: "labels".to_string(),
        }
    }

    #[tokio::test]
    async fn a_write_is_previewed_refused_and_then_sent() {
        let server = site().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields/labels"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);

        let preview = screen_change_yaml(&client, Ok(remove()), Consent::Confirm(false), true)
            .await
            .unwrap();
        assert!(preview.contains("Would remove field labels"), "{preview}");
        assert!(preview.contains("It reaches project WEB."), "{preview}");
        assert!(preview.contains("/fields/labels"), "{preview}");

        let read = server.received_requests().await.unwrap().len();
        let refusal = screen_change_yaml(&client, Ok(remove()), Consent::Confirm(false), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("`confirm: true`"), "{refusal}");
        assert_eq!(server.received_requests().await.unwrap().len(), read);

        let sent = screen_change_yaml(&client, Ok(remove()), Consent::Confirm(true), false)
            .await
            .unwrap();
        assert!(sent.contains("status: ok"), "{sent}");
        assert!(sent.contains("Removed field labels"), "{sent}");
    }

    #[tokio::test]
    async fn a_broad_addition_is_refused_with_what_it_reaches() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme/20/project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "values": [{ "id": "1001", "key": "WEB" }, { "id": "1007", "key": "NEW" }]
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "id": 102, "name": "More" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let add = || {
            Ok(ScreenChange::AddTab {
                screen: 10,
                name: "More".to_string(),
            })
        };
        let refusal = screen_change_yaml(&client, add(), Consent::BroadReach(false), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("`allow_broad_reach: true`"), "{refusal}");
        assert!(refusal.contains("NEW, WEB"), "{refusal}");
        let sent = screen_change_yaml(&client, add(), Consent::BroadReach(true), false)
            .await
            .unwrap();
        assert!(sent.contains("id: '102'"), "{sent}");
    }

    #[tokio::test]
    async fn a_copy_is_previewed_refused_when_unnamed_and_then_made() {
        let server = site().await;
        let client = client(&server);
        let params = |name: &str, dry_run| ScreenCopyParams {
            screen_id: 10,
            name: name.to_string(),
            description: None,
            dry_run,
        };

        let preview = screen_copy_yaml(&client, &params("Copy", true))
            .await
            .unwrap();
        for expected in [
            "dry_run: true",
            "Would copy screen 10",
            "POST",
            "/rest/api/3/screens",
            "2 tab(s) and 3 field(s)",
            "<new screen ID>",
            "name: Copy",
        ] {
            assert!(preview.contains(expected), "{expected}: {preview}");
        }
        let error = screen_copy_yaml(&client, &params(" ", false))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("name must not be empty"), "{error}");
        // Only reads, so far.
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() == "GET"));

        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{ "id": 400, "name": "Field Tab" }])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        // The new screen reads back as the source does.
        for (at, body) in [
            (
                "/rest/api/3/screens/40/tabs",
                json!([{ "id": 400, "name": "General" }, { "id": 401, "name": "Extra" }]),
            ),
            (
                "/rest/api/3/screens/40/tabs/400/fields",
                json!([{ "id": "summary", "name": "Summary" }, { "id": "duedate", "name": "Due date" }]),
            ),
            (
                "/rest/api/3/screens/40/tabs/401/fields",
                json!([{ "id": "labels", "name": "Labels" }]),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/screens/40/tabs/400"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 401 })))
            .mount(&server)
            .await;
        for tab in [400, 401] {
            Mock::given(method("POST"))
                .and(path(format!("/rest/api/3/screens/40/tabs/{tab}/fields")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "x" })))
                .mount(&server)
                .await;
        }
        let sent = screen_copy_yaml(&client, &params("Copy", false))
            .await
            .unwrap();
        assert!(sent.contains("status: ok"), "{sent}");
        assert!(sent.contains("id: '40'"), "{sent}");
        assert!(sent.contains("2 tab(s), 3 field(s)"), "{sent}");
    }

    #[tokio::test]
    async fn a_creation_needs_no_confirmation_and_returns_the_id() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({ "id": 99, "name": "New" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let create = ScreenChange::CreateScreen {
            name: "New".to_string(),
            description: None,
        };
        let sent = screen_change_yaml(&client(&server), Ok(create), Consent::NotAsked, false)
            .await
            .unwrap();
        assert!(sent.contains("id: '99'"), "{sent}");
    }

    #[test]
    fn a_move_names_exactly_one_place() {
        for (place, expected) in [
            (json!({ "to": "first" }), FieldPlacement::First),
            (json!({ "to": "last" }), FieldPlacement::Last),
            (json!({ "to": "earlier" }), FieldPlacement::Earlier),
            (json!({ "to": "later" }), FieldPlacement::Later),
            (
                json!({ "after_field_id": "summary" }),
                FieldPlacement::After("summary".to_string()),
            ),
        ] {
            let mut value = json!({ "screen_id": 10, "field_id": "labels" });
            value
                .as_object_mut()
                .unwrap()
                .extend(place.as_object().unwrap().clone());
            let change = field_move(params(value).0).unwrap();
            let ScreenChange::MoveField { to, .. } = change else {
                panic!("not a move");
            };
            assert_eq!(to, expected);
        }
        for value in [
            json!({ "screen_id": 10, "field_id": "labels" }),
            json!({ "screen_id": 10, "field_id": "labels", "to": "first",
                "after_field_id": "summary" }),
        ] {
            assert!(field_move(params(value).0).is_err());
        }
    }

    #[test]
    fn a_scheme_operation_takes_a_screen_or_the_default_not_both() {
        let change = scheme_update(
            params(json!({ "scheme_id": 50, "edit_screen_id": 11,
                "use_default_for": ["create"] }))
            .0,
        )
        .unwrap();
        let ScreenChange::UpdateScreenScheme {
            create, edit, view, ..
        } = change
        else {
            panic!("not an update");
        };
        assert_eq!(create, Some(ScreenSlot::Default));
        assert_eq!(edit, Some(ScreenSlot::Screen(11)));
        assert_eq!(view, None);
        let both = params(json!({ "scheme_id": 50, "view_screen_id": 11,
            "use_default_for": ["view"] }));
        assert!(scheme_update(both.0).is_err());
    }

    /// Every handler, against the site of the environment.
    #[tokio::test]
    async fn each_tool_answers() {
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");
        let tools = JiraiyaServer::new();

        macro_rules! ok {
            ($tool:ident, $value:tt) => {
                let result = tools.$tool(params(json!($value))).await;
                assert!(result.is_ok(), "{}: {result:?}", stringify!($tool));
            };
        }

        ok!(jira_screen_available_fields, { "screen_id": 10 });
        ok!(jira_screen_create, { "name": "New", "dry_run": true });
        ok!(jira_screen_copy, { "screen_id": 10, "name": "New", "dry_run": true });
        ok!(jira_screen_update, { "screen_id": 10, "name": "New", "dry_run": true });
        ok!(jira_screen_tab_add, { "screen_id": 10, "name": "More", "dry_run": true });
        ok!(jira_screen_tab_rename,
            { "screen_id": 10, "tab": "Extra", "name": "More", "dry_run": true });
        ok!(jira_screen_tab_move,
            { "screen_id": 10, "tab": "Extra", "position": 0, "dry_run": true });
        ok!(jira_screen_tab_delete, { "screen_id": 10, "tab": "Extra", "dry_run": true });
        ok!(jira_screen_field_add,
            { "screen_id": 10, "field_id": "environment", "tab": "Extra", "dry_run": true });
        ok!(jira_screen_field_remove,
            { "screen_id": 10, "field_id": "labels", "dry_run": true });
        ok!(jira_screen_field_move,
            { "screen_id": 10, "field_id": "summary", "to": "first", "dry_run": true });
        ok!(jira_screen_scheme_list, {});
        ok!(jira_screen_scheme_create,
            { "name": "New", "default_screen_id": 10, "dry_run": true });
        ok!(jira_screen_scheme_update,
            { "scheme_id": 50, "name": "New", "dry_run": true });
        ok!(jira_screen_scheme_delete, { "scheme_id": 52, "dry_run": true });
        ok!(jira_issue_type_screen_scheme_list, {});
        ok!(jira_issue_type_screen_scheme_get, { "scheme_id": 20 });
        ok!(jira_issue_type_screen_scheme_create,
            { "name": "New", "default_screen_scheme_id": 50, "dry_run": true });
        ok!(jira_issue_type_screen_scheme_update,
            { "scheme_id": 20, "name": "New", "dry_run": true });
        ok!(jira_issue_type_screen_scheme_set_default,
            { "scheme_id": 20, "screen_scheme_id": 52, "dry_run": true });
        ok!(jira_issue_type_screen_scheme_map, { "scheme_id": 20,
            "mappings": { "1": 52 }, "dry_run": true });
        ok!(jira_issue_type_screen_scheme_unmap,
            { "scheme_id": 20, "issue_type_ids": ["3"], "dry_run": true });
        ok!(jira_issue_type_screen_scheme_delete, { "scheme_id": 22, "dry_run": true });
        ok!(jira_issue_type_screen_scheme_assign,
            { "scheme_id": 21, "project": "WEB", "dry_run": true });

        let in_use = tools
            .jira_screen_delete(params(json!({ "screen_id": 10, "dry_run": true })))
            .await;
        assert!(in_use.is_err(), "{in_use:?}");
    }
}
