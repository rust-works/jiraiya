//! MCP tool handlers that write JIRA Cloud workflows: copy, create, update,
//! validate and delete.
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::content_input::require_content_input;
use super::dry_run::{dry_run_checked_yaml, dry_run_delete_yaml};
use super::server::JiraiyaServer;
use super::truncate::{build_truncated_result, write_result};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::interrupt::Cancelled;
use crate::atlassian::jira_workflow_screen::WorkflowSelector;
use crate::atlassian::jira_workflow_write::{
    refuse, CopiedScreen, CreatedWorkflow, RepointedTransition, SharedScreen, UpdatedWorkflow,
    WorkflowCopyPlan, WorkflowDefinition, WorkflowIssue, WorkflowProject, WorkflowTask,
    WorkflowWrite, TASK_INTERVAL, TASK_TIMEOUT,
};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_workflow_copy` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowCopyParams {
    /// Name or UUID of the workflow to copy. Mutually exclusive with `project`
    /// / `issue_type`.
    #[serde(default)]
    pub workflow: Option<String>,
    /// Project key or ID, to copy the workflow it uses for `issue_type`.
    #[serde(default)]
    pub project: Option<String>,
    /// Issue type ID or name in `project`.
    #[serde(default)]
    pub issue_type: Option<String>,
    /// Name of the new workflow.
    pub name: String,
    /// Description of the new workflow (default: the source's).
    #[serde(default)]
    pub description: Option<String>,
    /// Also copy each transition screen, named `<source screen> (<name>)`, and
    /// point the new workflow's transitions at the copies.
    #[serde(default)]
    pub copy_screens: bool,
    /// Read the source and return what would be done without writing.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_workflow_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowCreateParams {
    /// The definition as JSON, as `jira_workflow_export` returns it. Give this
    /// or `definition_path`.
    #[serde(default)]
    pub definition: Option<String>,
    /// A file holding the definition.
    #[serde(default)]
    pub definition_path: Option<String>,
    /// Name of the new workflow (default: the name in the definition).
    #[serde(default)]
    pub name: Option<String>,
    /// Have Jira validate the definition and return the request without
    /// creating anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_workflow_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowUpdateParams {
    /// The edited export of the workflow, as JSON. Give this or
    /// `definition_path`.
    #[serde(default)]
    pub definition: Option<String>,
    /// A file holding the edited export.
    #[serde(default)]
    pub definition_path: Option<String>,
    /// Required to update: `confirm: true`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would change, the projects it reaches and Jira's errors and
    /// warnings, without updating (no `confirm` needed).
    #[serde(default)]
    pub dry_run: bool,
    /// Whether to wait for Jira to move issues between statuses (default true).
    #[serde(default)]
    pub wait: Option<bool>,
    /// Seconds to wait for that (default 600).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Which write `jira_workflow_validate` checks a definition for.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ValidateFor {
    /// A new workflow.
    Create,
    /// The workflow the definition was exported from.
    Update,
}

/// Parameters for the `jira_workflow_validate` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowValidateParams {
    /// The definition as JSON. Give this or `definition_path`.
    #[serde(default)]
    pub definition: Option<String>,
    /// A file holding the definition.
    #[serde(default)]
    pub definition_path: Option<String>,
    /// The write to validate for: `"create"` or `"update"`.
    #[serde(rename = "for")]
    pub write: ValidateFor,
    /// With `for: "create"`, the name of the new workflow.
    #[serde(default)]
    pub name: Option<String>,
}

/// Parameters for the `jira_workflow_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowDeleteParams {
    /// Workflow name or UUID.
    pub workflow: String,
    /// Required to delete: `confirm: true`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would be deleted without deleting it (no `confirm` needed).
    #[serde(default)]
    pub dry_run: bool,
}

/// The dry run of a create or an update.
#[derive(Serialize)]
struct WorkflowDryRun {
    dry_run: bool,
    outcome: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    projects: Vec<WorkflowProject>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    new_statuses: Vec<String>,
    /// Why jiraiya would not send the request.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<String>,
    /// Jira's errors and warnings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    validation: Vec<WorkflowIssue>,
    method: &'static str,
    path: &'static str,
    body: Value,
}

/// What a create did.
#[derive(Serialize)]
struct WorkflowCreated {
    status: &'static str,
    #[serde(flatten)]
    workflow: CreatedWorkflow,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

/// What a copy did.
#[derive(Serialize)]
struct WorkflowCopied {
    status: &'static str,
    #[serde(flatten)]
    workflow: CreatedWorkflow,
    /// The transition screens the copy shares with the source; empty when it
    /// shares none, and absent when `copy_screens` could not read the new
    /// workflow back, which `warnings` says.
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_screens: Option<Vec<SharedScreen>>,
    /// What sharing the screens means, and how to separate them.
    screens_note: String,
    /// The screens made for the new workflow, with `copy_screens`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    copied_screens: Vec<CopiedScreen>,
    /// The transitions of the new workflow that show them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    transitions: Vec<RepointedTransition>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

/// What an update did.
#[derive(Serialize)]
struct WorkflowUpdated {
    status: &'static str,
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_number: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    projects: Vec<WorkflowProject>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<WorkflowTask>,
    /// Why moving the issues failed, or was not waited for.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
}

/// What a validation found.
#[derive(Serialize)]
struct WorkflowValidated {
    valid: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    validation: Vec<WorkflowIssue>,
}

/// What a delete did.
#[derive(Serialize)]
struct WorkflowDeleted {
    status: &'static str,
    id: String,
    name: String,
}

/// Serializes `value` as the YAML a tool answers with.
fn yaml<T: Serialize>(value: &T) -> Result<String> {
    serde_norway::to_string(value).context("Failed to serialize the result as YAML")
}

/// The definition given inline or in a file.
fn definition(inline: Option<&str>, path: Option<&str>) -> Result<WorkflowDefinition> {
    WorkflowDefinition::parse(&require_content_input(inline, path, "definition")?)
}

pub(crate) async fn workflow_copy_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowCopyParams,
) -> Result<String> {
    let source = match (&params.workflow, &params.project, &params.issue_type) {
        (Some(workflow), None, None) => WorkflowSelector::NameOrId(workflow.clone()),
        (None, Some(project), Some(issue_type)) => WorkflowSelector::ProjectAndIssueType {
            project: project.clone(),
            issue_type: issue_type.clone(),
        },
        _ => bail!("Pass either `workflow` or both `project` and `issue_type`."),
    };
    let call = TaskCall::current();
    if params.copy_screens {
        return Box::pin(workflow_screens_copy_yaml(client, &call, &source, params)).await;
    }
    let plan = call
        .read_before_submitting(client.plan_workflow_copy(
            &source,
            &params.name,
            params.description.as_deref(),
        ))
        .await?;
    if params.dry_run {
        return dry_run_checked_yaml(
            format!(
                "Would copy workflow \"{}\" to \"{}\". {}",
                plan.source_name,
                plan.name,
                plan.screens_summary_mcp()
            ),
            "POST",
            WorkflowCopyPlan::PATH.to_string(),
            Some(plan.body.clone()),
            plan.screen_lines()
                .into_iter()
                .map(|line| format!("Shared with the source: {line}"))
                .collect(),
            Vec::new(),
        );
    }
    call.check_not_cancelled()?;
    yaml(&WorkflowCopied {
        status: "copied",
        workflow: client.send_workflow_copy(&plan).await?,
        screens_note: plan.screens_summary_mcp(),
        shared_screens: Some(plan.shared_screens),
        copied_screens: Vec::new(),
        transitions: Vec::new(),
        warnings: Vec::new(),
    })
}

/// [`workflow_copy_yaml`] with `copy_screens`.
async fn workflow_screens_copy_yaml(
    client: &AtlassianClient,
    call: &TaskCall,
    source: &WorkflowSelector,
    params: &JiraWorkflowCopyParams,
) -> Result<String> {
    let plan = call
        .read_before_submitting(client.plan_workflow_screens_copy(
            source,
            &params.name,
            params.description.as_deref(),
        ))
        .await?;
    if params.dry_run {
        let mut notes: Vec<String> = plan
            .screen_lines()
            .into_iter()
            .map(|line| format!("Would copy {line}"))
            .collect();
        notes.extend(plan.transition_lines());
        let screens = if plan.screens.is_empty() {
            plan.copy.screens_summary_mcp()
        } else {
            format!(
                "It would get copies of {} transition screen(s).",
                plan.screens.len()
            )
        };
        return dry_run_checked_yaml(
            format!(
                "Would copy workflow \"{}\" to \"{}\". {screens}",
                plan.copy.source_name, plan.copy.name
            ),
            "POST",
            WorkflowCopyPlan::PATH.to_string(),
            Some(plan.copy.body.clone()),
            notes,
            vec!["that Jira accepts the screen copies and the workflow update".to_string()],
        );
    }
    call.check_not_cancelled()?;
    let copied = client.send_workflow_screens_copy(&plan).await?;
    let screens_note = copied.screens_summary().to_string();
    // A cancelled call's response is dropped, and the log records this of it.
    call.record(format!(
        "copied the workflow to {} with {} new screen(s)",
        copied.workflow.id,
        copied.screens.len()
    ));
    yaml(&WorkflowCopied {
        status: "copied",
        workflow: copied.workflow,
        shared_screens: copied.shared_screens,
        screens_note,
        copied_screens: copied.screens,
        transitions: copied.transitions,
        warnings: copied.warnings,
    })
}

pub(crate) async fn workflow_create_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowCreateParams,
) -> Result<String> {
    let definition = definition(
        params.definition.as_deref(),
        params.definition_path.as_deref(),
    )?;
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(client.plan_workflow_create(&definition, params.name.as_deref()))
        .await?;
    if params.dry_run {
        let validation = client
            .validate_workflow(WorkflowWrite::Create, &plan.body)
            .await?;
        return yaml(&WorkflowDryRun {
            dry_run: true,
            outcome: format!("Would create workflow \"{}\".", plan.name),
            projects: Vec::new(),
            changes: Vec::new(),
            new_statuses: plan.new_statuses,
            problems: plan.problems,
            validation,
            method: "POST",
            path: WorkflowWrite::Create.path(),
            body: plan.body,
        });
    }
    let warnings = call
        .read_before_submitting(client.check_workflow_create(&plan))
        .await?;
    call.check_not_cancelled()?;
    yaml(&WorkflowCreated {
        status: "created",
        workflow: client.send_workflow_create(&plan).await?,
        warnings,
    })
}

/// Fails unless `jira_workflow_update` was confirmed or is a dry run.
fn check_update_confirmed(params: &JiraWorkflowUpdateParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to update a workflow: it replaces the workflow's statuses, transitions and \
             rules, at once for every project using it. Call with `dry_run: true`, show the user \
             the changes and projects it returns, then pass `confirm: true`."
        );
    }
    Ok(())
}

pub(crate) async fn workflow_update_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowUpdateParams,
) -> Result<String> {
    check_update_confirmed(params)?;
    let definition = definition(
        params.definition.as_deref(),
        params.definition_path.as_deref(),
    )?;
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(client.plan_workflow_update(&definition))
        .await?;
    if params.dry_run {
        let validation = client
            .validate_workflow(WorkflowWrite::Update, &plan.body)
            .await?;
        let outcome = if plan.changes.is_empty() {
            format!(
                "Nothing to change in the {}, so nothing would be sent.",
                plan.named()
            )
        } else {
            format!("Would update the {}. {}", plan.named(), plan.reach())
        };
        return yaml(&WorkflowDryRun {
            dry_run: true,
            outcome,
            projects: plan.projects,
            changes: plan.changes,
            new_statuses: Vec::new(),
            problems: plan.problems,
            validation,
            method: "POST",
            path: WorkflowWrite::Update.path(),
            body: plan.body,
        });
    }
    refuse(&plan.problems, &[])?;
    let mut report = WorkflowUpdated {
        status: "unchanged",
        id: plan.id.clone(),
        name: plan.name.clone(),
        version_number: plan.version.as_ref().map(|version| version.number),
        projects: Vec::new(),
        changes: Vec::new(),
        warnings: Vec::new(),
        task_id: None,
        task: None,
        failure: None,
    };
    if plan.changes.is_empty() {
        return yaml(&report);
    }
    report.warnings = call
        .read_before_submitting(client.check_workflow_update(&plan))
        .await?;
    call.check_not_cancelled()?;
    let UpdatedWorkflow {
        version_number,
        task_id,
        ..
    } = client.send_workflow_update(&plan).await?;
    report.status = "updated";
    report.version_number = version_number;
    report.projects = plan.projects.clone();
    report.changes = plan.changes.clone();
    report.task_id = task_id.clone();
    call.record(format!("updated the {}", plan.named()));

    // Once sent, the task ID must reach the caller whatever happens while
    // waiting.
    if let Some(task_id) = task_id.filter(|_| params.wait.unwrap_or(true)) {
        call.announce(format!(
            "Workflow updated; waiting for Jira task {task_id} to move issues. Cancelling stops \
             the wait, not the task."
        ))
        .await;
        let timeout = params
            .timeout_seconds
            .map_or(TASK_TIMEOUT, Duration::from_secs);
        match client
            .wait_for_workflow_task(&task_id, TASK_INTERVAL, timeout)
            .await
        {
            Ok(task) => {
                report.failure = task.failure("workflow");
                report.task = Some(task);
            }
            Err(error) => {
                if error.is::<Cancelled>() {
                    call.record(format!(
                        "stopped waiting for task {task_id}, which continues on Jira"
                    ));
                }
                report.failure = Some(format!(
                    "The workflow was updated, but waiting for task {task_id} failed: {error:#}"
                ));
            }
        }
    }
    yaml(&report)
}

pub(crate) async fn workflow_validate_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowValidateParams,
) -> Result<String> {
    if matches!(params.write, ValidateFor::Update) && params.name.is_some() {
        bail!("`name` is only for `for: \"create\"`: an update does not rename a workflow");
    }
    let definition = definition(
        params.definition.as_deref(),
        params.definition_path.as_deref(),
    )?;
    let (write, body, problems) = match params.write {
        ValidateFor::Create => {
            let plan = client
                .plan_workflow_create(&definition, params.name.as_deref())
                .await?;
            (WorkflowWrite::Create, plan.body, plan.problems)
        }
        ValidateFor::Update => {
            let plan = client.plan_workflow_update(&definition).await?;
            (WorkflowWrite::Update, plan.body, plan.problems)
        }
    };
    let validation = client.validate_workflow(write, &body).await?;
    yaml(&WorkflowValidated {
        valid: problems.is_empty() && !validation.iter().any(WorkflowIssue::is_error),
        problems,
        validation,
    })
}

/// Fails unless `jira_workflow_delete` was confirmed or is a dry run.
fn check_delete_confirmed(params: &JiraWorkflowDeleteParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to delete workflow {}: pass `confirm: true` to authorise this destructive \
             operation. `dry_run: true` previews what would be deleted.",
            params.workflow
        );
    }
    Ok(())
}

pub(crate) async fn workflow_delete_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowDeleteParams,
) -> Result<String> {
    check_delete_confirmed(params)?;
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(client.plan_workflow_delete(&params.workflow))
        .await?;
    if params.dry_run {
        return dry_run_delete_yaml(&plan.named(), plan.path);
    }
    call.check_not_cancelled()?;
    client.send_workflow_delete(&plan).await?;
    yaml(&WorkflowDeleted {
        status: "deleted",
        id: plan.id,
        name: plan.name,
    })
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_workflow_write_tool_router` fn.
#[tool_router(router = jira_workflow_write_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: copy a workflow.
    #[tool(
        description = "Copy a JIRA Cloud workflow, with its statuses, transitions and rules, to \
                       a new workflow `name` that no project uses. Name the source with \
                       `workflow` (name or UUID) OR `project` and `issue_type`; `description` \
                       defaults to the source's. The copy keeps the source's transition \
                       screens, so editing one changes both workflows: the answer lists them \
                       as `shared_screens` (`dry_run` as `warnings`). With `copy_screens: \
                       true`, each is also copied once, named `<source screen> (<name>)`, and \
                       the new workflow's transitions are pointed at the copies (several \
                       requests: a failure names what was made, and nothing is deleted); a \
                       name already in use is refused before any write. Returns YAML `{status, \
                       id, name, shared_screens, screens_note}`, with `copy_screens` also \
                       `copied_screens`, `transitions` and `warnings`; `shared_screens` is left \
                       out if the new workflow could not be read back. Set `dry_run: true` to \
                       read the source and return what would be done without writing. Jira \
                       Cloud only. Mirrors `jiraiya jira workflow copy` (and \
                       `--dry-run`).",
        annotations(
            title = "Copy Jira workflow",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_copy(
        &self,
        Parameters(params): Parameters<JiraWorkflowCopyParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_copy_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: create a workflow.
    #[tool(
        description = "Create a JIRA Cloud workflow from a `definition` (or `definition_path`): \
                       the JSON `jira_workflow_export` returns, `statuses` and one workflow, \
                       edited as needed; `name` renames it. A status with an `id` must be given \
                       as the site has it (Jira would otherwise change it for every workflow); \
                       one without an `id` is created. Fields jiraiya does not know and \
                       values of the wrong shape are refused. Jira validates first. Returns YAML `{status, id, name, \
                       created_statuses, warnings}`. Set `dry_run: true` to return Jira's \
                       errors and warnings and the request without creating anything. Jira \
                       Cloud only. Mirrors `jiraiya jira workflow create` (and `--dry-run`).",
        annotations(
            title = "Create Jira workflow",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_create(
        &self,
        Parameters(params): Parameters<JiraWorkflowCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_create_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: update a workflow.
    #[tool(
        description = "Replace a JIRA Cloud workflow with an edited export of it (`definition` \
                       or `definition_path`, from `jira_workflow_export`). Transitions and \
                       rules left out are removed, a `description` left out is cleared, and it \
                       applies at once to every project using the workflow. Always call with \
                       `dry_run: true` first, which returns the `changes`, the `projects` and \
                       Jira's validation, show them to the user, and only then pass `confirm: \
                       true`. A definition exported before the workflow last changed is \
                       refused. Statuses must be given as the site has them. To move issues \
                       out of a removed status, add Jira's `statusMappings` or \
                       `defaultStatusMappings` to the workflow; the task is waited for unless \
                       `wait: false`. Jira Cloud only. Mirrors `jiraiya jira workflow update` \
                       (and `--dry-run`).",
        annotations(
            title = "Update Jira workflow",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_update(
        &self,
        Parameters(params): Parameters<JiraWorkflowUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        // Refused before credentials are asked for.
        check_update_confirmed(&params).map_err(tool_error_or_cancelled)?;
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_update_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: validate a workflow definition.
    #[tool(
        description = "Validate a JIRA Cloud workflow `definition` (or `definition_path`) \
                       without writing it, `for: \"create\"` (a new workflow, optionally named \
                       `name`) or `for: \"update\"` (the workflow it was exported from). \
                       Returns YAML `{valid, problems, validation}`: what jiraiya would refuse \
                       and Jira's errors and warnings. Jira Cloud only. Mirrors `jiraiya jira \
                       workflow validate`.",
        annotations(
            title = "Validate Jira workflow",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_validate(
        &self,
        Parameters(params): Parameters<JiraWorkflowValidateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_validate_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(build_truncated_result(text))
    }

    /// Tool: delete a workflow.
    #[tool(
        description = "Delete a JIRA Cloud workflow that no project and no workflow scheme \
                       uses; one in use is refused, naming them. It cannot be restored, so ask \
                       the user first and keep a `jira_workflow_export`. Requires `confirm: \
                       true` and the Administer Jira permission. Set `dry_run: true` (no \
                       `confirm` needed) to check it and return what would be deleted. Returns \
                       YAML `{status, id, name}`. Jira Cloud only. Mirrors `jiraiya jira \
                       workflow delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira workflow",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_delete(
        &self,
        Parameters(params): Parameters<JiraWorkflowDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        // Refused before credentials are asked for.
        check_delete_confirmed(&params).map_err(tool_error_or_cancelled)?;
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_delete_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "jira_workflow_write_tools_tests.rs"]
mod tests;
