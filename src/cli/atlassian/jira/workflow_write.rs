//! CLI commands that write JIRA Cloud workflows: copying, creating,
//! updating, validating and deleting one.

use std::io::{self, BufRead, Write};
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};

use super::workflow::WorkflowSelectorArgs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_workflow_write::{
    refuse, CopiedScreen, RepointedTransition, SharedScreen, WorkflowCopyPlan, WorkflowDefinition,
    WorkflowIssue, WorkflowUpdatePlan, WorkflowWrite, TASK_INTERVAL, TASK_TIMEOUT,
};
use crate::cli::atlassian::helpers::{create_client, read_input};
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Reads the definition in `file`, or on standard input for `-`.
fn read_definition(file: &str) -> Result<WorkflowDefinition> {
    WorkflowDefinition::parse(&read_input(Some(file))?)
}

/// Writes `heading` and `lines` as a list, when there are any lines.
pub(super) fn write_list(
    out: &mut (dyn Write + Send),
    heading: &str,
    lines: &[String],
) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    safe_writeln!(out, "{heading}")?;
    for line in lines {
        safe_writeln!(out, "  - {}", terminal::line(line))?;
    }
    Ok(())
}

/// Writes the request a dry run would have sent.
pub(super) fn write_request(
    out: &mut (dyn Write + Send),
    method: &str,
    path: &str,
    body: &serde_json::Value,
) -> Result<()> {
    safe_writeln!(
        out,
        "\n{method} {path}\n{}",
        terminal::json(&serde_json::to_string_pretty(body)?)
    )?;
    Ok(())
}

/// Writes what jiraiya and Jira have to say of a write.
fn write_findings(
    out: &mut (dyn Write + Send),
    problems: &[String],
    issues: &[WorkflowIssue],
) -> Result<()> {
    write_list(out, "Problems jiraiya found:", problems)?;
    if issues.is_empty() {
        safe_writeln!(out, "Jira's validation: no errors or warnings.")?;
        return Ok(());
    }
    safe_writeln!(out, "Jira's validation:")?;
    for issue in issues {
        safe_writeln!(
            out,
            "  {} {}",
            terminal::line(&issue.level),
            issue.describe()
        )?;
    }
    Ok(())
}

/// Fails when a write that was looked at would be refused.
fn would_be_refused(problems: &[String], issues: &[WorkflowIssue]) -> Result<()> {
    let count = problems.len() + issues.iter().filter(|issue| issue.is_error()).count();
    if count > 0 {
        bail!(
            "The write would be refused: {count} {}",
            if count == 1 { "error" } else { "errors" }
        );
    }
    Ok(())
}

/// Copies a JIRA Cloud workflow.
#[derive(Parser)]
pub struct WorkflowCopyCommand {
    /// The workflow to copy.
    #[command(flatten)]
    pub source: WorkflowSelectorArgs,

    /// Name of the new workflow.
    #[arg(long, value_name = "NAME")]
    pub name: String,

    /// Description of the new workflow (default: the source's).
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Also copies each transition screen, and points the new workflow's
    /// transitions at the copies instead of the source's screens.
    #[arg(long)]
    pub copy_screens: bool,

    /// Reads the source and prints what would be done without writing.
    #[arg(long)]
    pub dry_run: bool,
}

impl WorkflowCopyCommand {
    /// Copies the workflow.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.run(&client, &mut io::stdout()).await
    }

    /// Copies the workflow, or with `--dry-run` shows how.
    async fn run(&self, client: &AtlassianClient, out: &mut (dyn Write + Send)) -> Result<()> {
        if self.copy_screens {
            return self.run_copying_screens(client, out).await;
        }
        let plan = client
            .plan_workflow_copy(
                &self.source.selector()?,
                &self.name,
                self.description.as_deref(),
            )
            .await?;
        let (source, name) = (
            terminal::line(&plan.source_name),
            terminal::line(&plan.name),
        );
        if self.dry_run {
            safe_writeln!(out, "Would copy workflow \"{source}\" to \"{name}\".")?;
            write_screens(out, &plan)?;
            return write_request(out, "POST", WorkflowCopyPlan::PATH, &plan.body);
        }
        let created = client.send_workflow_copy(&plan).await?;
        safe_writeln!(
            out,
            "Copied workflow \"{source}\" to \"{}\" (ID: {}).",
            terminal::line(&created.name),
            terminal::line(&created.id)
        )?;
        write_screens(out, &plan)
    }

    /// [`Self::run`] with `--copy-screens`.
    async fn run_copying_screens(
        &self,
        client: &AtlassianClient,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client
            .plan_workflow_screens_copy(
                &self.source.selector()?,
                &self.name,
                self.description.as_deref(),
            )
            .await?;
        let (source, name) = (
            terminal::line(&plan.copy.source_name),
            terminal::line(&plan.copy.name),
        );
        if self.dry_run {
            safe_writeln!(out, "Would copy workflow \"{source}\" to \"{name}\".")?;
            if plan.screens.is_empty() {
                write_screens(out, &plan.copy)?;
            }
            write_list(out, "Would then copy:", &plan.screen_lines())?;
            write_list(
                out,
                "And point these transitions of the new workflow at the copies:",
                &plan.transition_lines(),
            )?;
            write_request(out, "POST", WorkflowCopyPlan::PATH, &plan.copy.body)?;
            if !plan.screens.is_empty() {
                safe_writeln!(
                    out,
                    "\nThen the requests of `jira screen copy` for each screen, and POST {} with \
                     the new workflow's transitions naming the new screens.",
                    WorkflowWrite::Update.path()
                )?;
            }
            return Ok(());
        }
        let copied = client.send_workflow_screens_copy(&plan).await?;
        safe_writeln!(
            out,
            "Copied workflow \"{source}\" to \"{}\" (ID: {}).",
            terminal::line(&copied.workflow.name),
            terminal::line(&copied.workflow.id)
        )?;
        let lines: Vec<String> = copied.screens.iter().map(CopiedScreen::line).collect();
        write_list(out, "Transition screens copied for it:", &lines)?;
        let lines: Vec<String> = copied
            .transitions
            .iter()
            .map(RepointedTransition::line)
            .collect();
        write_list(
            out,
            "Transitions of the new workflow that show the copies:",
            &lines,
        )?;
        let lines: Vec<String> = copied
            .shared_screens
            .iter()
            .flatten()
            .map(SharedScreen::line)
            .collect();
        write_list(
            out,
            "Transition screens the copy still shares with the source:",
            &lines,
        )?;
        write_list(out, "Warnings:", &copied.warnings)?;
        safe_writeln!(out, "{}", copied.screens_summary())?;
        Ok(())
    }
}

/// Says which transition screens the copy shares with the source, or that it
/// shares none.
fn write_screens(out: &mut (dyn Write + Send), plan: &WorkflowCopyPlan) -> Result<()> {
    if plan.shared_screens.is_empty() {
        safe_writeln!(out, "{}", plan.screens_summary())?;
        return Ok(());
    }
    write_list(
        out,
        "Transition screens the copy shares with the source:",
        &plan.screen_lines(),
    )?;
    safe_writeln!(out, "{}", plan.screens_summary())?;
    Ok(())
}

/// Creates a JIRA Cloud workflow from a definition.
#[derive(Parser)]
pub struct WorkflowCreateCommand {
    /// File holding the definition, as `jira workflow export` writes it
    /// (`-` for standard input).
    #[arg(value_name = "FILE")]
    pub file: String,

    /// Name of the new workflow (default: the name in the file).
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Has Jira validate the definition, and prints the request without
    /// sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl WorkflowCreateCommand {
    /// Creates the workflow.
    pub async fn execute(self) -> Result<()> {
        // Read first, so a bad file is refused before credentials are asked for.
        let definition = read_definition(&self.file)?;
        let (client, _instance_url) = create_client()?;
        self.run(&client, &definition, &mut io::stdout()).await
    }

    /// Creates the workflow, or with `--dry-run` validates it.
    async fn run(
        &self,
        client: &AtlassianClient,
        definition: &WorkflowDefinition,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client
            .plan_workflow_create(definition, self.name.as_deref())
            .await?;
        let name = terminal::line(&plan.name);
        if self.dry_run {
            let issues = client
                .validate_workflow(WorkflowWrite::Create, &plan.body)
                .await?;
            safe_writeln!(out, "Would create workflow \"{name}\".")?;
            write_list(
                out,
                "New statuses this would create on the site:",
                &plan.new_statuses,
            )?;
            write_findings(out, &plan.problems, &issues)?;
            write_request(out, "POST", WorkflowWrite::Create.path(), &plan.body)?;
            return would_be_refused(&plan.problems, &issues);
        }
        let warnings = client.check_workflow_create(&plan).await?;
        write_list(out, "Jira warns:", &warnings)?;
        let created = client.send_workflow_create(&plan).await?;
        safe_writeln!(
            out,
            "Created workflow \"{}\" (ID: {}).",
            terminal::line(&created.name),
            terminal::line(&created.id)
        )?;
        let statuses: Vec<String> = created
            .created_statuses
            .iter()
            .map(|status| format!("{} (ID {})", status.name, status.id))
            .collect();
        write_list(out, "New statuses created on the site:", &statuses)
    }
}

/// Replaces a JIRA Cloud workflow with an edited export of it.
#[derive(Parser)]
pub struct WorkflowUpdateCommand {
    /// File holding the edited export of the workflow (`-` for standard
    /// input, with `--force`).
    #[arg(value_name = "FILE")]
    pub file: String,

    /// Prints what would change, whom it reaches and what Jira's validation
    /// says, without updating.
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

impl WorkflowUpdateCommand {
    /// Updates the workflow.
    pub async fn execute(self) -> Result<()> {
        let definition = read_definition(&self.file)?;
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &definition, &mut reader, &mut io::stdout())
            .await
    }

    /// Says what changes, asks, and updates.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        definition: &WorkflowDefinition,
        reader: &mut (dyn BufRead + Send),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client.plan_workflow_update(definition).await?;
        if self.dry_run {
            return self.dry_run(client, &plan, out).await;
        }
        refuse(&plan.problems, &[])?;
        if plan.changes.is_empty() {
            safe_writeln!(
                out,
                "Nothing to update: the {} is already as the file says.",
                plan.named()
            )?;
            return Ok(());
        }
        let warnings = client.check_workflow_update(&plan).await?;
        write_list(out, "Changes:", &plan.changes)?;
        write_list(out, "Jira warns:", &warnings)?;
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
            let again = client.plan_workflow_update(definition).await?;
            if again != plan {
                bail!(
                    "Nothing was updated: the {} or the projects using it changed while you were \
                     asked. Look at it, then run the command again",
                    plan.named()
                );
            }
        }
        let updated = client.send_workflow_update(&plan).await?;
        let version = updated
            .version_number
            .map(|number| format!(", now at version {number}"))
            .unwrap_or_default();
        safe_writeln!(out, "Updated the {}{version}.", plan.named())?;

        let Some(task_id) = updated.task_id else {
            return Ok(());
        };
        let task_id_shown = terminal::line(&task_id);
        if self.no_wait {
            safe_writeln!(
                out,
                "Jira is moving issues to their new statuses (task {task_id_shown})."
            )?;
            return Ok(());
        }
        safe_writeln!(
            out,
            "Jira is moving issues to their new statuses (task {task_id_shown}); waiting..."
        )?;
        out.flush()?;
        let task = client
            .wait_for_workflow_task(&task_id, TASK_INTERVAL, Duration::from_secs(self.timeout))
            .await
            .map_err(|error| {
                error.context(format!(
                    "The workflow was updated, but waiting for task {task_id_shown} failed"
                ))
            })?;
        if let Some(failure) = task.failure("workflow") {
            bail!(failure);
        }
        safe_writeln!(out, "Task {task_id_shown} is complete.")?;
        Ok(())
    }

    /// Prints what the update would do, and fails when it would be refused.
    async fn dry_run(
        &self,
        client: &AtlassianClient,
        plan: &WorkflowUpdatePlan,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let issues = client
            .validate_workflow(WorkflowWrite::Update, &plan.body)
            .await?;
        safe_writeln!(out, "Would update the {}.", plan.named())?;
        safe_writeln!(out, "{}", plan.reach())?;
        if plan.changes.is_empty() {
            safe_writeln!(
                out,
                "Nothing to change, so nothing would be sent: the workflow is already as the file \
                 says."
            )?;
        }
        write_list(out, "Changes:", &plan.changes)?;
        write_findings(out, &plan.problems, &issues)?;
        if !plan.changes.is_empty() {
            write_request(out, "POST", WorkflowWrite::Update.path(), &plan.body)?;
        }
        would_be_refused(&plan.problems, &issues)
    }
}

/// The write `jira workflow validate` checks a definition for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WorkflowWriteArg {
    /// A new workflow (`jira workflow create`).
    Create,
    /// The workflow it was exported from (`jira workflow update`).
    Update,
}

/// Validates a JIRA Cloud workflow definition without writing it.
#[derive(Parser)]
pub struct WorkflowValidateCommand {
    /// File holding the definition (`-` for standard input).
    #[arg(value_name = "FILE")]
    pub file: String,

    /// The write to validate the definition for.
    #[arg(long = "for", value_enum, value_name = "WRITE")]
    pub write: WorkflowWriteArg,

    /// With `--for create`, the name of the new workflow.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

impl WorkflowValidateCommand {
    /// Validates the definition.
    pub async fn execute(self) -> Result<()> {
        if self.write == WorkflowWriteArg::Update && self.name.is_some() {
            bail!("`--name` is only for `--for create`: an update does not rename a workflow");
        }
        let definition = read_definition(&self.file)?;
        let (client, _instance_url) = create_client()?;
        self.run(&client, &definition, &mut io::stdout()).await
    }

    /// Prints what jiraiya and Jira find, and fails on an error.
    async fn run(
        &self,
        client: &AtlassianClient,
        definition: &WorkflowDefinition,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let (write, body, problems) = match self.write {
            WorkflowWriteArg::Create => {
                let plan = client
                    .plan_workflow_create(definition, self.name.as_deref())
                    .await?;
                (WorkflowWrite::Create, plan.body, plan.problems)
            }
            WorkflowWriteArg::Update => {
                let plan = client.plan_workflow_update(definition).await?;
                (WorkflowWrite::Update, plan.body, plan.problems)
            }
        };
        let issues = client.validate_workflow(write, &body).await?;
        write_findings(out, &problems, &issues)?;
        would_be_refused(&problems, &issues)
    }
}

/// Deletes an inactive JIRA Cloud workflow.
#[derive(Parser)]
pub struct WorkflowDeleteCommand {
    /// Workflow name or UUID.
    #[arg(value_name = "WORKFLOW")]
    pub workflow: String,

    /// Reads the workflow and its uses, and prints what would be deleted
    /// without deleting it.
    #[arg(long)]
    pub dry_run: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,
}

impl WorkflowDeleteCommand {
    /// Deletes the workflow.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// Reads the workflow, asks, reads it again and deletes it.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client.plan_workflow_delete(&self.workflow).await?;
        let named = plan.named();
        let prompt = format!(
            "Delete {named}, which no project or workflow scheme uses? It cannot be restored; \
             `jira workflow export` keeps a copy. [y/N] "
        );
        let dry_run_message = format!("Would delete {named}.\n\nDELETE {}", plan.path);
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
            let again = client.plan_workflow_delete(&plan.id).await?;
            if again != plan {
                bail!(
                    "Nothing was deleted: the {named} changed while you were asked. Look at it, \
                     then run the command again"
                );
            }
        }
        client.send_workflow_delete(&plan).await?;
        safe_writeln!(out, "Deleted {named}.")?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "workflow_write_tests.rs"]
mod tests;
