//! CLI commands that write JIRA Cloud workflow schemes: `jira workflow-scheme
//! create|update|delete|assign`.

use std::io::{self, BufRead, Write};
use std::time::Duration;

use anyhow::{bail, Result};
use clap::Parser;

use super::workflow_write::{write_list, write_request};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_workflow_scheme_write::{
    NewWorkflowScheme, SchemeAssignPlan, SchemeCreatePlan, SchemeMappingArg, SchemeUpdatePlan,
    StatusMoveArg, WorkflowSchemeChange,
};
use crate::atlassian::jira_workflow_write::{refuse, TASK_INTERVAL, TASK_TIMEOUT};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Creates a workflow scheme.
#[derive(Parser)]
pub struct SchemeCreateCommand {
    /// Name of the new scheme.
    #[arg(long, value_name = "NAME")]
    pub name: String,

    /// Description of the new scheme.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Workflow (name or ID) of every issue type not mapped.
    #[arg(long, value_name = "WORKFLOW")]
    pub default_workflow: Option<String>,

    /// Gives an issue type (name or ID) a workflow (name or ID) of its own;
    /// repeat for more.
    #[arg(long = "map", value_name = "ISSUETYPE=WORKFLOW")]
    pub mappings: Vec<SchemeMappingArg>,

    /// Looks the workflows and issue types up and prints the request without
    /// sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl SchemeCreateCommand {
    /// Creates the scheme.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.run(&client, &mut io::stdout()).await
    }

    /// Creates the scheme, or with `--dry-run` shows how.
    async fn run(&self, client: &AtlassianClient, out: &mut (dyn Write + Send)) -> Result<()> {
        let plan = client
            .plan_workflow_scheme_create(&NewWorkflowScheme {
                name: self.name.clone(),
                description: self.description.clone(),
                default_workflow: self.default_workflow.clone(),
                mappings: self.mappings.clone(),
            })
            .await?;
        let name = terminal::line(&plan.name);
        if self.dry_run {
            safe_writeln!(out, "Would create workflow scheme \"{name}\".")?;
            write_list(out, "Workflows:", &plan.lines())?;
            return write_request(out, "POST", SchemeCreatePlan::PATH, &plan.body);
        }
        let id = client.send_workflow_scheme_create(&plan).await?;
        safe_writeln!(out, "Created workflow scheme \"{name}\" (ID: {id}).")?;
        write_list(out, "Workflows:", &plan.lines())?;
        safe_writeln!(
            out,
            "No project uses it yet: `jira workflow-scheme assign PROJECT --scheme {id}`."
        )?;
        Ok(())
    }
}

/// Changes a workflow scheme.
#[derive(Parser)]
pub struct SchemeUpdateCommand {
    /// Numeric workflow scheme ID.
    #[arg(value_name = "ID")]
    pub id: u64,

    /// A new name.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// A new description (`""` clears it).
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// A new workflow (name or ID) for every issue type not mapped.
    #[arg(long, value_name = "WORKFLOW")]
    pub default_workflow: Option<String>,

    /// Gives an issue type (name or ID) a workflow (name or ID) of its own;
    /// repeat for more.
    #[arg(long = "map", value_name = "ISSUETYPE=WORKFLOW")]
    pub map: Vec<SchemeMappingArg>,

    /// Puts an issue type (name or ID) back on the default workflow; repeat
    /// for more.
    #[arg(long, value_name = "ISSUETYPE")]
    pub unmap: Vec<String>,

    /// Moves issues from a status their new workflow lacks to one it has
    /// (names or IDs), for every issue type or for one; repeat for more. A
    /// status whose name holds `:` or `=` is given by ID.
    #[arg(long = "move-status", value_name = "[ISSUETYPE:]OLD=NEW")]
    pub moves: Vec<StatusMoveArg>,

    /// Prints what would change, the projects it reaches and the request,
    /// without updating.
    #[arg(long)]
    pub dry_run: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Returns without waiting for Jira to move issues between statuses.
    #[arg(long)]
    pub no_wait: bool,

    /// Seconds to wait for Jira to move issues between statuses.
    #[arg(long, value_name = "SECONDS", default_value_t = TASK_TIMEOUT.as_secs(), conflicts_with = "no_wait")]
    pub timeout: u64,
}

impl SchemeUpdateCommand {
    /// Updates the scheme.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    fn change(&self) -> WorkflowSchemeChange {
        WorkflowSchemeChange {
            name: self.name.clone(),
            description: self.description.clone(),
            default_workflow: self.default_workflow.clone(),
            map: self.map.clone(),
            unmap: self.unmap.clone(),
            moves: self.moves.clone(),
        }
    }

    /// Says what changes and whom it reaches, asks, and updates.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let change = self.change();
        let plan = client.plan_workflow_scheme_update(self.id, &change).await?;
        if self.dry_run {
            return dry_run_update(&plan, out);
        }
        refuse(&plan.problems, &[])?;
        if plan.changes.is_empty() {
            safe_writeln!(
                out,
                "Nothing to update: the {} is already so.",
                plan.named()
            )?;
            return Ok(());
        }
        write_list(out, "Changes:", &plan.changes)?;
        write_list(out, "Status moves:", &plan.moves)?;
        let prompt = format!("Update the {}? {} [y/N] ", plan.named(), plan.reach());
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: "",
                force: self.force,
                dry_run: false,
            },
            reader,
            out,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if self.force {
            safe_writeln!(out, "{}", plan.reach())?;
        } else {
            // Nothing is sent if what was asked about changed meanwhile.
            let again = client.plan_workflow_scheme_update(self.id, &change).await?;
            if again != plan {
                bail!(
                    "Nothing was updated: the {} or the projects using it changed while you were \
                     asked. Look at it, then run the command again",
                    plan.named()
                );
            }
        }
        self.send(client, &plan, out).await
    }

    /// Sends the update, and waits for the task Jira may start. It is said to
    /// be done only when there is no task or the task did all of it.
    async fn send(
        &self,
        client: &AtlassianClient,
        plan: &SchemeUpdatePlan,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let sent = client.send_workflow_scheme_update(plan).await?;
        let Some(task_id) = sent.task_id else {
            safe_writeln!(out, "Updated the {}.", plan.named())?;
            return Ok(());
        };
        let task_id_shown = terminal::line(&task_id);
        safe_writeln!(
            out,
            "Jira accepted the change to the {} and is moving issues to their new statuses (task \
             {task_id_shown}).",
            plan.named()
        )?;
        if self.no_wait {
            safe_writeln!(
                out,
                "Not waited for: the update is not finished until that task is."
            )?;
            return Ok(());
        }
        safe_writeln!(out, "Waiting for the task...")?;
        out.flush()?;
        let task = client
            .wait_for_workflow_task(&task_id, TASK_INTERVAL, Duration::from_secs(self.timeout))
            .await
            .map_err(|error| {
                error.context(format!(
                    "The update is not known to be finished: Jira accepted it, but waiting for \
                     task {task_id_shown} failed"
                ))
            })?;
        if let Some(failure) = task.failure("workflow scheme") {
            bail!(failure);
        }
        safe_writeln!(
            out,
            "Task {task_id_shown} is complete. Updated the {}.",
            plan.named()
        )?;
        Ok(())
    }
}

/// Prints what the update would do, and fails when it would be refused.
fn dry_run_update(plan: &SchemeUpdatePlan, out: &mut (dyn Write + Send)) -> Result<()> {
    safe_writeln!(out, "Would update the {}.", plan.named())?;
    safe_writeln!(out, "{}", plan.reach())?;
    if plan.changes.is_empty() {
        safe_writeln!(
            out,
            "Nothing to change, so nothing would be sent: the scheme is already so."
        )?;
    }
    write_list(out, "Changes:", &plan.changes)?;
    write_list(out, "Status moves:", &plan.moves)?;
    write_list(out, "Problems jiraiya found:", &plan.problems)?;
    if !plan.changes.is_empty() {
        write_request(out, "POST", SchemeUpdatePlan::PATH, &plan.body)?;
    }
    match plan.problems.len() {
        0 => Ok(()),
        1 => bail!("The write would be refused: 1 error"),
        count => bail!("The write would be refused: {count} errors"),
    }
}

/// Deletes a workflow scheme.
#[derive(Parser)]
pub struct SchemeDeleteCommand {
    /// Numeric workflow scheme ID.
    #[arg(value_name = "ID")]
    pub id: u64,

    /// Reads the scheme and its projects, and prints what would be deleted
    /// without deleting it.
    #[arg(long)]
    pub dry_run: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,
}

impl SchemeDeleteCommand {
    /// Deletes the scheme.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// Reads the scheme, asks, reads it again and deletes it.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client.plan_workflow_scheme_delete(self.id).await?;
        let named = plan.named();
        let prompt = format!(
            "Delete the {named}? Jira lists no project using it; one in the trash is not \
                 listed. It cannot be restored. [y/N] "
        );
        let dry_run_message = format!("Would delete the {named}.\n\nDELETE {}", plan.path);
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            out,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if !self.force {
            let again = client.plan_workflow_scheme_delete(self.id).await?;
            if again != plan {
                bail!(
                    "Nothing was deleted: the {named} changed while you were asked. Look at it, \
                     then run the command again"
                );
            }
        }
        client.send_workflow_scheme_delete(&plan).await?;
        safe_writeln!(out, "Deleted the {named}.")?;
        Ok(())
    }
}

/// Gives a project a workflow scheme.
#[derive(Parser)]
pub struct SchemeAssignCommand {
    /// Project key, numeric ID, or URL.
    #[arg(value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub project: String,

    /// Numeric ID of the workflow scheme to assign.
    #[arg(long, value_name = "ID")]
    pub scheme: u64,

    /// Reads the project and the scheme, and prints the request without
    /// sending it.
    #[arg(long)]
    pub dry_run: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,
}

impl SchemeAssignCommand {
    /// Assigns the scheme.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// Reads the project and the scheme, asks, reads them again and assigns.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client
            .plan_workflow_scheme_assign(&self.project, self.scheme)
            .await?;
        let (named, project) = (plan.named(), plan.project.named());
        if plan.unchanged {
            safe_writeln!(
                out,
                "Nothing to do: project {project} already uses the {named}."
            )?;
            return Ok(());
        }
        write_list(out, "The project would use:", &plan.workflows)?;
        let prompt = format!(
            "Assign the {named} to project {project}{}? [y/N] ",
            plan.replacing()
        );
        let dry_run_message = format!(
            "Would assign the {named} to project {project}{}.\n\n{}",
            plan.replacing(),
            request_shown(&plan)?
        );
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            out,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if !self.force {
            let again = client
                .plan_workflow_scheme_assign(&plan.project.id, self.scheme)
                .await?;
            if again != plan {
                bail!(
                    "Nothing was assigned: the {named} or project {project} changed while you \
                     were asked. Look at it, then run the command again"
                );
            }
        }
        client.send_workflow_scheme_assign(&plan).await?;
        safe_writeln!(
            out,
            "Assigned the {named} to project {project}{}.",
            plan.replacing()
        )?;
        Ok(())
    }
}

/// The request of `plan`, as a dry run shows it.
fn request_shown(plan: &SchemeAssignPlan) -> Result<String> {
    Ok(format!(
        "PUT {}\n{}",
        SchemeAssignPlan::PATH,
        terminal::json(&serde_json::to_string_pretty(&plan.body)?)
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "scheme_write_tests.rs"]
mod tests;
