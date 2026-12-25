//! CLI commands for Jira bulk operations: transitions, field edits, deletes,
//! watches and unwatches applied to many issues at once, the asynchronous task
//! they run as, and the sequential bulk create.
//!
//! `jira move` lives in [`super::move_issue`] but shares this module's issue
//! selection, write flags and submission ([`submit_with_io`]).

use std::io::{self, BufRead, Write};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::atlassian::adf_validated::{check_value_schema, fill_value_local_ids};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::UNREAD_AFTER_ANSWER;
use crate::atlassian::jira_bulk::{
    check_bulk_descriptions, delete_request_body, derive_edit_actions, describe_delete,
    describe_keys, edit_request_body, ensure_every_issue_grouped, issue_count,
    parse_bulk_create_input, plan_bulk_transition, resolve_issue_selection, run_bulk_create,
    transition_request_body, wait_for_bulk_task, watch_request_body, BulkEditableField,
    BulkOperation, BulkTaskProgress, BulkTransitionGroup, WAIT_INTERVAL, WAIT_TIMEOUT,
};
use crate::atlassian::jira_bulk_edit::{parse_field_edits, resolve_field_edits};
use crate::atlassian::jira_marks::check_documents;
use crate::atlassian::jira_named_ids::{check_bulk_held_versions, check_bulk_ids};
use crate::cli::atlassian::format::{
    write_listing, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::{create_client, read_input};
use crate::cli::atlassian::jira::comment_audience::check_bulk_comment;
use crate::cli::atlassian::jira::visibility::Caller;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_write, safe_writeln};

/// Applies one change to many JIRA issues.
#[derive(Parser)]
pub struct BulkCommand {
    /// The bulk subcommand to execute.
    #[command(subcommand)]
    pub command: BulkSubcommands,
}

/// Bulk subcommands.
#[derive(Subcommand)]
pub enum BulkSubcommands {
    /// Transitions many issues at once (mirrors the `jira_bulk_transition` MCP tool).
    ///
    /// Bulk transitions offer only transitions that need no field input. The name
    /// is resolved separately in each workflow the issues use.
    Transition(TransitionCommand),
    /// Lists the transitions a set of issues can take in bulk (mirrors the `jira_bulk_transition_list` MCP tool).
    Transitions(TransitionsCommand),
    /// Edits fields on many issues at once (mirrors the `jira_bulk_edit` MCP tool).
    ///
    /// Name the fields with `--set-field`, `--add-field` and `--remove-field`, or
    /// pass the API's `editedFieldsInput` object as `--edits FILE` (JSON or YAML);
    /// `jira bulk fields` lists the fields, their IDs and options.
    ///
    /// Jira takes no archived version in Fix versions or Affects versions: an
    /// edit that sets or adds one is refused, in a dry run too, and so is one
    /// that removes one by name.
    ///
    /// With `--edits`, an edit that gives version IDs for either field or a
    /// version picker custom field, or component IDs, reads the first issue's
    /// project and its versions or components to check them, in a dry run too.
    /// It is refused for a version ID that is none of the project's, for an
    /// archived version set or added in either field, or removed from it when
    /// none of the issues holds it, for a component name, and for component IDs
    /// of which none is the project's. A component ID that is not the project's
    /// beside one that is only warns: Jira ignores it, or refuses the edit if
    /// it is another project's. So does such a version ID in a
    /// `multipleVersionPickerFields` entry of a version picker custom field. Of
    /// several entries for one version field Jira applies the last, one in
    /// `multipleVersionPickerFields` before any in `singleVersionPickerFields`,
    /// and only that one's IDs are checked.
    ///
    /// Refused too, as Jira refuses them: a `bulkEditMultiSelectFieldOption` of
    /// a version or component entry that is not one of `ADD`, `REMOVE`,
    /// `REPLACE` and `REMOVE_ALL` by name (a number as well, though Jira takes
    /// some); an entry with no `versions`, `version` or `components`; a
    /// component with no `componentId`; an `ADD`, `REMOVE` or `REPLACE` that
    /// gives Fix versions, Affects versions or Components no value; and, on a
    /// version picker of one version, only a misspelt ID such as `1.0`, or only
    /// a negative one such as `-1` where the field is required.
    ///
    /// On a custom field that picks a single version, Jira does not remove what a
    /// `multipleVersionPickerFields` removal lists: it sets the field to it. So
    /// `--edits` refuses a `REMOVE` there, and a `REMOVE_ALL` that lists a
    /// version, in a dry run too; the field list is read for such an entry of any
    /// custom field. `REMOVE_ALL` with an empty `versions` list asks Jira to
    /// empty the field (it refuses that where the field is required), and
    /// `singleVersionPickerFields` sets a version.
    ///
    /// Jira keeps an archived version the issues hold when an edit sets, clears
    /// or removes either field. Such an edit reads the selected issues, in a dry
    /// run too, and warns of each archived version they would keep.
    ///
    /// For example, to add a label with `--edits`:
    ///
    /// `{"labelsFields": [{"fieldId": "labels", "bulkEditMultiSelectFieldOption": "ADD", "labels": [{"name": "triaged"}]}]}`
    Edit(EditCommand),
    /// Lists the fields a set of issues can be bulk edited in (mirrors the `jira_bulk_fields` MCP tool).
    Fields(FieldsCommand),
    /// Deletes many issues at once, permanently (mirrors the `jira_bulk_delete` MCP tool).
    ///
    /// The sub-tasks of the selected issues are deleted with them, and the
    /// prompt and `--dry-run` count them. The result `--wait` prints is Jira's
    /// task, which counts the selected issues only and leaves the sub-tasks
    /// out, as `jira bulk status` does.
    ///
    /// The prompt says how many issues the keys or `--jql` selected and how many
    /// sub-tasks go with them, naming up to ten of each; `--dry-run` shows them and
    /// the request without deleting anything. The issues cannot be restored.
    Delete(DeleteCommand),
    /// Watches many issues at once (mirrors the `jira_bulk_watch` MCP tool).
    Watch(WatchCommand),
    /// Stops watching many issues at once (mirrors the `jira_bulk_unwatch` MCP tool).
    Unwatch(UnwatchCommand),
    /// Shows the progress or result of a bulk task (mirrors the `jira_bulk_status` MCP tool).
    ///
    /// The issue count is Jira's. For a bulk delete it counts the selected
    /// issues only, and leaves out the sub-tasks deleted with them.
    Status(StatusCommand),
    /// Creates issues and links from a YAML or JSON file (mirrors the `jira_bulk_create` MCP tool).
    ///
    /// The file has the `jira_bulk_create` tool's parameters: `issues` (each with
    /// `project`, `summary`, optional `description` in JFM, `issue_type` and
    /// `alias`), optional `links` (`link_type`, `inward`, `outward`, each an alias
    /// or an existing key) and `fail_fast`. Prints a YAML report and exits non-zero
    /// if anything failed.
    Create(CreateCommand),
}

impl BulkCommand {
    /// Executes the bulk command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            BulkSubcommands::Transition(cmd) => cmd.execute().await,
            BulkSubcommands::Transitions(cmd) => cmd.execute().await,
            BulkSubcommands::Edit(cmd) => cmd.execute().await,
            BulkSubcommands::Fields(cmd) => cmd.execute().await,
            BulkSubcommands::Delete(cmd) => cmd.execute().await,
            BulkSubcommands::Watch(cmd) => cmd.execute().await,
            BulkSubcommands::Unwatch(cmd) => cmd.execute().await,
            BulkSubcommands::Status(cmd) => cmd.execute().await,
            BulkSubcommands::Create(cmd) => cmd.execute().await,
        }
    }
}

// ── shared arguments and submission ────────────────────────────────────────

/// The issues a bulk command acts on: keys, or a JQL query.
#[derive(Args, Debug, Default)]
pub struct IssueSelectionArgs {
    /// Issue keys (e.g., PROJ-1 PROJ-2). At most 1,000. Omit them to use
    /// `--jql`. Also takes the issue's URL. The keys are read first, so that
    /// an issue named twice is taken once, under its current key.
    #[arg(value_name = "KEY", required_unless_present = "jql", value_parser = pasted_url::issue_key)]
    pub keys: Vec<String>,

    /// Acts on the issues this JQL query matches instead of named keys. It
    /// must match between 1 and 1,000 issues.
    #[arg(long, value_name = "JQL", conflicts_with = "keys")]
    pub jql: Option<String>,
}

impl IssueSelectionArgs {
    /// Resolves the selection to issue keys.
    pub(crate) async fn resolve(&self, client: &AtlassianClient) -> Result<Vec<String>> {
        resolve_issue_selection(client, &self.keys, self.jql.as_deref()).await
    }
}

/// Flags every asynchronous bulk write takes.
#[derive(Args, Debug, Default)]
pub struct BulkWriteArgs {
    /// Sends no bulk change notification email. Jira sends one by default.
    #[arg(long)]
    pub no_notify: bool,

    /// Waits for the task to finish and prints its result, exiting non-zero
    /// unless it completed on every issue. Without it the command prints the
    /// task ID for `jira bulk status`.
    #[arg(long)]
    pub wait: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints the request that would be sent without sending it. It still
    /// runs `--jql` and reads what the command resolves names against.
    #[arg(long)]
    pub dry_run: bool,
}

/// How [`submit_with_io`] waits for a task; tests shorten it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WaitPolicy {
    /// Time between polls.
    pub interval: Duration,
    /// How long to wait in total.
    pub timeout: Duration,
}

impl Default for WaitPolicy {
    fn default() -> Self {
        Self {
            interval: WAIT_INTERVAL,
            timeout: WAIT_TIMEOUT,
        }
    }
}

/// A bulk write ready to confirm and submit.
pub(crate) struct Submission {
    /// The operation.
    pub operation: BulkOperation,
    /// What it does, as a lower-case verb phrase:
    /// `move 2 issues (PROJ-1, PROJ-2) to DEST as Story`.
    pub summary: String,
    /// What else it does, a sentence or two a line, shown with the prompt and
    /// the dry run.
    pub notes: Vec<String>,
    /// The request body.
    pub body: serde_json::Value,
}

/// Upper-cases the first character of `s`.
fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// Confirms `submission` (or previews it for `--dry-run`), submits it, and
/// reports the task, waiting for it with `--wait`.
///
/// # Errors
///
/// When the prompt input ends, a request fails, or with `--wait` the task does
/// not complete on every issue.
pub(crate) async fn submit_with_io(
    client: &AtlassianClient,
    submission: &Submission,
    flags: &BulkWriteArgs,
    wait: WaitPolicy,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    if !confirm_submission(submission, flags, reader, writer)? {
        return Ok(());
    }
    send_submission(client, submission, flags, wait, writer).await
}

/// Asks about `submission`, or previews it for `--dry-run`, and returns
/// whether to send it ([`send_submission`]). `--force` answers by itself.
///
/// # Errors
///
/// When the prompt input ends, or nothing can be written.
fn confirm_submission(
    submission: &Submission,
    flags: &BulkWriteArgs,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<bool> {
    // The summary can name things as the site has them.
    let summary = terminal::line(&submission.summary);
    let prompt = format!("{}? [y/N] ", capitalise(&summary));
    let body =
        serde_json::to_string_pretty(&submission.body).context("Failed to render the request")?;
    // A line each: the notes name things as the site has them too.
    let notes: String = submission
        .notes
        .iter()
        .flat_map(|note| [terminal::line(note), "\n".to_string()])
        .collect();
    let dry_run_message = format!(
        "Would {summary}.\n{notes}\nPOST {}\n{}",
        submission.operation.path(),
        terminal::json(&body)
    );
    // The prompt is kept to one line, so the notes go before it.
    if !flags.force && !flags.dry_run {
        safe_write!(writer, "{notes}")?;
    }
    let outcome = guard_destructive_with_io(
        &GuardOptions {
            prompt: &prompt,
            dry_run_message: &dry_run_message,
            force: flags.force,
            dry_run: flags.dry_run,
        },
        reader,
        writer,
    )?;
    Ok(outcome == GuardOutcome::Proceed)
}

/// Submits `submission` and reports the task, waiting for it with `--wait`.
///
/// # Errors
///
/// When a request fails, or with `--wait` the task does not complete on every
/// issue.
async fn send_submission(
    client: &AtlassianClient,
    submission: &Submission,
    flags: &BulkWriteArgs,
    wait: WaitPolicy,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let task = client
        .submit_bulk_operation(submission.operation, &submission.body)
        .await?;
    let noun = submission.operation.noun();
    if !flags.wait {
        safe_writeln!(
            writer,
            "Submitted bulk {noun} task {id}. Check it with `jiraiya jira bulk status {id}`.",
            id = task.task_id
        )?;
        return Ok(());
    }
    safe_writeln!(writer, "Submitted bulk {noun} task {}.", task.task_id)?;
    let progress = wait_for_bulk_task(client, &task.task_id, wait.interval, wait.timeout).await?;
    write_progress(&progress, writer)?;
    if let Some(failure) = progress.failure() {
        bail!(failure);
    }
    Ok(())
}

impl JsonlSerialize for BulkTaskProgress {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// Writes a task's progress as text (see [`progress_text`]).
fn write_progress(progress: &BulkTaskProgress, writer: &mut (dyn Write + Send)) -> Result<()> {
    safe_write!(writer, "{}", progress_text(progress))?;
    Ok(())
}

/// Whether a task completed without failures but lists no processed issues.
/// Jira lists no processed issue IDs for a finished watch or unwatch, so such
/// a task is not reported as having processed none.
fn lists_no_processed_issues(progress: &BulkTaskProgress) -> bool {
    progress.processed_issue_ids.is_empty()
        && progress.status == "COMPLETE"
        && progress.failure().is_none()
}

/// A task's progress as text.
fn progress_text(progress: &BulkTaskProgress) -> String {
    let total = issue_count(usize::try_from(progress.total_issue_count).unwrap_or(usize::MAX));
    let counts = if lists_no_processed_issues(progress) {
        format!("{total}, none failed, none listed as processed")
    } else {
        format!(
            "{} of {total} processed",
            progress.processed_issue_ids.len()
        )
    };
    let mut text = format!(
        "Bulk task {}: {}, {}% ({counts}).\n",
        progress.task_id, progress.status, progress.progress_percent,
    );
    for (issue, reasons) in &progress.failed_issues {
        let reasons = terminal::line(&reasons.join("; "));
        text.push_str(&format!("  Issue {issue} failed: {reasons}\n"));
    }
    if progress.invalid_or_inaccessible_issue_count > 0 {
        text.push_str(&format!(
            "  {} invalid or inaccessible.\n",
            issue_count(
                usize::try_from(progress.invalid_or_inaccessible_issue_count).unwrap_or(usize::MAX)
            )
        ));
    }
    text
}

/// A task's progress: [`progress_text`] in `table`, and a row per field and
/// per failed issue in `csv` and `plain`.
fn progress_listing(progress: &BulkTaskProgress) -> Listing {
    // Left empty, not 0, when Jira lists none for a task that did its work.
    let processed = if lists_no_processed_issues(progress) {
        String::new()
    } else {
        progress.processed_issue_ids.len().to_string()
    };
    let mut table = Table::fields([
        ("Task", progress.task_id.clone()),
        ("Status", progress.status.clone()),
        ("Progress percent", progress.progress_percent.to_string()),
        ("Total issues", progress.total_issue_count.to_string()),
        ("Processed issues", processed),
        (
            "Invalid or inaccessible issues",
            progress.invalid_or_inaccessible_issue_count.to_string(),
        ),
    ]);
    for (issue, reasons) in &progress.failed_issues {
        let failure = format!("{issue}: {}", reasons.join("; "));
        table.push(vec!["Failed issue".into(), failure.into()]);
    }
    Listing::new(table).text(progress_text(progress))
}

// ── transition ─────────────────────────────────────────────────────────────

/// Transitions many issues at once.
#[derive(Parser)]
pub struct TransitionCommand {
    /// The issues to transition.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Transition name (any case) or ID.
    #[arg(long, value_name = "NAME|ID")]
    pub transition: String,

    /// Notification, wait, confirmation and dry-run flags.
    #[command(flatten)]
    pub write: BulkWriteArgs,
}

impl TransitionCommand {
    /// Executes the bulk transition.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(
            &client,
            WaitPolicy::default(),
            &mut reader,
            &mut io::stdout(),
        )
        .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let keys = self.selection.resolve(client).await?;
        let groups = client.bulk_transitions(&keys).await?;
        ensure_every_issue_grouped(&keys, &groups)?;
        let plan = plan_bulk_transition(&self.transition, &groups)?;
        let mut names: Vec<&str> = Vec::new();
        for p in &plan {
            if !names.contains(&p.transition_name.as_str()) {
                names.push(&p.transition_name);
            }
        }
        let submission = Submission {
            operation: BulkOperation::Transition,
            summary: format!(
                "transition {} ({}) with \"{}\"",
                issue_count(keys.len()),
                describe_keys(&keys),
                names.join("\", \"")
            ),
            notes: Vec::new(),
            body: transition_request_body(&plan, !self.write.no_notify),
        };
        submit_with_io(client, &submission, &self.write, wait, reader, writer).await
    }
}

/// Lists the transitions a set of issues can take in bulk.
#[derive(Parser)]
pub struct TransitionsCommand {
    /// The issues to check.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl TransitionsCommand {
    /// Lists the transitions.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        self.run_with_io(&client, &mut io::stdout()).await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let keys = self.selection.resolve(client).await?;
        let groups = client.bulk_transitions(&keys).await?;
        write_listing(&groups, &self.output, writer, || {
            transition_groups_listing(&groups)
        })
    }
}

/// What a listing of bulk transitions says of a workflow that has some it
/// cannot offer.
const FIELD_INPUT_NOT_OFFERED: &str = "Transitions that need field input are not offered in bulk.";

/// Workflow groups and their transitions: `table` lists them under each group's
/// issues, and `csv` and `plain` show a row per group and transition.
fn transition_groups_listing(groups: &[BulkTransitionGroup]) -> Listing {
    let mut table = Table::new(["ISSUES", "ID", "NAME", "TO STATUS"]);
    for group in groups {
        let issues = group.issues.join(", ");
        for t in &group.transitions {
            table.push(vec![
                Cell::new(&issues),
                Cell::new(&t.id),
                Cell::new(&t.name),
                Cell::new(t.to_status.clone().unwrap_or_default()),
            ]);
        }
    }
    let listing = Listing::new(table).text(transition_groups_text(groups));
    let notes = groups.iter().filter_map(|group| {
        let issues = describe_keys(&group.issues);
        if group.transitions.is_empty() {
            Some(format!("No transitions available for {issues}."))
        } else {
            group
                .filtered
                .then(|| format!("{issues}: {FIELD_INPUT_NOT_OFFERED}"))
        }
    });
    notes.fold(listing, Listing::note)
}

/// A group's transitions as `table` lines them up under its issues.
fn transitions_table(group: &BulkTransitionGroup) -> Table {
    let columns = [
        Column::new("ID").min_width(2),
        Column::new("NAME").min_width(4),
        Column::new("TO STATUS"),
    ];
    let rows = group.transitions.iter().map(|t| {
        let to_status = format!("-> {}", t.to_status.as_deref().unwrap_or("?"));
        vec![Cell::new(&t.id), Cell::new(&t.name), Cell::new(to_status)]
    });
    Table::new(columns).without_header().indented(2).rows(rows)
}

/// Workflow groups and their transitions as text.
fn transition_groups_text(groups: &[BulkTransitionGroup]) -> String {
    if groups.is_empty() {
        return "No transitions available.\n".to_string();
    }
    let mut text = String::new();
    for (n, group) in groups.iter().enumerate() {
        if n > 0 {
            text.push('\n');
        }
        text.push_str(&format!("Issues: {}\n", describe_keys(&group.issues)));
        if group.transitions.is_empty() {
            text.push_str("  No transitions available.\n");
        }
        text.push_str(&transitions_table(group).text());
        if group.filtered {
            text.push_str(&format!("  ({FIELD_INPUT_NOT_OFFERED})\n"));
        }
    }
    text
}

// ── edit ───────────────────────────────────────────────────────────────────

/// Edits fields on many issues at once.
#[derive(Parser)]
pub struct EditCommand {
    /// The issues to edit.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// File holding the edits (`editedFieldsInput`), JSON or YAML; `-` reads
    /// standard input. Use it, or the `--set-field`, `--add-field` and
    /// `--remove-field` flags.
    #[arg(
        long,
        value_name = "FILE",
        required_unless_present_any = ["set_fields", "add_fields", "remove_fields"],
        conflicts_with_all = ["set_fields", "add_fields", "remove_fields"]
    )]
    pub edits: Option<String>,

    /// Sets a field, by name (any case) or ID: `--set-field "NAME=VALUE"`.
    /// Can be used multiple times. VALUE is text, read by the field's type:
    /// list fields (labels, components, versions, multi-selects, users) take
    /// comma-separated values (`Labels=a,b`) or a list (`Labels=[a, b]`) and
    /// replace what the issues have; priorities, issue types, select
    /// options, components and versions are named or given by ID
    /// (components and versions from the issues' project); rich-text fields
    /// take JFM markdown; user fields (the assignee, the reporter, user
    /// pickers) take account IDs, never display names. An empty VALUE (or
    /// `[]`) clears a labels,
    /// components, versions, multi-select, number, date or user field (not
    /// the reporter).
    #[arg(long = "set-field", value_name = "NAME=VALUE")]
    pub set_fields: Vec<String>,

    /// Adds values to a labels, components or versions field, keeping the
    /// ones the issues have: `--add-field "Labels=triaged"`. Can be used
    /// multiple times.
    #[arg(long = "add-field", value_name = "NAME=VALUE")]
    pub add_fields: Vec<String>,

    /// Removes values from a labels, components or versions field:
    /// `--remove-field "Labels=stale"`. Can be used multiple times.
    #[arg(long = "remove-field", value_name = "NAME=VALUE")]
    pub remove_fields: Vec<String>,

    /// A field ID to edit (`selectedActions`), with `--edits`. Can be used
    /// multiple times. By default the fields are taken from the edits: each
    /// entry's `fieldId`, or the field a `priority`, `issueType`, `status`,
    /// `originalEstimateField` or `timeTrackingField` entry sets.
    #[arg(
        long = "action",
        value_name = "FIELD_ID",
        conflicts_with_all = ["set_fields", "add_fields", "remove_fields"]
    )]
    pub actions: Vec<String>,

    /// Notification, wait, confirmation and dry-run flags.
    #[command(flatten)]
    pub write: BulkWriteArgs,
}

impl EditCommand {
    /// Executes the bulk edit.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        let edits = self
            .edits
            .as_deref()
            .map(|e| read_input(Some(e)))
            .transpose()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(
            &client,
            edits.as_deref(),
            WaitPolicy::default(),
            &mut reader,
            &mut io::stdout(),
        )
        .await
    }

    /// Runs the edit; `edits` is the `--edits` file's text, when given.
    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        edits: Option<&str>,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let (keys, edits, actions, removals) = if let Some(text) = edits {
            let mut edits = parse_edits(text)?;
            fill_value_local_ids(&mut edits);
            check_documents(&edits).context("The edits cannot be sent")?;
            check_value_schema(&edits, &[]).context("The edits cannot be sent")?;
            AttachmentRefs::of_value(&edits)
                .check(&AttachmentRefs::default())
                .context("The edits cannot be sent")?;
            let actions = if self.actions.is_empty() {
                derive_edit_actions(&edits)?
            } else {
                self.actions.clone()
            };
            let keys = self.selection.resolve(client).await?;
            let removals = check_bulk_ids(client, &keys, &edits, &actions).await?;
            (keys, edits, actions, removals)
        } else {
            let field_edits =
                parse_field_edits(&self.set_fields, &self.add_fields, &self.remove_fields)?;
            if field_edits.is_empty() {
                bail!(
                    "Name the change: pass --set-field, --add-field or --remove-field, or the \
                     edits as --edits FILE"
                );
            }
            let keys = self.selection.resolve(client).await?;
            let (edits, actions) = resolve_field_edits(client, &keys, &field_edits).await?;
            (keys, edits, actions, Vec::new())
        };
        check_bulk_held_versions(client, &keys, &edits, &actions, &removals).await?;
        check_bulk_comment(client, &keys, &edits, &actions, Caller::Cli).await?;
        let submission = Submission {
            operation: BulkOperation::Edit,
            summary: format!(
                "edit {} on {} ({})",
                actions.join(", "),
                issue_count(keys.len()),
                describe_keys(&keys)
            ),
            notes: Vec::new(),
            body: edit_request_body(&keys, &edits, &actions, !self.write.no_notify),
        };
        submit_with_io(client, &submission, &self.write, wait, reader, writer).await
    }
}

/// Parses the edits as JSON or YAML into a JSON value.
pub(crate) fn parse_edits(text: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_norway::from_str(text)
        .context("Failed to parse the edits as JSON or YAML (the API's `editedFieldsInput`)")?;
    if !value.is_object() {
        bail!("The edits must be an object (the API's `editedFieldsInput`)");
    }
    Ok(value)
}

/// Lists the fields a set of issues can be bulk edited in.
#[derive(Parser)]
pub struct FieldsCommand {
    /// The issues to check.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Lists only the fields whose name matches this text.
    #[arg(long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl FieldsCommand {
    /// Lists the fields.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        self.run_with_io(&client, &mut io::stdout()).await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let keys = self.selection.resolve(client).await?;
        let fields = client
            .bulk_editable_fields(&keys, self.search.as_deref())
            .await?;
        write_listing(&fields, &self.output, writer, || fields_listing(&fields))
    }
}

/// Editable fields as a listing.
fn fields_listing(fields: &[BulkEditableField]) -> Listing {
    let rows = fields.iter().map(|f| {
        let mut notes = f.multi_select_options.join(",");
        if let Some(why) = &f.unavailable {
            if !notes.is_empty() {
                notes.push(' ');
            }
            notes.push_str(&format!("(unavailable: {why})"));
        }
        vec![Cell::new(&f.id), Cell::new(&f.name), Cell::new(notes)]
    });
    Listing::new(Table::new(["ID", "NAME", "OPTIONS"]).rows(rows))
        .empty_text("No fields can be bulk edited.")
}

// ── delete ─────────────────────────────────────────────────────────────────

/// Deletes many issues at once. The issues cannot be restored.
#[derive(Parser)]
pub struct DeleteCommand {
    /// The issues to delete.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Notification, wait, confirmation and dry-run flags.
    #[command(flatten)]
    pub write: BulkWriteArgs,
}

impl DeleteCommand {
    /// Executes the bulk delete.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(
            &client,
            WaitPolicy::default(),
            &mut reader,
            &mut io::stdout(),
        )
        .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let keys = self.selection.resolve(client).await?;
        let selected = if self.selection.jql.is_some() {
            format!("the {} the JQL query matches", issue_count(keys.len()))
        } else {
            issue_count(keys.len())
        };
        // Only the prompt and the dry run show the summary, so a forced delete
        // does not look the sub-tasks up.
        let (summary, read) = if self.write.force && !self.write.dry_run {
            let summary = format!("permanently delete {selected} ({})", describe_keys(&keys));
            (summary, None)
        } else {
            // This also refuses a selected issue that cannot be read.
            let by_query = self.selection.jql.is_some();
            let read = client.bulk_delete_read(&keys, by_query).await?;
            let summary = format!(
                "permanently delete {}",
                describe_delete(&selected, &keys, &read.subtask_keys())
            );
            (summary, Some(read))
        };
        let submission = Submission {
            operation: BulkOperation::Delete,
            summary,
            notes: Vec::new(),
            body: delete_request_body(&keys, !self.write.no_notify),
        };
        if !confirm_submission(&submission, &self.write, reader, writer)? {
            return Ok(());
        }
        // Read them again: a sub-task added while the question waited would be
        // deleted unshown (rust-works/jiraiya#727). The keys sent are the ones
        // shown, so a query is not run again.
        if let Some(asked) = read {
            let now = client
                .bulk_delete_read(&keys, false)
                .await
                .context(UNREAD_AFTER_ANSWER)?;
            asked.ensure_unchanged(&now)?;
        }
        send_submission(client, &submission, &self.write, wait, writer).await
    }
}

// ── watch and unwatch ──────────────────────────────────────────────────────

/// Flags `jira bulk watch` and `jira bulk unwatch` take. They change only
/// your own watch and send no notification, so they do not ask first.
#[derive(Args, Debug, Default)]
pub struct WatchArgs {
    /// Waits for the task to finish and prints its result, exiting non-zero
    /// unless it completed on every issue. Without it the command prints the
    /// task ID for `jira bulk status`.
    #[arg(long)]
    pub wait: bool,

    /// Prints the request that would be sent without sending it. It still
    /// runs `--jql`.
    #[arg(long)]
    pub dry_run: bool,
}

/// Adds or removes the caller's watch on the selected issues.
async fn watch_with_io(
    operation: BulkOperation,
    selection: &IssueSelectionArgs,
    flags: &WatchArgs,
    client: &AtlassianClient,
    wait: WaitPolicy,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let keys = selection.resolve(client).await?;
    let submission = Submission {
        operation,
        summary: format!(
            "{} {} ({})",
            operation.noun(),
            issue_count(keys.len()),
            describe_keys(&keys)
        ),
        notes: Vec::new(),
        body: watch_request_body(&keys),
    };
    // Nothing to confirm: `force` skips the prompt, so the reader is unused.
    let flags = BulkWriteArgs {
        no_notify: false,
        wait: flags.wait,
        force: true,
        dry_run: flags.dry_run,
    };
    submit_with_io(client, &submission, &flags, wait, &mut io::empty(), writer).await
}

/// Watches many issues at once: you are added as a watcher of each.
#[derive(Parser)]
pub struct WatchCommand {
    /// The issues to watch.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Wait and dry-run flags.
    #[command(flatten)]
    pub flags: WatchArgs,
}

impl WatchCommand {
    /// Executes the bulk watch.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        self.run_with_io(&client, WaitPolicy::default(), &mut io::stdout())
            .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        watch_with_io(
            BulkOperation::Watch,
            &self.selection,
            &self.flags,
            client,
            wait,
            writer,
        )
        .await
    }
}

/// Stops watching many issues at once: you are removed as a watcher of each.
#[derive(Parser)]
pub struct UnwatchCommand {
    /// The issues to stop watching.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Wait and dry-run flags.
    #[command(flatten)]
    pub flags: WatchArgs,
}

impl UnwatchCommand {
    /// Executes the bulk unwatch.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        self.run_with_io(&client, WaitPolicy::default(), &mut io::stdout())
            .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        watch_with_io(
            BulkOperation::Unwatch,
            &self.selection,
            &self.flags,
            client,
            wait,
            writer,
        )
        .await
    }
}

// ── status ─────────────────────────────────────────────────────────────────

/// Shows the progress or result of a bulk task.
#[derive(Parser)]
pub struct StatusCommand {
    /// The task ID a bulk move, transition, edit, delete, watch or unwatch
    /// printed.
    pub task_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl StatusCommand {
    /// Shows the task.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        self.run_with_io(&client, &mut io::stdout()).await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let progress = client.bulk_task_progress(&self.task_id).await?;
        write_listing(&progress, &self.output, writer, || {
            progress_listing(&progress)
        })
    }
}

// ── create ─────────────────────────────────────────────────────────────────

/// Creates issues and the links between them from a YAML or JSON file.
#[derive(Parser)]
pub struct CreateCommand {
    /// The YAML or JSON file; omit it or pass `-` to read standard input (then
    /// pass `--force`, since the prompt cannot be answered).
    pub file: Option<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Lists what would be created without creating it. Makes no API calls.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateCommand {
    /// Executes the bulk create.
    pub async fn execute(self) -> Result<()> {
        let input = read_input(self.file.as_deref())?;
        if self.dry_run {
            // A dry run makes no API calls, so it needs no credentials.
            let mut reader = crate::cli::confirm::stdin_reader();
            return self
                .run_with_io(None, &input, &mut reader, &mut io::stdout())
                .await;
        }
        let (client, _) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(Some(&client), &input, &mut reader, &mut io::stdout())
            .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: Option<&AtlassianClient>,
        input: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let batch = parse_bulk_create_input(input)?;
        if batch.issues.is_empty() && batch.links.is_empty() {
            bail!("The file names no issues and no links to create");
        }
        check_bulk_descriptions(&batch.issues)?;
        let summary = format!(
            "create {} and {}",
            issue_count(batch.issues.len()),
            if batch.links.len() == 1 {
                "1 link".to_string()
            } else {
                format!("{} links", batch.links.len())
            }
        );
        let mut preview = format!("Would {summary}:");
        for spec in &batch.issues {
            preview.push_str(&format!(
                "\n  {} {}: {}",
                spec.project,
                spec.issue_type.as_deref().unwrap_or("Task"),
                spec.summary
            ));
            if let Some(alias) = &spec.alias {
                preview.push_str(&format!(" (alias {alias})"));
            }
        }
        for link in &batch.links {
            preview.push_str(&format!(
                "\n  {} {} {}",
                link.inward, link.link_type, link.outward
            ));
        }
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("{}? [y/N] ", capitalise(&summary)),
                dry_run_message: &preview,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        let Some(client) = client else {
            bail!("No client to create the issues with");
        };
        let report = run_bulk_create(client, &batch.issues, &batch.links, batch.fail_fast).await;
        write!(
            writer,
            "{}",
            terminal::stdout_yaml(&report).context("Failed to serialize the report")?
        )?;
        if report.has_failures() {
            let unconfirmed = match report.may_exist() {
                0 => String::new(),
                count => format!(
                    ". {} reported as failed may have been created (`may_exist` in the report): \
                     check before creating again",
                    issue_count(count)
                ),
            };
            bail!(
                "{} of {} and {} of {} failed; the report lists them{unconfirmed}",
                report.summary.issues_failed,
                issue_count(batch.issues.len()),
                report.summary.links_failed,
                if batch.links.len() == 1 {
                    "1 link".to_string()
                } else {
                    format!("{} links", batch.links.len())
                }
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use crate::atlassian::jira_bulk::BulkTransitionOption;
    use crate::cli::atlassian::format::Columnar;
    use crate::test_support::failing_io::{assert_every_write_failure_propagates, FailingWriter};
    use crate::test_support::{
        issue_with_subtasks, mount_delete_read, mount_delete_selection, mount_delete_selections,
    };
    use std::io::Cursor;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    pub(crate) const FAST: WaitPolicy = WaitPolicy {
        interval: Duration::from_millis(5),
        timeout: Duration::from_secs(5),
    };

    /// `--help` for `jira bulk delete` and `jira bulk status` says that the
    /// count `--wait` and `status` print is Jira's, which leaves out the
    /// sub-tasks a delete removes (rust-works/jiraiya#397).
    #[test]
    fn delete_and_status_help_say_jiras_count_leaves_subtasks_out() {
        use clap::CommandFactory;
        let mut bulk = BulkCommand::command();
        let mut long_help = |name: &str| {
            let help = bulk
                .find_subcommand_mut(name)
                .unwrap()
                .render_long_help()
                .to_string();
            help.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let delete = long_help("delete");
        assert!(
            delete.contains(
                "The result `--wait` prints is Jira's task, which counts the selected issues \
                 only and leaves the sub-tasks out, as `jira bulk status` does."
            ),
            "{delete}"
        );
        let status = long_help("status");
        assert!(
            status.contains(
                "For a bulk delete it counts the selected issues only, and leaves out the \
                 sub-tasks deleted with them."
            ),
            "{status}"
        );
    }

    pub(crate) fn selection(keys: &[&str]) -> IssueSelectionArgs {
        IssueSelectionArgs {
            keys: keys.iter().map(|k| (*k).to_string()).collect(),
            jql: None,
        }
    }

    pub(crate) fn forced() -> BulkWriteArgs {
        BulkWriteArgs {
            force: true,
            ..BulkWriteArgs::default()
        }
    }

    pub(crate) async fn mount_task(server: &MockServer, op: &str, status: &str) {
        crate::test_support::mount_named_keys(server).await;
        Mock::given(method("POST"))
            .and(path(format!("/rest/api/3/bulk/issues/{op}")))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "77",
                "status": status,
                "progressPercent": 100,
                "totalIssueCount": 2,
                "processedAccessibleIssues": [1],
                "failedAccessibleIssues": {"2": ["Not allowed"]},
                "invalidOrInaccessibleIssueCount": 1,
            })))
            .mount(server)
            .await;
    }

    pub(crate) async fn run_out<F>(f: F) -> (Result<()>, String)
    where
        F: AsyncFnOnce(&mut Cursor<Vec<u8>>, &mut Vec<u8>) -> Result<()>,
    {
        let mut input = Cursor::new(Vec::new());
        let mut output = Vec::new();
        let result = f(&mut input, &mut output).await;
        (result, String::from_utf8(output).unwrap())
    }

    async fn mount_transitions(server: &MockServer) {
        crate::test_support::mount_named_keys(server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .and(query_param("issueIdsOrKeys", "P-1,Q-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [
                    {"issues": ["P-1"], "isTransitionsFiltered": false, "transitions": [
                        {"transitionId": 41, "transitionName": "Done",
                         "to": {"statusName": "Done"}}]},
                    {"issues": ["Q-1"], "isTransitionsFiltered": true, "transitions": [
                        {"transitionId": 7, "transitionName": "done"}]},
                ],
            })))
            .mount(server)
            .await;
    }

    fn transition_cmd(write: BulkWriteArgs) -> TransitionCommand {
        TransitionCommand {
            selection: selection(&["P-1", "Q-1"]),
            transition: "Done".to_string(),
            write,
        }
    }

    #[test]
    fn capitalise_handles_empty_and_words() {
        assert_eq!(capitalise(""), "");
        assert_eq!(capitalise("move it"), "Move it");
    }

    #[tokio::test]
    async fn transition_sends_one_input_per_workflow() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .and(body_json(serde_json::json!({
                "sendBulkNotification": false,
                "bulkTransitionInputs": [
                    {"selectedIssueIdsOrKeys": ["P-1"], "transitionId": "41"},
                    {"selectedIssueIdsOrKeys": ["Q-1"], "transitionId": "7"},
                ],
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = transition_cmd(BulkWriteArgs {
            no_notify: true,
            ..forced()
        });
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(
            out.contains(
                "Submitted bulk transition task 77. Check it with `jiraiya jira bulk status 77`."
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn transition_prompts_and_cancels() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        let client = mock_client(&server.uri());
        let cmd = transition_cmd(BulkWriteArgs::default());
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(&client, FAST, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.contains("Transition 2 issues (P-1, Q-1) with \"Done\", \"done\"? [y/N]"),
            "{out}"
        );
        assert!(out.contains("Cancelled."), "{out}");
    }

    #[tokio::test]
    async fn transition_dry_run_prints_the_request() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        let client = mock_client(&server.uri());
        let cmd = transition_cmd(BulkWriteArgs {
            dry_run: true,
            ..forced()
        });
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.starts_with("Would transition 2 issues"), "{out}");
        assert!(
            out.contains("POST /rest/api/3/bulk/issues/transition"),
            "{out}"
        );
        assert!(out.contains("\"transitionId\": \"41\""), "{out}");
        assert!(out.contains("\"sendBulkNotification\": true"), "{out}");
    }

    #[tokio::test]
    async fn transition_names_a_transition_two_workflows_share_once() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [
                    {"issues": ["P-1"], "isTransitionsFiltered": false, "transitions": [
                        {"transitionId": 41, "transitionName": "Done"}]},
                    {"issues": ["Q-1"], "isTransitionsFiltered": false, "transitions": [
                        {"transitionId": 7, "transitionName": "Done"}]},
                ],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = transition_cmd(BulkWriteArgs::default());
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(&client, FAST, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.starts_with("Transition 2 issues (P-1, Q-1) with \"Done\"? [y/N]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn transition_without_wait_propagates_a_write_failure() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        mount_task(&server, "transition", "COMPLETE").await;
        let client = mock_client(&server.uri());
        let cmd = transition_cmd(forced());
        let mut input = Cursor::new(Vec::new());
        let err = cmd
            .run_with_io(&client, FAST, &mut input, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"), "{err}");
    }

    #[test]
    fn write_progress_propagates_every_write_failure() {
        let progress = BulkTaskProgress {
            task_id: "77".to_string(),
            status: "COMPLETE".to_string(),
            progress_percent: 100,
            total_issue_count: 3,
            processed_issue_ids: vec![1],
            failed_issues: [("2".to_string(), vec!["Not allowed".to_string()])].into(),
            invalid_or_inaccessible_issue_count: 1,
            created: None,
            started: None,
            updated: None,
        };
        assert_every_write_failure_propagates(|w| write_progress(&progress, w));
    }

    #[test]
    fn progress_listing_shows_a_row_per_field_and_failed_issue() {
        let mut progress = BulkTaskProgress {
            task_id: "77".to_string(),
            status: "COMPLETE".to_string(),
            progress_percent: 100,
            total_issue_count: 3,
            processed_issue_ids: vec![1],
            failed_issues: [("2".to_string(), vec!["Not allowed".to_string()])].into(),
            invalid_or_inaccessible_issue_count: 1,
            created: None,
            started: None,
            updated: None,
        };
        assert_eq!(
            progress_listing(&progress).csv_view(),
            "FIELD,VALUE\r\nTask,77\r\nStatus,COMPLETE\r\nProgress percent,100\r\n\
             Total issues,3\r\nProcessed issues,1\r\nInvalid or inaccessible issues,1\r\n\
             Failed issue,2: Not allowed\r\n"
        );
        // A finished watch lists no processed issues: unknown, not none.
        progress.processed_issue_ids.clear();
        progress.failed_issues.clear();
        progress.invalid_or_inaccessible_issue_count = 0;
        let plain = progress_listing(&progress).plain_view();
        assert!(plain.contains("\nProcessed issues\t\n"), "{plain}");
        progress.status = "RUNNING".to_string();
        let plain = progress_listing(&progress).plain_view();
        assert!(plain.contains("\nProcessed issues\t0\n"), "{plain}");
    }

    #[test]
    fn write_progress_does_not_count_a_clean_task_that_lists_no_issues() {
        let mut progress = BulkTaskProgress {
            task_id: "88".to_string(),
            status: "COMPLETE".to_string(),
            progress_percent: 100,
            total_issue_count: 2,
            processed_issue_ids: vec![],
            failed_issues: std::collections::BTreeMap::new(),
            invalid_or_inaccessible_issue_count: 0,
            created: None,
            started: None,
            updated: None,
        };
        let text = |progress: &BulkTaskProgress| {
            let mut out = Vec::new();
            write_progress(progress, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            text(&progress),
            "Bulk task 88: COMPLETE, 100% (2 issues, none failed, none listed as processed).\n"
        );
        progress.status = "RUNNING".to_string();
        progress.progress_percent = 50;
        assert_eq!(
            text(&progress),
            "Bulk task 88: RUNNING, 50% (0 of 2 issues processed).\n"
        );
        progress.status = "COMPLETE".to_string();
        progress.invalid_or_inaccessible_issue_count = 1;
        assert!(text(&progress).contains("(0 of 2 issues processed)"));
    }

    #[tokio::test]
    async fn transition_wait_reports_failures_and_exits_non_zero() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        mount_task(&server, "transition", "COMPLETE").await;
        let client = mock_client(&server.uri());
        let cmd = transition_cmd(BulkWriteArgs {
            wait: true,
            ..forced()
        });
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(
            out.contains("Submitted bulk transition task 77.\n"),
            "{out}"
        );
        assert!(
            out.contains("Bulk task 77: COMPLETE, 100% (1 of 2 issues processed)."),
            "{out}"
        );
        assert!(out.contains("Issue 2 failed: Not allowed"), "{out}");
        assert!(out.contains("1 issue invalid or inaccessible."), "{out}");
        assert!(err.contains("failed on 1 issue"), "{err}");
    }

    #[tokio::test]
    async fn transition_without_a_match_sends_nothing() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut cmd = transition_cmd(forced());
        cmd.transition = "Reopen".to_string();
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Cannot transition every issue"));
    }

    #[tokio::test]
    async fn transitions_lists_groups_as_text_and_yaml() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        let client = mock_client(&server.uri());
        let cmd = TransitionsCommand {
            selection: selection(&["P-1", "Q-1"]),
            output: OutputFormat::Table,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Issues: P-1\n  41  Done  -> Done"), "{text}");
        assert!(text.contains("Issues: Q-1\n  7   done  -> ?"), "{text}");
        assert!(text.contains("need field input"), "{text}");

        let cmd = TransitionsCommand {
            selection: selection(&["P-1", "Q-1"]),
            output: OutputFormat::Yaml,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        let yaml = String::from_utf8(out).unwrap();
        assert!(yaml.contains("filtered: true"), "{yaml}");
    }

    #[test]
    fn transition_groups_text_handles_empty() {
        assert_eq!(
            transition_groups_listing(&[]).table_view(),
            "No transitions available.\n"
        );
        let listing = transition_groups_listing(&[BulkTransitionGroup {
            issues: vec!["P-1".to_string()],
            transitions: vec![],
            filtered: false,
        }]);
        assert!(listing.table_view().contains("  No transitions available."));
        let (rows, notes) = listing.rendered(Columnar::Plain);
        assert_eq!(rows, "");
        assert_eq!(notes, "No transitions available for P-1.\n");
    }

    #[test]
    fn transition_groups_listing_shows_a_row_per_group_and_transition() {
        let transition = BulkTransitionOption {
            id: "41".to_string(),
            name: "Done".to_string(),
            to_status: Some("Done".to_string()),
        };
        let groups = [
            BulkTransitionGroup {
                issues: vec!["P-1".to_string(), "P-2".to_string()],
                transitions: vec![transition.clone()],
                filtered: true,
            },
            BulkTransitionGroup {
                issues: vec!["Q-1".to_string()],
                transitions: vec![BulkTransitionOption {
                    to_status: None,
                    ..transition
                }],
                filtered: false,
            },
        ];
        let (csv, notes) = transition_groups_listing(&groups).rendered(Columnar::Csv);
        assert_eq!(
            csv,
            "ISSUES,ID,NAME,TO STATUS\r\n\"P-1, P-2\",41,Done,Done\r\nQ-1,41,Done,\r\n"
        );
        assert!(
            notes.contains("Transitions that need field input are not offered in bulk."),
            "{notes}"
        );
        assert_eq!(notes.lines().count(), 1, "{notes}");
    }

    // ── edit ───────────────────────────────────────────────────────────────

    const LABEL_EDITS: &str = "labelsFields:\n  - fieldId: labels\n    \
        bulkEditMultiSelectFieldOption: ADD\n    labels:\n      - name: triaged\n";

    #[tokio::test]
    async fn edit_derives_actions_and_sends_the_edits() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {"labelsFields": [{
                    "fieldId": "labels",
                    "bulkEditMultiSelectFieldOption": "ADD",
                    "labels": [{"name": "triaged"}],
                }]},
                "selectedActions": ["labels"],
                "selectedIssueIdsOrKeys": ["P-1", "P-2"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = EditCommand {
            selection: selection(&["P-1", "P-2"]),
            edits: Some("-".to_string()),
            set_fields: vec![],
            add_fields: vec![],
            remove_fields: vec![],
            actions: vec![],
            write: forced(),
        };
        let (result, out) = run_out(async |r, w| {
            cmd.run_with_io(&client, Some(LABEL_EDITS), FAST, r, w)
                .await
        })
        .await;
        result.unwrap();
        assert!(out.contains("Submitted bulk edit task 77."), "{out}");
    }

    #[tokio::test]
    async fn edit_uses_explicit_actions_and_prompts() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        let client = mock_client(&server.uri());
        let cmd = EditCommand {
            selection: selection(&["P-1"]),
            edits: Some("-".to_string()),
            set_fields: vec![],
            add_fields: vec![],
            remove_fields: vec![],
            actions: vec!["customfield_1".to_string()],
            write: BulkWriteArgs::default(),
        };
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(
            &client,
            Some(r#"{"urlFields": [{"url": "https://example.com"}]}"#),
            FAST,
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.contains("Edit customfield_1 on 1 issue (P-1)? [y/N]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_holding_a_mark_jira_refuses() {
        // Nothing listens there: a request would fail with another error.
        let client = mock_client("http://127.0.0.1:1");
        let cmd = EditCommand {
            selection: selection(&["P-1"]),
            edits: Some("-".to_string()),
            set_fields: vec![],
            add_fields: vec![],
            remove_fields: vec![],
            actions: vec![],
            write: forced(),
        };
        let edits = r#"{"richTextFields": [{"fieldId": "environment", "richText": {"adfValue":
            {"version": 1, "type": "doc", "content":
                [{"type": "rule", "marks": [{"type": "breakout", "attrs": {"mode": "wide"}}]}]}}}]}"#;
        let (result, _) =
            run_out(async |r, w| cmd.run_with_io(&client, Some(edits), FAST, r, w).await).await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.starts_with("The edits cannot be sent: Jira refuses"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_holding_an_attachment_image() {
        // Nothing listens there: a request would fail with another error.
        let client = mock_client("http://127.0.0.1:1");
        let cmd = EditCommand {
            selection: selection(&["P-1"]),
            edits: Some("-".to_string()),
            set_fields: vec![],
            add_fields: vec![],
            remove_fields: vec![],
            actions: vec![],
            write: forced(),
        };
        let edits = r#"{"richTextFields": [{"fieldId": "environment", "richText": {"adfValue":
            {"version": 1, "type": "doc", "content": [{"type": "mediaSingle", "content":
                [{"type": "media", "attrs": {"type": "external", "url": "attachment:a.png"}}]}]}}}]}"#;
        let (result, _) =
            run_out(async |r, w| cmd.run_with_io(&client, Some(edits), FAST, r, w).await).await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.starts_with("The edits cannot be sent: Refused to send `attachment:a.png`"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_holding_an_invalid_document() {
        // Issue rust-works/jiraiya#914. Nothing listens there: a request
        // would fail with another error.
        let client = mock_client("http://127.0.0.1:1");
        let cmd = EditCommand {
            selection: selection(&["P-1"]),
            edits: Some("-".to_string()),
            set_fields: vec![],
            add_fields: vec![],
            remove_fields: vec![],
            actions: vec![],
            write: forced(),
        };
        let edits = serde_json::json!({"richTextFields": [{"fieldId": "environment",
            "richText": {"adfValue": crate::test_support::expand_in_panel_body("a")}}]})
        .to_string();
        let (result, _) =
            run_out(async |r, w| cmd.run_with_io(&client, Some(&edits), FAST, r, w).await).await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.starts_with(
                "The edits cannot be sent: The field `environment` cannot be sent: invalid ADF \
                 nesting"
            ),
            "{message}"
        );
    }

    #[tokio::test]
    async fn edit_gives_a_document_in_the_edits_local_ids() {
        // Issue rust-works/jiraiya#939.
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let edits = serde_json::json!({"richTextFields": [{"fieldId": "environment",
            "richText": {"adfValue": crate::test_support::task_and_decision_body(false)}}]})
        .to_string();
        let filled = crate::test_support::task_and_decision_body(true);
        for dry_run in [true, false] {
            let cmd = EditCommand {
                selection: selection(&["P-1"]),
                edits: Some("-".to_string()),
                set_fields: vec![],
                add_fields: vec![],
                remove_fields: vec![],
                actions: vec![],
                write: BulkWriteArgs {
                    dry_run,
                    ..forced()
                },
            };
            let (result, out) =
                run_out(async |r, w| cmd.run_with_io(&client, Some(&edits), FAST, r, w).await)
                    .await;
            result.unwrap();
            if dry_run {
                assert_eq!(out.matches("\"localId\": \"\"").count(), 4, "{out}");
            }
        }
        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/rest/api/3/bulk/issues/fields")
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["editedFieldsInput"]["richTextFields"][0]["richText"]["adfValue"],
            filled
        );
    }

    fn set_field_cmd(set: &[&str], add: &[&str], write: BulkWriteArgs) -> EditCommand {
        let strings = |list: &[&str]| list.iter().map(|s| (*s).to_string()).collect();
        EditCommand {
            selection: selection(&["P-1", "P-2"]),
            edits: None,
            set_fields: strings(set),
            add_fields: strings(add),
            remove_fields: vec![],
            actions: vec![],
            write,
        }
    }

    async fn mount_editable_fields(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(query_param("issueIdsOrKeys", "P-1,P-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "labels", "name": "Labels", "type": "labels",
                     "multiSelectFieldOptions": ["ADD", "REMOVE", "REPLACE", "REMOVE_ALL"]},
                    {"id": "priority", "name": "Priority", "type": "priority",
                     "fieldOptions": [{"id": "1", "priority": "Highest"},
                                      {"id": "2", "priority": "High"}]},
                    {"id": "duedate", "name": "Due date", "type": "duedate"},
                ],
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn edit_by_field_name_resolves_the_fields_and_sends_their_buckets() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_editable_fields(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {
                    "priority": {"priorityId": "2"},
                    "datePickerFields": [
                        {"fieldId": "duedate", "date": {"formattedDate": "2026-12-31"}}],
                    "labelsFields": [{"fieldId": "labels",
                        "bulkEditMultiSelectFieldOption": "ADD",
                        "labels": [{"name": "a"}, {"name": "b"}]}],
                },
                "selectedActions": ["priority", "duedate", "labels"],
                "selectedIssueIdsOrKeys": ["P-1", "P-2"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = set_field_cmd(
            &["priority=high", "Due date=2026-12-31"],
            &["Labels=a,b"],
            BulkWriteArgs {
                no_notify: true,
                ..forced()
            },
        );
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.contains("Submitted bulk edit task 77."), "{out}");
    }

    #[tokio::test]
    async fn edit_by_field_name_names_components_and_versions_from_the_project() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "components", "name": "Components", "type": "components"},
                    {"id": "customfield_5", "name": "Target",
                     "type": "com.atlassian.jira.plugin.system.customfieldtypes:version"},
                ],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .and(query_param("fields", "project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/components"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10002", "name": "API"}, {"id": "10003", "name": "UI"},
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/versions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "10004", "name": "v1"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {
                    "multiselectComponents": {"fieldId": "components",
                        "bulkEditMultiSelectFieldOption": "REPLACE",
                        "components": [{"componentId": 10003}, {"componentId": 10002}]},
                    "singleVersionPickerFields": [
                        {"fieldId": "customfield_5", "version": {"versionId": "10004"}}],
                },
                "selectedActions": ["components", "customfield_5"],
                "selectedIssueIdsOrKeys": ["P-1", "P-2"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = set_field_cmd(&["Components=ui, 10002", "Target=v1"], &[], forced());
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.contains("Submitted bulk edit task 77."), "{out}");
    }

    #[tokio::test]
    async fn edit_by_field_name_refuses_a_bad_value_before_the_prompt() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_editable_fields(&server).await;
        let client = mock_client(&server.uri());
        let cmd = set_field_cmd(&["Priority=Urgent"], &[], BulkWriteArgs::default());
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("\"Urgent\" is not one of its options: \"Highest\" (id: 1)"),
            "{err}"
        );
        assert!(out.is_empty(), "{out}");
    }

    /// Mounts the bulk-editable fields of `P-1` and `P-2`: the assignee and a
    /// multi-user picker.
    async fn mount_user_fields(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "assignee", "name": "Assignee", "type": "assignee"},
                    {"id": "customfield_11", "name": "Reviewers", "type":
                     "com.atlassian.jira.plugin.system.customfieldtypes:multiuserpicker"},
                ],
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn edit_sends_users_by_account_id() {
        const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";
        const BOB: &str = "0123456789abcdef01234567";
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_user_fields(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {
                    "singleSelectClearableUserPickerFields": [
                        {"fieldId": "assignee", "user": {"accountId": ALICE}}],
                    "multipleSelectClearableUserPickerFields": [{"fieldId": "customfield_11",
                        "users": [{"accountId": ALICE}, {"accountId": BOB}]}],
                },
                "selectedActions": ["assignee", "customfield_11"],
                "selectedIssueIdsOrKeys": ["P-1", "P-2"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "78"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let assignee = format!("Assignee={ALICE}");
        let reviewers = format!("Reviewers={ALICE}, {BOB}");
        let cmd = set_field_cmd(&[assignee.as_str(), reviewers.as_str()], &[], forced());
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.contains("Submitted bulk edit task 78."), "{out}");
    }

    #[tokio::test]
    async fn edit_refuses_a_user_that_is_not_an_account_id_before_the_prompt() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_user_fields(&server).await;
        let client = mock_client(&server.uri());
        for value in [
            "Assignee=Alice Smith",
            "Reviewers=0123456789abcdef01234567, carol2",
        ] {
            let cmd = set_field_cmd(&[value], &[], BulkWriteArgs::default());
            let (result, out) =
                run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("is not an account ID: "), "{value}: {err}");
            assert!(out.is_empty(), "{out}");
        }
        // Nothing but reads, one of them of the issues named.
        let sent = server.received_requests().await.unwrap();
        assert!(
            sent.iter().all(
                |r| r.method.as_str() == "GET" || r.url.path() == "/rest/api/3/issue/bulkfetch"
            ),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn edit_needs_edits_or_a_field() {
        let client = mock_client("http://127.0.0.1:1");
        let cmd = set_field_cmd(&[], &[], forced());
        let (result, _) =
            run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("pass --set-field, --add-field or --remove-field"));
        let cmd = set_field_cmd(&["no equals sign"], &[], forced());
        let (result, _) =
            run_out(async |r, w| cmd.run_with_io(&client, None, FAST, r, w).await).await;
        assert!(result.unwrap_err().to_string().contains("NAME=VALUE"));
    }

    #[test]
    fn edit_flags_conflict_with_edits_and_one_is_required() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            edit: EditCommand,
        }
        let parse = |args: &[&str]| Cli::try_parse_from([&["x", "P-1"], args].concat());
        assert!(parse(&["--set-field", "Labels=a"]).is_ok());
        assert!(parse(&["--add-field", "Labels=a", "--remove-field", "Labels=b"]).is_ok());
        assert!(parse(&["--edits", "f.yaml", "--action", "labels"]).is_ok());
        assert!(parse(&[]).is_err());
        assert!(parse(&["--edits", "f.yaml", "--set-field", "Labels=a"]).is_err());
        assert!(parse(&["--set-field", "Labels=a", "--action", "labels"]).is_err());
    }

    #[test]
    fn parse_edits_rejects_bad_input() {
        assert!(parse_edits("[1, 2]")
            .unwrap_err()
            .to_string()
            .contains("must be an object"));
        assert!(parse_edits("{: x")
            .unwrap_err()
            .to_string()
            .contains("Failed to parse"));
        assert!(parse_edits("{\"a\": 1}").unwrap().is_object());
    }

    #[tokio::test]
    async fn fields_lists_ids_options_and_why_unavailable() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(query_param("issueIdsOrKeys", "P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "labels", "name": "Labels", "type": "labels",
                     "multiSelectFieldOptions": ["ADD", "REMOVE"]},
                    {"id": "components", "name": "Components", "type": "components",
                     "multiSelectFieldOptions": ["ADD"],
                     "unavailableMessage": "{0}NOTE{1}: none"},
                    {"id": "customfield_9", "name": "Dev", "type": "x",
                     "unavailableMessage": "{0}NOTE{1}: no"},
                ],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = FieldsCommand {
            selection: selection(&["P-1"]),
            search: None,
            output: OutputFormat::Table,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("ID             NAME        OPTIONS\n"),
            "{text}"
        );
        assert!(
            text.contains("labels         Labels      ADD,REMOVE\n"),
            "{text}"
        );
        assert!(
            text.contains("components     Components  ADD (unavailable: NOTE: none)"),
            "{text}"
        );
        assert!(
            text.contains("customfield_9  Dev         (unavailable: NOTE: no)"),
            "{text}"
        );

        let cmd = FieldsCommand {
            selection: selection(&["P-1"]),
            search: None,
            output: OutputFormat::Json,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("\"type\": \"labels\""));
    }

    #[test]
    fn fields_text_handles_empty() {
        assert_eq!(
            fields_listing(&[]).table_view(),
            "No fields can be bulk edited.\n"
        );
    }

    #[test]
    fn fields_listing_orders_its_columns() {
        let fields = [BulkEditableField {
            id: "components".to_string(),
            name: "Components".to_string(),
            field_type: "components".to_string(),
            required: false,
            multi_select_options: vec!["ADD".to_string(), "REMOVE".to_string()],
            unavailable: Some("NOTE: none".to_string()),
            options: vec![],
        }];
        assert_eq!(
            fields_listing(&fields).csv_view(),
            "\"ID\",NAME,OPTIONS\r\ncomponents,Components,\"ADD,REMOVE (unavailable: NOTE: none)\"\r\n"
        );
    }

    // ── status ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn status_prints_text_and_yaml() {
        let server = MockServer::start().await;
        mount_task(&server, "move", "RUNNING").await;
        let client = mock_client(&server.uri());
        let cmd = StatusCommand {
            task_id: "77".to_string(),
            output: OutputFormat::Table,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("Bulk task 77: RUNNING, 100%"), "{text}");

        let cmd = StatusCommand {
            task_id: "77".to_string(),
            output: OutputFormat::Yaml,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        let yaml = String::from_utf8(out).unwrap();
        assert!(yaml.contains("status: RUNNING"), "{yaml}");
        assert!(yaml.contains("failed_issues:"), "{yaml}");
    }

    #[tokio::test]
    async fn status_writes_one_jsonl_line() {
        let server = MockServer::start().await;
        mount_task(&server, "move", "RUNNING").await;
        let client = mock_client(&server.uri());
        let cmd = StatusCommand {
            task_id: "77".to_string(),
            output: OutputFormat::Jsonl,
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["task_id"], "77");
        assert_eq!(json["status"], "RUNNING");
    }

    // ── create ─────────────────────────────────────────────────────────────

    const BATCH: &str = "issues:\n  - project: PROJ\n    summary: Story A\n    alias: a\n  \
        - project: PROJ\n    summary: Story B\n    issue_type: Bug\nlinks:\n  - link_type: \
        Blocks\n    inward: a\n    outward: PROJ-9\n";

    fn create_cmd(force: bool, dry_run: bool) -> CreateCommand {
        CreateCommand {
            file: None,
            force,
            dry_run,
        }
    }

    #[tokio::test]
    async fn create_dry_run_lists_the_batch_without_a_client() {
        let cmd = create_cmd(false, true);
        let (result, out) = run_out(async |r, w| cmd.run_with_io(None, BATCH, r, w).await).await;
        result.unwrap();
        assert_eq!(
            out,
            "Would create 2 issues and 1 link:\n  PROJ Task: Story A (alias a)\n  PROJ Bug: \
             Story B\n  a Blocks PROJ-9\n"
        );
    }

    #[tokio::test]
    async fn create_refuses_a_description_with_a_mark_jira_refuses() {
        // In a dry run, and before the first issue of a real run is created.
        let batch = "issues:\n  - project: PROJ\n    summary: Story A\n  - project: PROJ\n    \
            summary: Story B\n    description: \"***\\n{breakout=wide}\"\n";
        for cmd in [create_cmd(false, true), create_cmd(true, false)] {
            let (result, out) =
                run_out(async |r, w| cmd.run_with_io(None, batch, r, w).await).await;
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.starts_with("Issue 2 of the batch (\"Story B\") cannot be created"),
                "{message}"
            );
            assert!(message.contains("`breakout` on a `rule`"), "{message}");
            assert_eq!(out, "");
        }
    }

    #[tokio::test]
    async fn create_prompts_and_cancels() {
        let cmd = create_cmd(false, false);
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(None, BATCH, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.starts_with("Create 2 issues and 1 link? [y/N] "),
            "{out}"
        );
    }

    #[tokio::test]
    async fn create_runs_the_batch_and_reports_failures() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_json(serde_json::json!({"fields": {
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Task"},
                "summary": "Story A",
            }})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "101", "key": "PROJ-101", "self": "https://example.atlassian.net/x",
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad type"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .and(body_json(serde_json::json!({
                "type": {"name": "Blocks"},
                "inwardIssue": {"key": "PROJ-101"},
                "outwardIssue": {"key": "PROJ-9"},
            })))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = create_cmd(true, false);
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(Some(&client), BATCH, r, w).await).await;
        assert!(out.contains("key: PROJ-101"), "{out}");
        assert!(out.contains("issues_failed: 1"), "{out}");
        assert!(out.contains("links_created: 1"), "{out}");
        let err = result.unwrap_err().to_string();
        assert_eq!(
            err,
            "1 of 2 issues and 0 of 1 link failed; the report lists them"
        );
    }

    #[tokio::test]
    async fn create_says_when_a_failed_issue_may_have_been_created() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with_err(|_: &wiremock::Request| {
                std::io::Error::from(std::io::ErrorKind::ConnectionReset)
            })
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = create_cmd(true, false);
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(Some(&client), BATCH, r, w).await).await;
        assert!(out.contains("may_exist: true"), "{out}");
        let err = result.unwrap_err().to_string();
        assert!(
            err.ends_with(
                "the report lists them. 2 issues reported as failed may have been created \
                 (`may_exist` in the report): check before creating again"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn create_counts_the_links_when_there_is_not_exactly_one() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(404).set_body_string("no such issue"))
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = create_cmd(true, false);
        let input = r#"{"links": [
            {"link_type": "Blocks", "inward": "P-1", "outward": "P-2"},
            {"link_type": "Blocks", "inward": "P-2", "outward": "P-3"}]}"#;
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(Some(&client), input, r, w).await).await;
        assert!(out.contains("links_failed: 2"), "{out}");
        assert_eq!(
            result.unwrap_err().to_string(),
            "0 of 0 issues and 2 of 2 links failed; the report lists them"
        );
    }

    #[tokio::test]
    async fn create_propagates_a_failure_to_write_the_report() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = create_cmd(true, false);
        let input = r#"{"links": [{"link_type": "Blocks", "inward": "P-1", "outward": "P-2"}]}"#;
        let mut reader = Cursor::new(Vec::new());
        let err = cmd
            .run_with_io(Some(&client), input, &mut reader, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"), "{err}");
    }

    #[tokio::test]
    async fn create_succeeds_quietly_on_a_clean_batch() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = create_cmd(true, false);
        let input = r#"{"links": [
            {"link_type": "Blocks", "inward": "P-1", "outward": "P-2"},
            {"link_type": "Blocks", "inward": "P-2", "outward": "P-3"}]}"#;
        let (result, out) =
            run_out(async |r, w| cmd.run_with_io(Some(&client), input, r, w).await).await;
        result.unwrap();
        assert!(out.contains("links_created: 2"), "{out}");
    }

    #[tokio::test]
    async fn create_rejects_bad_and_empty_files() {
        let cmd = create_cmd(true, false);
        let (result, _) = run_out(async |r, w| cmd.run_with_io(None, "{}", r, w).await).await;
        assert!(result.unwrap_err().to_string().contains("no issues"));
        let (result, _) =
            run_out(async |r, w| cmd.run_with_io(None, "issues: 3", r, w).await).await;
        assert!(result.unwrap_err().to_string().contains("Failed to read"));
        let (result, _) = run_out(async |r, w| {
            cmd.run_with_io(
                None,
                "links:\n  - {link_type: B, inward: a, outward: b}",
                r,
                w,
            )
            .await
        })
        .await;
        assert!(result.unwrap_err().to_string().contains("No client"));
    }

    // ── delete ─────────────────────────────────────────────────────────────

    fn delete_cmd(write: BulkWriteArgs) -> DeleteCommand {
        DeleteCommand {
            selection: selection(&["P-1", "Q-1"]),
            write,
        }
    }

    /// A delete request that must never be sent.
    async fn refuse_writes(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }

    /// Answers the selection's JQL search with three issues.
    async fn mount_jql(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"jql": "project = P"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"key": "P-1", "fields": {"summary": "a"}},
                    {"key": "P-2", "fields": {"summary": "b"}},
                    {"key": "P-3", "fields": {"summary": "c"}},
                ],
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    /// A search and a read of the selected issues that must never be sent.
    async fn refuse_lookups(server: &MockServer) {
        for route in ["/rest/api/3/search/jql", "/rest/api/3/issue/bulkfetch"] {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(server)
                .await;
        }
    }

    async fn run_with_input(
        cmd: &DeleteCommand,
        client: &AtlassianClient,
        input: &[u8],
    ) -> (Result<()>, String) {
        let mut input = Cursor::new(input.to_vec());
        let mut output = Vec::new();
        let result = cmd.run_with_io(client, FAST, &mut input, &mut output).await;
        (result, String::from_utf8(output).unwrap())
    }

    #[tokio::test]
    async fn delete_sends_the_keys_and_the_notification_flag() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1", "Q-1"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        refuse_lookups(&server).await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs {
            no_notify: true,
            ..forced()
        });
        let (result, out) = run_with_input(&cmd, &client, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Submitted bulk delete task 77. Check it with `jiraiya jira bulk status 77`.\n"
        );
    }

    #[tokio::test]
    async fn delete_prompt_counts_and_names_the_issues_and_their_subtasks_and_cancels() {
        let server = MockServer::start().await;
        mount_delete_selection(&server, &["P-1", "Q-1"], &["P-2", "P-3", "Q-2"]).await;
        refuse_writes(&server).await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs::default());
        let (result, out) = run_with_input(&cmd, &client, b"n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Permanently delete 2 issues (P-1, Q-1) and their 3 sub-tasks (P-2, P-3, Q-2)? \
             [y/N] Cancelled.\n"
        );
    }

    #[tokio::test]
    async fn delete_stops_before_the_prompt_when_the_subtask_read_fails() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        refuse_writes(&server).await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs::default());
        let (result, out) = run_with_input(&cmd, &client, b"y\n").await;
        assert!(
            format!("{:#}", result.unwrap_err()).contains("sub-tasks"),
            "{out}"
        );
        assert!(out.is_empty(), "{out}");
    }

    #[tokio::test]
    async fn delete_without_an_answer_fails_and_sends_nothing() {
        let server = MockServer::start().await;
        mount_delete_selection(&server, &["P-1", "Q-1"], &[]).await;
        refuse_writes(&server).await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs::default());
        let (result, _) = run_with_input(&cmd, &client, b"").await;
        assert!(
            result.unwrap_err().to_string().contains("Not confirmed"),
            "an unanswered prompt must not delete"
        );
    }

    /// rust-works/jiraiya#490: a key Jira does not know is refused, named,
    /// before the prompt and in a dry run, and nothing is sent.
    #[tokio::test]
    async fn delete_refuses_keys_that_name_no_issue() {
        for dry_run in [false, true] {
            let server = MockServer::start().await;
            mount_delete_read(
                &server,
                &["P-1", "Q-1"],
                vec![issue_with_subtasks("10001", "P-1", &[])],
            )
            .await;
            refuse_writes(&server).await;
            let client = mock_client(&server.uri());
            let cmd = delete_cmd(BulkWriteArgs {
                dry_run,
                ..BulkWriteArgs::default()
            });
            let (result, out) = run_with_input(&cmd, &client, b"y\n").await;
            assert_eq!(
                result.unwrap_err().to_string(),
                "Q-1 does not exist, or you cannot see it, so nothing was deleted"
            );
            assert!(out.is_empty(), "{out}");
        }
    }

    /// `--force` alone skips the read of the issues' sub-tasks.
    #[tokio::test]
    async fn a_forced_delete_does_not_look_the_subtasks_up() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        refuse_lookups(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs {
            force: true,
            ..BulkWriteArgs::default()
        });
        let (result, _) = run_with_input(&cmd, &client, b"").await;
        result.unwrap();
    }

    /// An issue named by its key and its ID is one issue to the preview and to
    /// the request, which Jira refuses when it names the issue twice, forced
    /// or not (rust-works/jiraiya#711).
    #[tokio::test]
    async fn delete_takes_an_issue_named_twice_once() {
        let server = MockServer::start().await;
        mount_one_issue_named(&server, &["P-1", "10000"]).await;
        mount_delete_read(
            &server,
            &["P-1"],
            vec![issue_with_subtasks("10000", "P-1", &[])],
        )
        .await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            selection: selection(&["P-1", "10000"]),
            write: BulkWriteArgs {
                dry_run: true,
                ..BulkWriteArgs::default()
            },
        };
        let (result, out) = run_with_input(&cmd, &client, b"").await;
        result.unwrap();
        assert!(
            out.starts_with("Would permanently delete 1 issue (P-1), which has no sub-tasks."),
            "{out}"
        );
        assert!(!out.contains("10000"), "{out}");

        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let cmd = DeleteCommand {
            selection: selection(&["P-1", "10000"]),
            write: forced(),
        };
        let (result, _) = run_with_input(&cmd, &client, b"").await;
        result.unwrap();
    }

    /// Answers the selection's read of `names`, which all name issue `P-1`.
    async fn mount_one_issue_named(server: &MockServer, names: &[&str]) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": names,
                "fields": ["summary"],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "10000", "key": "P-1", "fields": {}}],
            })))
            // Ahead of the echo of other selections.
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn delete_proceeds_on_yes_and_sends_the_notification_by_default() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1", "Q-1"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_delete_selections(&server, &["P-1", "Q-1"], &[], 2).await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs::default());
        let (result, out) = run_with_input(&cmd, &client, b"y\n").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Permanently delete 2 issues (P-1, Q-1), which have no sub-tasks? [y/N] \
                 Submitted bulk delete"
            ),
            "{out}"
        );
    }

    /// Answers the bulk delete's read of P-1 and Q-1 with `before` once, for
    /// the question, and with `after` once, for the read after the answer.
    async fn mount_changed_selection(
        server: &MockServer,
        before: Vec<serde_json::Value>,
        after: Vec<serde_json::Value>,
    ) {
        crate::test_support::mount_named_keys(server).await;
        for issues in [before, after] {
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": issues})),
                )
                .up_to_n_times(1)
                .expect(1)
                .mount(server)
                .await;
        }
    }

    /// Issue `key`, with ID `id`, titled `summary`, with the sub-tasks given
    /// as `(ID, key, summary)`.
    fn titled(
        id: &str,
        key: &str,
        summary: &str,
        subtasks: &[(&str, &str, &str)],
    ) -> serde_json::Value {
        let subtasks: Vec<serde_json::Value> = subtasks
            .iter()
            .map(|(id, key, summary)| {
                serde_json::json!({"id": id, "key": key, "fields": {"summary": summary}})
            })
            .collect();
        serde_json::json!({
            "id": id, "key": key, "fields": {"summary": summary, "subtasks": subtasks}
        })
    }

    /// rust-works/jiraiya#727: the keys are not submitted once a sub-task has
    /// been added, or one of the issues has changed, while the question waited.
    #[tokio::test]
    async fn delete_is_not_submitted_when_the_issues_changed_while_asked() {
        let asked = || {
            vec![
                titled("1", "P-1", "One", &[("3", "P-2", "Sub")]),
                titled("2", "Q-1", "Two", &[]),
            ]
        };
        let one = |p1: serde_json::Value| vec![p1, titled("2", "Q-1", "Two", &[])];
        for (after, change) in [
            (
                one(titled(
                    "1",
                    "P-1",
                    "One",
                    &[("3", "P-2", "Sub"), ("4", "P-9", "Late")],
                )),
                "a sub-task was added: P-9 (Late)",
            ),
            (
                one(titled("1", "P-1", "Uno", &[("3", "P-2", "Sub")])),
                "the summary of P-1 changed (now \"Uno\")",
            ),
            (
                one(titled("1", "P-1", "One", &[("3", "P-2", "Edited")])),
                "the summary of P-2 changed (now \"Edited\")",
            ),
            (
                one(titled("1", "R-7", "One", &[("3", "R-8", "Sub")])),
                "P-1 moved, and is now R-7; P-2 moved, and is now R-8",
            ),
        ] {
            let server = MockServer::start().await;
            mount_changed_selection(&server, asked(), after).await;
            refuse_writes(&server).await;
            let client = mock_client(&server.uri());
            let cmd = delete_cmd(BulkWriteArgs::default());

            let (result, out) = run_with_input(&cmd, &client, b"y\n").await;

            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Nothing was deleted: while you were asked, {change}. Deleted issues cannot \
                     be restored: look at the issues, then run the command again"
                )
            );
            assert!(out.ends_with("[y/N] "), "{out}");
        }
    }

    /// A sub-task gone meanwhile leaves less to delete.
    #[tokio::test]
    async fn delete_is_submitted_when_a_subtask_is_gone_after_the_question() {
        let server = MockServer::start().await;
        mount_changed_selection(
            &server,
            vec![
                titled("1", "P-1", "One", &[("3", "P-2", "Sub")]),
                titled("2", "Q-1", "Two", &[]),
            ],
            vec![
                titled("1", "P-1", "One", &[]),
                titled("2", "Q-1", "Two", &[]),
            ],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs::default());

        let (result, out) = run_with_input(&cmd, &client, b"y\n").await;

        result.unwrap();
        assert!(out.contains("Submitted bulk delete task 77."), "{out}");
    }

    /// Nothing is submitted when the read after the answer fails, or a
    /// selected issue is gone by then.
    #[tokio::test]
    async fn delete_is_not_submitted_when_the_issues_cannot_be_read_again() {
        for (after, expected) in [
            (ResponseTemplate::new(400), "400"),
            (
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [titled("1", "P-1", "One", &[])]
                })),
                "Q-1 does not exist",
            ),
        ] {
            let server = MockServer::start().await;
            crate::test_support::mount_named_keys(&server).await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [titled("1", "P-1", "One", &[]), titled("2", "Q-1", "Two", &[])]
                })))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(after)
                .mount(&server)
                .await;
            refuse_writes(&server).await;
            let client = mock_client(&server.uri());
            let cmd = delete_cmd(BulkWriteArgs::default());

            let (result, _) = run_with_input(&cmd, &client, b"y\n").await;

            let err = format!("{:#}", result.unwrap_err());
            assert!(err.starts_with(UNREAD_AFTER_ANSWER), "{err}");
            assert!(err.contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn delete_dry_run_shows_how_many_issues_the_query_matched() {
        let server = MockServer::start().await;
        mount_jql(&server).await;
        // P-3 is a sub-task of P-1 and selected itself, so it is not counted again.
        mount_delete_selection(&server, &["P-1", "P-2", "P-3"], &["P-3", "P-4"]).await;
        refuse_writes(&server).await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            selection: IssueSelectionArgs {
                keys: vec![],
                jql: Some("project = P".to_string()),
            },
            write: BulkWriteArgs {
                dry_run: true,
                ..forced()
            },
        };
        let (result, out) = run_with_input(&cmd, &client, b"").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Would permanently delete the 3 issues the JQL query matches (P-1, P-2, P-3) and \
                 their 1 sub-task (P-4).\n\n\
                 POST /rest/api/3/bulk/issues/delete\n"
            ),
            "{out}"
        );
        assert!(out.contains("\"sendBulkNotification\": true"), "{out}");
    }

    #[tokio::test]
    async fn delete_refuses_an_empty_or_missing_selection() {
        let server = MockServer::start().await;
        refuse_writes(&server).await;
        let client = mock_client(&server.uri());
        for selection in [
            selection(&[]),
            selection(&[" ", ""]),
            IssueSelectionArgs {
                keys: vec![],
                jql: Some("  ".to_string()),
            },
        ] {
            let cmd = DeleteCommand {
                selection,
                write: forced(),
            };
            let (result, out) = run_with_input(&cmd, &client, b"").await;
            assert!(
                result.unwrap_err().to_string().contains("Name the issues"),
                "{out}"
            );
            assert!(out.is_empty(), "{out}");
        }
    }

    #[tokio::test]
    async fn delete_refuses_a_query_that_matches_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [],
            })))
            .mount(&server)
            .await;
        refuse_writes(&server).await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            selection: IssueSelectionArgs {
                keys: vec![],
                jql: Some("project = NONE".to_string()),
            },
            write: forced(),
        };
        let (result, _) = run_with_input(&cmd, &client, b"").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("matched no issues"));
    }

    #[tokio::test]
    async fn delete_wait_reports_the_task_and_its_failures() {
        let server = MockServer::start().await;
        mount_task(&server, "delete", "COMPLETE").await;
        let client = mock_client(&server.uri());
        let cmd = delete_cmd(BulkWriteArgs {
            wait: true,
            ..forced()
        });
        let (result, out) = run_with_input(&cmd, &client, b"").await;
        assert!(out.contains("Submitted bulk delete task 77.\n"), "{out}");
        assert!(out.contains("Issue 2 failed: Not allowed"), "{out}");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("failed on 1 issue"));
    }

    #[test]
    fn delete_needs_a_selection_and_takes_the_write_flags() {
        use clap::Parser as _;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            bulk: BulkSubcommands,
        }
        assert!(Cli::try_parse_from(["t", "delete"]).is_err());
        assert!(Cli::try_parse_from(["t", "delete", "P-1", "--jql", "x"]).is_err());
        let cli = Cli::try_parse_from([
            "t",
            "delete",
            "--jql",
            "project = P",
            "--force",
            "--no-notify",
            "--wait",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            cli.bulk,
            BulkSubcommands::Delete(DeleteCommand {
                selection: IssueSelectionArgs { ref jql, .. },
                write: BulkWriteArgs {
                    force: true,
                    no_notify: true,
                    wait: true,
                    dry_run: true,
                },
            }) if jql.as_deref() == Some("project = P")
        ));
        assert!(Cli::try_parse_from(["t", "watch", "P-1", "--force"]).is_err());
        assert!(Cli::try_parse_from(["t", "unwatch", "P-1", "--no-notify"]).is_err());
    }

    // ── watch and unwatch ──────────────────────────────────────────────────

    async fn mount_clean_task(server: &MockServer, op: &str, keys: &[&str]) {
        Mock::given(method("POST"))
            .and(path(format!("/rest/api/3/bulk/issues/{op}")))
            .and(body_json(
                serde_json::json!({"selectedIssueIdsOrKeys": keys}),
            ))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "88"})),
            )
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/88"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "88",
                "status": "COMPLETE",
                "progressPercent": 100,
                "totalIssueCount": keys.len(),
                // As Jira sends it for watch and unwatch: no processed IDs.
                "processedAccessibleIssues": [],
                "invalidOrInaccessibleIssueCount": 0,
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn watch_sends_the_keys_without_asking() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_clean_task(&server, "watch", &["P-1", "Q-1"]).await;
        let client = mock_client(&server.uri());
        let cmd = WatchCommand {
            selection: selection(&["P-1", "Q-1"]),
            flags: WatchArgs::default(),
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, FAST, &mut out).await.unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Submitted bulk watch task 88. Check it with `jiraiya jira bulk status 88`.\n"
        );
    }

    #[tokio::test]
    async fn unwatch_waits_for_the_task() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_clean_task(&server, "unwatch", &["P-1", "Q-1"]).await;
        let client = mock_client(&server.uri());
        let cmd = UnwatchCommand {
            selection: selection(&["P-1", "Q-1"]),
            flags: WatchArgs {
                wait: true,
                dry_run: false,
            },
        };
        let mut out = Vec::new();
        cmd.run_with_io(&client, FAST, &mut out).await.unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Submitted bulk unwatch task 88.\n\
             Bulk task 88: COMPLETE, 100% (2 issues, none failed, none listed as processed).\n"
        );
    }

    #[tokio::test]
    async fn watch_and_unwatch_dry_runs_print_the_request() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let flags = || WatchArgs {
            wait: false,
            dry_run: true,
        };
        let mut out = Vec::new();
        WatchCommand {
            selection: selection(&["P-1"]),
            flags: flags(),
        }
        .run_with_io(&client, FAST, &mut out)
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Would watch 1 issue (P-1).\n\nPOST /rest/api/3/bulk/issues/watch\n{\n  \
             \"selectedIssueIdsOrKeys\": [\n    \"P-1\"\n  ]\n}\n"
        );
        let mut out = Vec::new();
        UnwatchCommand {
            selection: selection(&["P-1"]),
            flags: flags(),
        }
        .run_with_io(&client, FAST, &mut out)
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("Would unwatch 1 issue (P-1).\n\nPOST /rest/api/3/bulk/issues/unwatch"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn unwatch_refuses_a_missing_selection() {
        let client = mock_client("http://127.0.0.1:1");
        let cmd = UnwatchCommand {
            selection: selection(&[]),
            flags: WatchArgs::default(),
        };
        let mut out = Vec::new();
        let err = cmd.run_with_io(&client, FAST, &mut out).await.unwrap_err();
        assert!(err.to_string().contains("Name the issues"), "{err}");
    }

    // ── dispatch through `execute` ─────────────────────────────────────────

    #[tokio::test]
    async fn execute_status_and_forced_transition_through_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        mount_task(&server, "transition", "COMPLETE").await;
        mount_transitions(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        BulkCommand {
            command: BulkSubcommands::Status(StatusCommand {
                task_id: "77".to_string(),
                output: OutputFormat::Yaml,
            }),
        }
        .execute()
        .await
        .unwrap();
        BulkCommand {
            command: BulkSubcommands::Transition(transition_cmd(forced())),
        }
        .execute()
        .await
        .unwrap();
        BulkCommand {
            command: BulkSubcommands::Transitions(TransitionsCommand {
                selection: selection(&["P-1", "Q-1"]),
                output: OutputFormat::Yaml,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn execute_edit_fields_and_forced_create_through_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        mount_task(&server, "fields", "COMPLETE").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(query_param("issueIdsOrKeys", "P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [{"id": "labels", "name": "Labels", "type": "labels"}],
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let edits = dir.path().join("edits.yaml");
        std::fs::write(&edits, LABEL_EDITS).unwrap();
        let batch = dir.path().join("batch.json");
        std::fs::write(
            &batch,
            r#"{"links": [{"link_type": "Blocks", "inward": "P-1", "outward": "P-2"}]}"#,
        )
        .unwrap();
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        BulkCommand {
            command: BulkSubcommands::Edit(EditCommand {
                selection: selection(&["P-1"]),
                edits: Some(edits.to_string_lossy().into_owned()),
                set_fields: vec![],
                add_fields: vec![],
                remove_fields: vec![],
                actions: vec![],
                write: forced(),
            }),
        }
        .execute()
        .await
        .unwrap();
        BulkCommand {
            command: BulkSubcommands::Fields(FieldsCommand {
                selection: selection(&["P-1"]),
                search: None,
                output: OutputFormat::Yaml,
            }),
        }
        .execute()
        .await
        .unwrap();
        BulkCommand {
            command: BulkSubcommands::Create(CreateCommand {
                file: Some(batch.to_string_lossy().into_owned()),
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
        let edit_posts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| {
                r.method.as_str() == "POST" && r.url.path() == "/rest/api/3/bulk/issues/fields"
            })
            .count();
        assert_eq!(edit_posts, 1);
    }

    #[tokio::test]
    async fn execute_delete_watch_and_unwatch_through_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        for op in ["delete", "watch", "unwatch"] {
            Mock::given(method("POST"))
                .and(path(format!("/rest/api/3/bulk/issues/{op}")))
                .respond_with(
                    ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        BulkCommand {
            command: BulkSubcommands::Delete(delete_cmd(forced())),
        }
        .execute()
        .await
        .unwrap();
        BulkCommand {
            command: BulkSubcommands::Watch(WatchCommand {
                selection: selection(&["P-1"]),
                flags: WatchArgs::default(),
            }),
        }
        .execute()
        .await
        .unwrap();
        BulkCommand {
            command: BulkSubcommands::Unwatch(UnwatchCommand {
                selection: selection(&["P-1"]),
                flags: WatchArgs::default(),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn execute_edit_reports_an_unreadable_edits_file() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.yaml");
        let _env = AtlassianEnvGuard::new("http://127.0.0.1:1", "u@t.com", "tok");
        let result = BulkCommand {
            command: BulkSubcommands::Edit(EditCommand {
                edits: Some(missing.to_string_lossy().into_owned()),
                ..set_field_cmd(&[], &[], forced())
            }),
        }
        .execute()
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_dry_run_create_needs_no_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("batch.yaml");
        std::fs::write(&file, BATCH).unwrap();
        BulkCommand {
            command: BulkSubcommands::Create(CreateCommand {
                file: Some(file.to_string_lossy().into_owned()),
                force: false,
                dry_run: true,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn edit_warns_of_the_archived_version_the_issues_keep() {
        // rust-works/jiraiya#754: in the dry run and the real run, from the flags and
        // from `--edits`.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        mount_task(&server, "fields", "COMPLETE").await;
        let client = mock_client(&server.uri());
        let edits = serde_json::json!({"multipleVersionPickerFields": [
            {"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REMOVE_ALL",
             "versions": []}
        ]})
        .to_string();

        for dry_run in [true, false] {
            for text in [None, Some(edits.as_str())] {
                let write = BulkWriteArgs {
                    dry_run,
                    ..forced()
                };
                let mut cmd = set_field_cmd(&["Fix versions="], &[], write);
                cmd.selection = selection(&["P-1"]);
                if text.is_some() {
                    cmd.set_fields = Vec::new();
                    cmd.edits = Some("-".to_string());
                }

                let ((result, out), warned) =
                    crate::atlassian::warnings::collect(run_out(async |r, w| {
                        cmd.run_with_io(&client, text, FAST, r, w).await
                    }))
                    .await;

                result.unwrap();
                let sent = out.contains("Submitted bulk edit task 77.");
                assert_eq!(sent, !dry_run, "{out}");
                assert_eq!(warned.len(), 1, "{warned:?}");
                assert!(
                    warned[0].starts_with(
                        "Fix versions keeps the archived version \"0.9\" (ID 10) on 1 issue (P-1)"
                    ),
                    "{warned:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn edit_refuses_edits_that_add_an_archived_version() {
        // rust-works/jiraiya#760: Jira refuses the edit, which the dry run passed.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        let client = mock_client(&server.uri());
        let edits = serde_json::json!({"multipleVersionPickerFields": [
            {"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "ADD",
                "versions": [{"versionId": "10"}]}
        ]})
        .to_string();

        for dry_run in [true, false] {
            let write = BulkWriteArgs {
                dry_run,
                ..forced()
            };
            let mut cmd = set_field_cmd(&[], &[], write);
            cmd.selection = selection(&["P-1"]);
            cmd.edits = Some("-".to_string());

            let (result, out) =
                run_out(async |r, w| cmd.run_with_io(&client, Some(&edits), FAST, r, w).await)
                    .await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with("Cannot add to field \"Fix versions\" (fixVersions)"),
                "{err}"
            );
            assert!(out.is_empty(), "{out}");
        }

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/rest/api/3/bulk/issues/fields"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_that_give_a_version_the_project_lacks() {
        // rust-works/jiraiya#775: Jira refuses the edit, which the dry run passed.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        let client = mock_client(&server.uri());
        let edits = serde_json::json!({"multipleVersionPickerFields": [
            {"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REMOVE",
                "versions": [{"versionId": "11"}, {"versionId": "99"}]}
        ]})
        .to_string();

        for dry_run in [true, false] {
            let write = BulkWriteArgs {
                dry_run,
                ..forced()
            };
            let mut cmd = set_field_cmd(&[], &[], write);
            cmd.selection = selection(&["P-1"]);
            cmd.edits = Some("-".to_string());

            let (result, out) =
                run_out(async |r, w| cmd.run_with_io(&client, Some(&edits), FAST, r, w).await)
                    .await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("project P has no version with the ID \"99\""),
                "{err}"
            );
            assert!(out.is_empty(), "{out}");
        }

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/rest/api/3/bulk/issues/fields"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_of_a_picker_or_an_archived_removal() {
        // rust-works/jiraiya#783, rust-works/jiraiya#784, rust-works/jiraiya#788:
        // in the dry run and the real run.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        crate::test_support::mount_bulk_picker_and_unheld(&server).await;
        let client = mock_client(&server.uri());

        for (edits, refusal) in crate::test_support::refused_picker_and_removal_edits() {
            let edits = edits.to_string();
            for dry_run in [true, false] {
                let write = BulkWriteArgs {
                    dry_run,
                    ..forced()
                };
                let mut cmd = set_field_cmd(&[], &[], write);
                cmd.selection = selection(&["P-1"]);
                cmd.edits = Some("-".to_string());

                let (result, out) =
                    run_out(async |r, w| cmd.run_with_io(&client, Some(&edits), FAST, r, w).await)
                        .await;

                let err = result.unwrap_err().to_string();
                assert!(err.starts_with(refusal), "{err}");
                assert!(out.is_empty(), "{out}");
            }
        }

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/rest/api/3/bulk/issues/fields"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn edit_sends_the_removal_of_an_archived_version_an_issue_holds() {
        // rust-works/jiraiya#784: a company-managed project completes it and
        // keeps the version, which is warned of.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        mount_task(&server, "fields", "COMPLETE").await;
        let client = mock_client(&server.uri());
        let edits = serde_json::json!({"multipleVersionPickerFields": [
            {"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REMOVE_ALL",
                "versions": [{"versionId": "10"}]}
        ]})
        .to_string();
        let mut cmd = set_field_cmd(&[], &[], forced());
        cmd.selection = selection(&["P-1"]);
        cmd.edits = Some("-".to_string());

        let ((result, out), warned) = crate::atlassian::warnings::collect(run_out(async |r, w| {
            cmd.run_with_io(&client, Some(&edits), FAST, r, w).await
        }))
        .await;

        result.unwrap();
        assert!(out.contains("Submitted bulk edit task 77."), "{out}");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with("Fix versions keeps the archived version \"0.9\" (ID 10)"),
            "{warned:?}"
        );
    }
}
