//! MCP tool handlers that write JIRA Cloud custom fields and field schemes.
//!
//! They cover contexts, options and field associations, and read the contexts
//! and schemes those writes name. `jira_field_list` and `jira_field_options`
//! are in [`super::jira_tools`].
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server. Every write is one `FieldChange`, handled by
//! `field_change_yaml`.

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
use crate::atlassian::jira_field_write::{CreatedOption, FieldChange};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_field_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldCreateParams {
    /// Name of the new field.
    pub name: String,
    /// Field type: `select`, `multiselect`, `radiobuttons`, `multicheckboxes`,
    /// `cascadingselect`, `textfield`, `textarea`, `float`, `datepicker`,
    /// `datetime`, `userpicker`, `multiuserpicker`, `grouppicker`,
    /// `multigrouppicker`, `version`, `multiversion`, `project`, `labels`,
    /// `url`, `readonlyfield`, `importid`, or the full key of an app's type.
    #[serde(rename = "type")]
    pub field_type: String,
    /// Field description.
    #[serde(default)]
    pub description: Option<String>,
    /// Searcher that makes the field searchable, by short or full key, or
    /// `none`. Omit for the type's own.
    #[serde(default)]
    pub searcher: Option<String>,
    /// Must be `true` to create a field when a custom field of this name
    /// exists, which Jira allows. Defaults to `false`.
    #[serde(default)]
    pub allow_duplicate_name: bool,
    /// Return the request that would be sent without creating the field.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldUpdateParams {
    /// Custom field ID, e.g. `customfield_10001`.
    pub field_id: String,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description; `""` clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// New searcher, by short or full key. Omit to leave unchanged.
    #[serde(default)]
    pub searcher: Option<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it replaces, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_trash` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldTrashParams {
    /// Custom field ID, e.g. `customfield_10001`.
    pub field_id: String,
    /// Must be `true` to authorise the move to the trash. Not needed with
    /// `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what uses the field,
    /// without sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_restore` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldRestoreParams {
    /// ID of a custom field in the trash.
    pub field_id: String,
    /// Return the request that would be sent without restoring the field.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_context_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldContextListParams {
    /// Custom field ID, e.g. `customfield_10001`.
    pub field_id: String,
}

/// Parameters for the `jira_field_context_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldContextCreateParams {
    /// Custom field ID, e.g. `customfield_10001`.
    pub field_id: String,
    /// Name of the context.
    pub name: String,
    /// Context description.
    #[serde(default)]
    pub description: Option<String>,
    /// Keys or IDs of the projects the context is for. Give these or
    /// `all_projects`.
    #[serde(default)]
    pub projects: Vec<String>,
    /// Make the context apply to all projects.
    #[serde(default)]
    pub all_projects: bool,
    /// IDs of the issue types the context is limited to. Omit for all.
    #[serde(default)]
    pub issue_type_ids: Vec<String>,
    /// Must be `true` to authorise the change: projects that leave the field's
    /// global context lose the options they pick from. Not needed with
    /// `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it replaces, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_context_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldContextUpdateParams {
    /// Custom field ID.
    pub field_id: String,
    /// Context ID, from `jira_field_context_list`.
    pub context_id: String,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description; `""` clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent without sending it. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_context_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldContextDeleteParams {
    /// Custom field ID.
    pub field_id: String,
    /// Context ID, from `jira_field_context_list`.
    pub context_id: String,
    /// Must be `true` to authorise the delete. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would be deleted without deleting it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_context_add_project` and
/// `jira_field_context_remove_project` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldContextProjectParams {
    /// Custom field ID.
    pub field_id: String,
    /// Context ID, from `jira_field_context_list`.
    pub context_id: String,
    /// Project keys or IDs.
    pub projects: Vec<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it replaces, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_option_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldOptionAddParams {
    /// Custom field ID.
    pub field_id: String,
    /// Context ID. Required when the field has several contexts.
    #[serde(default)]
    pub context_id: Option<String>,
    /// Values of the new options, in the order they are to have.
    pub values: Vec<String>,
    /// Option ID to add these under, in a cascading select.
    #[serde(default)]
    pub parent_option_id: Option<String>,
    /// Add the options disabled.
    #[serde(default)]
    pub disabled: bool,
    /// Must be `true` to authorise the change: every project that picks from
    /// the context is offered the new options. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the projects it reaches,
    /// without sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_option_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldOptionUpdateParams {
    /// Custom field ID.
    pub field_id: String,
    /// Context ID. Required when the field has several contexts.
    #[serde(default)]
    pub context_id: Option<String>,
    /// Option ID, from `jira_field_options`.
    pub option_id: String,
    /// New value; issues that have the option show it. Omit to leave
    /// unchanged.
    #[serde(default)]
    pub value: Option<String>,
    /// `true` disables the option, `false` enables it. Omit to leave
    /// unchanged.
    #[serde(default)]
    pub disabled: Option<bool>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and what it replaces, without
    /// sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_option_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldOptionDeleteParams {
    /// Custom field ID.
    pub field_id: String,
    /// Context ID. Required when the field has several contexts.
    #[serde(default)]
    pub context_id: Option<String>,
    /// Option ID, from `jira_field_options`.
    pub option_id: String,
    /// Must be `true` to authorise the delete. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would be deleted, with the count of issues that have it,
    /// without deleting it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_associate` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldAssociateParams {
    /// Field IDs, at most 50.
    pub field_ids: Vec<String>,
    /// Keys or IDs of company-managed projects.
    pub projects: Vec<String>,
    /// Must be `true` to authorise the change. Call with `dry_run` first and
    /// tell the user which other projects it names. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the other projects it
    /// reaches, without sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_scheme_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldSchemeListParams {
    /// Only the scheme this project (key or ID) uses. Omit for all.
    #[serde(default)]
    pub project: Option<String>,
}

/// Parameters for the `jira_field_scheme_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldSchemeGetParams {
    /// Field scheme ID.
    pub scheme_id: String,
    /// Only this field ID. Omit for all fields.
    #[serde(default)]
    pub field_id: Option<String>,
}

/// Parameters for the `jira_field_scheme_clone` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldSchemeCloneParams {
    /// ID of the field scheme to copy.
    pub scheme_id: String,
    /// Name of the copy.
    pub name: String,
    /// Description of the copy.
    #[serde(default)]
    pub description: Option<String>,
    /// Return the request that would be sent without sending it. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_scheme_assign` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldSchemeAssignParams {
    /// Field scheme ID.
    pub scheme_id: String,
    /// Keys or IDs of company-managed projects.
    pub projects: Vec<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the fields the projects
    /// would lose and gain, without sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_scheme_set` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldSchemeSetParams {
    /// Field scheme ID.
    pub scheme_id: String,
    /// Field ID, custom or system.
    pub field_id: String,
    /// Whether the field is required. Omit to leave unchanged.
    #[serde(default)]
    pub required: Option<bool>,
    /// The field's description in this scheme; `""` clears it. Omit to leave
    /// unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Must be `true` to authorise the change. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the projects it reaches,
    /// without sending it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_field_scheme_remove_field` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FieldSchemeRemoveFieldParams {
    /// Field scheme ID.
    pub scheme_id: String,
    /// Field IDs to remove.
    pub field_ids: Vec<String>,
    /// Must be `true` to authorise the removal. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent, and the projects it reaches,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    options: Vec<CreatedOption>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    notes: &'a [String],
}

/// What `change` does, for a refusal made before anything is read.
fn summary(change: &FieldChange) -> &'static str {
    match change {
        FieldChange::CreateField { .. } => "create a custom field",
        FieldChange::UpdateField { .. } => "change a custom field in every project that has it",
        FieldChange::TrashField { .. } => "move a custom field to the trash",
        FieldChange::RestoreField { .. } => "restore a custom field",
        FieldChange::CreateContext { .. } => {
            "create a field context, which can replace the options projects pick from"
        }
        FieldChange::UpdateContext { .. } => "change a field context",
        FieldChange::DeleteContext { .. } => "delete a field context with its options",
        FieldChange::AddContextProjects { .. } => {
            "move projects into a field context, which can replace the options they pick from"
        }
        FieldChange::RemoveContextProjects { .. } => "move projects out of a field context",
        FieldChange::AddOptions { .. } => {
            "add field options, which every project that picks from the context is offered"
        }
        FieldChange::UpdateOption { .. } => "change a field option",
        FieldChange::DeleteOption { .. } => {
            "delete a field option, clearing it from the issues that have it"
        }
        FieldChange::Associate { .. } => {
            "associate fields, which reaches every project on the same field schemes"
        }
        FieldChange::CloneScheme { .. } => "clone a field scheme",
        FieldChange::AssignScheme { .. } => "move projects to another field scheme",
        FieldChange::SetSchemeField { .. } => "change a field for every project of a field scheme",
        FieldChange::RemoveSchemeFields { .. } => {
            "remove fields from every project of a field scheme"
        }
    }
}

/// Plans `change` and answers with the request (`dry_run`) or sends it.
/// `confirm` is `None` for a tool that takes none, and `Some(false)` is
/// refused before anything is read.
pub(crate) async fn field_change_yaml(
    client: &AtlassianClient,
    change: &FieldChange,
    confirm: Option<bool>,
    dry_run: bool,
) -> Result<String> {
    if confirm == Some(false) && !dry_run {
        bail!(
            "Refusing without `confirm: true` to {}. Run the call with `dry_run: true` first, \
             which names what it reaches, replaces or removes; tell the user, and pass \
             `confirm: true` once they agree.",
            summary(change)
        );
    }
    let plan = client.plan_field_change(change).await?;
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
    // Only a create of a taken name is to be confirmed by a tool that takes no
    // `confirm`.
    if plan.confirm && confirm.is_none() {
        bail!(
            "Refusing without `allow_duplicate_name: true` to {}:\n{}",
            plan.action,
            plan.notes.join("\n")
        );
    }
    let written = client.send_field_write(&plan).await?;
    Ok(serde_norway::to_string(&Written {
        status: "ok",
        done: &plan.done,
        id: written.id,
        options: written.options,
        notes: &plan.notes,
    })?)
}

/// [`field_change_yaml`] as a tool's answer, dropping the cached field
/// catalogue after a call that may have written.
async fn field_change_result(
    server: &JiraiyaServer,
    change: FieldChange,
    confirm: Option<bool>,
    dry_run: bool,
) -> Result<CallToolResult, McpError> {
    let yaml = (async {
        let (client, _) = create_client()?;
        field_change_yaml(&client, &change, confirm, dry_run).await
    })
    .await;
    if !dry_run {
        server.catalogue_cache.forget_fields().await;
    }
    Ok(write_result(dry_run, yaml.map_err(tool_error)?))
}

pub(crate) async fn field_context_list_yaml(
    client: &AtlassianClient,
    params: &FieldContextListParams,
) -> Result<String> {
    let contexts = client.list_jira_field_contexts(&params.field_id).await?;
    Ok(serde_norway::to_string(&contexts)?)
}

pub(crate) async fn field_scheme_list_yaml(
    client: &AtlassianClient,
    params: &FieldSchemeListParams,
) -> Result<String> {
    let schemes = client
        .list_jira_field_schemes(params.project.as_deref())
        .await?;
    Ok(serde_norway::to_string(&schemes)?)
}

pub(crate) async fn field_scheme_get_yaml(
    client: &AtlassianClient,
    params: &FieldSchemeGetParams,
) -> Result<String> {
    let detail = client
        .get_jira_field_scheme(&params.scheme_id, params.field_id.as_deref())
        .await?;
    Ok(serde_norway::to_string(&detail)?)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_field_tool_router` fn.
#[tool_router(router = jira_field_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: create a custom field.
    #[tool(
        description = "Create a JIRA custom field (`name`, `type` such as `select`, \
                       `multiselect`, `textfield` or `float`; optional `description` and \
                       `searcher`). Jira gives it a context for all projects, but no project has \
                       it until `jira_field_associate` puts it in a field scheme; add options \
                       with `jira_field_option_add`. Jira allows two fields of one name; when \
                       one exists this is refused without `allow_duplicate_name: true`, so \
                       reuse it instead where you can. Requires the Administer Jira permission. Returns YAML `{status, \
                       done, id, notes}`. Set `dry_run: true` to return the request without \
                       creating. Jira Cloud only. Mirrors `jiraiya jira field create`.",
        annotations(
            title = "Create Jira custom field",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_create(
        &self,
        Parameters(params): Parameters<FieldCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::CreateField {
            name: params.name,
            field_type: params.field_type,
            description: params.description,
            searcher: params.searcher,
        };
        let allowed = params.allow_duplicate_name.then_some(true);
        field_change_result(self, change, allowed, params.dry_run).await
    }

    /// Tool: update a custom field.
    #[tool(
        description = "Change a JIRA custom field's `name`, `description` or `searcher`, in \
                       every project that has it; supply at least one. Requires `confirm: true` \
                       (`dry_run: true` first shows old and new values). Requires the \
                       Administer Jira permission. Jira Cloud only. Mirrors `jiraiya jira field \
                       update`.",
        annotations(
            title = "Update Jira custom field",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_update(
        &self,
        Parameters(params): Parameters<FieldUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::UpdateField {
            field: params.field_id,
            name: params.name,
            description: params.description,
            searcher: params.searcher,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: move a custom field to the trash.
    #[tool(
        description = "Move a JIRA custom field to the trash: no project has it while it is \
                       there, `jira_field_restore` brings it back, and Jira deletes it for good \
                       after 60 days. Ask the user first. Requires `confirm: true`; `dry_run: \
                       true` first counts the projects, contexts and screens that use it. \
                       Requires the Administer Jira permission. Jira Cloud only. Mirrors \
                       `jiraiya jira field trash`.",
        annotations(
            title = "Trash Jira custom field",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_trash(
        &self,
        Parameters(params): Parameters<FieldTrashParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::TrashField {
            field: params.field_id,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: restore a custom field from the trash.
    #[tool(
        description = "Restore a JIRA custom field from the trash. Requires the Administer Jira \
                       permission. `dry_run: true` returns the request without restoring. Jira \
                       Cloud only. Mirrors `jiraiya jira field restore`.",
        annotations(
            title = "Restore Jira custom field",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_restore(
        &self,
        Parameters(params): Parameters<FieldRestoreParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::RestoreField {
            field: params.field_id,
        };
        field_change_result(self, change, None, params.dry_run).await
    }

    /// Tool: list a custom field's contexts.
    #[tool(
        description = "List the contexts of a JIRA custom field: which projects and issue types \
                       each set of options is for. Returns a YAML list of `{id, name, global, \
                       projects, any_issue_type, issue_types}`. Requires the Administer Jira \
                       permission. Jira Cloud only. Mirrors `jiraiya jira field context list`.",
        annotations(
            title = "List Jira field contexts",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_context_list(
        &self,
        Parameters(params): Parameters<FieldContextListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            field_context_list_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a context.
    #[tool(
        description = "Create a context of a JIRA custom field, for `projects` (keys or IDs, \
                       company-managed) or with `all_projects: true`; optional `issue_type_ids`. \
                       A new context has no options, so projects moved into it from the global \
                       context can pick none until `jira_field_option_add`. Requires `confirm: \
                       true` and the Administer Jira permission; `dry_run: true` first shows \
                       what would be replaced. Jira Cloud only. Mirrors `jiraiya jira \
                       field context create`.",
        annotations(
            title = "Create Jira field context",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_context_create(
        &self,
        Parameters(params): Parameters<FieldContextCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::CreateContext {
            field: params.field_id,
            name: params.name,
            description: params.description,
            projects: params.projects,
            all_projects: params.all_projects,
            issue_types: params.issue_type_ids,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: update a context.
    #[tool(
        description = "Change the `name` or `description` of a JIRA custom field context. \
                       Requires `confirm: true` and the Administer Jira permission. `dry_run: \
                       true` returns the request. Jira Cloud only. Mirrors `jiraiya jira field \
                       context update`.",
        annotations(
            title = "Update Jira field context",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_context_update(
        &self,
        Parameters(params): Parameters<FieldContextUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::UpdateContext {
            field: params.field_id,
            context: params.context_id,
            name: params.name,
            description: params.description,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: delete a context.
    #[tool(
        description = "Delete a JIRA custom field context with its options and default value, \
                       which cannot be brought back; its projects go back to the global context. \
                       Jira does not delete the global context. Ask the user first. Requires \
                       `confirm: true`; `dry_run: true` first names the projects and counts the \
                       issues that have its options. Requires the Administer Jira permission. \
                       Jira Cloud only. Mirrors `jiraiya jira field context delete`.",
        annotations(
            title = "Delete Jira field context",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_context_delete(
        &self,
        Parameters(params): Parameters<FieldContextDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::DeleteContext {
            field: params.field_id,
            context: params.context_id,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: add projects to a context.
    #[tool(
        description = "Move company-managed projects into a JIRA custom field context. Projects \
                       that use the global context now pick from this context's options \
                       instead. Requires `confirm: true`; `dry_run: true` first shows that. \
                       Jira does not limit the global context to projects. Requires the \
                       Administer Jira permission. Jira Cloud only. Mirrors `jiraiya jira field context \
                       add-project`.",
        annotations(
            title = "Add projects to Jira field context",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_context_add_project(
        &self,
        Parameters(params): Parameters<FieldContextProjectParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::AddContextProjects {
            field: params.field_id,
            context: params.context_id,
            projects: params.projects,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: remove projects from a context.
    #[tool(
        description = "Move projects out of a JIRA custom field context; they go back to the \
                       global context. Requires `confirm: true`; `dry_run: true` shows what they \
                       go back to. Requires the Administer Jira permission. Jira Cloud only. \
                       Mirrors `jiraiya jira field context remove-project`.",
        annotations(
            title = "Remove projects from Jira field context",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_context_remove_project(
        &self,
        Parameters(params): Parameters<FieldContextProjectParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::RemoveContextProjects {
            field: params.field_id,
            context: params.context_id,
            projects: params.projects,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: add options.
    #[tool(
        description = "Add options (`values`, in order) to a JIRA custom field context \
                       (`context_id` when the field has several); `parent_option_id` adds \
                       cascading children. Every project that picks from the context is offered \
                       them: call with `dry_run: true` first, which names those projects, and \
                       pass `confirm: true` once the user agrees. Returns YAML `{status, done, \
                       options: [{id, value}]}`. Requires the Administer Jira permission. Jira \
                       Cloud only. Mirrors `jiraiya jira field option add`.",
        annotations(
            title = "Add Jira field options",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_option_add(
        &self,
        Parameters(params): Parameters<FieldOptionAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::AddOptions {
            field: params.field_id,
            context: params.context_id,
            values: params.values,
            parent: params.parent_option_id,
            disabled: params.disabled,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: update an option.
    #[tool(
        description = "Rename (`value`), disable or enable (`disabled`) a JIRA custom field \
                       option in every project that picks from its context. A rename shows on \
                       the issues that have it. Requires `confirm: true`; `dry_run: true` first \
                       names those projects and counts those issues. Requires the Administer Jira \
                       permission. Jira Cloud only. Mirrors `jiraiya jira field option update`.",
        annotations(
            title = "Update Jira field option",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_option_update(
        &self,
        Parameters(params): Parameters<FieldOptionUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::UpdateOption {
            field: params.field_id,
            context: params.context_id,
            option: params.option_id,
            value: params.value,
            disabled: params.disabled,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: delete an option.
    #[tool(
        description = "Delete a JIRA custom field option. Jira clears it from every issue that \
                       has it, which cannot be undone; disabling it \
                       (`jira_field_option_update` with `disabled: true`) keeps the values. Ask \
                       the user first. Requires `confirm: true`; `dry_run: true` first names \
                       the projects and counts the issues. Requires the Administer Jira \
                       permission. Jira Cloud only. Mirrors `jiraiya jira field option delete`.",
        annotations(
            title = "Delete Jira field option",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_option_delete(
        &self,
        Parameters(params): Parameters<FieldOptionDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::DeleteOption {
            field: params.field_id,
            context: params.context_id,
            option: params.option_id,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: associate fields with projects.
    #[tool(
        description = "Make fields available to company-managed projects. Jira adds each field \
                       to the field scheme of each project, so EVERY OTHER PROJECT on that \
                       scheme gets it too. Call with `dry_run: true` first, which names them, \
                       tell the user, and pass `confirm: true` only once they agree. Requires \
                       the Administer Jira permission. Jira Cloud only. Mirrors `jiraiya jira \
                       field associate`.",
        annotations(
            title = "Associate Jira fields with projects",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_associate(
        &self,
        Parameters(params): Parameters<FieldAssociateParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::Associate {
            fields: params.field_ids,
            projects: params.projects,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: list field schemes.
    #[tool(
        description = "List JIRA field schemes (which replace field configurations), or the one \
                       a `project` uses. Returns a YAML list of `{id, name, default, \
                       field_count}`. Requires the Administer Jira permission. Jira Cloud only. \
                       Mirrors `jiraiya jira field scheme list`.",
        annotations(
            title = "List Jira field schemes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_scheme_list(
        &self,
        Parameters(params): Parameters<FieldSchemeListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            field_scheme_list_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: show a field scheme.
    #[tool(
        description = "Show a JIRA field scheme: the projects that use it, and its fields with \
                       whether each is required, its description, the issue types it is limited \
                       to and those with settings of their own. `field_id` limits it to one \
                       field. Requires the Administer Jira permission. Jira Cloud only. Mirrors \
                       `jiraiya jira field scheme show`.",
        annotations(
            title = "Get Jira field scheme",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_scheme_get(
        &self,
        Parameters(params): Parameters<FieldSchemeGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            field_scheme_get_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: clone a field scheme.
    #[tool(
        description = "Copy a JIRA field scheme. No project uses the copy until \
                       `jira_field_scheme_assign`. Returns YAML `{status, done, id}`. Requires \
                       the Administer Jira permission. `dry_run: true` returns the request. \
                       Jira Cloud only. Mirrors `jiraiya jira field scheme clone`.",
        annotations(
            title = "Clone Jira field scheme",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_scheme_clone(
        &self,
        Parameters(params): Parameters<FieldSchemeCloneParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::CloneScheme {
            scheme: params.scheme_id,
            name: params.name,
            description: params.description,
        };
        field_change_result(self, change, None, params.dry_run).await
    }

    /// Tool: assign a field scheme to projects.
    #[tool(
        description = "Move company-managed projects to a JIRA field scheme. They get its \
                       fields and required settings instead of their scheme's. Requires \
                       `confirm: true`; `dry_run: true` first lists the fields they would lose, \
                       gain or find changed. Requires the Administer Jira permission. Jira \
                       Cloud only. Mirrors `jiraiya jira field scheme assign`.",
        annotations(
            title = "Assign Jira field scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_scheme_assign(
        &self,
        Parameters(params): Parameters<FieldSchemeAssignParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::AssignScheme {
            scheme: params.scheme_id,
            projects: params.projects,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: change a field in a scheme.
    #[tool(
        description = "Make a field `required` or not in a JIRA field scheme, or set its \
                       `description` there, for EVERY project of the scheme. Requires \
                       `confirm: true`; `dry_run: true` first names those projects. Requires \
                       the Administer Jira permission. Jira Cloud only. Mirrors `jiraiya jira \
                       field scheme set`.",
        annotations(
            title = "Change a field in a Jira field scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_scheme_set(
        &self,
        Parameters(params): Parameters<FieldSchemeSetParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::SetSchemeField {
            scheme: params.scheme_id,
            field: params.field_id,
            required: params.required,
            description: params.description,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }

    /// Tool: remove fields from a scheme.
    #[tool(
        description = "Remove fields from a JIRA field scheme, which hides them in EVERY \
                       project of the scheme and drops what it said of them (required, \
                       description). Ask the user first. Requires `confirm: true`; `dry_run: \
                       true` first names those projects. Requires the Administer Jira \
                       permission. Jira Cloud only. Mirrors `jiraiya jira field scheme \
                       remove-field`.",
        annotations(
            title = "Remove fields from a Jira field scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_field_scheme_remove_field(
        &self,
        Parameters(params): Parameters<FieldSchemeRemoveFieldParams>,
    ) -> Result<CallToolResult, McpError> {
        let change = FieldChange::RemoveSchemeFields {
            scheme: params.scheme_id,
            fields: params.field_ids,
        };
        field_change_result(self, change, Some(params.confirm), params.dry_run).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::field_site::{site, writes};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn association() -> FieldChange {
        FieldChange::Associate {
            fields: vec!["summary".to_string()],
            projects: vec!["OWN".to_string()],
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_call_is_refused_before_anything_is_read() {
        let server = site().await;
        let error = field_change_yaml(&client(&server), &association(), Some(false), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("to associate fields"), "{error}");
        assert!(error.contains("`dry_run: true`"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_answers_with_the_request_and_the_reach() {
        let server = site().await;
        let yaml = field_change_yaml(&client(&server), &association(), Some(false), true)
            .await
            .unwrap();
        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("method: PUT"), "{yaml}");
        assert!(yaml.contains("field(s) too: OTHER."), "{yaml}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_confirmed_call_sends_and_answers_with_what_was_done() {
        let server = site().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/field/association"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let yaml = field_change_yaml(&client(&server), &association(), Some(true), false)
            .await
            .unwrap();
        assert!(yaml.starts_with("status: ok\ndone: "), "{yaml}");
        assert!(yaml.contains("field(s) too: OTHER."), "{yaml}");
        assert_eq!(writes(&server).await.len(), 1);
    }

    /// Each change names itself in its own words.
    #[test]
    fn every_change_has_a_summary() {
        let text = String::new;
        let changes = [
            FieldChange::CreateField {
                name: text(),
                field_type: text(),
                description: None,
                searcher: None,
            },
            FieldChange::UpdateField {
                field: text(),
                name: None,
                description: None,
                searcher: None,
            },
            FieldChange::TrashField { field: text() },
            FieldChange::RestoreField { field: text() },
            FieldChange::CreateContext {
                field: text(),
                name: text(),
                description: None,
                projects: Vec::new(),
                all_projects: false,
                issue_types: Vec::new(),
            },
            FieldChange::UpdateContext {
                field: text(),
                context: text(),
                name: None,
                description: None,
            },
            FieldChange::DeleteContext {
                field: text(),
                context: text(),
            },
            FieldChange::AddContextProjects {
                field: text(),
                context: text(),
                projects: Vec::new(),
            },
            FieldChange::RemoveContextProjects {
                field: text(),
                context: text(),
                projects: Vec::new(),
            },
            FieldChange::AddOptions {
                field: text(),
                context: None,
                values: Vec::new(),
                parent: None,
                disabled: false,
            },
            FieldChange::UpdateOption {
                field: text(),
                context: None,
                option: text(),
                value: None,
                disabled: None,
            },
            FieldChange::DeleteOption {
                field: text(),
                context: None,
                option: text(),
            },
            association(),
            FieldChange::CloneScheme {
                scheme: text(),
                name: text(),
                description: None,
            },
            FieldChange::AssignScheme {
                scheme: text(),
                projects: Vec::new(),
            },
            FieldChange::SetSchemeField {
                scheme: text(),
                field: text(),
                required: None,
                description: None,
            },
            FieldChange::RemoveSchemeFields {
                scheme: text(),
                fields: Vec::new(),
            },
        ];
        let summaries: std::collections::BTreeSet<_> = changes.iter().map(summary).collect();
        assert_eq!(summaries.len(), changes.len());
    }

    #[tokio::test]
    async fn a_second_field_of_a_name_needs_to_be_allowed() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "customfield_7"})))
            .mount(&server)
            .await;
        let change = FieldChange::CreateField {
            name: "gate".to_string(),
            field_type: "select".to_string(),
            description: None,
            searcher: None,
        };
        let error = field_change_yaml(&client(&server), &change, None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("`allow_duplicate_name: true`"), "{error}");
        assert!(error.contains("(customfield_1)"), "{error}");
        assert!(writes(&server).await.is_empty());
        let yaml = field_change_yaml(&client(&server), &change, Some(true), false)
            .await
            .unwrap();
        assert!(yaml.contains("id: customfield_7"), "{yaml}");
    }

    #[tokio::test]
    async fn the_reads_answer_in_yaml() {
        let server = site().await;
        let client = client(&server);
        let contexts = field_context_list_yaml(
            &client,
            &FieldContextListParams {
                field_id: "customfield_1".to_string(),
            },
        )
        .await
        .unwrap();
        assert!(contexts.contains("- OWN"), "{contexts}");
        let schemes = field_scheme_list_yaml(&client, &FieldSchemeListParams { project: None })
            .await
            .unwrap();
        assert!(schemes.contains("name: Default"), "{schemes}");
        let scheme = field_scheme_get_yaml(
            &client,
            &FieldSchemeGetParams {
                scheme_id: "7".to_string(),
                field_id: None,
            },
        )
        .await
        .unwrap();
        assert!(scheme.contains("key: OTHER"), "{scheme}");
    }

    fn params<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    /// Every tool builds its own change and reaches the site: each write as a
    /// dry run, which sends nothing.
    #[tokio::test]
    async fn every_tool_runs() {
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tools = JiraiyaServer::new();
        let field = "customfield_1";
        macro_rules! ok {
            ($tool:ident, $arguments:tt) => {
                let result = tools.$tool(params(json!($arguments))).await;
                assert!(result.is_ok(), "{}: {result:?}", stringify!($tool));
            };
        }
        ok!(jira_field_create, {"name": "n", "type": "float", "dry_run": true});
        ok!(jira_field_update, {"field_id": field, "name": "n", "dry_run": true});
        ok!(jira_field_trash, {"field_id": field, "dry_run": true});
        ok!(jira_field_restore, {"field_id": "customfield_8", "dry_run": true});
        ok!(jira_field_context_list, {"field_id": field});
        ok!(jira_field_context_create,
            {"field_id": field, "name": "n", "projects": ["NEW"], "dry_run": true});
        ok!(jira_field_context_update,
            {"field_id": field, "context_id": "200", "name": "n", "dry_run": true});
        ok!(jira_field_context_delete,
            {"field_id": field, "context_id": "200", "dry_run": true});
        ok!(jira_field_context_add_project,
            {"field_id": field, "context_id": "200", "projects": ["NEW"], "dry_run": true});
        ok!(jira_field_option_add,
            {"field_id": field, "context_id": "100", "values": ["v"], "dry_run": true});
        ok!(jira_field_option_update,
            {"field_id": field, "context_id": "100", "option_id": "1", "value": "v",
             "dry_run": true});
        ok!(jira_field_option_delete,
            {"field_id": field, "context_id": "100", "option_id": "1", "dry_run": true});
        ok!(jira_field_associate,
            {"field_ids": [field], "projects": ["OWN"], "dry_run": true});
        ok!(jira_field_scheme_list, {});
        ok!(jira_field_scheme_get, {"scheme_id": "7"});
        ok!(jira_field_scheme_clone, {"scheme_id": "7", "name": "n", "dry_run": true});
        ok!(jira_field_scheme_assign,
            {"scheme_id": "7", "projects": ["NEW"], "dry_run": true});
        ok!(jira_field_scheme_set,
            {"scheme_id": "7", "field_id": "customfield_2", "required": true, "dry_run": true});
        ok!(jira_field_scheme_remove_field,
            {"scheme_id": "7", "field_ids": ["customfield_2"], "dry_run": true});
        // The only project of the context cannot be removed beside a global
        // one, so this answers with that refusal.
        let refused = tools
            .jira_field_context_remove_project(params(json!(
                {"field_id": field, "context_id": "200", "projects": ["OWN"], "dry_run": true}
            )))
            .await;
        assert!(refused.is_err());
        assert!(writes(&server).await.is_empty());
    }
}
