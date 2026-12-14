//! CLI commands for JIRA agile boards.

pub mod open;

use std::io::Write;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_board::{
    AgileBoardSummary, AgileBoardVersionList, AgileQuickFilterList, BoardCreatePlan, BoardLocation,
    BoardType, NewBoard,
};
use crate::atlassian::jira_board_compare::{BoardComparison, ComparisonResult};
use crate::atlassian::jira_types::{
    AgileBoardColumnStatus, AgileBoardConfig, AgileBoardList, AgileEpicList, JiraProjectList,
    RankPosition,
};
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, Column, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::rank::{parse_issue_list, report_issue_results, RankArgs};
use crate::cli::atlassian::jira::search::{issue_listing, resolve_selected_fields, selected_ids};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_eprintln, safe_writeln};

/// Manages JIRA agile boards.
#[derive(Parser)]
pub struct BoardCommand {
    /// The board subcommand to execute.
    #[command(subcommand)]
    pub command: BoardSubcommands,
}

/// Board subcommands.
#[derive(Subcommand)]
pub enum BoardSubcommands {
    /// Lists agile boards (mirrors the `jira_board_list` MCP tool).
    List(ListCommand),
    /// Opens a board in the web browser, or prints its URL.
    ///
    /// Opens `/secure/RapidBoard.jspa?rapidView=ID`, which Jira Cloud redirects
    /// to the board's page. No request is sent, so an ID with no board is not
    /// refused here: Jira shows that it was not found.
    Open(open::OpenCommand),
    /// Lists issues on a board (mirrors the `jira_board_issues` MCP tool).
    Issues(IssuesCommand),
    /// Lists a board's backlog in rank order (mirrors the `jira_board_backlog` MCP tool).
    Backlog(BacklogCommand),
    /// Shows a board's columns, filter, estimation and rank field (mirrors the `jira_board_config` MCP tool).
    Config(ConfigCommand),
    /// Compares the settings of two boards (mirrors the `jira_board_compare` MCP tool).
    ///
    /// Reads both boards and writes nothing. Compares the board type, the
    /// columns and their names and order, the statuses mapped to each, column
    /// limits, the kanban sub-query, estimation, the rank field and the quick
    /// filters. The output never says that two boards match: it names what was
    /// not compared (swimlanes, card layout and whatever else Jira's public API
    /// does not expose, among others) and what could not be read.
    ///
    /// One status ID is the same status. Two different IDs are the same only
    /// when the boards use two filters, neither ID is in any column of the other
    /// board, and their names (case included) and status categories are equal.
    /// Columns and quick filters are matched by name. Sub-queries and quick
    /// filter JQL are compared as text, so one that names its own project
    /// differs.
    Compare(CompareCommand),
    /// Lists the epics on a board (mirrors the `jira_board_epics` MCP tool).
    Epics(EpicsCommand),
    /// Moves issues from a board's backlog onto the board (mirrors the `jira_board_add` MCP tool).
    Add(AddCommand),
    /// Creates a board over a saved filter (mirrors the `jira_board_create` MCP tool).
    ///
    /// Jira allows two boards of one name, so running this again makes a
    /// second. The board shows the issues of the filter; without `ORDER BY
    /// Rank` in its JQL they cannot be reordered on the board.
    ///
    /// Only the name, type, filter and location are set, as Jira's public API
    /// takes no more. The columns and the statuses mapped to them, column
    /// limits, the kanban sub-query, estimation, quick filters, swimlanes, card
    /// layout and every other setting are left at Jira's defaults, which need
    /// not be what another board has, even one whose settings were never
    /// changed. Change them in the board's settings on the site; `jira board
    /// compare` shows where two boards differ, in what it can read.
    Create(CreateCommand),
    /// Deletes a board, which cannot be undone (mirrors the `jira_board_delete` MCP tool).
    ///
    /// The board's columns, quick filters and other settings go with it. Its
    /// filter and issues are kept, and so are the sprints created on it, which
    /// then name a board that no longer exists. Jira does not delete the board
    /// of a team-managed project.
    Delete(DeleteCommand),
    /// Lists a board's quick filters (mirrors the `jira_board_quick_filters` MCP tool).
    QuickFilters(QuickFiltersCommand),
    /// Lists the versions of a board's projects (mirrors the `jira_board_versions` MCP tool).
    Versions(VersionsCommand),
    /// Lists a board's projects (mirrors the `jira_board_projects` MCP tool).
    Projects(ProjectsCommand),
}

impl BoardCommand {
    /// Executes the board command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            BoardSubcommands::List(cmd) => cmd.execute().await,
            BoardSubcommands::Open(cmd) => cmd.execute(),
            BoardSubcommands::Issues(cmd) => cmd.execute().await,
            BoardSubcommands::Backlog(cmd) => cmd.execute().await,
            BoardSubcommands::Config(cmd) => cmd.execute().await,
            BoardSubcommands::Compare(cmd) => cmd.execute().await,
            BoardSubcommands::Epics(cmd) => cmd.execute().await,
            BoardSubcommands::Add(cmd) => cmd.execute().await,
            BoardSubcommands::Create(cmd) => cmd.execute().await,
            BoardSubcommands::Delete(cmd) => cmd.execute().await,
            BoardSubcommands::QuickFilters(cmd) => cmd.execute().await,
            BoardSubcommands::Versions(cmd) => cmd.execute().await,
            BoardSubcommands::Projects(cmd) => cmd.execute().await,
        }
    }
}

/// Lists agile boards.
#[derive(Parser)]
pub struct ListCommand {
    /// Filter by project key or ID.
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Filter by board type: `scrum`, `kanban` or `simple`, or a
    /// comma-separated list (e.g. `scrum,kanban`).
    #[arg(long, value_name = "TYPE")]
    pub r#type: Option<String>,

    /// Filter by board name: boards whose name contains this text. A blank
    /// value filters nothing.
    #[arg(long, value_name = "TEXT")]
    pub name: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays boards.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_boards(
            &client,
            self.project.as_deref(),
            self.r#type.as_deref(),
            self.name.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Lists issues on a board.
#[derive(Parser)]
pub struct IssuesCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// JQL filter for issues.
    #[arg(long)]
    pub jql: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Fields to show for each issue (comma-separated), each a field ID
    /// (e.g. `duedate`, `customfield_10016`) or name (e.g. `"Story Points"`).
    /// The table adds a column per field; JSON and YAML list them under
    /// `custom_fields`.
    #[arg(long, value_delimiter = ',')]
    pub fields: Vec<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl IssuesCommand {
    /// Fetches and displays board issues.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_board_issues(
            &client,
            self.board_id,
            self.jql.as_deref(),
            self.limit,
            &self.fields,
            &self.output,
        )
        .await
    }
}

/// Lists a board's backlog.
#[derive(Parser)]
pub struct BacklogCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// JQL filter for issues. An ORDER BY replaces the rank order.
    #[arg(long)]
    pub jql: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl BacklogCommand {
    /// Fetches and displays the backlog.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_board_backlog(
            &client,
            self.board_id,
            self.jql.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Shows a board's configuration.
#[derive(Parser)]
pub struct ConfigCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ConfigCommand {
    /// Fetches and displays the configuration.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_board_config(&client, self.board_id, &self.output, &mut std::io::stdout()).await
    }
}

/// Compares the settings of two boards.
#[derive(Parser)]
pub struct CompareCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// The board to compare it with. Also takes the board's URL.
    #[arg(long, value_name = "BOARD_ID", value_parser = pasted_url::board_id)]
    pub with: u64,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl CompareCommand {
    /// Reads both boards and displays where they differ.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_board_compare(
            &client,
            self.board_id,
            self.with,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Lists the epics on a board.
#[derive(Parser)]
pub struct EpicsCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// List only the epics that are done (`true`) or not done (`false`);
    /// omit for all.
    #[arg(long, value_name = "BOOL")]
    pub done: Option<bool>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl EpicsCommand {
    /// Fetches and displays the board's epics.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_board_epics(
            &client,
            self.board_id,
            self.done,
            self.limit,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Moves issues from a board's backlog onto the board: into the board's issue
/// list, or for a kanban board with a backlog, into its first column.
#[derive(Parser)]
pub struct AddCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Comma-separated issue keys or IDs (e.g., "PROJ-1,PROJ-2"). Each may be an issue URL.
    #[arg(long, value_parser = pasted_url::issue_keys)]
    pub issues: String,

    /// Where to rank the moved issues.
    #[command(flatten)]
    pub rank: RankArgs,

    /// Output format for the per-issue results.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl AddCommand {
    /// Moves the issues.
    pub async fn execute(self) -> Result<()> {
        let issues = parse_issue_list(&self.issues)?;
        let position = self.rank.position();
        let (client, _instance_url) = create_client()?;
        run_board_add(
            &client,
            self.board_id,
            &issues,
            position.as_ref(),
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Creates a board.
#[derive(Parser)]
pub struct CreateCommand {
    /// Board name, at most 255 characters.
    #[arg(long)]
    pub name: String,

    /// Board type.
    #[arg(long, value_enum)]
    pub r#type: BoardType,

    /// ID of the saved filter whose issues the board shows (from `filter
    /// list` or `filter create`). Also takes the filter's URL.
    #[arg(long, value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// Puts the board in this project, by key (in Jira's case) or ID. Without
    /// this or `--user` the board has no location. Also takes the project's
    /// URL.
    #[arg(long, value_parser = pasted_url::project_key, conflicts_with = "user")]
    pub project: Option<String>,

    /// Puts the board among your own boards instead of in a project.
    #[arg(long)]
    pub user: bool,

    /// Prints the board that would be created without creating it. Reads Jira
    /// to check the name, the filter and the project, and says what could not
    /// be checked.
    #[arg(long)]
    pub dry_run: bool,

    /// Output format for the created board.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl CreateCommand {
    /// Creates the board.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client, &mut std::io::stdout()).await
    }

    /// Inner form taking explicit client and output handles, for unit tests.
    async fn execute_with(
        self,
        client: &AtlassianClient,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let new = self.new_board();
        if self.dry_run {
            let plan = client.plan_board_create(&new).await?;
            for warning in &plan.warnings {
                safe_eprintln!("warning: {}", terminal::line(warning));
            }
            return print_create_plan(&new, &plan, out);
        }
        let board = client.create_board(&new).await?;
        write_listing(&board, &self.output, out, || created_board_listing(&board))
    }

    /// The board the flags ask for.
    fn new_board(&self) -> NewBoard {
        let location = match &self.project {
            Some(project) => Some(BoardLocation::Project(project.clone())),
            None => self.user.then_some(BoardLocation::User),
        };
        NewBoard {
            name: self.name.clone(),
            board_type: self.r#type,
            filter_id: self.filter_id.clone(),
            location,
        }
    }
}

/// Prints what a dry run of a create found: the board, then what was not
/// checked.
fn print_create_plan(new: &NewBoard, plan: &BoardCreatePlan, out: &mut dyn Write) -> Result<()> {
    safe_writeln!(out, "Would create board {}.", terminal::line(&new.name))?;
    safe_writeln!(out, "Type:        {}", new.board_type.as_str())?;
    safe_writeln!(out, "Filter:      {}", terminal::line(&new.filter_id))?;
    let location = match &new.location {
        Some(BoardLocation::Project(project)) => format!("project {}", terminal::line(project)),
        Some(BoardLocation::User) => "your own boards".to_string(),
        None => "none".to_string(),
    };
    safe_writeln!(out, "Location:    {location}")?;
    for what in &plan.not_checked {
        safe_writeln!(out, "Not checked: {}", terminal::indented(what, 13))?;
    }
    Ok(())
}

/// The created board as a listing of one.
fn created_board_listing(board: &AgileBoardSummary) -> Listing {
    let row = vec![
        Cell::new(board.id.to_string()),
        Cell::new(&board.board_type),
        Cell::new(&board.name),
    ];
    Listing::new(Table::new(["ID", "TYPE", "NAME"]).rows([row]))
}

/// Deletes a board.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Board ID. Also takes the board's own URL, not one of something on it.
    #[arg(long, value_parser = pasted_url::own_board_id)]
    pub board_id: u64,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted and kept without deleting. Reads the
    /// board, and a scrum board's sprints.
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
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        if !self.force || self.dry_run {
            let (target, consequences) = client.board_delete_target(self.board_id).await?;
            if !self.dry_run {
                safe_writeln!(writer, "{consequences}")?;
            }
            let prompt = format!("Delete {target}? This cannot be undone. [y/N] ");
            let dry_run_message = format!("Would delete {target}.\n{consequences}");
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
            // Nothing is deleted if it changed while the question waited.
            target.recheck(
                client
                    .board_delete_target(self.board_id)
                    .await
                    .map(|(target, _)| target),
            )?;
        }

        client.delete_board(self.board_id).await?;
        safe_writeln!(writer, "Deleted board {}.", self.board_id)?;
        Ok(())
    }
}

/// Lists a board's quick filters.
#[derive(Parser)]
pub struct QuickFiltersCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl QuickFiltersCommand {
    /// Fetches and displays the quick filters.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client, &mut std::io::stdout()).await
    }

    /// Inner form taking explicit client and output handles, for unit tests.
    async fn execute_with(
        self,
        client: &AtlassianClient,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let result = client
            .get_board_quick_filters(self.board_id, self.limit)
            .await?;
        write_listing(&result, &self.output, out, || {
            quick_filters_listing(&result)
        })
    }
}

/// Lists the versions of a board's projects.
#[derive(Parser)]
pub struct VersionsCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// List only the versions that are released (`true`) or unreleased
    /// (`false`); omit for all.
    #[arg(long, value_name = "BOOL")]
    pub released: Option<bool>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl VersionsCommand {
    /// Fetches and displays the versions.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client, &mut std::io::stdout()).await
    }

    /// Inner form taking explicit client and output handles, for unit tests.
    async fn execute_with(
        self,
        client: &AtlassianClient,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let result = client
            .get_board_versions(self.board_id, self.released, self.limit)
            .await?;
        write_listing(&result, &self.output, out, || {
            board_versions_listing(&result)
        })
    }
}

/// Lists a board's projects: those its filter refers to and those with an
/// issue on it.
#[derive(Parser)]
pub struct ProjectsCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ProjectsCommand {
    /// Fetches and displays the projects.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client, &mut std::io::stdout()).await
    }

    /// Inner form taking explicit client and output handles, for unit tests.
    async fn execute_with(
        self,
        client: &AtlassianClient,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let result = client.get_board_projects(self.board_id, self.limit).await?;
        write_listing(&result, &self.output, out, || {
            board_projects_listing(&result)
        })
    }
}

/// Fetches and displays boards.
async fn run_list_boards(
    client: &AtlassianClient,
    project: Option<&str>,
    board_type: Option<&str>,
    name: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client
        .search_boards(project, board_type, name, limit)
        .await?;
    print_listing(&result, output, || boards_listing(&result))
}

/// Fetches and displays issues on a board.
async fn run_board_issues(
    client: &AtlassianClient,
    board_id: u64,
    jql: Option<&str>,
    limit: u32,
    fields: &[String],
    output: &OutputFormat,
) -> Result<()> {
    let fields = resolve_selected_fields(client, fields).await?;
    let result = client
        .get_board_issues(board_id, jql, limit, &selected_ids(&fields))
        .await?;
    print_listing(&result, output, || issue_listing(&result, &fields))
}

/// Fetches and displays a board's backlog, in rank order.
async fn run_board_backlog(
    client: &AtlassianClient,
    board_id: u64,
    jql: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.get_board_backlog(board_id, jql, limit).await?;
    print_listing(&result, output, || issue_listing(&result, &[]))
}

/// Fetches and displays a board's configuration.
async fn run_board_config(
    client: &AtlassianClient,
    board_id: u64,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let config = client.get_board_configuration(board_id).await?;
    write_listing(&config, output, out, || board_config_listing(&config))
}

/// Compares two boards' settings and displays the comparison.
async fn run_board_compare(
    client: &AtlassianClient,
    board_id: u64,
    with_board_id: u64,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let comparison = client.compare_boards(board_id, with_board_id).await?;
    write_listing(&comparison, output, out, || {
        board_comparison_listing(&comparison)
    })
}

/// A comparison of two boards: `table` shows what was found, the differences,
/// what could not be read and what was not compared. `csv` and `plain` show a row
/// for the outcome, then one for each difference, unread setting, status taken
/// as the same by name and thing not compared.
fn board_comparison_listing(comparison: &BoardComparison) -> Listing {
    let (board, with) = (&comparison.board, &comparison.with);
    let mut text = String::new();
    for each in [board, with] {
        let kind = each
            .board_type
            .as_deref()
            .map(|t| format!(" ({})", terminal::line(t)))
            .unwrap_or_default();
        text.push_str(&format!(
            "Board {}: {}{kind}\n",
            each.id,
            terminal::line(&each.name)
        ));
    }
    let found = match comparison.result {
        ComparisonResult::Different if comparison.not_read.is_empty() => "the boards differ",
        ComparisonResult::Different => "the boards differ, and some settings could not be compared",
        ComparisonResult::NoDifferencesInComparedSettings => {
            "no difference in the settings compared; those not compared may differ"
        }
        ComparisonResult::Incomplete => {
            "incomplete: some settings could not be compared, so the boards may differ"
        }
    };
    text.push_str(&format!("Result: {found}\n"));

    let mut rows = Vec::new();
    let mut row = |result: &str, setting: &str, board: &str, with: &str, note: &str| {
        rows.push([result, setting, board, with, note].map(Cell::new).to_vec());
    };
    row(
        "outcome",
        comparison.result.as_str(),
        &board.id.to_string(),
        &with.id.to_string(),
        found,
    );
    if !comparison.differences.is_empty() {
        text.push_str("\nDifferences:\n");
    }
    for difference in &comparison.differences {
        text.push_str(&format!(
            "- {}\n    board {}: {}\n    board {}: {}\n",
            terminal::line(&difference.setting),
            board.id,
            terminal::line(&difference.board),
            with.id,
            terminal::line(&difference.with),
        ));
        row(
            "differs",
            &difference.setting,
            &difference.board,
            &difference.with,
            "",
        );
    }
    if !comparison.not_read.is_empty() {
        text.push_str("\nCould not be compared:\n");
    }
    for unread in &comparison.not_read {
        text.push_str(&format!(
            "- {}: {}\n",
            terminal::line(&unread.setting),
            terminal::line(&unread.reason)
        ));
        row("not read", &unread.setting, "", "", &unread.reason);
    }
    for matched in &comparison.matched_by_name {
        row(
            "same by name",
            &matched.status,
            &matched.board_status_id,
            &matched.with_status_id,
            "",
        );
    }
    text.push_str("\nNot compared:\n");
    for what in &comparison.not_compared {
        text.push_str(&format!("- {}\n", terminal::line(what)));
        row("not compared", what, "", "", "");
    }
    text.push_str(&format!("\nCompared: {}\n", comparison.compared.join(", ")));
    if !comparison.matched_by_name.is_empty() {
        let matched: Vec<String> = comparison
            .matched_by_name
            .iter()
            .map(|m| {
                format!(
                    "{} ({} and {})",
                    terminal::line(&m.status),
                    m.board_status_id,
                    m.with_status_id
                )
            })
            .collect();
        text.push_str(&format!(
            "Same by name and category, under different IDs: {}\n",
            matched.join(", ")
        ));
    }
    text.push_str("\nWhat counts as the same:\n");
    for rule in &comparison.matching {
        text.push_str(&format!("- {rule}\n"));
    }

    let table = Table::new(["RESULT", "SETTING", "BOARD", "WITH", "NOTE"]).rows(rows);
    Listing::new(table).text(text)
}

/// Fetches and displays the epics on a board.
async fn run_board_epics(
    client: &AtlassianClient,
    board_id: u64,
    done: Option<bool>,
    limit: u32,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let epics = client.get_board_epics(board_id, done, limit).await?;
    write_listing(&epics, output, out, || epics_listing(&epics))
}

/// Moves issues from a board's backlog onto the board and reports the result.
async fn run_board_add(
    client: &AtlassianClient,
    board_id: u64,
    issues: &[String],
    position: Option<&RankPosition>,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let refs: Vec<&str> = issues.iter().map(String::as_str).collect();
    let results = client
        .move_issues_to_board(board_id, &refs, position)
        .await?;
    report_issue_results(
        &results,
        output,
        &format!("moved onto board {board_id}"),
        out,
    )
}

/// A board's configuration: `table` shows labelled lines and then the columns
/// as a table, which is what `csv` and `plain` show.
fn board_config_listing(config: &AgileBoardConfig) -> Listing {
    let mut text = format!(
        "Board {}: {}{}\n",
        config.id,
        terminal::line(&config.name),
        config
            .board_type
            .as_deref()
            .map(|t| format!(" ({t})"))
            .unwrap_or_default()
    );
    if let Some(location) = &config.location {
        let kind = location.location_type.as_deref().unwrap_or("location");
        let name = location
            .key
            .as_deref()
            .or(location.name.as_deref())
            .or(location.id.as_deref())
            .unwrap_or("-");
        let name = terminal::line(name);
        text.push_str(&format!("Location:   {kind} {name}\n"));
    }
    if let Some(filter) = &config.filter_id {
        text.push_str(&format!("Filter:     {filter}\n"));
    }
    if let Some(query) = &config.sub_query {
        let query = terminal::indented(query, 12);
        text.push_str(&format!("Sub-query:  {query}\n"));
    }
    if let Some(estimation) = &config.estimation {
        let field = match (&estimation.field_id, &estimation.field_name) {
            (Some(id), Some(name)) => format!(" {id} ({})", terminal::line(name)),
            (Some(id), None) => format!(" {id}"),
            _ => String::new(),
        };
        text.push_str(&format!(
            "Estimation: {}{field}\n",
            estimation.estimation_type
        ));
    }
    if let Some(rank) = config.rank_field_id {
        text.push_str(&format!("Rank field: customfield_{rank}\n"));
    }
    if let Some(constraint) = &config.constraint_type {
        text.push_str(&format!("Limits:     {constraint}\n"));
    }

    let limit = |value: Option<u64>| Cell::optional(value.map(|v| v.to_string()));
    let rows = config.columns.iter().map(|column| {
        let statuses: Vec<String> = column.statuses.iter().map(status_label).collect();
        vec![
            Cell::new(&column.name),
            limit(column.min),
            limit(column.max),
            Cell::new(statuses.join(", ")),
        ]
    });
    let table = Table::new(["COLUMN", "MIN", "MAX", "STATUSES"]).rows(rows);
    if !config.columns.is_empty() {
        text.push('\n');
        text.push_str(&table.text());
    }
    Listing::new(table).text(text)
}

/// A column status as `Name (ID)`, or the bare ID when it has no name.
fn status_label(status: &AgileBoardColumnStatus) -> String {
    match &status.name {
        Some(name) => format!("{name} ({})", status.id),
        None => status.id.clone(),
    }
}

/// A board's epics as a listing: ID, key, whether done, and the title.
fn epics_listing(epics: &AgileEpicList) -> Listing {
    let rows = epics.epics.iter().map(|epic| {
        vec![
            Cell::new(epic.id.to_string()),
            Cell::new(&epic.key),
            Cell::new(if epic.done { "yes" } else { "no" }),
            Cell::new(epic.title()),
        ]
    });
    Listing::new(Table::new(["ID", "KEY", "DONE", "TITLE"]).rows(rows))
        .empty_text("No epics found.")
        .maybe_note(epics.truncation_note())
}

/// A board's quick filters as a listing.
fn quick_filters_listing(result: &AgileQuickFilterList) -> Listing {
    let rows = result.quick_filters.iter().map(|filter| {
        vec![
            Cell::new(filter.id.to_string()),
            Cell::new(&filter.name),
            Cell::new(&filter.jql),
        ]
    });
    Listing::new(Table::new(["ID", "NAME", "JQL"]).rows(rows))
        .empty_text("No quick filters found.")
        .maybe_note(result.truncation_note())
}

/// A board's versions as a listing.
fn board_versions_listing(result: &AgileBoardVersionList) -> Listing {
    let columns = [
        "ID",
        "PROJECT ID",
        "RELEASED",
        "ARCHIVED",
        "RELEASE DATE",
        "NAME",
    ];
    let yes_no = |value: bool| Cell::new(if value { "yes" } else { "no" });
    let rows = result.versions.iter().map(|version| {
        vec![
            Cell::new(&version.id),
            Cell::optional(version.project_id.as_deref()),
            yes_no(version.released),
            yes_no(version.archived),
            Cell::optional(version.release_date.as_deref()),
            Cell::new(&version.name),
        ]
    });
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No versions found.")
        .maybe_note(result.truncation_note())
}

/// A board's projects as a listing.
fn board_projects_listing(result: &JiraProjectList) -> Listing {
    let rows = result.projects.iter().map(|project| {
        vec![
            Cell::new(&project.id),
            Cell::new(&project.key),
            Cell::optional(project.project_type.as_deref()),
            Cell::new(&project.name),
        ]
    });
    Listing::new(Table::new(["ID", "KEY", "TYPE", "NAME"]).rows(rows))
        .empty_text("No projects found.")
        .maybe_note(result.truncation_note())
}

/// The boards as a listing.
fn boards_listing(result: &AgileBoardList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("TYPE"),
        Column::new("PROJECT"),
        Column::new("NAME"),
    ];
    let rows = result.boards.iter().map(|board| {
        vec![
            Cell::new(board.id.to_string()),
            Cell::new(&board.board_type),
            Cell::optional(board.project_key.as_deref()),
            Cell::new(&board.name),
        ]
    });
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No boards found.")
        .maybe_note(result.truncation_note())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{
        AgileBoard, AgileBoardColumn, AgileBoardConfigLocation, AgileBoardEstimation, AgileEpic,
        JiraIssue, JiraSearchResult,
    };
    use crate::cli::atlassian::format::Columnar;

    fn sample_board(id: u64, name: &str, board_type: &str, project: Option<&str>) -> AgileBoard {
        AgileBoard {
            id,
            name: name.to_string(),
            board_type: board_type.to_string(),
            project_key: project.map(String::from),
            project_id: None,
        }
    }

    fn sample_issue(
        key: &str,
        summary: &str,
        status: Option<&str>,
        assignee: Option<&str>,
    ) -> JiraIssue {
        JiraIssue {
            parent: None,
            key: key.to_string(),
            summary: summary.to_string(),
            description_adf: None,
            status: status.map(String::from),
            issue_type: None,
            assignee: assignee.map(String::from),
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![],
        }
    }

    // ── print_boards ───────────────────────────────────────────────

    #[test]
    fn boards_listing_without_boards() {
        let result = AgileBoardList {
            boards: vec![],
            total: 0,
            has_more: false,
        };
        let listing = boards_listing(&result);
        assert_eq!(listing.table_view(), "No boards found.\n");
        assert_eq!(listing.csv_view(), "\"ID\",TYPE,PROJECT,NAME\r\n");
    }

    #[test]
    fn boards_listing_orders_its_columns() {
        let result = AgileBoardList {
            boards: vec![
                sample_board(1, "PROJ Board", "scrum", Some("PROJ")),
                sample_board(2, "Kanban", "kanban", None),
            ],
            total: 2,
            has_more: false,
        };
        assert_eq!(
            boards_listing(&result).csv_view(),
            "\"ID\",TYPE,PROJECT,NAME\r\n1,scrum,PROJ,PROJ Board\r\n2,kanban,,Kanban\r\n"
        );
    }

    #[test]
    fn boards_listing_notes_further_boards() {
        let result = AgileBoardList {
            boards: vec![sample_board(1, "Board", "scrum", Some("PROJ"))],
            total: 100,
            has_more: true,
        };
        let (_, notes) = boards_listing(&result).rendered(Columnar::Csv);
        assert!(notes.starts_with("Showing 1 of 100 boards."), "{notes}");
    }

    // ── board issue listings ────────────────────────────────────────

    #[test]
    fn board_issue_listing_empty() {
        let result = JiraSearchResult {
            issues: vec![],
            total: 0,
            has_more: false,
        };
        assert_eq!(
            issue_listing(&result, &[]).table_view(),
            "No issues found.\n"
        );
    }

    #[test]
    fn board_issue_listing_with_data() {
        let result = JiraSearchResult {
            issues: vec![
                sample_issue("PROJ-1", "Fix login", Some("Open"), Some("Alice")),
                sample_issue("PROJ-2", "Add feature", None, None),
            ],
            total: 2,
            has_more: false,
        };
        assert_eq!(
            issue_listing(&result, &[]).plain_view(),
            "PROJ-1\tOpen\tAlice\tFix login\nPROJ-2\t\t\tAdd feature\n"
        );
    }

    #[test]
    fn board_issue_listing_with_pagination() {
        let result = JiraSearchResult {
            issues: vec![sample_issue("PROJ-1", "Issue", Some("Open"), None)],
            total: 50,
            has_more: false,
        };
        let table = issue_listing(&result, &[]).table_view();
        assert!(table.contains("\nShowing 1 of 50 "), "{table}");
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn board_command_list_variant() {
        let cmd = BoardCommand {
            command: BoardSubcommands::List(ListCommand {
                project: None,
                r#type: None,
                name: None,
                limit: 50,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, BoardSubcommands::List(_)));
    }

    #[test]
    fn board_command_issues_variant() {
        let cmd = BoardCommand {
            command: BoardSubcommands::Issues(IssuesCommand {
                board_id: 1,
                jql: None,
                limit: 50,
                fields: vec![],
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, BoardSubcommands::Issues(_)));
    }

    #[test]
    fn list_command_with_filters() {
        let cmd = ListCommand {
            project: Some("PROJ".to_string()),
            r#type: Some("scrum".to_string()),
            name: None,
            limit: 25,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.project.as_deref(), Some("PROJ"));
        assert_eq!(cmd.r#type.as_deref(), Some("scrum"));
    }

    #[test]
    fn issues_command_with_jql() {
        let cmd = IssuesCommand {
            board_id: 42,
            jql: Some("status = Open".to_string()),
            limit: 10,
            fields: vec![],
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.board_id, 42);
        assert_eq!(cmd.jql.as_deref(), Some("status = Open"));
    }

    // ── run_list_boards / run_board_issues ─────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_list_boards_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{
                        "id": 1, "name": "Board", "type": "scrum",
                        "location": {"projectKey": "PROJ"}
                    }],
                    "total": 1, "isLast": true
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_list_boards(&client, None, None, None, 50, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_list_boards_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_boards(
            &client,
            Some("PROJ"),
            Some("scrum"),
            None,
            50,
            &OutputFormat::Json
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_list_boards_sends_a_trimmed_type_list() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("type", "scrum,kanban"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_list_boards(
            &client,
            None,
            Some("scrum, kanban"),
            None,
            50,
            &OutputFormat::Json,
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn board_list_command_sends_the_name_flag() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .and(wiremock::matchers::query_param("name", "Team Board"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0, "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        BoardCommand::try_parse_from(["board", "list", "--name", "Team Board"])
            .unwrap()
            .execute()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_list_boards_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_boards(&client, None, None, None, 50, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn run_board_issues_requests_selected_fields() {
        let server = wiremock::MockServer::start().await;
        // A system field ID is checked against the site's field list.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "duedate", "name": "Due date", "custom": false}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/software/1.0/board/3/issue"))
            .and(wiremock::matchers::query_param(
                "fields",
                "summary,status,issuetype,assignee,priority,labels,duedate",
            ))
            .and(wiremock::matchers::query_param("expand", "names"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {"summary": "S", "duedate": "2027-01-31"}
                    }],
                    "names": {"duedate": "Due date"},
                    "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_board_issues(
            &client,
            3,
            None,
            50,
            &["duedate".to_string()],
            &OutputFormat::Table,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_board_issues_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/software/1.0/board/1/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [],
                    "total": 0
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_board_issues(&client, 1, None, 50, &[], &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_board_backlog_lists_the_backlog() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/board/1/backlog",
            ))
            .and(wiremock::matchers::query_param("jql", "type = Bug"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{"key": "PROJ-1", "fields": {"summary": "One"}}],
                    "isLast": true
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        for output in [OutputFormat::Table, OutputFormat::Json] {
            run_board_backlog(&client, 1, Some("type = Bug"), 50, &output)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn run_board_backlog_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/board/9/backlog",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let err = run_board_backlog(
            &mock_client(&server.uri()),
            9,
            None,
            50,
            &OutputFormat::Table,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    async fn mount_config(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/configuration"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 3,
                    "name": "Team board",
                    "type": "scrum",
                    "location": {"type": "project", "key": "PROJ"},
                    "filter": {"id": "10002"},
                    "columnConfig": {
                        "columns": [
                            {"name": "To Do", "statuses": [{"id": "10010"}]},
                            {"name": "In Progress", "max": 3, "statuses": [{"id": "10011"}, {"id": "10012"}]}
                        ],
                        "constraintType": "issueCount"
                    },
                    "estimation": {"type": "field",
                                   "field": {"fieldId": "customfield_10016", "displayName": "Story Points"}},
                    "ranking": {"rankCustomFieldId": 10019}
                })),
            )
            .mount(server)
            .await;
        // Status 10012 is not in Jira's status list.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/status"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "10010", "name": "To Do", "statusCategory": {"key": "new"}},
                    {"id": "10011", "name": "In Progress",
                     "statusCategory": {"key": "indeterminate"}}
                ])),
            )
            .mount(server)
            .await;
    }

    fn bare_status(id: &str) -> AgileBoardColumnStatus {
        AgileBoardColumnStatus {
            id: id.into(),
            name: None,
            category: None,
        }
    }

    #[tokio::test]
    async fn run_board_config_prints_the_configuration() {
        let server = wiremock::MockServer::start().await;
        mount_config(&server).await;

        let mut out = Vec::new();
        run_board_config(
            &mock_client(&server.uri()),
            3,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Board 3: Team board (scrum)\n\
             Location:   project PROJ\n\
             Filter:     10002\n\
             Estimation: field customfield_10016 (Story Points)\n\
             Rank field: customfield_10019\n\
             Limits:     issueCount\n\
             \n\
             COLUMN       MIN  MAX  STATUSES\n\
             -----------  ---  ---  --------\n\
             To Do        -    -    To Do (10010)\n\
             In Progress  -    3    In Progress (10011), 10012\n"
        );
    }

    #[tokio::test]
    async fn run_board_config_writes_yaml() {
        let server = wiremock::MockServer::start().await;
        mount_config(&server).await;

        let mut out = Vec::new();
        run_board_config(
            &mock_client(&server.uri()),
            3,
            &OutputFormat::Yaml,
            &mut out,
        )
        .await
        .unwrap();
        let yaml = String::from_utf8(out).unwrap();
        assert!(yaml.contains("rank_field_id: 10019"), "{yaml}");
        assert!(yaml.contains("statuses:"), "{yaml}");
        assert!(yaml.contains("name: In Progress"), "{yaml}");
        assert!(yaml.contains("category: indeterminate"), "{yaml}");
    }

    #[test]
    fn write_board_config_sizes_columns_by_characters_and_limits() {
        let config = AgileBoardConfig {
            id: 5,
            name: "Wide".into(),
            board_type: None,
            location: None,
            filter_id: None,
            sub_query: None,
            columns: vec![AgileBoardColumn {
                name: "Готово".into(),
                statuses: vec![bare_status("1")],
                min: None,
                max: Some(1000),
            }],
            constraint_type: None,
            estimation: None,
            rank_field_id: None,
        };
        let listing = board_config_listing(&config);
        assert_eq!(
            listing.csv_view(),
            "COLUMN,MIN,MAX,STATUSES\r\nГотово,,1000,1\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "Board 5: Wide\n\
             \n\
             COLUMN  MIN  MAX   STATUSES\n\
             ------  ---  ----  --------\n\
             Готово  -    1000  1\n"
        );
    }

    #[test]
    fn write_board_config_prints_only_what_jira_returned() {
        let config = AgileBoardConfig {
            id: 5,
            name: "Bare".into(),
            board_type: None,
            location: None,
            filter_id: None,
            sub_query: Some("resolution = EMPTY".into()),
            columns: vec![],
            constraint_type: None,
            estimation: None,
            rank_field_id: None,
        };
        assert_eq!(
            board_config_listing(&config).table_view(),
            "Board 5: Bare\nSub-query:  resolution = EMPTY\n"
        );
    }

    fn bare_config() -> AgileBoardConfig {
        AgileBoardConfig {
            id: 5,
            name: "Bare".into(),
            board_type: None,
            location: None,
            filter_id: None,
            sub_query: None,
            columns: vec![],
            constraint_type: None,
            estimation: None,
            rank_field_id: None,
        }
    }

    fn estimation_line(field_id: Option<&str>, field_name: Option<&str>) -> String {
        let config = AgileBoardConfig {
            estimation: Some(AgileBoardEstimation {
                estimation_type: if field_id.is_some() {
                    "field"
                } else {
                    "issueCount"
                }
                .into(),
                field_id: field_id.map(Into::into),
                field_name: field_name.map(Into::into),
            }),
            ..bare_config()
        };
        board_config_listing(&config)
            .table_view()
            .lines()
            .nth(1)
            .unwrap()
            .to_string()
    }

    #[test]
    fn write_board_config_names_the_estimation_field_it_has() {
        assert_eq!(
            estimation_line(Some("customfield_1"), Some("Story Points")),
            "Estimation: field customfield_1 (Story Points)"
        );
        assert_eq!(
            estimation_line(Some("customfield_1"), None),
            "Estimation: field customfield_1"
        );
        assert_eq!(estimation_line(None, None), "Estimation: issueCount");
    }

    #[test]
    fn write_board_config_names_the_location_by_key_then_name_then_id() {
        let location_line = |location: AgileBoardConfigLocation| {
            let config = AgileBoardConfig {
                location: Some(location),
                ..bare_config()
            };
            board_config_listing(&config)
                .table_view()
                .lines()
                .nth(1)
                .unwrap()
                .to_string()
        };
        let location =
            |kind: Option<&str>, key: Option<&str>, name: Option<&str>, id: Option<&str>| {
                AgileBoardConfigLocation {
                    location_type: kind.map(Into::into),
                    key: key.map(Into::into),
                    name: name.map(Into::into),
                    id: id.map(Into::into),
                }
            };
        assert_eq!(
            location_line(location(
                Some("project"),
                Some("PROJ"),
                Some("Project"),
                Some("1")
            )),
            "Location:   project PROJ"
        );
        assert_eq!(
            location_line(location(Some("user"), None, Some("Alice"), Some("1"))),
            "Location:   user Alice"
        );
        assert_eq!(
            location_line(location(None, None, None, Some("10010"))),
            "Location:   location 10010"
        );
        assert_eq!(
            location_line(location(None, None, None, None)),
            "Location:   location -"
        );
    }

    fn epic(id: u64, key: &str, name: Option<&str>, summary: &str, done: bool) -> AgileEpic {
        AgileEpic {
            id,
            key: key.into(),
            name: name.map(String::from),
            summary: Some(summary.into()),
            color: None,
            done,
        }
    }

    #[tokio::test]
    async fn run_board_epics_prints_a_table_from_the_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .and(wiremock::matchers::query_param("done", "false"))
            .and(wiremock::matchers::query_param("maxResults", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": false,
                    "values": [{"id": 11, "key": "PROJ-1", "name": "", "summary": "Checkout",
                                "done": false}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_board_epics(
            &mock_client(&server.uri()),
            3,
            Some(false),
            1,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ID  KEY     DONE  TITLE\n\
             --  ------  ----  -----\n\
             11  PROJ-1  no    Checkout\n\
             \n\
             Showing the first 1 epics; more match. Raise --limit, or pass 0 for all, to see more.\n"
        );
    }

    #[tokio::test]
    async fn run_board_epics_writes_jsonl_and_reports_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [
                        {"id": 11, "key": "PROJ-1", "name": "Checkout", "done": true},
                        {"id": 12, "key": "PROJ-2", "summary": "Search", "done": false}
                    ]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/9/epic"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let mut out = Vec::new();
        run_board_epics(&client, 3, None, 50, &OutputFormat::Jsonl, &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert_eq!(lines[0]["key"], "PROJ-1");
        assert_eq!(lines[0]["done"], true);
        assert_eq!(lines[1]["summary"], "Search");

        let err = run_board_epics(&client, 9, None, 50, &OutputFormat::Table, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[test]
    fn write_epics_sizes_columns_and_says_when_there_are_none() {
        let list = AgileEpicList {
            epics: vec![
                epic(7, "P-1", Some("Ünïcode"), "ignored", true),
                epic(12345, "PROJ-10", None, "By summary", false),
            ],
            total: 2,
            has_more: false,
        };
        let listing = epics_listing(&list);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",KEY,DONE,TITLE\r\n7,P-1,yes,Ünïcode\r\n12345,PROJ-10,no,By summary\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID     KEY      DONE  TITLE\n\
             -----  -------  ----  -----\n\
             7      P-1      yes   Ünïcode\n\
             12345  PROJ-10  no    By summary\n"
        );

        let empty = AgileEpicList {
            epics: vec![],
            total: 0,
            has_more: false,
        };
        assert_eq!(epics_listing(&empty).table_view(), "No epics found.\n");
    }

    #[test]
    fn epics_command_parses_done_and_rejects_anything_but_a_bool() {
        let cmd =
            EpicsCommand::try_parse_from(["epics", "--board-id", "3", "--done", "true"]).unwrap();
        assert_eq!((cmd.board_id, cmd.done, cmd.limit), (3, Some(true), 50));
        let cmd = EpicsCommand::try_parse_from(["epics", "--board-id", "3"]).unwrap();
        assert_eq!(cmd.done, None);
        assert!(
            EpicsCommand::try_parse_from(["epics", "--board-id", "3", "--done", "yes"]).is_err()
        );
    }

    #[tokio::test]
    async fn run_board_add_moves_issues_onto_the_board() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issues": ["PROJ-1", "PROJ-2"],
                "rankBeforeIssue": "PROJ-5"
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_board_add(
            &mock_client(&server.uri()),
            3,
            &["PROJ-1".into(), "PROJ-2".into()],
            Some(&RankPosition::Before("PROJ-5".into())),
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2 issue(s) moved onto board 3.\n"
        );
    }

    #[tokio::test]
    async fn run_board_issues_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/board/999/issue",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_board_issues(&client, 999, None, 50, &[], &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[test]
    fn board_config_keeps_a_long_query_under_its_label() {
        let config = AgileBoardConfig {
            sub_query: Some("a = 1\nRank field: none".into()),
            estimation: Some(AgileBoardEstimation {
                estimation_type: "field".into(),
                field_id: Some("customfield_1".into()),
                field_name: Some("Points\nLimits: none".into()),
            }),
            ..bare_config()
        };
        assert_eq!(
            board_config_listing(&config).table_view(),
            "Board 5: Bare\nSub-query:  a = 1\n            Rank field: none\n\
             Estimation: field customfield_1 (Points Limits: none)\n"
        );
    }

    // ── create, delete and the board's listings ─────────────────────

    async fn mock_get(server: &wiremock::MockServer, at: &str, body: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(at))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn mock_delete(server: &wiremock::MockServer, times: u64) {
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/7"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(times)
            .mount(server)
            .await;
    }

    /// Board 7, a scrum board with one open and one closed sprint of its own
    /// and one of another board.
    async fn scrum_board(server: &wiremock::MockServer) {
        mock_get(
            server,
            "/rest/agile/1.0/board/7",
            serde_json::json!({"id": 7, "name": "Team", "type": "scrum"}),
        )
        .await;
        mock_get(
            server,
            "/rest/agile/1.0/board/7/sprint",
            serde_json::json!({"values": [
                {"id": 1, "name": "Done", "state": "closed", "originBoardId": 7},
                {"id": 2, "name": "Now", "state": "active", "originBoardId": 7},
                {"id": 3, "name": "Theirs", "state": "future", "originBoardId": 8},
            ], "isLast": true}),
        )
        .await;
    }

    async fn delete(
        server: &wiremock::MockServer,
        force: bool,
        dry_run: bool,
        answer: &str,
    ) -> (Result<()>, String) {
        let command = DeleteCommand {
            board_id: 7,
            force,
            dry_run,
        };
        let mut reader = std::io::Cursor::new(answer.as_bytes().to_vec());
        let mut writer = Vec::new();
        let result = command
            .execute_with_io(&mock_client(&server.uri()), &mut reader, &mut writer)
            .await;
        (result, String::from_utf8(writer).unwrap())
    }

    #[tokio::test]
    async fn delete_dry_run_names_the_sprints_it_keeps_and_deletes_nothing() {
        let server = wiremock::MockServer::start().await;
        scrum_board(&server).await;
        mock_delete(&server, 0).await;
        let (result, out) = delete(&server, true, true, "").await;
        result.unwrap();
        assert!(
            out.starts_with("Would delete board 7 (Team, scrum).\n"),
            "{out}"
        );
        assert!(
            out.contains("sprint 2 (Now, active), 1 closed sprint."),
            "{out}"
        );
        assert!(
            out.ends_with(
                "To have one not outlive the board, delete it first (`jira sprint delete`, MCP \
                 `jira_sprint_delete`); closing a sprint keeps it.\n"
            ),
            "{out}"
        );
        assert!(!out.contains("Theirs"), "{out}");
    }

    #[tokio::test]
    async fn delete_confirmed_deletes() {
        let server = wiremock::MockServer::start().await;
        scrum_board(&server).await;
        mock_delete(&server, 1).await;
        let (result, out) = delete(&server, false, false, "y\n").await;
        result.unwrap();
        assert!(out.contains("sprint 2 (Now, active)"), "{out}");
        assert!(out.contains("This cannot be undone. [y/N] "), "{out}");
        assert!(out.ends_with("Deleted board 7.\n"), "{out}");
    }

    #[tokio::test]
    async fn delete_declined_or_unanswered_deletes_nothing() {
        let server = wiremock::MockServer::start().await;
        scrum_board(&server).await;
        mock_delete(&server, 0).await;
        let (result, out) = delete(&server, false, false, "n\n").await;
        result.unwrap();
        assert!(out.ends_with("Cancelled.\n"), "{out}");
        let (result, _) = delete(&server, false, false, "").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn delete_forced_reads_nothing() {
        let server = wiremock::MockServer::start().await;
        mock_delete(&server, 1).await;
        let (result, out) = delete(&server, true, false, "").await;
        result.unwrap();
        assert_eq!(out, "Deleted board 7.\n");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delete_refuses_a_board_that_changed_while_asked() {
        let server = wiremock::MockServer::start().await;
        mock_get(
            &server,
            "/rest/agile/1.0/board/7",
            serde_json::json!({"id": 7, "name": "Team", "type": "scrum"}),
        )
        .await;
        for sprints in [
            serde_json::json!([]),
            serde_json::json!([{"id": 4, "name": "New", "state": "future", "originBoardId": 7}]),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/agile/1.0/board/7/sprint"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"values": sprints, "isLast": true})),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        mock_delete(&server, 0).await;
        let (result, _) = delete(&server, false, false, "y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("the sprints created on it changed"), "{err}");
    }

    #[tokio::test]
    async fn delete_reads_no_sprints_of_a_kanban_board() {
        let server = wiremock::MockServer::start().await;
        mock_get(
            &server,
            "/rest/agile/1.0/board/7",
            serde_json::json!({"id": 7, "name": "Flow", "type": "kanban"}),
        )
        .await;
        let (result, out) = delete(&server, false, true, "").await;
        result.unwrap();
        assert!(!out.contains("sprint"), "{out}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delete_refuses_what_it_cannot_or_should_not_delete() {
        for (status, body, why) in [
            (
                200,
                serde_json::json!({"id": 7, "name": "T", "type": "simple"}),
                "team-managed project",
            ),
            (
                200,
                serde_json::json!({"id": 8, "name": "T", "type": "kanban"}),
                "with board 8",
            ),
            (
                404,
                serde_json::json!({}),
                "does not exist, or you cannot see it",
            ),
            // A scrum board whose sprints cannot be read: the mock has none.
            (
                200,
                serde_json::json!({"id": 7, "name": "T", "type": "scrum"}),
                "Could not read the sprints of board 7",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/agile/1.0/board/7"))
                .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(body))
                .mount(&server)
                .await;
            mock_delete(&server, 0).await;
            let (result, _) = delete(&server, false, false, "y\n").await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn delete_takes_only_the_url_of_the_board_itself() {
        let parse = |board: &str| DeleteCommand::try_parse_from(["delete", "--board-id", board]);
        let board = "https://example.atlassian.net/jira/software/projects/P/boards/7";
        assert_eq!(parse(board).unwrap().board_id, 7);
        assert_eq!(parse("7").unwrap().board_id, 7);
        for inside in [
            format!("{board}?selectedIssue=P-1"),
            format!("{board}/reports/burndown"),
        ] {
            let message = parse(&inside).err().unwrap().to_string();
            assert!(message.contains("not the board's own URL"), "{message}");
        }
    }

    fn create_command(dry_run: bool) -> CreateCommand {
        CreateCommand {
            name: "Team".to_string(),
            r#type: BoardType::Kanban,
            filter_id: "5".to_string(),
            project: Some("PROJ".to_string()),
            user: false,
            dry_run,
            output: OutputFormat::Table,
        }
    }

    #[tokio::test]
    async fn create_prints_the_board() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 9, "name": "Team", "type": "kanban"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        create_command(false)
            .execute_with(&mock_client(&server.uri()), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("kanban") && out.contains("Team"), "{out}");
    }

    #[tokio::test]
    async fn create_dry_run_prints_the_board_and_posts_nothing() {
        let server = wiremock::MockServer::start().await;
        mock_get(
            &server,
            "/rest/api/3/filter/5",
            serde_json::json!({"id": "5", "name": "f", "jql": ""}),
        )
        .await;
        mock_get(
            &server,
            "/rest/api/3/project/PROJ",
            serde_json::json!({"id": "1", "key": "PROJ"}),
        )
        .await;
        let mut out = Vec::new();
        // The board listing has no mock, so the name goes unchecked.
        create_command(true)
            .execute_with(&mock_client(&server.uri()), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("Would create board Team.\n"), "{out}");
        assert!(out.contains("Location:    project PROJ\n"), "{out}");
        assert!(
            out.contains("Not checked: whether a board has this name"),
            "{out}"
        );
    }

    #[test]
    fn create_takes_one_location_and_only_the_types_jira_creates() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["create", "--name", "n", "--filter-id", "5"];
            argv.extend(extra);
            CreateCommand::try_parse_from(argv)
        };
        assert_eq!(
            parse(&["--type", "scrum", "--user"])
                .unwrap()
                .new_board()
                .location,
            Some(BoardLocation::User)
        );
        assert_eq!(
            parse(&["--type", "kanban"]).unwrap().new_board().location,
            None
        );
        assert!(parse(&["--type", "simple"]).is_err());
        assert!(parse(&[]).is_err());
        assert!(parse(&["--type", "scrum", "--user", "--project", "P"]).is_err());
    }

    #[tokio::test]
    async fn the_board_listings_print_their_rows() {
        let server = wiremock::MockServer::start().await;
        mock_get(
            &server,
            "/rest/agile/1.0/board/7/quickfilter",
            serde_json::json!({"values": [{"id": 1, "name": "Mine", "jql": "a = b"}],
                               "isLast": true}),
        )
        .await;
        mock_get(
            &server,
            "/rest/agile/1.0/board/7/version",
            serde_json::json!({"values": [{"id": 2, "projectId": 3, "name": "1.0",
                               "released": true}], "isLast": true}),
        )
        .await;
        mock_get(
            &server,
            "/rest/agile/1.0/board/7/project",
            serde_json::json!({"values": [{"id": "3", "key": "P", "name": "Proj"}],
                               "isLast": true}),
        )
        .await;
        let client = mock_client(&server.uri());

        let mut out = Vec::new();
        QuickFiltersCommand {
            board_id: 7,
            limit: 50,
            output: OutputFormat::Csv,
        }
        .execute_with(&client, &mut out)
        .await
        .unwrap();
        VersionsCommand {
            board_id: 7,
            released: None,
            limit: 50,
            output: OutputFormat::Csv,
        }
        .execute_with(&client, &mut out)
        .await
        .unwrap();
        ProjectsCommand {
            board_id: 7,
            limit: 50,
            output: OutputFormat::Csv,
        }
        .execute_with(&client, &mut out)
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\"ID\",NAME,JQL\r\n1,Mine,a = b\r\n\
             \"ID\",PROJECT ID,RELEASED,ARCHIVED,RELEASE DATE,NAME\r\n2,3,yes,no,,1.0\r\n\
             \"ID\",KEY,TYPE,NAME\r\n3,P,,Proj\r\n"
        );
    }

    /// Boards 1 and 2, which differ in a column's limit and name one status
    /// each by another ID, and board 3, whose quick filters cannot be read.
    async fn boards_to_compare() -> wiremock::MockServer {
        use crate::test_support::board_compare::{config, mount_board, mount_statuses};

        let server = wiremock::MockServer::start().await;
        mount_statuses(&server).await;
        mount_board(&server, 1, config(1), serde_json::json!([])).await;
        let mut other = config(2);
        other["columnConfig"]["columns"][0]["statuses"] = serde_json::json!([{"id": "11"}]);
        other["columnConfig"]["columns"][0]["max"] = serde_json::json!(4);
        mount_board(&server, 2, other, serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/agile/1.0/board/3/configuration",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(config(3)))
            .mount(&server)
            .await;
        server
    }

    async fn compared(server: &wiremock::MockServer, with: u64, output: OutputFormat) -> String {
        let mut out = Vec::new();
        run_board_compare(&mock_client(&server.uri()), 1, with, &output, &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn run_board_compare_shows_differences_and_what_was_not_compared() {
        let server = boards_to_compare().await;
        let table = compared(&server, 2, OutputFormat::Table).await;
        for line in [
            "Board 1: Board 1 (scrum)\n",
            "Result: the boards differ\n",
            "- maximum of column \"To Do\"\n    board 1: (none)\n    board 2: 4\n",
            "Not compared:\n- not in Jira's public API: swimlanes",
            "Compared: board type, columns, status mapping",
            "Same by name and category, under different IDs: To Do (1 and 11)\n",
            "What counts as the same:\n",
        ] {
            assert!(table.contains(line), "{line:?}: {table}");
        }
        let csv = compared(&server, 2, OutputFormat::Csv).await;
        let mut lines = csv.lines();
        assert_eq!(
            lines.next(),
            Some("RESULT,SETTING,BOARD,WITH,NOTE"),
            "{csv}"
        );
        assert_eq!(
            lines.next(),
            Some("outcome,different,1,2,the boards differ"),
            "{csv}"
        );
        assert!(csv.contains("same by name,To Do,1,11,"), "{csv}");
        let plain = compared(&server, 2, OutputFormat::Plain).await;
        assert!(plain.starts_with("outcome\tdifferent\t1\t2\t"), "{plain}");
        assert!(plain.contains("same by name\tTo Do\t1\t11\t"), "{plain}");
        let json = compared(&server, 2, OutputFormat::Jsonl).await;
        assert_eq!(json.lines().count(), 1, "{json}");
        assert!(json.contains("\"result\":\"different\""), "{json}");
        assert!(json.contains("\"not_compared\":["), "{json}");
    }

    #[tokio::test]
    async fn run_board_compare_never_shows_an_unread_setting_as_the_same() {
        let server = boards_to_compare().await;
        let table = compared(&server, 3, OutputFormat::Table).await;
        assert!(table.contains("Result: incomplete"), "{table}");
        assert!(!table.contains("Differences:"), "{table}");
        assert!(
            table.contains("Could not be compared:\n- quick filters of board 3: "),
            "{table}"
        );
        let csv = compared(&server, 3, OutputFormat::Csv).await;
        assert!(
            csv.contains("not read,quick filters of board 3,,,"),
            "{csv}"
        );
        assert!(csv.contains("not compared,"), "{csv}");
        assert!(csv.contains("outcome,incomplete,1,3,"), "{csv}");
    }

    #[test]
    fn a_comparison_with_no_differences_still_has_rows_and_says_so() {
        use crate::atlassian::jira_board_compare::ComparedBoard;

        let board = |id| ComparedBoard {
            id,
            name: "B".to_string(),
            board_type: None,
            filter_id: None,
        };
        let mut comparison = BoardComparison {
            result: ComparisonResult::NoDifferencesInComparedSettings,
            board: board(1),
            with: board(2),
            not_read: Vec::new(),
            not_compared: vec!["swimlanes".to_string()],
            compared: vec!["columns"],
            matching: Vec::new(),
            matched_by_name: Vec::new(),
            differences: Vec::new(),
        };
        let listing = board_comparison_listing(&comparison);
        assert!(listing
            .table_view()
            .contains("Result: no difference in the settings compared; those not compared may"));
        assert!(listing.plain_view().contains("not compared\tswimlanes"));
        assert!(listing
            .plain_view()
            .starts_with("outcome\tno_differences_in_compared_settings\t1\t2\t"));

        comparison.result = ComparisonResult::Different;
        comparison.not_read = vec![crate::atlassian::jira_board_compare::UnreadSetting {
            setting: "rank field".to_string(),
            reason: "not reported".to_string(),
        }];
        assert!(board_comparison_listing(&comparison)
            .table_view()
            .contains("Result: the boards differ, and some settings could not be compared"));
    }

    #[test]
    fn compare_takes_each_board_by_id_or_url() {
        let url = "https://example.atlassian.net/jira/software/projects/P/boards/7";
        let cmd =
            CompareCommand::try_parse_from(["compare", "--board-id", "3", "--with", url]).unwrap();
        assert_eq!((cmd.board_id, cmd.with), (3, 7));
        assert!(CompareCommand::try_parse_from(["compare", "--board-id", "3"]).is_err());
    }
}
