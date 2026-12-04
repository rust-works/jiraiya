//! CLI commands for JIRA agile sprints.

use std::io::Write;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{AgileSprint, AgileSprintList};
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, Column, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::rank::{parse_issue_list, report_issue_results};
use crate::cli::atlassian::jira::search::{issue_listing, resolve_selected_fields, selected_ids};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_println, safe_writeln};

/// Manages JIRA agile sprints.
#[derive(Parser)]
pub struct SprintCommand {
    /// The sprint subcommand to execute.
    #[command(subcommand)]
    pub command: SprintSubcommands,
}

/// Sprint subcommands.
#[derive(Subcommand)]
pub enum SprintSubcommands {
    /// Lists sprints for a board (mirrors the `jira_sprint_list` MCP tool).
    List(ListCommand),
    /// Shows one sprint (mirrors the `jira_sprint_read` MCP tool).
    Read(ReadCommand),
    /// Lists issues in a sprint (mirrors the `jira_sprint_issues` MCP tool).
    Issues(IssuesCommand),
    /// Adds issues to a sprint (mirrors the `jira_sprint_add` MCP tool).
    Add(AddCommand),
    /// Creates a new sprint (mirrors the `jira_sprint_create` MCP tool).
    Create(CreateCommand),
    /// Updates an existing sprint (mirrors the `jira_sprint_update` MCP tool).
    Update(UpdateCommand),
    /// Deletes a sprint (mirrors the `jira_sprint_delete` MCP tool).
    Delete(DeleteCommand),
}

impl SprintCommand {
    /// Executes the sprint command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            SprintSubcommands::List(cmd) => cmd.execute().await,
            SprintSubcommands::Read(cmd) => cmd.execute().await,
            SprintSubcommands::Issues(cmd) => cmd.execute().await,
            SprintSubcommands::Add(cmd) => cmd.execute().await,
            SprintSubcommands::Create(cmd) => cmd.execute().await,
            SprintSubcommands::Update(cmd) => cmd.execute().await,
            SprintSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists sprints for a board.
#[derive(Parser)]
pub struct ListCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Filter by sprint state: `active`, `future` or `closed`, or a
    /// comma-separated list (e.g. `active,future`).
    #[arg(long)]
    pub state: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays sprints.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_sprints(
            &client,
            self.board_id,
            self.state.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Shows one sprint.
#[derive(Parser)]
pub struct ReadCommand {
    /// Sprint ID. Also takes a URL with `?sprint=`.
    #[arg(long, value_parser = pasted_url::sprint_id)]
    pub sprint_id: u64,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ReadCommand {
    /// Fetches and displays the sprint.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_read_sprint(
            &client,
            self.sprint_id,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Lists issues in a sprint.
#[derive(Parser)]
pub struct IssuesCommand {
    /// Sprint ID. Also takes a URL with `?sprint=`.
    #[arg(long, value_parser = pasted_url::sprint_id)]
    pub sprint_id: u64,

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
    /// Fetches and displays sprint issues.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_sprint_issues(
            &client,
            self.sprint_id,
            self.jql.as_deref(),
            self.limit,
            &self.fields,
            &self.output,
        )
        .await
    }
}

/// Adds issues to a sprint.
#[derive(Parser)]
pub struct AddCommand {
    /// Sprint ID. Also takes a URL with `?sprint=`.
    #[arg(long, value_parser = pasted_url::sprint_id)]
    pub sprint_id: u64,

    /// Comma-separated issue keys (e.g., "PROJ-1,PROJ-2"), sent 50 per request.
    /// Each may be an issue URL.
    #[arg(long, value_parser = pasted_url::issue_keys)]
    pub issues: String,

    /// Output format for the per-issue results.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl AddCommand {
    /// Parses issue keys and adds them to the sprint.
    pub async fn execute(self) -> Result<()> {
        let keys = parse_issue_list(&self.issues)?;
        let (client, _instance_url) = create_client()?;
        run_add_to_sprint(
            &client,
            self.sprint_id,
            &keys,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Creates a new sprint on a board.
#[derive(Parser)]
pub struct CreateCommand {
    /// Board ID to create the sprint on. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Sprint name.
    #[arg(long)]
    pub name: String,

    /// Start date (ISO 8601, e.g., "2026-05-01").
    #[arg(long)]
    pub start_date: Option<String>,

    /// End date (ISO 8601, e.g., "2026-05-14").
    #[arg(long)]
    pub end_date: Option<String>,

    /// Sprint goal.
    #[arg(long)]
    pub goal: Option<String>,
}

impl CreateCommand {
    /// Creates the sprint.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_create_sprint(
            &client,
            self.board_id,
            &self.name,
            self.start_date.as_deref(),
            self.end_date.as_deref(),
            self.goal.as_deref(),
        )
        .await
    }
}

/// Updates an existing sprint.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Sprint ID. Also takes a URL with `?sprint=`.
    #[arg(long, value_parser = pasted_url::sprint_id)]
    pub sprint_id: u64,

    /// New sprint name.
    #[arg(long)]
    pub name: Option<String>,

    /// New state (e.g., "active", "closed").
    #[arg(long)]
    pub state: Option<String>,

    /// New start date (ISO 8601).
    #[arg(long)]
    pub start_date: Option<String>,

    /// New end date (ISO 8601).
    #[arg(long)]
    pub end_date: Option<String>,

    /// New sprint goal.
    #[arg(long)]
    pub goal: Option<String>,
}

impl UpdateCommand {
    /// Updates the sprint.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_update_sprint(
            &client,
            self.sprint_id,
            self.name.as_deref(),
            self.state.as_deref(),
            self.start_date.as_deref(),
            self.end_date.as_deref(),
            self.goal.as_deref(),
        )
        .await
    }
}

/// Deletes a sprint.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Sprint ID. Also takes a URL with `?sprint=`.
    #[arg(long, value_parser = pasted_url::sprint_id)]
    pub sprint_id: u64,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the sprint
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
        if !self.force || self.dry_run {
            // Read the sprint first, so the prompt and the dry run name it and
            // a missing ID fails here (rust-works/jiraiya#490).
            let target = client.sprint_delete_target(self.sprint_id).await?;
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");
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
            // Nothing is deleted if it changed while the question waited
            // (rust-works/jiraiya#728).
            target.recheck(client.sprint_delete_target(self.sprint_id).await)?;
        }

        client.delete_sprint(self.sprint_id).await?;
        safe_writeln!(writer, "Deleted sprint {}.", self.sprint_id)?;
        Ok(())
    }
}

/// Fetches and displays sprints for a board.
async fn run_list_sprints(
    client: &AtlassianClient,
    board_id: u64,
    state: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.get_sprints(board_id, state, limit).await?;
    print_listing(&result, output, || sprints_listing(&result))
}

/// Fetches and displays one sprint.
async fn run_read_sprint(
    client: &AtlassianClient,
    sprint_id: u64,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let sprint = client.get_sprint(sprint_id).await?;
    write_listing(&sprint, output, out, || sprint_listing(&sprint))
}

/// One sprint: labelled lines in `table`, and a row per field in `csv` and
/// `plain`.
fn sprint_listing(sprint: &AgileSprint) -> Listing {
    let start = sprint.start_date.as_deref();
    let end = sprint.end_date.as_deref();
    let goal = sprint.goal.as_deref().filter(|g| !g.is_empty());
    let name = terminal::line(&sprint.name);
    let mut text = format!("Sprint {}: {name}\n", sprint.id);
    text.push_str(&format!("State: {}\n", sprint.state));
    text.push_str(&format!("Start: {}\n", start.unwrap_or("-")));
    text.push_str(&format!("End:   {}\n", end.unwrap_or("-")));
    if let Some(goal) = goal {
        let goal = terminal::indented(goal, 7);
        text.push_str(&format!("Goal:  {goal}\n"));
    }
    let id = sprint.id.to_string();
    let mut table = Table::fields([
        ("ID", Cell::new(id)),
        ("Name", Cell::new(&sprint.name)),
        ("State", Cell::new(&sprint.state)),
        ("Start", Cell::optional(start)),
        ("End", Cell::optional(end)),
    ]);
    if let Some(goal) = goal {
        table.push(vec!["Goal".into(), goal.into()]);
    }
    Listing::new(table).text(text)
}

/// Fetches and displays issues in a sprint.
async fn run_sprint_issues(
    client: &AtlassianClient,
    sprint_id: u64,
    jql: Option<&str>,
    limit: u32,
    fields: &[String],
    output: &OutputFormat,
) -> Result<()> {
    let fields = resolve_selected_fields(client, fields).await?;
    let result = client
        .get_sprint_issues(sprint_id, jql, limit, &selected_ids(&fields))
        .await?;
    print_listing(&result, output, || issue_listing(&result, &fields))
}

/// Adds issues to a sprint and reports the result for each issue.
async fn run_add_to_sprint(
    client: &AtlassianClient,
    sprint_id: u64,
    keys: &[String],
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let results = client.add_issues_to_sprint(sprint_id, &key_refs).await?;
    report_issue_results(
        &results,
        output,
        &format!("added to sprint {sprint_id}"),
        out,
    )
}

/// Creates a new sprint on a board.
async fn run_create_sprint(
    client: &AtlassianClient,
    board_id: u64,
    name: &str,
    start_date: Option<&str>,
    end_date: Option<&str>,
    goal: Option<&str>,
) -> Result<()> {
    let sprint = client
        .create_sprint(board_id, name, start_date, end_date, goal)
        .await?;
    let name = terminal::line(&sprint.name);
    safe_println!("Created sprint {name} (id: {}).", sprint.id);
    Ok(())
}

/// Updates an existing sprint.
async fn run_update_sprint(
    client: &AtlassianClient,
    sprint_id: u64,
    name: Option<&str>,
    state: Option<&str>,
    start_date: Option<&str>,
    end_date: Option<&str>,
    goal: Option<&str>,
) -> Result<()> {
    if [name, state, start_date, end_date, goal]
        .iter()
        .all(Option::is_none)
    {
        anyhow::bail!(
            "Nothing to update: pass at least one of --name, --state, --start-date, \
             --end-date, or --goal."
        );
    }
    client
        .update_sprint(sprint_id, name, state, start_date, end_date, goal)
        .await?;
    safe_println!("Updated sprint {sprint_id}.");
    Ok(())
}

/// The sprints as a listing.
fn sprints_listing(result: &AgileSprintList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("STATE"),
        Column::new("START").min_width(10),
        Column::new("END").min_width(10),
        Column::new("NAME"),
    ];
    let rows = result.sprints.iter().map(|sprint| {
        vec![
            Cell::new(sprint.id.to_string()),
            Cell::new(&sprint.state),
            date_cell(sprint.start_date.as_deref()),
            date_cell(sprint.end_date.as_deref()),
            Cell::new(&sprint.name),
        ]
    });
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No sprints found.")
        .maybe_note(result.truncation_note())
}

/// A timestamp: whole in `csv` and `plain`, its date in `table`.
fn date_cell(date: Option<&str>) -> Cell {
    match date {
        Some(whole) => Cell::new(whole).shown_as(format_date(date)),
        None => Cell::optional(date),
    }
}

/// Formats an ISO date string to just the date portion, or "-" if absent.
fn format_date(date: Option<&str>) -> &str {
    match date {
        Some(d) if d.len() >= 10 => &d[..10],
        Some(d) => d,
        None => "-",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{AgileSprint, JiraIssue, JiraSearchResult};

    fn sample_sprint(
        id: u64,
        name: &str,
        state: &str,
        start: Option<&str>,
        end: Option<&str>,
        goal: Option<&str>,
    ) -> AgileSprint {
        AgileSprint {
            id,
            name: name.to_string(),
            state: state.to_string(),
            start_date: start.map(String::from),
            end_date: end.map(String::from),
            goal: goal.map(String::from),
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

    // ── format_date ────────────────────────────────────────────────

    #[test]
    fn format_date_full_iso() {
        assert_eq!(format_date(Some("2026-03-15T10:00:00.000Z")), "2026-03-15");
    }

    #[test]
    fn format_date_just_date() {
        assert_eq!(format_date(Some("2026-03-15")), "2026-03-15");
    }

    #[test]
    fn format_date_short() {
        assert_eq!(format_date(Some("2026")), "2026");
    }

    #[test]
    fn format_date_none() {
        assert_eq!(format_date(None), "-");
    }

    // ── print_sprints ──────────────────────────────────────────────

    #[test]
    fn sprints_listing_without_sprints() {
        let result = AgileSprintList {
            sprints: vec![],
            total: 0,
            has_more: false,
        };
        assert_eq!(sprints_listing(&result).table_view(), "No sprints found.\n");
    }

    #[test]
    fn sprints_listing_shows_dates_whole_in_the_data_formats() {
        let result = AgileSprintList {
            sprints: vec![
                sample_sprint(
                    10,
                    "Sprint 1",
                    "closed",
                    Some("2026-03-01T09:00:00.000Z"),
                    Some("2026-03-14"),
                    Some("MVP"),
                ),
                sample_sprint(11, "Sprint 2", "active", Some("2026-03-15"), None, None),
            ],
            total: 2,
            has_more: false,
        };
        let listing = sprints_listing(&result);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",STATE,START,END,NAME\r\n\
             10,closed,2026-03-01T09:00:00.000Z,2026-03-14,Sprint 1\r\n\
             11,active,2026-03-15,,Sprint 2\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID  STATE   START       END         NAME\n\
             --  ------  ----------  ----------  ----\n\
             10  closed  2026-03-01  2026-03-14  Sprint 1\n\
             11  active  2026-03-15  -           Sprint 2\n"
        );
    }

    #[test]
    fn sprints_listing_notes_further_sprints() {
        let result = AgileSprintList {
            sprints: vec![sample_sprint(10, "Sprint 1", "active", None, None, None)],
            total: 50,
            has_more: true,
        };
        let table = sprints_listing(&result).table_view();
        assert!(table.contains("\n\nShowing 1 of 50 sprints."), "{table}");
    }

    // ── sprint issue listings ───────────────────────────────────────

    #[test]
    fn sprint_issue_listing_empty() {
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
    fn sprint_issue_listing_with_data() {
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
    fn sprint_issue_listing_with_pagination() {
        let result = JiraSearchResult {
            issues: vec![sample_issue("PROJ-1", "Issue", Some("Open"), None)],
            total: 100,
            has_more: false,
        };
        let table = issue_listing(&result, &[]).table_view();
        assert!(table.contains("\nShowing 1 of 100 "), "{table}");
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn sprint_command_list_variant() {
        let cmd = SprintCommand {
            command: SprintSubcommands::List(ListCommand {
                board_id: 1,
                state: None,
                limit: 50,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, SprintSubcommands::List(_)));
    }

    #[test]
    fn sprint_command_issues_variant() {
        let cmd = SprintCommand {
            command: SprintSubcommands::Issues(IssuesCommand {
                sprint_id: 10,
                jql: None,
                limit: 50,
                fields: vec![],
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, SprintSubcommands::Issues(_)));
    }

    #[test]
    fn sprint_command_add_variant() {
        let cmd = SprintCommand {
            command: SprintSubcommands::Add(AddCommand {
                sprint_id: 10,
                issues: "PROJ-1,PROJ-2".to_string(),
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, SprintSubcommands::Add(_)));
    }

    #[test]
    fn list_command_with_state() {
        let cmd = ListCommand {
            board_id: 1,
            state: Some("active".to_string()),
            limit: 25,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.state.as_deref(), Some("active"));
    }

    #[test]
    fn sprint_command_create_variant() {
        let cmd = SprintCommand {
            command: SprintSubcommands::Create(CreateCommand {
                board_id: 1,
                name: "Sprint 5".to_string(),
                start_date: None,
                end_date: None,
                goal: None,
            }),
        };
        assert!(matches!(cmd.command, SprintSubcommands::Create(_)));
    }

    #[test]
    fn sprint_command_update_variant() {
        let cmd = SprintCommand {
            command: SprintSubcommands::Update(UpdateCommand {
                sprint_id: 42,
                name: Some("Updated".to_string()),
                state: None,
                start_date: None,
                end_date: None,
                goal: None,
            }),
        };
        assert!(matches!(cmd.command, SprintSubcommands::Update(_)));
    }

    #[test]
    fn sprint_command_delete_variant() {
        let cmd = SprintCommand {
            command: SprintSubcommands::Delete(DeleteCommand {
                sprint_id: 42,
                force: false,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, SprintSubcommands::Delete(_)));
    }

    #[tokio::test]
    async fn delete_sprint_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            sprint_id: 42,
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Deleted sprint 42."));
    }

    /// A server whose sprint 42 is "Sprint 42", closed, for the read a
    /// delete's prompt and dry run make (rust-works/jiraiya#490).
    async fn server_with_sprint() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/agile/1.0/sprint/42",
            serde_json::json!({"id": 42, "name": "Sprint 42", "state": "closed"}),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn delete_sprint_dry_run_names_the_sprint_and_deletes_nothing() {
        let server = server_with_sprint().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            sprint_id: 42,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(out, "Would delete sprint 42 (Sprint 42, closed).\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a dry run of a sprint that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_sprint_dry_run_of_a_missing_sprint_fails() {
        let server = wiremock::MockServer::start().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            sprint_id: 99999,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Sprint 99999 does not exist"),
            "{err}"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[test]
    fn create_command_all_fields() {
        let cmd = CreateCommand {
            board_id: 1,
            name: "Sprint 5".to_string(),
            start_date: Some("2026-05-01".to_string()),
            end_date: Some("2026-05-14".to_string()),
            goal: Some("Ship v2".to_string()),
        };
        assert_eq!(cmd.board_id, 1);
        assert_eq!(cmd.name, "Sprint 5");
        assert_eq!(cmd.goal.as_deref(), Some("Ship v2"));
    }

    #[test]
    fn update_command_partial_fields() {
        let cmd = UpdateCommand {
            sprint_id: 42,
            name: None,
            state: Some("active".to_string()),
            start_date: None,
            end_date: None,
            goal: Some("New goal".to_string()),
        };
        assert_eq!(cmd.sprint_id, 42);
        assert!(cmd.name.is_none());
        assert_eq!(cmd.state.as_deref(), Some("active"));
    }

    // ── run_* sprint functions ──────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    async fn mount_sprint(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/37"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 37, "state": "active", "name": "Sprint 37",
                    "startDate": "2027-01-04T00:00:00.000Z",
                    "goal": "Ship checkout"
                })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_read_sprint_prints_the_sprint() {
        let server = wiremock::MockServer::start().await;
        mount_sprint(&server).await;

        let mut out = Vec::new();
        run_read_sprint(
            &mock_client(&server.uri()),
            37,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Sprint 37: Sprint 37\n\
             State: active\n\
             Start: 2027-01-04T00:00:00.000Z\n\
             End:   -\n\
             Goal:  Ship checkout\n"
        );
    }

    #[tokio::test]
    async fn run_read_sprint_writes_json() {
        let server = wiremock::MockServer::start().await;
        mount_sprint(&server).await;

        let mut out = Vec::new();
        run_read_sprint(
            &mock_client(&server.uri()),
            37,
            &OutputFormat::Json,
            &mut out,
        )
        .await
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["id"], 37);
        assert_eq!(json["goal"], "Ship checkout");
    }

    #[test]
    fn write_sprint_leaves_out_a_missing_or_empty_goal() {
        for goal in [None, Some("")] {
            let sprint = sample_sprint(
                4,
                "Sprint 4",
                "future",
                None,
                Some("2027-01-18T00:00:00.000Z"),
                goal,
            );
            assert_eq!(
                sprint_listing(&sprint).table_view(),
                "Sprint 4: Sprint 4\n\
                 State: future\n\
                 Start: -\n\
                 End:   2027-01-18T00:00:00.000Z\n"
            );
        }
    }

    #[test]
    fn sprint_listing_shows_a_row_per_field() {
        let sprint = sample_sprint(4, "Sprint 4", "active", None, None, Some("Ship it"));
        let listing = sprint_listing(&sprint);
        assert_eq!(
            listing.csv_view(),
            "FIELD,VALUE\r\nID,4\r\nName,Sprint 4\r\nState,active\r\nStart,\r\nEnd,\r\n\
             Goal,Ship it\r\n"
        );
        assert!(listing.table_view().ends_with("Goal:  Ship it\n"));
    }

    #[tokio::test]
    async fn run_read_sprint_reports_a_missing_sprint() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/9"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let mut out = Vec::new();
        let err = run_read_sprint(
            &mock_client(&server.uri()),
            9,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_list_sprints_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/1/sprint"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": 10, "name": "Sprint 1", "state": "active"}],
                    "isLast": true
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_sprints(&client, 1, None, 50, &OutputFormat::Table)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_sprints_sends_a_trimmed_state_list() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/1/sprint"))
            .and(wiremock::matchers::query_param("state", "active,future"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "isLast": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_list_sprints(&client, 1, Some("active, future"), 50, &OutputFormat::Json)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_list_sprints_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/999/sprint"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_sprints(&client, 999, None, 50, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_sprint_issues_requests_selected_fields() {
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
            .and(wiremock::matchers::path(
                "/rest/software/1.0/sprint/3/issue",
            ))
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
        run_sprint_issues(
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
    async fn run_sprint_issues_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/software/1.0/sprint/10/issue",
            ))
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
            run_sprint_issues(&client, 10, None, 50, &[], &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_add_to_sprint_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"issues": ["PROJ-1", "PROJ-2"]}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let keys = vec!["PROJ-1".to_string(), "PROJ-2".to_string()];
        let mut out = Vec::new();
        run_add_to_sprint(&client, 10, &keys, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2 issue(s) added to sprint 10.\n"
        );
    }

    #[tokio::test]
    async fn run_add_to_sprint_sends_fifty_issues_a_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;

        let keys: Vec<String> = (1..=75).map(|n| format!("PROJ-{n}")).collect();
        let mut out = Vec::new();
        run_add_to_sprint(
            &mock_client(&server.uri()),
            10,
            &keys,
            &OutputFormat::Json,
            &mut out,
        )
        .await
        .unwrap();
        let sizes: Vec<usize> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                body["issues"].as_array().unwrap().len()
            })
            .collect();
        assert_eq!(sizes, [50, 25]);
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["succeeded"], 75);
        assert_eq!(json["issues"][74]["issue"], "PROJ-75");
    }

    #[tokio::test]
    async fn run_add_to_sprint_lists_the_issues_jira_refused() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/10/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(207).set_body_json(serde_json::json!({
                    "entries": [
                        {"issueKey": "PROJ-1", "status": 200},
                        {"issueKey": "PROJ-2", "status": 403, "errors": ["No permission"]}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let keys = vec!["PROJ-1".to_string(), "PROJ-2".to_string()];
        let mut out = Vec::new();
        let err = run_add_to_sprint(
            &mock_client(&server.uri()),
            10,
            &keys,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap_err();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1 issue(s) added to sprint 10.\nPROJ-2: No permission\n"
        );
        assert_eq!(
            err.to_string(),
            "1 of 2 issue(s) were not added to sprint 10"
        );
    }

    #[tokio::test]
    async fn run_add_to_sprint_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/999/issue"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let keys = vec!["PROJ-1".to_string()];
        let err = run_add_to_sprint(&client, 999, &keys, &OutputFormat::Table, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn run_create_sprint_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": 100, "name": "Sprint 5", "state": "future"
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_create_sprint(&client, 1, "Sprint 5", None, None, None)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_create_sprint_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_create_sprint(&client, 1, "Sprint", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn run_update_sprint_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 42, "name": "Updated", "state": "active"
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_update_sprint(&client, 42, Some("Updated"), None, None, None, None)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_update_sprint_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_update_sprint(&client, 999, Some("X"), None, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_update_sprint_without_fields_makes_no_request() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_update_sprint(&client, 42, None, None, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    /// Answering "y" takes the `GuardOutcome::Proceed` arm.
    #[tokio::test]
    async fn delete_sprint_prompt_yes_calls_delete() {
        let server = server_with_sprint().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            sprint_id: 42,
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete sprint 42 (Sprint 42, closed)? [y/N] "));
        assert!(out.contains("Deleted sprint 42."));
    }

    /// Dry-run with a failing writer covers the `?` on the guard call.
    #[tokio::test]
    async fn delete_sprint_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = server_with_sprint().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            sprint_id: 42,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Drives the `Delete` dispatch arm and `DeleteCommand::execute`'s
    /// create_client + stdin/stdout wiring (`--force` skips the prompt).
    #[tokio::test]
    async fn sprint_command_execute_delete_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        SprintCommand {
            command: SprintSubcommands::Delete(DeleteCommand {
                sprint_id: 42,
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// Drives `AddCommand::execute`: the issue list is parsed and sent through
    /// `create_client`, and an empty list fails before any request.
    #[tokio::test]
    async fn sprint_command_execute_add_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/sprint/42/issue"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"issues": ["PROJ-1", "PROJ-2"]}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let add = |issues: &str| SprintCommand {
            command: SprintSubcommands::Add(AddCommand {
                sprint_id: 42,
                issues: issues.to_string(),
                output: OutputFormat::Json,
            }),
        };
        add(" PROJ-1, PROJ-2 ,").execute().await.unwrap();
        let err = add(" , ").execute().await.unwrap_err();
        assert!(err.to_string().contains("No issues given"), "{err}");
    }

    #[test]
    fn sprint_listing_keeps_a_long_goal_under_its_label() {
        let goal = Some("x\rState: closed");
        let sprint = sample_sprint(5, "S\nState: closed", "active", None, None, goal);
        let text = sprint_listing(&sprint).table_view();
        assert!(
            text.starts_with("Sprint 5: S State: closed\nState: active\n"),
            "{text}"
        );
        assert!(text.ends_with("Goal:  x\n       State: closed\n"), "{text}");
    }

    /// rust-works/jiraiya#728: nothing is deleted when the sprint changed while
    /// the question waited.
    #[tokio::test]
    async fn a_sprint_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/agile/1.0/sprint/5",
            serde_json::json!({"id": 5, "name": "Sprint 5", "state": "future"}),
            serde_json::json!({"id": 5, "name": "Sprint 5", "state": "active"}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteCommand {
            sprint_id: 5,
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
            err.starts_with("Sprint 5 was not deleted: its state changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }
}
