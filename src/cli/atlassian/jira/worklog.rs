//! CLI commands for JIRA issue worklogs.

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::with_worklog_effects;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_timesheet::{
    parse_timesheet_date, JiraTimesheet, TimesheetEntry, TimesheetQuery,
    DEFAULT_TIMESHEET_MAX_ISSUES,
};
use crate::atlassian::jira_types::{
    JiraVisibilityChange, JiraWorklog, JiraWorklogList, WorklogEstimate, WorklogEstimateMode,
    WorklogWrite, WorklogWriteOptions,
};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::visibility::{
    self, check_visibility_applied, Caller, RestrictedItem, VisibilityArgs, VisibilityEditArgs,
};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_println, safe_writeln};

/// Manages worklogs (time tracking) on JIRA issues and cross-issue timesheets.
#[derive(Parser)]
pub struct WorklogCommand {
    /// The worklog subcommand to execute.
    #[command(subcommand)]
    pub command: WorklogSubcommands,
}

/// Worklog subcommands.
#[derive(Subcommand)]
pub enum WorklogSubcommands {
    /// Lists worklogs on a JIRA issue (mirrors the `jira_worklog_list` MCP tool).
    ///
    /// The table names each worklog's author; JSON and YAML output give the
    /// display name (`author`) and the account ID (`author_account_id`).
    List(ListCommand),
    /// Builds a timesheet of worklogs across issues for a user and date range (mirrors the `jira_worklog_timesheet` MCP tool).
    ///
    /// Date boundaries (`--from` and `--to`, inclusive) are evaluated in your
    /// Jira profile's time zone (falling back to UTC when the profile names
    /// none), never the local machine's time zone. When `--to` is omitted, it
    /// defaults to today in that zone.
    ///
    /// `--user` defaults to `me` (the authenticated caller). Pass a display
    /// name, email, account ID, or `all` for every user. Use `--project`
    /// and/or `--jql` (filter conditions only, without `ORDER BY`) to narrow
    /// candidate issues, and `--group-by` to summarize the table/CSV/plain
    /// view by `issue`, `date`, or `author`. JSON and YAML output always carry
    /// both the individual entries and all three subtotal breakdowns.
    ///
    /// Jira Cloud only.
    Timesheet(TimesheetCommand),
    /// Adds a worklog entry to a JIRA issue (mirrors the `jira_worklog_add` MCP tool).
    Add(AddCommand),
    /// Edits a worklog entry on a JIRA issue (mirrors the `jira_worklog_update` MCP tool).
    Edit(EditCommand),
    /// Deletes a worklog entry from a JIRA issue (mirrors the `jira_worklog_delete` MCP tool).
    Delete(DeleteCommand),
}

impl WorklogCommand {
    /// Executes the worklog command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WorklogSubcommands::List(cmd) => cmd.execute().await,
            WorklogSubcommands::Timesheet(cmd) => cmd.execute().await,
            WorklogSubcommands::Add(cmd) => cmd.execute().await,
            WorklogSubcommands::Edit(cmd) => cmd.execute().await,
            WorklogSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists worklogs on a JIRA issue.
#[derive(Parser)]
pub struct ListCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays worklogs.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_worklogs(
            &client,
            &self.key,
            self.limit,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Fetches worklogs and writes them to `out` in `output` format. A comment
/// that could not be rendered is warned about by the client, through the
/// command's warning sink (stderr).
async fn run_list_worklogs(
    client: &AtlassianClient,
    key: &str,
    limit: u32,
    output: &OutputFormat,
    out: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    let result = client.get_worklogs(key, limit).await?;
    write_listing(&result, output, out, || worklogs_listing(&result))
}

/// How `jira worklog timesheet` groups rows in table, CSV and plain output.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum CliTimesheetGroupBy {
    /// One row per worklog entry (default).
    #[default]
    None,
    /// Subtotalled by issue.
    Issue,
    /// Subtotalled by calendar date.
    Date,
    /// Subtotalled by author.
    Author,
}

/// Builds a timesheet of worklogs across issues for a user and date range.
#[derive(Parser)]
pub struct TimesheetCommand {
    /// Start date, inclusive (YYYY-MM-DD).
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_timesheet_date)]
    pub from: jiff::civil::Date,

    /// End date, inclusive (YYYY-MM-DD). Defaults to today in your Jira
    /// profile's time zone.
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_timesheet_date)]
    pub to: Option<jiff::civil::Date>,

    /// User to build the timesheet for: `me` (default), `all` (every user), an
    /// account ID, or a display name or email.
    #[arg(long)]
    pub user: Option<String>,

    /// Narrow candidate issues to this project key. Also takes the project's
    /// URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Additional JQL filter (conditions only, without `ORDER BY`).
    #[arg(long)]
    pub jql: Option<String>,

    /// How to group table, CSV and plain output (`json` and `yaml` always
    /// include both individual entries and every subtotal).
    #[arg(long, value_enum, default_value_t = CliTimesheetGroupBy::None)]
    pub group_by: CliTimesheetGroupBy,

    /// Maximum number of candidate issues to scan, 0 for unlimited (default:
    /// 500).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_TIMESHEET_MAX_ISSUES)]
    pub max_issues: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl TimesheetCommand {
    /// Fetches and displays the timesheet.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let query = TimesheetQuery {
            from: self.from,
            to: self.to,
            user: self.user,
            project: self.project,
            jql: self.jql,
            max_issues: self.max_issues,
        };
        run_timesheet(
            &client,
            &query,
            self.group_by,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Fetches a cross-issue timesheet and writes it to `out` in `output` format.
async fn run_timesheet(
    client: &AtlassianClient,
    query: &TimesheetQuery,
    group_by: CliTimesheetGroupBy,
    output: &OutputFormat,
    out: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    let sheet = client.get_timesheet(query).await?;
    write_listing(&sheet, output, out, || timesheet_listing(&sheet, group_by))
}

/// How logging or deleting work changes the issue's remaining estimate.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum CliAdjustEstimate {
    /// Adjust it by the time logged or removed (Jira's default).
    Auto,
    /// Leave it unchanged.
    Leave,
    /// Set it to `--new-estimate`.
    New,
    /// Reduce it by `--reduce-by` (add) or increase it by `--increase-by`
    /// (delete).
    Manual,
}

impl From<CliAdjustEstimate> for WorklogEstimateMode {
    fn from(value: CliAdjustEstimate) -> Self {
        match value {
            CliAdjustEstimate::Auto => Self::Auto,
            CliAdjustEstimate::Leave => Self::Leave,
            CliAdjustEstimate::New => Self::New,
            CliAdjustEstimate::Manual => Self::Manual,
        }
    }
}

/// How editing a worklog changes the issue's remaining estimate. Jira has no
/// manual amount for an edit.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum CliEditAdjustEstimate {
    /// Adjust it by the change in time spent (Jira's default).
    Auto,
    /// Leave it unchanged.
    Leave,
    /// Set it to `--new-estimate`.
    New,
}

impl From<CliEditAdjustEstimate> for WorklogEstimateMode {
    fn from(value: CliEditAdjustEstimate) -> Self {
        match value {
            CliEditAdjustEstimate::Auto => Self::Auto,
            CliEditAdjustEstimate::Leave => Self::Leave,
            CliEditAdjustEstimate::New => Self::New,
        }
    }
}

/// Adds a worklog entry to a JIRA issue.
#[derive(Parser)]
#[command(mut_arg("visibility_type", visibility::type_help("worklog")))]
pub struct AddCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Time spent in JIRA duration format (e.g., "2h 30m", "1d", "45m").
    #[arg(long)]
    pub time_spent: String,

    /// When the work was started: an ISO 8601 / RFC 3339 date-time
    /// (e.g., "2026-11-29T09:00:00+10:00", "2026-11-29T09:00Z") or Jira's own
    /// "2026-11-29T09:00:00.000+1000". A time without an offset
    /// ("2026-11-29T09:00") is in your Jira profile's time zone, and a bare
    /// date ("2026-11-29") is the start of that day there.
    #[arg(long)]
    pub started: Option<String>,

    /// Comment describing the work performed, in JFM markdown (as `comment add`
    /// takes; `worklog list` shows it in the same form).
    #[arg(long)]
    pub comment: Option<String>,

    /// How to change the issue's remaining estimate; Jira reduces it by the
    /// time logged (`auto`) when omitted.
    #[arg(long, value_enum)]
    pub adjust_estimate: Option<CliAdjustEstimate>,

    /// The remaining estimate to set, in JIRA duration format (e.g., "2d").
    /// Needs `--adjust-estimate new`.
    #[arg(long)]
    pub new_estimate: Option<String>,

    /// How much to reduce the remaining estimate by (e.g., "1h"). Needs
    /// `--adjust-estimate manual`.
    #[arg(long)]
    pub reduce_by: Option<String>,

    /// Does not email the issue's watchers about the new worklog.
    #[arg(long)]
    pub no_notify: bool,

    /// Who may see the worklog; unrestricted when omitted.
    #[command(flatten)]
    pub visibility: VisibilityArgs,
}

impl AddCommand {
    /// Posts the worklog entry.
    pub async fn execute(self) -> Result<()> {
        // Convert and validate before building the client, so a bad comment or
        // option combination sends nothing.
        let comment = comment_adf(self.comment.as_deref())?;
        let options = WorklogWriteOptions {
            estimate: WorklogEstimate::from_parts(
                WorklogWrite::Add,
                self.adjust_estimate.map(Into::into),
                self.new_estimate,
                self.reduce_by,
            )?,
            notify_users: !self.no_notify,
            visibility: self
                .visibility
                .into_visibility("worklog")?
                .map(JiraVisibilityChange::Restrict),
        };
        let (client, _instance_url) = create_client()?;
        run_add_worklog(
            &client,
            &self.key,
            &self.time_spent,
            self.started.as_deref(),
            comment.as_ref(),
            &options,
        )
        .await
    }
}

/// Converts a JFM worklog comment to validated ADF, as `comment add` does. An
/// empty comment converts to an empty document: no comment on an add, and on
/// an edit it clears the comment.
fn comment_adf(comment: Option<&str>) -> Result<Option<ValidatedAdfDocument>> {
    let adf = comment.map(body_to_validated_adf).transpose()?;
    if let Some(adf) = &adf {
        check_marks(adf)?;
    }
    Ok(adf)
}

/// Posts a worklog entry to an issue.
async fn run_add_worklog(
    client: &AtlassianClient,
    key: &str,
    time_spent: &str,
    started: Option<&str>,
    comment: Option<&ValidatedAdfDocument>,
    options: &WorklogWriteOptions,
) -> Result<()> {
    let created = client
        .add_worklog(key, time_spent, started, comment, options)
        .await?;
    check_worklog_added(key, &created, options.visibility.as_ref(), Caller::Cli)?;
    let message = worklog_added_message(key, time_spent, &created);
    safe_println!("{}", terminal::line(&message));
    Ok(())
}

/// What `worklog add` reports: the new worklog's ID, which `worklog edit`
/// takes, and the restriction Jira says it applied.
fn worklog_added_message(key: &str, time_spent: &str, created: &JiraWorklog) -> String {
    let id = &created.id;
    match &created.visibility {
        Some(applied) => {
            format!("Worklog {id} added to {key} ({time_spent}, restricted to {applied}).")
        }
        None => format!("Worklog {id} added to {key} ({time_spent})."),
    }
}

/// Checks that a new worklog, as Jira returned it, has the restriction that
/// was asked for: one asked for but missing from Jira's answer leaves the
/// worklog visible to everyone who can see the issue, and one other than asked
/// for may show it to the wrong people. The error names `caller`'s commands
/// or tools as the fix.
pub(crate) fn check_worklog_added(
    key: &str,
    created: &JiraWorklog,
    requested: Option<&JiraVisibilityChange>,
    caller: Caller,
) -> Result<()> {
    let id = &created.id;
    check_visibility_applied(
        RestrictedItem::Worklog,
        caller,
        &format!("added worklog {id} to {key}"),
        created.visibility.as_ref(),
        requested,
    )
}

/// Checks that an edited worklog, as Jira returned it, has the restriction
/// change that was asked for: a restriction asked for but missing leaves the
/// worklog visible to everyone who can see the issue, one other than asked
/// for may show it to the wrong people, and one asked to be removed but still
/// there leaves it hidden from them. The error names `caller`'s commands or
/// tools as the fix.
pub(crate) fn check_worklog_edited(
    key: &str,
    updated: &JiraWorklog,
    change: Option<&JiraVisibilityChange>,
    caller: Caller,
) -> Result<()> {
    let id = &updated.id;
    check_visibility_applied(
        RestrictedItem::Worklog,
        caller,
        &format!("updated worklog {id} on {key}"),
        updated.visibility.as_ref(),
        change,
    )
}

/// Edits an existing worklog entry on a JIRA issue.
#[derive(Parser)]
#[command(
    mut_arg("visibility_type", visibility::type_help("worklog")),
    mut_arg("clear_visibility", visibility::clear_help("worklog"))
)]
pub struct EditCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Worklog ID to edit (from `worklog list`).
    pub worklog_id: String,

    /// New time spent in JIRA duration format (e.g., "2h 30m").
    #[arg(long)]
    pub time_spent: Option<String>,

    /// New start time, in the forms `worklog add --started` takes: an ISO
    /// 8601 / RFC 3339 date-time, or one without an offset or a bare date in
    /// your Jira profile's time zone.
    #[arg(long)]
    pub started: Option<String>,

    /// New comment describing the work performed, in JFM markdown (as
    /// `comment add` takes; `worklog list` shows it in the same form). An empty
    /// string clears the comment.
    #[arg(long)]
    pub comment: Option<String>,

    /// How to change the issue's remaining estimate; Jira adjusts it by the
    /// change in time spent (`auto`) when omitted.
    #[arg(long, value_enum)]
    pub adjust_estimate: Option<CliEditAdjustEstimate>,

    /// The remaining estimate to set, in JIRA duration format (e.g., "2d").
    /// Needs `--adjust-estimate new`.
    #[arg(long)]
    pub new_estimate: Option<String>,

    /// Does not email the issue's watchers about the change.
    #[arg(long)]
    pub no_notify: bool,

    /// The restriction to set or remove; the worklog's current one is kept
    /// when omitted.
    #[command(flatten)]
    pub visibility: VisibilityEditArgs,
}

impl EditCommand {
    /// Updates the worklog entry.
    pub async fn execute(self) -> Result<()> {
        let options = WorklogWriteOptions {
            estimate: WorklogEstimate::from_parts(
                WorklogWrite::Update,
                self.adjust_estimate.map(Into::into),
                self.new_estimate,
                None,
            )?,
            notify_users: !self.no_notify,
            visibility: self.visibility.into_change("worklog")?,
        };
        if self.time_spent.is_none()
            && self.started.is_none()
            && self.comment.is_none()
            && !options.changes_something_alone()
        {
            anyhow::bail!(
                "Nothing to update: pass at least one of --time-spent, --started, --comment, \
                 --visibility-type, --clear-visibility, or --adjust-estimate new."
            );
        }
        let comment = comment_adf(self.comment.as_deref())?;
        let (client, _instance_url) = create_client()?;
        run_edit_worklog(
            &client,
            &self.key,
            &self.worklog_id,
            self.time_spent.as_deref(),
            self.started.as_deref(),
            comment.as_ref(),
            &options,
        )
        .await
    }
}

/// Updates a worklog entry on an issue.
async fn run_edit_worklog(
    client: &AtlassianClient,
    key: &str,
    worklog_id: &str,
    time_spent: Option<&str>,
    started: Option<&str>,
    comment: Option<&ValidatedAdfDocument>,
    options: &WorklogWriteOptions,
) -> Result<()> {
    let updated = client
        .update_worklog(key, worklog_id, time_spent, started, comment, options)
        .await?;
    check_worklog_edited(key, &updated, options.visibility.as_ref(), Caller::Cli)?;
    safe_println!("Worklog {worklog_id} updated on {key}.");
    Ok(())
}

/// Deletes a worklog entry from a JIRA issue.
#[derive(Parser)]
pub struct DeleteCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Worklog ID to delete (from `worklog list`).
    pub worklog_id: String,

    /// How to change the issue's remaining estimate; Jira increases it by the
    /// time removed (`auto`) when omitted.
    #[arg(long, value_enum)]
    pub adjust_estimate: Option<CliAdjustEstimate>,

    /// The remaining estimate to set, in JIRA duration format (e.g., "2d").
    /// Needs `--adjust-estimate new`.
    #[arg(long)]
    pub new_estimate: Option<String>,

    /// How much to increase the remaining estimate by (e.g., "1h"). Needs
    /// `--adjust-estimate manual`.
    #[arg(long)]
    pub increase_by: Option<String>,

    /// Does not email the issue's watchers about the deletion.
    #[arg(long)]
    pub no_notify: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the worklog
    /// to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        path_segment("issue key", &self.key)?;
        path_segment("worklog ID", &self.worklog_id)?;
        let options = WorklogWriteOptions {
            estimate: WorklogEstimate::from_parts(
                WorklogWrite::Delete,
                self.adjust_estimate.map(Into::into),
                self.new_estimate,
                self.increase_by,
            )?,
            notify_users: !self.no_notify,
            visibility: None,
        };
        if !self.force || self.dry_run {
            // Read the worklog first, so the prompt and the dry run name it
            // and a missing ID fails here (rust-works/jiraiya#490).
            let target = client
                .worklog_delete_target(&self.key, &self.worklog_id)
                .await?;
            let shown = with_worklog_effects(&target.name, &options);
            let prompt = format!("Delete {shown}? [y/N] ");
            let dry_run_message = format!("Would delete {shown}.");

            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &prompt,
                    dry_run_message: &dry_run_message,
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;

            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Nothing is deleted if it was edited while the question waited
            // (rust-works/jiraiya#728).
            target.recheck(
                client
                    .worklog_delete_target(&self.key, &self.worklog_id)
                    .await,
            )?;
        }

        client
            .delete_worklog(&self.key, &self.worklog_id, &options)
            .await?;
        safe_writeln!(
            writer,
            "Deleted worklog {} on {}.",
            self.worklog_id,
            self.key
        )?;

        Ok(())
    }
}

/// Longest issue summary shown in the ungrouped timesheet table, in characters.
const SUMMARY_WIDTH: usize = 40;

/// Longest comment shown in the worklog table, in characters.
const COMMENT_WIDTH: usize = 60;

/// Header of the worklog table's restriction column.
const VISIBLE_TO: &str = "VISIBLE TO";

/// Placeholder in the worklog table for a comment that could not be rendered
/// as JFM, as `comment list` shows such a comment.
const UNRENDERED_COMMENT: &str = "[ADF content]";

/// The worklogs as a listing, led by the worklog ID, which `worklog edit` and
/// `worklog delete` take. `table` shows each comment on one line, cut to
/// [`COMMENT_WIDTH`] characters; `csv` and `plain` carry it whole.
fn worklogs_listing(result: &JiraWorklogList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("AUTHOR").min_width(6),
        Column::new("SPENT"),
        Column::new("STARTED").min_width(10),
        // `table` has it only when some worklog is restricted, so a list of
        // unrestricted worklogs stays narrow.
        Column::new(VISIBLE_TO).when_filled(),
        Column::new("COMMENT"),
    ];
    let rows = result.worklogs.iter().map(|worklog| {
        let started = Cell::new(&worklog.started).shown_as(format_date(&worklog.started));
        vec![
            Cell::new(&worklog.id),
            Cell::new(&worklog.author),
            Cell::new(&worklog.time_spent),
            started,
            Cell::optional(worklog.visibility.as_ref().map(ToString::to_string)),
            comment_cell(worklog),
        ]
    });

    let shown = result.worklogs.len();
    let more = (result.total > shown as u32)
        .then(|| format!("Showing {shown} of {} worklogs.", result.total));
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No worklogs.")
        .maybe_note(more)
}

/// Truncates single-line `text` to `max_chars` characters, ending with `...`.
fn truncate_for_table(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        let head: String = text.chars().take(max_chars - 3).collect();
        format!("{head}...")
    } else {
        text.to_string()
    }
}

/// A worklog comment cell, shared by `worklog list` and `worklog timesheet`.
fn comment_cell_parts(comment: Option<&str>, unrendered: Option<&str>) -> Cell {
    let comment = match (comment, unrendered) {
        (Some(comment), _) => comment,
        (None, Some(_)) => return Cell::new(UNRENDERED_COMMENT),
        (None, None) => return Cell::optional(None::<String>),
    };
    let line = one_line(comment);
    let shown = truncate_for_table(&line, COMMENT_WIDTH);
    Cell::new(comment).shown_as(shown)
}

/// A worklog's comment, as the `COMMENT` column shows it.
fn comment_cell(worklog: &JiraWorklog) -> Cell {
    comment_cell_parts(
        worklog.comment.as_deref(),
        worklog.comment_unrendered.as_deref(),
    )
}

/// Builds the columnar listing for a [`JiraTimesheet`].
fn timesheet_listing(sheet: &JiraTimesheet, group_by: CliTimesheetGroupBy) -> Listing {
    let table = match group_by {
        CliTimesheetGroupBy::None => timesheet_entries_table(&sheet.entries),
        CliTimesheetGroupBy::Issue => {
            let columns = [
                Column::new("ISSUE"),
                Column::new("SUMMARY"),
                Column::new("ENTRIES").right(),
                Column::new("TOTAL").right(),
            ];
            let rows = sheet.by_issue.iter().map(|row| {
                vec![
                    Cell::new(&row.issue_key),
                    Cell::new(&row.issue_summary),
                    Cell::new(row.entry_count.to_string()),
                    Cell::new(&row.total_time_spent),
                ]
            });
            Table::new(columns).rows(rows)
        }
        CliTimesheetGroupBy::Date => {
            let columns = [
                Column::new("DATE").min_width(10),
                Column::new("ENTRIES").right(),
                Column::new("TOTAL").right(),
            ];
            let rows = sheet.by_date.iter().map(|row| {
                vec![
                    Cell::new(&row.date),
                    Cell::new(row.entry_count.to_string()),
                    Cell::new(&row.total_time_spent),
                ]
            });
            Table::new(columns).rows(rows)
        }
        CliTimesheetGroupBy::Author => {
            let columns = [
                Column::new("AUTHOR").min_width(6),
                Column::new("ACCOUNT ID").data_only(),
                Column::new("ENTRIES").right(),
                Column::new("TOTAL").right(),
            ];
            let rows = sheet.by_author.iter().map(|row| {
                vec![
                    Cell::new(&row.author),
                    Cell::optional(row.author_account_id.as_deref()),
                    Cell::new(row.entry_count.to_string()),
                    Cell::new(&row.total_time_spent),
                ]
            });
            Table::new(columns).rows(rows)
        }
    };

    let scanned_word = if sheet.issues_scanned == 1 {
        "issue"
    } else {
        "issues"
    };
    let empty = if sheet.has_more {
        format!(
            "No worklogs found between {} and {} ({}) across {} scanned candidate {scanned_word} \
             (cap reached; pass --max-issues 0 to scan all).",
            sheet.from, sheet.to, sheet.time_zone, sheet.issues_scanned
        )
    } else {
        format!(
            "No worklogs found between {} and {} ({}).",
            sheet.from, sheet.to, sheet.time_zone
        )
    };

    let worklog_word = if sheet.entry_count == 1 {
        "worklog"
    } else {
        "worklogs"
    };
    let issue_word = if sheet.issue_count == 1 {
        "issue"
    } else {
        "issues"
    };
    let summary_note = (sheet.entry_count > 0).then(|| {
        format!(
            "Total: {} ({} {worklog_word} across {} {issue_word}; {} to {}, {}).",
            sheet.total_time_spent,
            sheet.entry_count,
            sheet.issue_count,
            sheet.from,
            sheet.to,
            sheet.time_zone
        )
    });
    let truncated_note = sheet.has_more.then(|| {
        format!(
            "Scanned {} candidate {scanned_word} (cap reached; pass --max-issues 0 to scan all). \
             Totals only reflect scanned issues.",
            sheet.issues_scanned
        )
    });

    Listing::new(table)
        .empty_text(empty)
        .maybe_note(summary_note)
        .maybe_note(truncated_note)
}

/// Ungrouped timesheet entries table.
fn timesheet_entries_table(entries: &[TimesheetEntry]) -> Table {
    let columns = [
        Column::new("DATE").min_width(10),
        Column::new("ISSUE"),
        Column::new("SUMMARY"),
        Column::new("AUTHOR").min_width(6),
        Column::new("SPENT").right(),
        Column::new("ID"),
        Column::new(VISIBLE_TO).when_filled(),
        Column::new("COMMENT"),
    ];
    let rows = entries.iter().map(|entry| {
        let summary_line = one_line(&entry.issue_summary);
        let summary_shown = truncate_for_table(&summary_line, SUMMARY_WIDTH);
        vec![
            Cell::new(&entry.started).shown_as(&entry.date),
            Cell::new(&entry.issue_key),
            Cell::new(&entry.issue_summary).shown_as(summary_shown),
            Cell::new(&entry.author),
            Cell::new(&entry.time_spent),
            Cell::new(&entry.worklog_id),
            Cell::optional(entry.visibility.as_ref().map(ToString::to_string)),
            comment_cell_parts(
                entry.comment.as_deref(),
                entry.comment_unrendered.as_deref(),
            ),
        ]
    });
    Table::new(columns).rows(rows)
}

/// Joins a multi-line comment into one line, so it stays on its table row.
fn one_line(comment: &str) -> String {
    comment
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Formats an ISO date string to just the date portion.
fn format_date(date: &str) -> &str {
    if date.len() >= 10 {
        &date[..10]
    } else {
        date
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{
        JiraReportedVisibility, JiraVisibility, JiraVisibilityTarget, JiraVisibilityType,
        JiraWorklog,
    };

    #[test]
    fn a_worklog_comment_with_a_mark_jira_refuses_is_refused() {
        let err = comment_adf(Some("***\n{breakout=wide}\n")).unwrap_err();
        assert!(err.to_string().contains("`breakout` on a `rule`"), "{err}");
        assert!(comment_adf(None).unwrap().is_none());
    }

    fn sample_worklog(
        id: &str,
        author: &str,
        time_spent: &str,
        seconds: u64,
        started: &str,
        comment: Option<&str>,
    ) -> JiraWorklog {
        JiraWorklog {
            id: id.to_string(),
            author: author.to_string(),
            author_account_id: None,
            time_spent: time_spent.to_string(),
            time_spent_seconds: seconds,
            started: started.to_string(),
            comment: comment.map(String::from),
            comment_unrendered: None,
            visibility: None,
        }
    }

    // ── format_date ────────────────────────────────────────────────

    #[test]
    fn format_date_full_iso() {
        assert_eq!(format_date("2026-04-16T09:00:00.000+0000"), "2026-04-16");
    }

    #[test]
    fn format_date_just_date() {
        assert_eq!(format_date("2026-04-16"), "2026-04-16");
    }

    #[test]
    fn format_date_short() {
        assert_eq!(format_date("2026"), "2026");
    }

    #[test]
    fn format_date_empty() {
        assert_eq!(format_date(""), "");
    }

    // ── worklogs_listing ───────────────────────────────────────────

    #[test]
    fn worklogs_listing_empty() {
        let result = JiraWorklogList {
            worklogs: vec![],
            total: 0,
        };
        assert_eq!(worklogs_listing(&result).table_view(), "No worklogs.\n");
    }

    #[test]
    fn worklogs_listing_with_data() {
        let result = JiraWorklogList {
            worklogs: vec![
                sample_worklog(
                    "1",
                    "Alice",
                    "2h",
                    7200,
                    "2026-04-16T09:00:00.000+0000",
                    Some("Debugging login"),
                ),
                sample_worklog(
                    "2",
                    "Bob",
                    "1d",
                    28800,
                    "2026-04-15T10:00:00.000+0000",
                    None,
                ),
            ],
            total: 2,
        };
        let listing = worklogs_listing(&result);
        assert!(listing.table_view().contains("Debugging login"));
        // `VISIBLE TO` is there, empty, though no worklog is restricted.
        assert_eq!(
            listing.csv_view(),
            "\"ID\",AUTHOR,SPENT,STARTED,VISIBLE TO,COMMENT\r\n\
             1,Alice,2h,2026-04-16T09:00:00.000+0000,,Debugging login\r\n\
             2,Bob,1d,2026-04-15T10:00:00.000+0000,,\r\n"
        );
        assert!(!listing.table_view().contains(VISIBLE_TO));
    }

    #[test]
    fn worklogs_listing_with_pagination() {
        let result = JiraWorklogList {
            worklogs: vec![sample_worklog(
                "1",
                "Alice",
                "30m",
                1800,
                "2026-04-16",
                None,
            )],
            total: 50,
        };
        assert!(worklogs_listing(&result)
            .table_view()
            .ends_with("\nShowing 1 of 50 worklogs.\n"));
    }

    #[test]
    fn worklogs_listing_long_comment_truncated() {
        let long_comment = "a".repeat(100);
        let result = JiraWorklogList {
            worklogs: vec![sample_worklog(
                "1",
                "Alice",
                "1h",
                3600,
                "2026-04-16",
                Some(&long_comment),
            )],
            total: 1,
        };
        assert!(worklogs_listing(&result)
            .table_view()
            .contains(&format!("{}...", "a".repeat(COMMENT_WIDTH - 3))));
        // The data formats carry the whole comment.
        assert!(worklogs_listing(&result)
            .plain_view()
            .ends_with(&format!("\t{long_comment}\n")));
    }

    #[test]
    fn rendered_worklogs_show_their_ids() {
        let result = JiraWorklogList {
            worklogs: vec![
                sample_worklog("10001", "Alice", "2h", 7200, "2026-04-16", Some("Fix")),
                sample_worklog("7", "Bob", "1d", 28800, "2026-04-15", None),
            ],
            total: 3,
        };
        assert_eq!(
            worklogs_listing(&result).table_view(),
            "ID     AUTHOR  SPENT  STARTED     COMMENT\n\
             -----  ------  -----  ----------  -------\n\
             10001  Alice   2h     2026-04-16  Fix\n\
             7      Bob     1d     2026-04-15  -\n\
             \nShowing 2 of 3 worklogs.\n"
        );
    }

    /// Truncation counts characters, so a multi-byte comment cannot be cut
    /// inside one.
    #[test]
    fn long_multibyte_comments_are_truncated_between_characters() {
        let comment = "é".repeat(100);
        let result = JiraWorklogList {
            worklogs: vec![sample_worklog(
                "1",
                "Alice",
                "1h",
                3600,
                "2026-04-16",
                Some(&comment),
            )],
            total: 1,
        };
        let expected = format!("{}...", "é".repeat(COMMENT_WIDTH - 3));
        assert!(worklogs_listing(&result).table_view().contains(&expected));
    }

    /// A comment of several paragraphs stays on its row.
    #[test]
    fn multi_line_comments_are_shown_on_one_row() {
        let result = JiraWorklogList {
            worklogs: vec![sample_worklog(
                "1",
                "Alice",
                "1h",
                3600,
                "2026-04-16",
                Some("First  part\n\nsecond\n- item"),
            )],
            total: 1,
        };
        assert!(worklogs_listing(&result)
            .table_view()
            .ends_with("First  part second - item\n"));
    }

    // ── unrendered comments ────────────────────────────────────────

    /// Why a worklog's comment could not be rendered, as the client reports it.
    const UNRENDERED_REASON: &str =
        "the worklog has a comment that could not be rendered as JFM: missing field `type`";

    /// Two worklogs: one whose comment could not be rendered, one without a
    /// comment.
    fn worklogs_with_an_unrendered_comment() -> JiraWorklogList {
        let mut unrendered = sample_worklog("10001", "Alice", "2h", 7200, "2026-04-16", None);
        unrendered.comment_unrendered = Some(UNRENDERED_REASON.to_string());
        JiraWorklogList {
            worklogs: vec![
                unrendered,
                sample_worklog("7", "Bob", "1d", 28800, "2026-04-15", None),
            ],
            total: 2,
        }
    }

    /// A comment that could not be rendered shows a placeholder, not the `-`
    /// of a worklog without a comment.
    #[test]
    fn rendered_worklogs_show_a_placeholder_for_an_unrendered_comment() {
        assert_eq!(
            worklogs_listing(&worklogs_with_an_unrendered_comment()).table_view(),
            "ID     AUTHOR  SPENT  STARTED     COMMENT\n\
             -----  ------  -----  ----------  -------\n\
             10001  Alice   2h     2026-04-16  [ADF content]\n\
             7      Bob     1d     2026-04-15  -\n"
        );
    }

    // ── run_list_worklogs ──────────────────────────────────────────

    /// Mounts a worklog list whose first comment is not valid ADF (a node
    /// without `type`) and whose second is.
    async fn mount_worklogs_with_an_unrenderable_comment(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::query_param("maxResults", "50"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 2,
                    "worklogs": [
                        {
                            "id": "10001",
                            "author": {
                                "displayName": "Alice",
                                "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                            },
                            "timeSpent": "2h",
                            "timeSpentSeconds": 7200,
                            "started": "2026-04-16T09:00:00.000+0000",
                            "comment": {
                                "version": 1,
                                "type": "doc",
                                "content": [{"content": [{"type": "text", "text": "lost"}]}]
                            }
                        },
                        {
                            "id": "7",
                            "author": {"displayName": "Bob"},
                            "timeSpent": "1d",
                            "timeSpentSeconds": 28800,
                            "started": "2026-04-15T10:00:00.000+0000",
                            "comment": jfm_comment_adf()
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    /// Runs `worklog list` against `server` in `output` format, returning
    /// what it wrote and the warnings it reported.
    async fn list_worklogs(
        server: &wiremock::MockServer,
        output: OutputFormat,
    ) -> (String, Vec<String>) {
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        let (result, warnings) = crate::atlassian::warnings::collect(run_list_worklogs(
            &client, "PROJ-1", 50, &output, &mut out,
        ))
        .await;
        result.unwrap();
        (String::from_utf8(out).unwrap(), warnings)
    }

    /// The warning `worklog list` reports for worklog 10001's comment.
    const UNRENDERED_WARNING: &str = "worklog 10001 on PROJ-1 has a comment that could not be \
         rendered as JFM (missing field `type`); writing a comment to the worklog replaces it";

    /// The table shows the placeholder, and the worklog is warned about.
    #[tokio::test]
    async fn run_list_worklogs_table_marks_an_unrenderable_comment() {
        let server = wiremock::MockServer::start().await;
        mount_worklogs_with_an_unrenderable_comment(&server).await;
        let (out, warnings) = list_worklogs(&server, OutputFormat::Table).await;
        assert!(
            out.contains("10001  Alice   2h     2026-04-16  [ADF content]\n"),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "7      Bob     1d     2026-04-15  {JFM_COMMENT}\n"
            )),
            "{out}"
        );
        assert_eq!(warnings, [UNRENDERED_WARNING]);
    }

    /// JSON output carries the marker instead of `comment`, and still warns.
    #[tokio::test]
    async fn run_list_worklogs_json_carries_the_unrendered_marker() {
        let server = wiremock::MockServer::start().await;
        mount_worklogs_with_an_unrenderable_comment(&server).await;
        let (out, warnings) = list_worklogs(&server, OutputFormat::Json).await;
        let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let unrendered = &listed["worklogs"][0];
        // Issue #361: each author comes with their account ID; the table
        // (above) does not show it.
        assert_eq!(
            unrendered["author_account_id"],
            "123456:00000000-0000-0000-0000-00000000000a"
        );
        assert!(
            listed["worklogs"][1]["author_account_id"].is_null(),
            "{out}"
        );
        assert!(unrendered.get("comment").is_none(), "{out}");
        assert!(unrendered["comment_unrendered"]
            .as_str()
            .unwrap()
            .starts_with("the worklog has a comment that could not be rendered as JFM: "));
        assert_eq!(listed["worklogs"][1]["comment"], JFM_COMMENT);
        assert!(listed["worklogs"][1].get("comment_unrendered").is_none());
        assert_eq!(warnings, [UNRENDERED_WARNING]);
    }

    #[tokio::test]
    async fn run_list_worklogs_propagates_api_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        let error = run_list_worklogs(&client, "PROJ-1", 50, &OutputFormat::Table, &mut out)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("500"), "{error}");
        assert!(out.is_empty());
    }

    // ── comment conversion ─────────────────────────────────────────

    /// A JFM comment and the ADF `comment` it is sent as.
    const JFM_COMMENT: &str = "Fixed `a_b` in *main* [link](https://example.com)";

    fn jfm_comment_adf() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Fixed "},
                    {"type": "text", "text": "a_b", "marks": [{"type": "code"}]},
                    {"type": "text", "text": " in "},
                    {"type": "text", "text": "main", "marks": [{"type": "em"}]},
                    {"type": "text", "text": " "},
                    {"type": "text", "text": "link", "marks": [
                        {"type": "link", "attrs": {"href": "https://example.com"}}
                    ]}
                ]
            }]
        })
    }

    /// JFM that converts but fails ADF validation.
    const BAD_ADF_JFM: &str = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";

    #[test]
    fn comment_adf_converts_jfm() {
        let adf = comment_adf(Some(JFM_COMMENT)).unwrap().unwrap();
        assert_eq!(serde_json::to_value(&adf).unwrap(), jfm_comment_adf());
        assert!(comment_adf(None).unwrap().is_none());
    }

    #[test]
    fn comment_adf_converts_an_empty_comment_to_an_empty_document() {
        let adf = comment_adf(Some("")).unwrap().unwrap();
        assert!(adf.content.is_empty());
    }

    #[test]
    fn comment_adf_rejects_invalid_nesting() {
        let err = comment_adf(Some(BAD_ADF_JFM)).unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
    }

    #[tokio::test]
    async fn run_add_worklog_sends_the_comment_as_adf() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "15m",
                "comment": jfm_comment_adf()
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let comment = comment_adf(Some(JFM_COMMENT)).unwrap();
        run_add_worklog(
            &client,
            "PROJ-1",
            "15m",
            None,
            comment.as_ref(),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_edit_worklog_sends_the_comment_as_adf() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"comment": jfm_comment_adf()}),
            ))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let comment = comment_adf(Some(JFM_COMMENT)).unwrap();
        run_edit_worklog(
            &client,
            "PROJ-1",
            "100",
            None,
            None,
            comment.as_ref(),
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap();
    }

    /// `--started` is sent in Jira's form: a bare date as the start of the
    /// day in the profile's time zone, and RFC 3339 with its offset (#320).
    #[tokio::test]
    async fn run_add_and_edit_worklog_convert_started() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"timeZone": "Australia/Sydney"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "15m",
                "started": "2026-11-29T00:00:00.000+1100"
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"started": "2026-11-29T09:30:00.000-0500"}),
            ))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let options = WorklogWriteOptions::default();
        run_add_worklog(&client, "PROJ-1", "15m", Some("2026-11-29"), None, &options)
            .await
            .unwrap();
        run_edit_worklog(
            &client,
            "PROJ-1",
            "100",
            None,
            Some("2026-11-29T09:30:00-05:00"),
            None,
            &options,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_edit_worklog_propagates_api_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_edit_worklog(
            &client,
            "PROJ-1",
            "100",
            Some("1h"),
            None,
            None,
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[tokio::test]
    async fn run_add_worklog_propagates_api_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(wiremock::ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_add_worklog(
            &client,
            "PROJ-1",
            "1h",
            None,
            None,
            &WorklogWriteOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    /// An invalid comment fails before credentials are read or a request is
    /// sent: the conversion runs first, so its error is the one returned.
    #[tokio::test]
    async fn add_and_edit_reject_an_invalid_comment_before_any_request() {
        let err = AddCommand {
            key: "PROJ-1".to_string(),
            time_spent: "1h".to_string(),
            started: None,
            comment: Some(BAD_ADF_JFM.to_string()),
            adjust_estimate: None,
            new_estimate: None,
            reduce_by: None,
            no_notify: false,
            visibility: VisibilityArgs::default(),
        }
        .execute()
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");

        let err = EditCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            time_spent: None,
            started: None,
            comment: Some(BAD_ADF_JFM.to_string()),
            adjust_estimate: None,
            new_estimate: None,
            no_notify: false,
            visibility: VisibilityEditArgs::default(),
        }
        .execute()
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn worklog_command_list_variant() {
        let cmd = WorklogCommand {
            command: WorklogSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                limit: 50,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, WorklogSubcommands::List(_)));
    }

    #[test]
    fn worklog_command_add_variant() {
        let cmd = WorklogCommand {
            command: WorklogSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                time_spent: "2h".to_string(),
                started: None,
                comment: None,
                adjust_estimate: None,
                new_estimate: None,
                reduce_by: None,
                no_notify: false,
                visibility: VisibilityArgs::default(),
            }),
        };
        assert!(matches!(cmd.command, WorklogSubcommands::Add(_)));
    }

    #[test]
    fn add_command_all_fields() {
        let cmd = AddCommand {
            key: "PROJ-1".to_string(),
            time_spent: "2h 30m".to_string(),
            started: Some("2026-04-16T09:00:00.000+0000".to_string()),
            comment: Some("Fixed the bug".to_string()),
            adjust_estimate: None,
            new_estimate: None,
            reduce_by: None,
            no_notify: false,
            visibility: VisibilityArgs::default(),
        };
        assert_eq!(cmd.key, "PROJ-1");
        assert_eq!(cmd.time_spent, "2h 30m");
        assert_eq!(cmd.started.as_deref(), Some("2026-04-16T09:00:00.000+0000"));
        assert_eq!(cmd.comment.as_deref(), Some("Fixed the bug"));
    }

    #[test]
    fn list_command_custom_limit() {
        let cmd = ListCommand {
            key: "PROJ-1".to_string(),
            limit: 10,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.limit, 10);
    }

    #[test]
    fn worklog_command_edit_variant() {
        let cmd = WorklogCommand {
            command: WorklogSubcommands::Edit(EditCommand {
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                time_spent: Some("3h".to_string()),
                started: None,
                comment: None,
                adjust_estimate: None,
                new_estimate: None,
                no_notify: false,
                visibility: VisibilityEditArgs::default(),
            }),
        };
        assert!(matches!(cmd.command, WorklogSubcommands::Edit(_)));
    }

    #[test]
    fn worklog_command_delete_variant() {
        let cmd = WorklogCommand {
            command: WorklogSubcommands::Delete(DeleteCommand {
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                force: false,
                dry_run: false,
                adjust_estimate: None,
                new_estimate: None,
                increase_by: None,
                no_notify: false,
            }),
        };
        assert!(matches!(cmd.command, WorklogSubcommands::Delete(_)));
    }

    // ── EditCommand ────────────────────────────────────────────────

    #[tokio::test]
    async fn edit_without_any_field_errors_before_client() {
        // All fields None → bail before create_client()/network.
        let cmd = EditCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            time_spent: None,
            started: None,
            comment: None,
            adjust_estimate: None,
            new_estimate: None,
            no_notify: false,
            visibility: VisibilityEditArgs::default(),
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    // ── WorklogCommand::execute() end-to-end ───────────────────────
    //
    // Drives the top-level dispatch arm *and* each subcommand's execute()
    // wrapper (create_client + API call) against a wiremock.

    #[tokio::test]
    async fn worklog_command_execute_edit_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "3h",
                "comment": jfm_comment_adf()
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "100"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        WorklogCommand {
            command: WorklogSubcommands::Edit(EditCommand {
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                time_spent: Some("3h".to_string()),
                started: None,
                comment: Some(JFM_COMMENT.to_string()),
                adjust_estimate: None,
                new_estimate: None,
                no_notify: false,
                visibility: VisibilityEditArgs::default(),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worklog_command_execute_list_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_worklogs_with_an_unrenderable_comment(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        WorklogCommand {
            command: WorklogSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                limit: 50,
                output: OutputFormat::Yaml,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worklog_command_execute_add_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "2h",
                "started": "2026-04-16T09:00:00.000+0000",
                "comment": jfm_comment_adf()
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        WorklogCommand {
            command: WorklogSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                time_spent: "2h".to_string(),
                started: Some("2026-04-16T09:00:00.000+0000".to_string()),
                comment: Some(JFM_COMMENT.to_string()),
                adjust_estimate: None,
                new_estimate: None,
                reduce_by: None,
                no_notify: false,
                visibility: VisibilityArgs::default(),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worklog_command_execute_delete_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // `--force` skips the prompt, so the wrapper's real stdin is not read.
        WorklogCommand {
            command: WorklogSubcommands::Delete(DeleteCommand {
                key: "PROJ-1".to_string(),
                worklog_id: "100".to_string(),
                force: true,
                dry_run: false,
                adjust_estimate: None,
                new_estimate: None,
                increase_by: None,
                no_notify: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    // ── DeleteCommand ──────────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn delete_worklog_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            force: true,
            dry_run: false,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Deleted worklog 100 on PROJ-1."));
    }

    /// A server holding worklog 100 on PROJ-1, for the read a delete's
    /// prompt and dry run make (rust-works/jiraiya#490).
    async fn server_with_worklog() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/issue/PROJ-1/worklog/100",
            serde_json::json!({
                "id": "100",
                "timeSpent": "2h",
                "author": {"displayName": "A User"},
                "started": "2026-11-02T09:00:00.000+0000"
            }),
        )
        .await;
        server
    }

    /// rust-works/jiraiya#490: a dry run of a worklog that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_worklog_dry_run_of_a_missing_worklog_fails() {
        let server = wiremock::MockServer::start().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "99999".to_string(),
            force: false,
            dry_run: true,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Worklog 99999 on PROJ-1 does not exist"),
            "{err}"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_worklog_dry_run_names_the_worklog_and_deletes_nothing() {
        let server = server_with_worklog().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            force: false,
            dry_run: true,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(
            out,
            "Would delete worklog 100 on PROJ-1 (2h, by A User, started 2026-11-02).\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_worklog_dry_run_rejects_ids_the_delete_would_reject() {
        for (key, worklog_id, wanted) in [
            ("PROJ/1", "100", "Invalid issue key"),
            ("PROJ-1", "..", "Invalid worklog ID"),
        ] {
            let client = mock_client("http://127.0.0.1:1");
            let cmd = DeleteCommand {
                key: key.to_string(),
                worklog_id: worklog_id.to_string(),
                force: false,
                dry_run: true,
                adjust_estimate: None,
                new_estimate: None,
                increase_by: None,
                no_notify: false,
            };
            let mut input = std::io::Cursor::new(Vec::<u8>::new());
            let mut output = Vec::<u8>::new();
            let err = cmd
                .execute_with_io(&client, &mut input, &mut output)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(wanted), "{err}");
            assert!(output.is_empty());
        }
    }

    /// Answering "y" takes the `GuardOutcome::Proceed` arm.
    #[tokio::test]
    async fn delete_worklog_prompt_yes_calls_delete() {
        let server = server_with_worklog().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            force: false,
            dry_run: false,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out
            .contains("Delete worklog 100 on PROJ-1 (2h, by A User, started 2026-11-02)? [y/N] "));
        assert!(out.contains("Deleted worklog 100 on PROJ-1."));
    }

    /// Dry-run with a failing writer covers the `?` on the guard call.
    #[tokio::test]
    async fn delete_worklog_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = server_with_worklog().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            force: false,
            dry_run: true,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Force + a failing writer covers the `?` on the post-success writeln.
    #[tokio::test]
    async fn delete_worklog_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            force: true,
            dry_run: false,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn delete_worklog_prompt_no_makes_no_delete() {
        let server = server_with_worklog().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            force: false,
            dry_run: false,
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
        };
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(!String::from_utf8(output)
            .unwrap()
            .contains("Deleted worklog"));
    }

    // ── estimate, notification and visibility options ──────────────

    /// Parses `worklog …` arguments as the CLI does.
    fn parse(args: &[&str]) -> Result<WorklogSubcommands, clap::Error> {
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: WorklogSubcommands,
        }
        Cli::try_parse_from(std::iter::once("worklog").chain(args.iter().copied()))
            .map(|cli| cli.command)
    }

    #[test]
    fn add_parses_every_option() {
        let cmd = AddCommand::try_parse_from([
            "add",
            "PROJ-1",
            "--time-spent",
            "1h",
            "--adjust-estimate",
            "manual",
            "--reduce-by",
            "30m",
            "--no-notify",
            "--visibility-type",
            "group",
            "--visibility-id",
            "0000-group-id",
        ])
        .unwrap();
        assert!(matches!(
            cmd.adjust_estimate,
            Some(CliAdjustEstimate::Manual)
        ));
        assert_eq!(cmd.reduce_by.as_deref(), Some("30m"));
        assert!(cmd.no_notify);
        assert_eq!(
            cmd.visibility.into_visibility("worklog").unwrap().unwrap(),
            JiraVisibility {
                ty: JiraVisibilityType::Group,
                target: JiraVisibilityTarget::Id("0000-group-id".to_string()),
            }
        );
    }

    #[test]
    fn visibility_flags_come_as_a_type_and_exactly_one_target() {
        let base = ["add", "PROJ-1", "--time-spent", "1h"];
        let with = |extra: &[&str]| {
            let mut args = base.to_vec();
            args.extend_from_slice(extra);
            parse(&args)
        };
        assert!(with(&["--visibility-type", "role"]).is_err());
        assert!(with(&["--visibility-value", "Developers"]).is_err());
        assert!(with(&["--visibility-id", "0000"]).is_err());
        assert!(with(&[
            "--visibility-type",
            "group",
            "--visibility-value",
            "team",
            "--visibility-id",
            "0000",
        ])
        .is_err());
        assert!(with(&[
            "--visibility-type",
            "role",
            "--visibility-value",
            "Developers"
        ])
        .is_ok());
    }

    #[test]
    fn edit_and_delete_take_only_their_own_options() {
        // An edit has no manual amount and no `manual` mode.
        assert!(parse(&["edit", "PROJ-1", "1", "--adjust-estimate", "manual"]).is_err());
        assert!(parse(&["edit", "PROJ-1", "1", "--reduce-by", "1h"]).is_err());
        let edit = EditCommand::try_parse_from([
            "edit",
            "PROJ-1",
            "1",
            "--adjust-estimate",
            "new",
            "--new-estimate",
            "3h",
            "--no-notify",
        ])
        .unwrap();
        assert!(matches!(
            edit.adjust_estimate,
            Some(CliEditAdjustEstimate::New)
        ));
        // A delete takes `--increase-by`, not `--reduce-by`, and no restriction.
        assert!(parse(&["delete", "PROJ-1", "1", "--reduce-by", "1h"]).is_err());
        assert!(parse(&["delete", "PROJ-1", "1", "--visibility-type", "role"]).is_err());
        let delete = DeleteCommand::try_parse_from([
            "delete",
            "PROJ-1",
            "1",
            "--adjust-estimate",
            "manual",
            "--increase-by",
            "1h",
        ])
        .unwrap();
        assert_eq!(delete.increase_by.as_deref(), Some("1h"));
    }

    #[test]
    fn cli_estimate_modes_map_to_jira_modes() {
        use WorklogEstimateMode as M;
        for (cli, mode) in [
            (CliAdjustEstimate::Auto, M::Auto),
            (CliAdjustEstimate::Leave, M::Leave),
            (CliAdjustEstimate::New, M::New),
            (CliAdjustEstimate::Manual, M::Manual),
        ] {
            assert_eq!(WorklogEstimateMode::from(cli), mode);
        }
        for (cli, mode) in [
            (CliEditAdjustEstimate::Auto, M::Auto),
            (CliEditAdjustEstimate::Leave, M::Leave),
            (CliEditAdjustEstimate::New, M::New),
        ] {
            assert_eq!(WorklogEstimateMode::from(cli), mode);
        }
    }

    #[tokio::test]
    async fn add_and_edit_refuse_bad_options_before_any_request() {
        let add = AddCommand::try_parse_from([
            "add",
            "PROJ-1",
            "--time-spent",
            "1h",
            "--new-estimate",
            "2h",
        ])
        .unwrap();
        let err = add.execute().await.unwrap_err().to_string();
        assert!(err.contains("needs `--adjust-estimate new`"), "{err}");

        let edit = EditCommand::try_parse_from([
            "edit",
            "PROJ-1",
            "1",
            "--visibility-type",
            "role",
            "--visibility-id",
            "10002",
        ])
        .unwrap();
        let err = edit.execute().await.unwrap_err().to_string();
        assert!(err.contains("a project role is given by name"), "{err}");
    }

    /// The raw query string of the one request the server received.
    async fn only_query(server: &wiremock::MockServer) -> Option<String> {
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        requests[0].url.query().map(String::from)
    }

    #[tokio::test]
    async fn add_sends_its_options() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "1h",
                "visibility": {"type": "role", "value": "Developers"}
            })))
            .respond_with(crate::test_support::worklog_reply(
                201,
                Some(serde_json::json!({"type": "role", "value": "Developers"})),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let add = AddCommand::try_parse_from([
            "add",
            "PROJ-1",
            "--time-spent",
            "1h",
            "--adjust-estimate",
            "new",
            "--new-estimate",
            "2d",
            "--no-notify",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Developers",
        ])
        .unwrap();
        add.execute().await.unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("notifyUsers=false&adjustEstimate=new&newEstimate=2d")
        );
    }

    /// A restriction alone is something to update; the estimate and notify
    /// options alone are not.
    #[tokio::test]
    async fn edit_sends_a_restriction_alone_with_its_options() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let nothing = EditCommand::try_parse_from([
            "edit",
            "PROJ-1",
            "10010",
            "--adjust-estimate",
            "leave",
            "--no-notify",
        ])
        .unwrap();
        let err = nothing.execute().await.unwrap_err().to_string();
        assert!(err.contains("Nothing to update"), "{err}");

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "visibility": {"type": "group", "value": "team"}
            })))
            .respond_with(crate::test_support::worklog_reply(
                200,
                Some(serde_json::json!({"type": "group", "value": "team"})),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let edit = EditCommand::try_parse_from([
            "edit",
            "PROJ-1",
            "10010",
            "--adjust-estimate",
            "leave",
            "--no-notify",
            "--visibility-type",
            "group",
            "--visibility-value",
            "team",
        ])
        .unwrap();
        edit.execute().await.unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("notifyUsers=false&adjustEstimate=leave")
        );
    }

    /// `--clear-visibility` alone is something to update, and sends
    /// `"visibility": null`; it cannot be combined with a restriction, and
    /// `add` does not take it.
    #[tokio::test]
    async fn edit_clears_a_restriction_alone() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        assert!(parse(&["add", "PROJ-1", "--time-spent", "1h", "--clear-visibility"]).is_err());
        assert!(parse(&[
            "edit",
            "PROJ-1",
            "10010",
            "--clear-visibility",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Developers",
        ])
        .is_err());

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"visibility": null}),
            ))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let edit =
            EditCommand::try_parse_from(["edit", "PROJ-1", "10010", "--clear-visibility"]).unwrap();
        edit.execute().await.unwrap();
        assert_eq!(only_query(&server).await, None);
    }

    /// A new remaining estimate alone is something to update: Jira applies it
    /// to a body with no fields.
    #[tokio::test]
    async fn edit_sends_a_new_estimate_alone() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({})))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let edit = EditCommand::try_parse_from([
            "edit",
            "PROJ-1",
            "10010",
            "--adjust-estimate",
            "new",
            "--new-estimate",
            "1d",
        ])
        .unwrap();
        edit.execute().await.unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("adjustEstimate=new&newEstimate=1d")
        );
    }

    /// The dry run (and the prompt) say what the options will do.
    #[tokio::test]
    async fn delete_dry_run_names_the_options() {
        let delete = DeleteCommand::try_parse_from([
            "delete",
            "PROJ-1",
            "100",
            "--dry-run",
            "--adjust-estimate",
            "new",
            "--new-estimate",
            "0m",
            "--no-notify",
        ])
        .unwrap();
        let server = server_with_worklog().await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        delete
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output).unwrap().contains(
            "Would delete worklog 100 on PROJ-1 (2h, by A User, started 2026-11-02; remaining \
             estimate set to 0m; watchers not emailed)."
        ));
    }

    #[tokio::test]
    async fn delete_sends_its_options() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let delete = DeleteCommand::try_parse_from([
            "delete",
            "PROJ-1",
            "100",
            "--force",
            "--adjust-estimate",
            "manual",
            "--increase-by",
            "1h",
            "--no-notify",
        ])
        .unwrap();
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        delete
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        assert_eq!(
            only_query(&server).await.as_deref(),
            Some("notifyUsers=false&adjustEstimate=manual&increaseBy=1h")
        );
    }

    /// Even a dry run refuses a bad combination, so it does not report a
    /// delete that would fail.
    #[tokio::test]
    async fn delete_refuses_bad_options_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let delete = DeleteCommand::try_parse_from([
            "delete",
            "PROJ-1",
            "100",
            "--dry-run",
            "--adjust-estimate",
            "manual",
        ])
        .unwrap();
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = delete
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs `--increase-by`"), "{err}");
        assert!(output.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn rendered_worklogs_show_a_restriction_column_when_one_is_restricted() {
        // `csv` has the column whatever the worklogs are, even none.
        let empty = worklogs_listing(&JiraWorklogList {
            worklogs: vec![],
            total: 0,
        });
        assert_eq!(
            empty.csv_view(),
            "\"ID\",AUTHOR,SPENT,STARTED,VISIBLE TO,COMMENT\r\n"
        );
        let mut restricted =
            sample_worklog("10001", "Alice", "2h", 7200, "2026-04-16", Some("Fix"));
        restricted.visibility = Some(JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Administrators".to_string()),
            identifier: Some("Administrators".to_string()),
        });
        let mut short = sample_worklog("10002", "Bob", "1h", 3600, "2026-04-16", None);
        short.visibility = Some(JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Dev".to_string()),
            identifier: None,
        });
        let open = sample_worklog("7", "Bob", "1d", 28800, "2026-04-15", None);
        assert_eq!(
            worklogs_listing(&JiraWorklogList {
                worklogs: vec![restricted, open],
                total: 2,
            })
            .table_view(),
            "ID     AUTHOR  SPENT  STARTED     VISIBLE TO           COMMENT\n\
             -----  ------  -----  ----------  -------------------  -------\n\
             10001  Alice   2h     2026-04-16  role Administrators  Fix\n\
             7      Bob     1d     2026-04-15  -                    -\n"
        );
        // The column is at least as wide as its header.
        assert_eq!(
            worklogs_listing(&JiraWorklogList {
                worklogs: vec![short],
                total: 1,
            })
            .table_view(),
            "ID     AUTHOR  SPENT  STARTED     VISIBLE TO  COMMENT\n\
             -----  ------  -----  ----------  ----------  -------\n\
             10002  Bob     1h     2026-04-16  role Dev    -\n"
        );
    }

    /// A restriction to the `Administrators` role, as asked for.
    fn restrict_admins() -> JiraVisibilityChange {
        JiraVisibilityChange::Restrict(JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name("Administrators".to_string()),
        })
    }

    /// A worklog as Jira returned it, restricted to the `Administrators` role
    /// when `restricted`.
    fn returned_worklog(restricted: bool) -> JiraWorklog {
        let mut worklog = sample_worklog("10010", "Alice", "2h", 7200, "2026-04-16", None);
        if restricted {
            worklog.visibility = Some(JiraReportedVisibility {
                ty: "role".to_string(),
                value: Some("Administrators".to_string()),
                identifier: Some("Administrators".to_string()),
            });
        }
        worklog
    }

    #[test]
    fn worklog_added_message_names_the_worklog_and_its_restriction() {
        assert_eq!(
            worklog_added_message("PROJ-1", "2h", &returned_worklog(false)),
            "Worklog 10010 added to PROJ-1 (2h)."
        );
        assert_eq!(
            worklog_added_message("PROJ-1", "2h", &returned_worklog(true)),
            "Worklog 10010 added to PROJ-1 (2h, restricted to role Administrators)."
        );
    }

    #[test]
    fn check_worklog_added_fails_when_jira_did_not_restrict_it() {
        let restrict = restrict_admins();
        check_worklog_added("PROJ-1", &returned_worklog(false), None, Caller::Cli).unwrap();
        check_worklog_added(
            "PROJ-1",
            &returned_worklog(true),
            Some(&restrict),
            Caller::Cli,
        )
        .unwrap();
        let err = check_worklog_added(
            "PROJ-1",
            &returned_worklog(false),
            Some(&restrict),
            Caller::Cli,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Jira added worklog 10010 to PROJ-1 but did not restrict it to role \
             Administrators, so everyone who can see the issue can see it. Restrict it with \
             `jira worklog edit` or remove it with `jira worklog delete`"
        );
    }

    #[test]
    fn check_worklog_edited_compares_the_restriction_with_the_change() {
        let restrict = restrict_admins();
        let remove = JiraVisibilityChange::Remove;
        // No change asked for: whatever Jira reports is kept.
        check_worklog_edited("PROJ-1", &returned_worklog(false), None, Caller::Cli).unwrap();
        check_worklog_edited("PROJ-1", &returned_worklog(true), None, Caller::Cli).unwrap();
        // The change applied.
        check_worklog_edited(
            "PROJ-1",
            &returned_worklog(true),
            Some(&restrict),
            Caller::Cli,
        )
        .unwrap();
        check_worklog_edited(
            "PROJ-1",
            &returned_worklog(false),
            Some(&remove),
            Caller::Cli,
        )
        .unwrap();
        // A different restriction from the one asked for.
        let developers = JiraVisibilityChange::Restrict(JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name("Developers".to_string()),
        });
        let err = check_worklog_edited(
            "PROJ-1",
            &returned_worklog(true),
            Some(&developers),
            Caller::Cli,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Jira updated worklog 10010 on PROJ-1 but restricted it to role Administrators, not \
             role Developers, so people it was meant to be hidden from may see it. Restrict it \
             with `jira worklog edit` or remove it with `jira worklog delete`"
        );
        // The change ignored.
        let err = check_worklog_edited(
            "PROJ-1",
            &returned_worklog(false),
            Some(&restrict),
            Caller::Cli,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with(
                "Jira updated worklog 10010 on PROJ-1 but did not restrict it to role \
                 Administrators, so everyone who can see the issue can see it."
            ),
            "{err}"
        );
        let err = check_worklog_edited(
            "PROJ-1",
            &returned_worklog(true),
            Some(&remove),
            Caller::Cli,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Jira updated worklog 10010 on PROJ-1 but kept its restriction to role \
             Administrators, so only they can see it. Try clearing it again with `jira worklog \
             edit --clear-visibility` or delete the worklog with `jira worklog delete`"
        );
    }

    /// `worklog add` fails, naming the new worklog, when Jira's answer does
    /// not carry the restriction asked for.
    #[tokio::test]
    async fn run_add_worklog_fails_when_jira_ignores_the_restriction() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/worklog"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "timeSpent": "2h",
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(crate::test_support::worklog_reply(201, None))
            .expect(1)
            .mount(&server)
            .await;
        let options = WorklogWriteOptions {
            visibility: Some(restrict_admins()),
            ..WorklogWriteOptions::default()
        };
        let err = run_add_worklog(
            &mock_client(&server.uri()),
            "PROJ-1",
            "2h",
            None,
            None,
            &options,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("Jira added worklog 10010 to PROJ-1 but did not restrict it"),
            "{err}"
        );
    }

    /// `worklog edit --clear-visibility` fails when Jira's answer still
    /// carries the restriction, and a restriction Jira left off fails too.
    #[tokio::test]
    async fn run_edit_worklog_fails_when_jira_ignores_the_change() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"visibility": null}),
            ))
            .respond_with(crate::test_support::worklog_reply(
                200,
                Some(serde_json::json!({"type": "role", "value": "Administrators"})),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/worklog/10010",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(crate::test_support::worklog_reply(200, None))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        for (change, expected) in [
            (
                JiraVisibilityChange::Remove,
                "kept its restriction to role Administrators",
            ),
            (
                restrict_admins(),
                "did not restrict it to role Administrators",
            ),
        ] {
            let options = WorklogWriteOptions {
                visibility: Some(change),
                ..WorklogWriteOptions::default()
            };
            let err = run_edit_worklog(&client, "PROJ-1", "10010", None, None, None, &options)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("Jira updated worklog 10010 on PROJ-1 but "),
                "{err}"
            );
            assert!(err.contains(expected), "{err}");
        }
    }

    /// rust-works/jiraiya#728: nothing is deleted when the worklog changed while
    /// the question waited.
    #[tokio::test]
    async fn a_worklog_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/issue/PROJ-1/worklog/100",
            serde_json::json!({"id": "100", "timeSpent": "2h"}),
            serde_json::json!({"id": "100", "timeSpent": "8h"}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            worklog_id: "100".to_string(),
            adjust_estimate: None,
            new_estimate: None,
            increase_by: None,
            no_notify: false,
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Worklog 100 on PROJ-1 was not deleted: its time spent changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── timesheet_listing & run_timesheet ──────────────────────────

    fn sample_timesheet(has_more: bool) -> JiraTimesheet {
        use crate::atlassian::jira_timesheet::{
            TimesheetAuthorTotal, TimesheetDateTotal, TimesheetIssueTotal, TimesheetUser,
        };

        JiraTimesheet {
            from: "2026-04-01".into(),
            to: "2026-04-07".into(),
            time_zone: "UTC".into(),
            user: Some(TimesheetUser {
                account_id: "acct-1".into(),
                display_name: Some("Alice".into()),
            }),
            jql: "worklogDate >= \"2026-03-31\"".into(),
            total_seconds: 9000,
            total_time_spent: "2h 30m".into(),
            entry_count: 2,
            issue_count: 1,
            issues_scanned: 1,
            has_more,
            by_issue: vec![TimesheetIssueTotal {
                issue_key: "ENG-1".into(),
                issue_summary: "Fix auth flow".into(),
                total_seconds: 9000,
                total_time_spent: "2h 30m".into(),
                entry_count: 2,
            }],
            by_date: vec![TimesheetDateTotal {
                date: "2026-04-02".into(),
                total_seconds: 9000,
                total_time_spent: "2h 30m".into(),
                entry_count: 2,
            }],
            by_author: vec![TimesheetAuthorTotal {
                author: "Alice".into(),
                author_account_id: Some("acct-1".into()),
                total_seconds: 9000,
                total_time_spent: "2h 30m".into(),
                entry_count: 2,
            }],
            entries: vec![
                TimesheetEntry {
                    date: "2026-04-02".into(),
                    started: "2026-04-02T09:00:00.000+0000".into(),
                    issue_key: "ENG-1".into(),
                    issue_summary: "Fix auth flow".into(),
                    worklog_id: "100".into(),
                    author: "Alice".into(),
                    author_account_id: Some("acct-1".into()),
                    time_spent: "2h".into(),
                    time_spent_seconds: 7200,
                    comment: Some("Investigated token".into()),
                    comment_unrendered: None,
                    visibility: None,
                },
                TimesheetEntry {
                    date: "2026-04-02".into(),
                    started: "2026-04-02T14:00:00.000+0000".into(),
                    issue_key: "ENG-1".into(),
                    issue_summary: "Fix auth flow".into(),
                    worklog_id: "101".into(),
                    author: "Alice".into(),
                    author_account_id: Some("acct-1".into()),
                    time_spent: "30m".into(),
                    time_spent_seconds: 1800,
                    comment: None,
                    comment_unrendered: None,
                    visibility: None,
                },
            ],
        }
    }

    #[test]
    fn timesheet_listing_renders_all_group_modes_and_truncation_notes() {
        let sheet = sample_timesheet(true);

        let entries_table = timesheet_listing(&sheet, CliTimesheetGroupBy::None).table_view();
        assert!(entries_table.contains("ENG-1"));
        assert!(entries_table.contains("Investigated token"));
        assert!(entries_table
            .contains("Total: 2h 30m (2 worklogs across 1 issue; 2026-04-01 to 2026-04-07, UTC)."));
        assert!(entries_table.contains("pass --max-issues 0 to scan all"));

        let by_issue = timesheet_listing(&sheet, CliTimesheetGroupBy::Issue).table_view();
        assert!(by_issue.contains("ISSUE"));
        assert!(by_issue.contains("ENTRIES"));
        assert!(by_issue.contains("2h 30m"));

        let by_date = timesheet_listing(&sheet, CliTimesheetGroupBy::Date).table_view();
        assert!(by_date.contains("2026-04-02"));
        assert!(by_date.contains("2h 30m"));

        let by_author = timesheet_listing(&sheet, CliTimesheetGroupBy::Author);
        assert!(by_author.table_view().contains("Alice"));
        assert!(!by_author.table_view().contains("ACCOUNT ID"));
        assert!(by_author.csv_view().contains("ACCOUNT ID"));
        assert!(by_author.csv_view().contains("acct-1"));
    }

    #[test]
    fn timesheet_listing_empty_and_singular_counts() {
        let mut empty = sample_timesheet(false);
        empty.entries.clear();
        empty.by_issue.clear();
        empty.by_date.clear();
        empty.by_author.clear();
        empty.entry_count = 0;
        empty.issue_count = 0;
        empty.total_seconds = 0;
        empty.total_time_spent = "0m".into();
        assert_eq!(
            timesheet_listing(&empty, CliTimesheetGroupBy::None).table_view(),
            "No worklogs found between 2026-04-01 and 2026-04-07 (UTC).\n"
        );

        empty.has_more = true;
        empty.issues_scanned = 500;
        assert!(timesheet_listing(&empty, CliTimesheetGroupBy::None)
            .table_view()
            .contains("500 scanned candidate issues"));

        let mut single = sample_timesheet(false);
        single.entries.truncate(1);
        single.entry_count = 1;
        single.issue_count = 2;
        let table = timesheet_listing(&single, CliTimesheetGroupBy::None).table_view();
        assert!(table.contains("(1 worklog across 2 issues;"));
    }

    #[tokio::test]
    async fn run_timesheet_fetches_and_writes_yaml() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "123456:00000000-0000-0000-0000-00000000000a",
                    "displayName": "Alice",
                    "timeZone": "UTC"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/jql/parse"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"queries": [{"query": "ok"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Demo",
                            "worklog": {
                                "total": 1,
                                "worklogs": [{
                                    "id": "50",
                                    "author": {
                                        "displayName": "Alice",
                                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                                    },
                                    "timeSpent": "1h",
                                    "timeSpentSeconds": 3600,
                                    "started": "2026-04-02T09:00:00.000+0000"
                                }]
                            }
                        }
                    }]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut query = TimesheetQuery::new(jiff::civil::date(2026, 4, 1));
        query.to = Some(jiff::civil::date(2026, 4, 7));
        let mut out = Vec::new();
        run_timesheet(
            &client,
            &query,
            CliTimesheetGroupBy::None,
            &OutputFormat::Yaml,
            &mut out,
        )
        .await
        .unwrap();
        let yaml = String::from_utf8(out).unwrap();
        assert!(yaml.contains("total_time_spent: 1h"), "{yaml}");
        assert!(yaml.contains("issue_key: PROJ-1"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn worklog_command_execute_timesheet_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "123456:00000000-0000-0000-0000-00000000000a",
                    "displayName": "Alice",
                    "timeZone": "UTC"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/jql/parse"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"queries": [{"query": "ok"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": []})),
            )
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = WorklogCommand {
            command: WorklogSubcommands::Timesheet(TimesheetCommand {
                from: jiff::civil::date(2026, 4, 1),
                to: Some(jiff::civil::date(2026, 4, 7)),
                user: None,
                project: None,
                jql: None,
                group_by: CliTimesheetGroupBy::None,
                max_issues: DEFAULT_TIMESHEET_MAX_ISSUES,
                output: OutputFormat::Yaml,
            }),
        };
        assert!(cmd.execute().await.is_ok());
    }
}
