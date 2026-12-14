//! MCP tool handlers that write JIRA Cloud workflow schemes: create, update,
//! delete and assign to a project.
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::dry_run::{dry_run_delete_yaml, dry_run_outcome_yaml};
use super::server::JiraiyaServer;
use super::truncate::write_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::interrupt::Cancelled;
use crate::atlassian::jira_workflow_scheme_write::{
    NewWorkflowScheme, SchemeAssignPlan, SchemeCreatePlan, SchemeMappingArg, SchemeTypeWorkflow,
    SchemeUpdatePlan, SchemeWorkflow, StatusMoveArg, WorkflowSchemeChange,
};
use crate::atlassian::jira_workflow_write::{
    refuse, WorkflowProject, WorkflowTask, TASK_INTERVAL, TASK_TIMEOUT,
};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_workflow_scheme_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowSchemeCreateParams {
    /// Name of the new scheme.
    pub name: String,
    /// Its description.
    #[serde(default)]
    pub description: Option<String>,
    /// Workflow (name or ID) of every issue type not mapped (default: Jira's
    /// `jira` workflow).
    #[serde(default)]
    pub default_workflow: Option<String>,
    /// Issue types with a workflow of their own: issue type name or ID to
    /// workflow name or ID.
    #[serde(default)]
    pub mappings: BTreeMap<String, String>,
    /// Look the workflows and issue types up and return the request without
    /// sending it.
    #[serde(default)]
    pub dry_run: bool,
}

/// Where the issues in a status go when their new workflow lacks it.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JiraStatusMove {
    /// The issue type (name or ID) it is for; every one when left out.
    #[serde(default)]
    pub issue_type: Option<String>,
    /// The status left, by name or ID.
    pub from: String,
    /// The status taken, by name or ID.
    pub to: String,
}

/// Parameters for the `jira_workflow_scheme_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowSchemeUpdateParams {
    /// Numeric workflow scheme ID.
    pub scheme_id: u64,
    /// A new name.
    #[serde(default)]
    pub name: Option<String>,
    /// A new description; `""` clears it.
    #[serde(default)]
    pub description: Option<String>,
    /// A new workflow (name or ID) for every issue type not mapped.
    #[serde(default)]
    pub default_workflow: Option<String>,
    /// Issue types to give a workflow of their own: issue type name or ID to
    /// workflow name or ID. Other mappings are kept.
    #[serde(default)]
    pub mappings: BTreeMap<String, String>,
    /// Issue types (names or IDs) to put back on the default workflow.
    #[serde(default)]
    pub unmap: Vec<String>,
    /// Where issues go from statuses their new workflow lacks.
    #[serde(default)]
    pub status_moves: Vec<JiraStatusMove>,
    /// Required to update: `confirm: true`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would change, the projects it reaches, the status moves
    /// Jira needs and the request, without updating (no `confirm` needed).
    #[serde(default)]
    pub dry_run: bool,
    /// Whether to wait for Jira to move issues between statuses (default
    /// true).
    #[serde(default)]
    pub wait: Option<bool>,
    /// Seconds to wait for that (default 600).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Parameters for the `jira_workflow_scheme_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowSchemeDeleteParams {
    /// Numeric workflow scheme ID.
    pub scheme_id: u64,
    /// Required to delete: `confirm: true`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would be deleted without deleting it (no `confirm` needed).
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_workflow_scheme_assign` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowSchemeAssignParams {
    /// Project key or numeric ID.
    pub project: String,
    /// Numeric ID of the workflow scheme to assign.
    pub scheme_id: u64,
    /// Required to assign: `confirm: true`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the project, both schemes and the request without sending it (no
    /// `confirm` needed).
    #[serde(default)]
    pub dry_run: bool,
}

/// What a create did.
#[derive(Serialize)]
struct SchemeCreated {
    status: &'static str,
    id: u64,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_workflow: Option<SchemeWorkflow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mappings: Vec<SchemeTypeWorkflow>,
}

/// The dry run of an update.
#[derive(Serialize)]
struct SchemeUpdateDryRun {
    dry_run: bool,
    outcome: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    projects: Vec<WorkflowProject>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    status_moves: Vec<String>,
    /// Why jiraiya would not send the request.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<String>,
    method: &'static str,
    path: &'static str,
    body: Value,
}

/// What an update did. `status` is `updated` only when Jira has nothing left
/// to do.
#[derive(Serialize)]
struct SchemeUpdated {
    status: &'static str,
    id: u64,
    name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    projects: Vec<WorkflowProject>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    status_moves: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<WorkflowTask>,
    /// Why moving the issues failed, or was not waited for.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
}

/// The status of an update that changed nothing.
const UNCHANGED: &str = "unchanged";
/// The status of an update with nothing left to do.
const UPDATED: &str = "updated";
/// The status of an update whose task is not known to have finished.
const UNFINISHED: &str = "unfinished";
/// The status of an update whose task did not do all its work.
const FAILED: &str = "failed";

/// What a delete did.
#[derive(Serialize)]
struct SchemeDeleted {
    status: &'static str,
    id: u64,
    name: String,
}

/// What an assignment did.
#[derive(Serialize)]
struct SchemeAssigned {
    status: &'static str,
    project: WorkflowProject,
    scheme_id: u64,
    scheme_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaced: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    workflows: Vec<String>,
}

/// Serializes `value` as the YAML a tool answers with.
fn yaml<T: Serialize>(value: &T) -> Result<String> {
    serde_norway::to_string(value).context("Failed to serialize the result as YAML")
}

/// The mappings of a call, as the client takes them.
fn mapping_args(mappings: &BTreeMap<String, String>) -> Vec<SchemeMappingArg> {
    mappings
        .iter()
        .map(|(issue_type, workflow)| SchemeMappingArg {
            issue_type: issue_type.clone(),
            workflow: workflow.clone(),
        })
        .collect()
}

pub(crate) async fn workflow_scheme_create_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowSchemeCreateParams,
) -> Result<String> {
    let scheme = NewWorkflowScheme {
        name: params.name.clone(),
        description: params.description.clone(),
        default_workflow: params.default_workflow.clone(),
        mappings: mapping_args(&params.mappings),
    };
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(client.plan_workflow_scheme_create(&scheme))
        .await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!("Would create workflow scheme \"{}\".", plan.name),
            "POST",
            SchemeCreatePlan::PATH.to_string(),
            Some(plan.body),
        );
    }
    call.check_not_cancelled()?;
    let id = client.send_workflow_scheme_create(&plan).await?;
    yaml(&SchemeCreated {
        status: "created",
        id,
        name: plan.name,
        default_workflow: plan.default_workflow,
        mappings: plan.mappings,
    })
}

/// Fails unless `jira_workflow_scheme_update` was confirmed or is a dry run.
fn check_update_confirmed(params: &JiraWorkflowSchemeUpdateParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to update a workflow scheme: there is no draft, so the change applies at \
             once to every project using it, and may move their issues. Call with `dry_run: \
             true`, show the user the changes and projects it returns, then pass `confirm: true`."
        );
    }
    Ok(())
}

pub(crate) async fn workflow_scheme_update_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowSchemeUpdateParams,
) -> Result<String> {
    check_update_confirmed(params)?;
    let change = WorkflowSchemeChange {
        name: params.name.clone(),
        description: params.description.clone(),
        default_workflow: params.default_workflow.clone(),
        map: mapping_args(&params.mappings),
        unmap: params.unmap.clone(),
        moves: params
            .status_moves
            .iter()
            .map(|m| StatusMoveArg {
                issue_type: m.issue_type.clone(),
                from: m.from.clone(),
                to: m.to.clone(),
            })
            .collect(),
    };
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(client.plan_workflow_scheme_update(params.scheme_id, &change))
        .await?;
    if params.dry_run {
        let outcome = if plan.changes.is_empty() {
            format!(
                "Nothing to change in the {}, so nothing would be sent.",
                plan.named()
            )
        } else {
            format!("Would update the {}. {}", plan.named(), plan.reach())
        };
        return yaml(&SchemeUpdateDryRun {
            dry_run: true,
            outcome,
            projects: plan.projects,
            changes: plan.changes,
            status_moves: plan.moves,
            problems: plan.problems,
            method: "POST",
            path: SchemeUpdatePlan::PATH,
            body: plan.body,
        });
    }
    refuse(&plan.problems, &[])?;
    let mut report = SchemeUpdated {
        status: UNCHANGED,
        id: plan.id,
        name: plan.name.clone(),
        projects: Vec::new(),
        changes: Vec::new(),
        status_moves: Vec::new(),
        task_id: None,
        task: None,
        failure: None,
    };
    if plan.changes.is_empty() {
        return yaml(&report);
    }
    call.check_not_cancelled()?;
    let sent = client.send_workflow_scheme_update(&plan).await?;
    report.projects.clone_from(&plan.projects);
    report.changes.clone_from(&plan.changes);
    report.status_moves.clone_from(&plan.moves);
    report.task_id.clone_from(&sent.task_id);
    call.record(format!("updated the {}", plan.named()));

    let Some(task_id) = sent.task_id else {
        report.status = UPDATED;
        return yaml(&report);
    };
    // Once sent, the task ID must reach the caller whatever happens while
    // waiting, and the update is not done until the task says so.
    report.status = UNFINISHED;
    if !params.wait.unwrap_or(true) {
        report.failure = Some(format!(
            "Not waited for: Jira is moving issues (task {task_id}), and the update is not \
             finished until that task is"
        ));
        return yaml(&report);
    }
    call.announce(format!(
        "Workflow scheme change accepted; waiting for Jira task {task_id} to move issues. \
         Cancelling stops the wait, not the task."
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
            report.failure = task.failure("workflow scheme");
            report.status = if report.failure.is_some() {
                FAILED
            } else {
                UPDATED
            };
            report.task = Some(task);
        }
        Err(error) => {
            if error.is::<Cancelled>() {
                call.record(format!(
                    "stopped waiting for task {task_id}, which continues on Jira"
                ));
            }
            report.failure = Some(format!(
                "The update is not known to be finished: Jira accepted it, but waiting for task \
                 {task_id} failed: {error:#}"
            ));
        }
    }
    yaml(&report)
}

/// Fails unless `jira_workflow_scheme_delete` was confirmed or is a dry run.
fn check_delete_confirmed(params: &JiraWorkflowSchemeDeleteParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to delete workflow scheme {}: pass `confirm: true` to authorise this \
             destructive operation. `dry_run: true` previews what would be deleted.",
            params.scheme_id
        );
    }
    Ok(())
}

pub(crate) async fn workflow_scheme_delete_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowSchemeDeleteParams,
) -> Result<String> {
    check_delete_confirmed(params)?;
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(client.plan_workflow_scheme_delete(params.scheme_id))
        .await?;
    if params.dry_run {
        return dry_run_delete_yaml(&plan.named(), plan.path);
    }
    call.check_not_cancelled()?;
    client.send_workflow_scheme_delete(&plan).await?;
    yaml(&SchemeDeleted {
        status: "deleted",
        id: plan.id,
        name: plan.name,
    })
}

/// Fails unless `jira_workflow_scheme_assign` was confirmed or is a dry run.
fn check_assign_confirmed(params: &JiraWorkflowSchemeAssignParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to assign workflow scheme {} to {}: it replaces the project's scheme. Call \
             with `dry_run: true`, show the user what it returns, then pass `confirm: true`.",
            params.scheme_id,
            params.project
        );
    }
    Ok(())
}

pub(crate) async fn workflow_scheme_assign_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowSchemeAssignParams,
) -> Result<String> {
    check_assign_confirmed(params)?;
    let call = TaskCall::current();
    let plan = call
        .read_before_submitting(
            client.plan_workflow_scheme_assign(&params.project, params.scheme_id),
        )
        .await?;
    if params.dry_run && !plan.unchanged {
        return dry_run_outcome_yaml(
            format!(
                "Would assign the {} to project {}{}.",
                plan.named(),
                plan.project.named(),
                plan.replacing()
            ),
            "PUT",
            SchemeAssignPlan::PATH.to_string(),
            Some(plan.body),
        );
    }
    let mut report = SchemeAssigned {
        status: UNCHANGED,
        project: plan.project.clone(),
        scheme_id: plan.scheme_id,
        scheme_name: plan.scheme_name.clone(),
        replaced: None,
        workflows: plan.workflows.clone(),
    };
    if !plan.unchanged {
        call.check_not_cancelled()?;
        client.send_workflow_scheme_assign(&plan).await?;
        report.status = "assigned";
        report.replaced = plan.current;
    }
    yaml(&report)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_workflow_scheme_write_tool_router` fn.
#[tool_router(router = jira_workflow_scheme_write_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: create a workflow scheme.
    #[tool(
        description = "Create a JIRA Cloud workflow scheme `name`, which maps issue types to \
                       workflows: `default_workflow` (name or ID; Jira's `jira` workflow when \
                       left out) and `mappings` (issue type name or ID to workflow name or ID, \
                       e.g. `{\"Bug\": \"Bug flow\"}`). No project uses it until \
                       `jira_workflow_scheme_assign`. Returns YAML `{status, id, name, \
                       default_workflow, mappings}`. Set `dry_run: true` to look everything up \
                       and return the request without creating. Administer Jira; Cloud only. \
                       Mirrors `jiraiya jira workflow-scheme create` (and `--dry-run`).",
        annotations(
            title = "Create Jira workflow scheme",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_scheme_create(
        &self,
        Parameters(params): Parameters<JiraWorkflowSchemeCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_scheme_create_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: update a workflow scheme.
    #[tool(
        description = "Change a company-managed JIRA Cloud workflow scheme (`scheme_id`): \
                       `name`, `description`, `default_workflow`, `mappings` (issue type to \
                       workflow) and `unmap` (back to the default); the rest is kept. There is no \
                       draft: it applies at once to every project using the scheme. Always call \
                       with `dry_run: true` first, which returns the `changes`, the `projects` \
                       and, in `problems`, the `status_moves` Jira needs (`{from, to, \
                       issue_type}` for each status a new workflow lacks, whether or not an issue \
                       has it), show them to the user, and only then pass `confirm: true`. Jira \
                       may move issues in a task, waited for unless `wait: false`: the update is \
                       done only when `status` is `updated`; `unfinished` or `failed` with \
                       `failure` otherwise. For a scheme no project uses, a change that needs a \
                       status move cannot be made: delete and create it anew. Administer Jira; \
                       Cloud only. Returns YAML. Mirrors `jiraiya jira workflow-scheme update` \
                       (and `--dry-run`).",
        annotations(
            title = "Update Jira workflow scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_scheme_update(
        &self,
        Parameters(params): Parameters<JiraWorkflowSchemeUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        // Refused before credentials are asked for.
        check_update_confirmed(&params).map_err(tool_error_or_cancelled)?;
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_scheme_update_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: delete a workflow scheme.
    #[tool(
        description = "Delete a JIRA Cloud workflow scheme (`scheme_id`) that no project uses; \
                       one in use is refused, naming the projects. Jira does not list a \
                       project in the trash, which still holds its scheme: Jira then \
                       refuses the delete. It cannot be restored, so ask the user first. Requires `confirm: true` and Administer Jira. Set \
                       `dry_run: true` (no `confirm` needed) to check it and return what would \
                       be deleted. Returns YAML `{status, id, name}`. Cloud only. Mirrors \
                       `jiraiya jira workflow-scheme delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira workflow scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_scheme_delete(
        &self,
        Parameters(params): Parameters<JiraWorkflowSchemeDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        // Refused before credentials are asked for.
        check_delete_confirmed(&params).map_err(tool_error_or_cancelled)?;
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_scheme_delete_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: give a project a workflow scheme.
    #[tool(
        description = "Give a company-managed JIRA Cloud project (`project`: key or ID) the \
                       workflow scheme `scheme_id`, replacing its own. Jira does this only while \
                       the project has no issues; one with issues is refused, and jiraiya does \
                       not move them to another scheme. Call with `dry_run: true`, which names \
                       the project and both schemes, show the user, then pass `confirm: true`. \
                       Administer Jira; Cloud only. Returns YAML `{status, project, scheme_id, \
                       scheme_name, replaced, workflows}`. Mirrors `jiraiya jira \
                       workflow-scheme assign` (and `--dry-run`).",
        annotations(
            title = "Assign Jira workflow scheme",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_scheme_assign(
        &self,
        Parameters(params): Parameters<JiraWorkflowSchemeAssignParams>,
    ) -> Result<CallToolResult, McpError> {
        // Refused before credentials are asked for.
        check_assign_confirmed(&params).map_err(tool_error_or_cancelled)?;
        let (client, _) = create_client().map_err(tool_error_or_cancelled)?;
        let text = workflow_scheme_assign_yaml(&client, &params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, text))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "jira_workflow_scheme_write_tools_tests.rs"]
mod tests;
