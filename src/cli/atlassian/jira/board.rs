//! CLI commands for JIRA agile boards.

use std::io::Write;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{
    AgileBoardColumnStatus, AgileBoardConfig, AgileBoardList, AgileEpicList, RankPosition,
};
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, Column, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::rank::{parse_issue_list, report_issue_results, RankArgs};
use crate::cli::atlassian::jira::search::{issue_listing, resolve_selected_fields, selected_ids};
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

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
    /// Lists issues on a board (mirrors the `jira_board_issues` MCP tool).
    Issues(IssuesCommand),
    /// Lists a board's backlog in rank order (mirrors the `jira_board_backlog` MCP tool).
    Backlog(BacklogCommand),
    /// Shows a board's columns, filter, estimation and rank field (mirrors the `jira_board_config` MCP tool).
    Config(ConfigCommand),
    /// Lists the epics on a board (mirrors the `jira_board_epics` MCP tool).
    Epics(EpicsCommand),
    /// Moves issues from a board's backlog onto the board (mirrors the `jira_board_add` MCP tool).
    Add(AddCommand),
}

impl BoardCommand {
    /// Executes the board command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            BoardSubcommands::List(cmd) => cmd.execute().await,
            BoardSubcommands::Issues(cmd) => cmd.execute().await,
            BoardSubcommands::Backlog(cmd) => cmd.execute().await,
            BoardSubcommands::Config(cmd) => cmd.execute().await,
            BoardSubcommands::Epics(cmd) => cmd.execute().await,
            BoardSubcommands::Add(cmd) => cmd.execute().await,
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

    #[tokio::test]
    async fn run_list_boards_sends_the_name_flag() {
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

        let command = BoardCommand::try_parse_from(["board", "list", "--name", "Team Board"])
            .unwrap()
            .command;
        let BoardSubcommands::List(list) = command else {
            panic!("not the list subcommand");
        };
        let client = mock_client(&server.uri());
        run_list_boards(
            &client,
            None,
            None,
            list.name.as_deref(),
            list.limit,
            &list.output,
        )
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
}
