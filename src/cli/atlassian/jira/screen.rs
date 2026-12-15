//! CLI commands for JIRA Cloud screens: listing/searching screens and
//! inspecting one screen's tabs and fields. The commands that change them are
//! in [`super::screen_admin`].

use std::io::{self, Write};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use super::screen_admin::{
    CopyCommand, CreateCommand, DeleteCommand, ScreenFieldCommand, TabCommand, UpdateCommand,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_workflow_screen::{
    JiraScreenDetails, JiraScreenList, ScreenListOptions, ScreenScopeFilter,
};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Lists, inspects and changes JIRA Cloud screens, their tabs and fields.
#[derive(Parser)]
pub struct ScreenCommand {
    /// The screen subcommand to execute.
    #[command(subcommand)]
    pub command: ScreenSubcommands,
}

/// Screen scope filter accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ScreenScopeArg {
    /// Global screens (`GLOBAL`).
    Global,
    /// Project-scoped screens (`PROJECT`).
    Project,
    /// Template-scoped screens (`TEMPLATE`).
    Template,
}

impl From<ScreenScopeArg> for ScreenScopeFilter {
    fn from(arg: ScreenScopeArg) -> Self {
        match arg {
            ScreenScopeArg::Global => Self::Global,
            ScreenScopeArg::Project => Self::Project,
            ScreenScopeArg::Template => Self::Template,
        }
    }
}

/// JIRA screen subcommands.
#[derive(Subcommand)]
pub enum ScreenSubcommands {
    /// Lists or searches JIRA Cloud screens (mirrors the `jira_screen_list` MCP tool).
    ///
    /// Filter by name substring (`--query`) or `--scope` (`global`, `project`,
    /// or `template`). Requires the Administer Jira global permission. Jira
    /// Cloud only.
    List(ScreenListCommand),
    /// Shows one JIRA Cloud screen with its tabs and fields (mirrors the `jira_screen_get` MCP tool).
    ///
    /// Pass `--project` (key or URL) to inspect a project-associated screen
    /// with Administer projects permission, and `--tab` (numeric ID or name)
    /// to show only one tab. Jira Cloud only.
    Show(ScreenShowCommand),
    /// Creates a screen, with one empty tab (mirrors the `jira_screen_create` MCP tool).
    Create(CreateCommand),
    /// Copies a screen with its tabs and fields to a new screen (mirrors the `jira_screen_copy` MCP tool).
    ///
    /// Jira has no call that copies a screen, so this reads the source, then
    /// makes the new screen, its tabs in order and the fields on each tab in
    /// order, with the calls of `screen create`, `tab add` and `field add`. The
    /// source is only read, and the new screen is used by nothing. If a request
    /// fails part-way, the error names what was made and how to remove it
    /// (`screen delete`); nothing is deleted for you. The description is the
    /// source's unless `--description` is given. Fields go on the screen only,
    /// so one a project's field configuration lacks stays hidden there, as on
    /// the source.
    Copy(CopyCommand),
    /// Changes a screen's name or description (mirrors the `jira_screen_update` MCP tool).
    ///
    /// The projects the screen reaches are named before it is asked about.
    Update(UpdateCommand),
    /// Deletes a screen that no screen scheme or workflow uses (mirrors the `jira_screen_delete` MCP tool).
    Delete(DeleteCommand),
    /// Adds, renames, moves and deletes the tabs of a screen.
    Tab(TabCommand),
    /// Adds, removes and moves the fields on a screen, and lists those that can be added.
    Field(ScreenFieldCommand),
}

impl ScreenCommand {
    /// Executes the screen command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ScreenSubcommands::List(cmd) => cmd.execute().await,
            ScreenSubcommands::Show(cmd) => cmd.execute().await,
            ScreenSubcommands::Create(cmd) => cmd.execute().await,
            ScreenSubcommands::Copy(cmd) => cmd.execute().await,
            ScreenSubcommands::Update(cmd) => cmd.execute().await,
            ScreenSubcommands::Delete(cmd) => cmd.execute().await,
            ScreenSubcommands::Tab(cmd) => cmd.execute().await,
            ScreenSubcommands::Field(cmd) => cmd.execute().await,
        }
    }
}

/// Lists or searches JIRA Cloud screens.
#[derive(Parser)]
pub struct ScreenListCommand {
    /// Substring to match anywhere in a screen name, ignoring case.
    #[arg(long, value_name = "TEXT")]
    pub query: Option<String>,

    /// Filter by screen scope (`global`, `project`, or `template`).
    #[arg(long, value_enum)]
    pub scope: Option<ScreenScopeArg>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ScreenListCommand {
    /// Fetches and prints matching screens.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        let options = ScreenListOptions {
            query: self.query.clone(),
            scope: self.scope.map(Into::into),
            limit: self.limit,
        };
        run_screen_list(client, &options, &self.output, &mut io::stdout()).await
    }
}

/// Shows one JIRA Cloud screen with its tabs and fields.
#[derive(Parser)]
pub struct ScreenShowCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Project key or URL for project-admin permission checks (`projectKey`).
    #[arg(long, value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Filter to a single tab by numeric ID or name (matched ignoring case).
    #[arg(long, value_name = "TAB")]
    pub tab: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ScreenShowCommand {
    /// Fetches and prints the screen with its tabs and fields.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        run_screen_show(
            client,
            self.screen_id,
            self.project.as_deref(),
            self.tab.as_deref(),
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

impl JsonlSerialize for JiraScreenList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.screens.iter(), out)
    }
}

impl JsonlSerialize for JiraScreenDetails {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// Fetches screens and writes the formatted output to `out`.
async fn run_screen_list(
    client: &AtlassianClient,
    options: &ScreenListOptions,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client.list_jira_screens(options).await?;
    write_listing(&result, output, out, || screens_listing(&result))
}

/// Fetches one screen with its tabs and fields and writes formatted output to `out`.
async fn run_screen_show(
    client: &AtlassianClient,
    screen_id: u64,
    project: Option<&str>,
    tab: Option<&str>,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let screen = client.get_jira_screen(screen_id, project, tab).await?;
    write_listing(&screen, output, out, || screen_listing(&screen))
}

/// Formats a screen's scope label.
fn format_screen_scope(scope_type: Option<&str>, scope_project: Option<&str>) -> Option<String> {
    match (scope_type, scope_project) {
        (Some(kind), Some(proj)) => Some(format!("{kind} ({proj})")),
        (Some(kind), None) => Some(kind.to_string()),
        _ => None,
    }
}

/// Screen search results as a listing.
fn screens_listing(result: &JiraScreenList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("SCOPE"),
        Column::new("DESCRIPTION"),
    ];
    let rows = result.screens.iter().map(|s| {
        let scope = format_screen_scope(s.scope_type.as_deref(), s.scope_project.as_deref());
        vec![
            Cell::new(s.id.to_string()),
            Cell::new(&s.name),
            Cell::optional(scope.as_deref()),
            Cell::optional(s.description.as_deref()),
        ]
    });
    let noun = if result.total == 1 {
        "screen"
    } else {
        "screens"
    };
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No screens found.")
        .maybe_note(result.has_more.then(|| {
            format!(
                "Showing the first {} {noun}; more exist (raise --limit, or 0 for all).",
                result.total
            )
        }))
}

/// One screen: `table` shows its metadata and a table of fields per tab;
/// `csv` and `plain` show one row per field and tab entry.
fn screen_listing(screen: &JiraScreenDetails) -> Listing {
    let id_str = screen.id.to_string();
    let scope_str = format_screen_scope(
        screen.scope_type.as_deref(),
        screen.scope_project.as_deref(),
    );
    let fields = [
        ("ID", Some(id_str.as_str())),
        ("Name", screen.name.as_deref()),
        ("Description", screen.description.as_deref()),
        ("Scope", scope_str.as_deref()),
    ];

    let mut text = String::new();
    for (label, value) in fields {
        let Some(val) = value else {
            continue;
        };
        let rendered = if label == "Description" {
            terminal::indented(val, 13)
        } else {
            terminal::line(val)
        };
        text.push_str(&format!("{:<13}{rendered}\n", format!("{label}:")));
    }

    if screen.tabs.is_empty() {
        text.push_str("\nNo tabs.\n");
    } else {
        for tab in &screen.tabs {
            text.push_str(&format!(
                "\nTab: {} (#{})\n",
                terminal::line(&tab.name),
                tab.id
            ));
            if tab.fields.is_empty() {
                text.push_str("No fields on this tab.\n");
            } else {
                let field_rows = tab
                    .fields
                    .iter()
                    .map(|f| vec![Cell::new(&f.id), Cell::new(&f.name)]);
                text.push_str(&Table::new(["FIELD_ID", "NAME"]).rows(field_rows).text());
            }
        }
    }

    let mut table = Table::fields(
        fields
            .into_iter()
            .filter_map(|(label, value)| value.map(|v| (label, Cell::new(v)))),
    );
    for tab in &screen.tabs {
        if tab.fields.is_empty() {
            table.push(vec![
                "Tab".into(),
                format!("{} (#{}) (no fields)", tab.name, tab.id).into(),
            ]);
        } else {
            for field in &tab.fields {
                table.push(vec![
                    "Field".into(),
                    format!("{} (#{}): {} ({})", tab.name, tab.id, field.name, field.id).into(),
                ]);
            }
        }
    }
    Listing::new(table).text(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn run_screen_list_renders_table_jsonl_and_truncation_note() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": false,
                "values": [{
                    "id": 1,
                    "name": "Default Screen",
                    "description": "All system fields",
                    "scope": { "type": "PROJECT", "project": { "key": "PROJ" } }
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let opts = ScreenListOptions {
            limit: 1,
            ..ScreenListOptions::default()
        };
        let mut out = Vec::new();
        run_screen_list(&client, &opts, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Default Screen"));
        assert!(text.contains("PROJECT (PROJ)"));
        assert!(text.contains("Showing the first 1 screen; more exist"));

        let mut jsonl_out = Vec::new();
        run_screen_list(&client, &opts, &OutputFormat::Jsonl, &mut jsonl_out)
            .await
            .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert!(jsonl.contains("\"name\":\"Default Screen\""));
    }

    #[tokio::test]
    async fn run_screen_list_empty_and_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 0,
                "isLast": true,
                "values": []
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let opts = ScreenListOptions::default();
        let mut out = Vec::new();
        run_screen_list(&client, &opts, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), "No screens found.");

        let mut json_out = Vec::new();
        run_screen_list(&client, &opts, &OutputFormat::Json, &mut json_out)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(v["total"], 0);
    }

    #[tokio::test]
    async fn run_screen_show_renders_table_plain_and_jsonl() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 10, "name": "Field Tab" },
                { "id": 11, "name": "Empty Tab" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs/10/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": "summary", "name": "Summary" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs/11/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{
                    "id": 1,
                    "name": "Default Screen",
                    "description": "Default fields",
                    "scope": { "type": "GLOBAL" }
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();

        let mut table_out = Vec::new();
        run_screen_show(&client, 1, None, None, &OutputFormat::Table, &mut table_out)
            .await
            .unwrap();
        let text = String::from_utf8(table_out).unwrap();
        assert!(text.contains("Default Screen"));
        assert!(text.contains("Tab: Field Tab (#10)"));
        assert!(text.contains("summary"));
        assert!(text.contains("No fields on this tab."));

        let mut plain_out = Vec::new();
        run_screen_show(&client, 1, None, None, &OutputFormat::Plain, &mut plain_out)
            .await
            .unwrap();
        let plain = String::from_utf8(plain_out).unwrap();
        assert!(plain.contains("Field\tField Tab (#10): Summary (summary)"));
        assert!(plain.contains("Tab\tEmpty Tab (#11) (no fields)"));

        let mut jsonl_out = Vec::new();
        run_screen_show(&client, 1, None, None, &OutputFormat::Jsonl, &mut jsonl_out)
            .await
            .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert!(jsonl.contains("\"id\":1"));
    }

    #[tokio::test]
    async fn run_screen_show_handles_no_tabs() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/5/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_screen_show(
            &client,
            5,
            Some("PROJ"),
            None,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ID:          5"));
        assert!(text.contains("No tabs."));
    }

    #[test]
    fn screen_scope_arg_conversions() {
        assert_eq!(
            ScreenScopeFilter::from(ScreenScopeArg::Global),
            ScreenScopeFilter::Global
        );
        assert_eq!(
            ScreenScopeFilter::from(ScreenScopeArg::Project),
            ScreenScopeFilter::Project
        );
        assert_eq!(
            ScreenScopeFilter::from(ScreenScopeArg::Template),
            ScreenScopeFilter::Template
        );
    }

    #[tokio::test]
    async fn screen_commands_execute_with_dispatches_through_client() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 0,
                "isLast": true,
                "values": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let list_cmd = ScreenListCommand {
            query: None,
            scope: None,
            limit: 50,
            output: OutputFormat::Json,
        };
        assert!(list_cmd.execute_with(&client).await.is_ok());

        let show_cmd = ScreenShowCommand {
            screen_id: 1,
            project: None,
            tab: None,
            output: OutputFormat::Json,
        };
        assert!(show_cmd.execute_with(&client).await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn screen_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let list = ScreenCommand {
            command: ScreenSubcommands::List(ScreenListCommand {
                query: None,
                scope: None,
                limit: 50,
                output: OutputFormat::Json,
            }),
        };
        assert!(list.execute().await.is_err());

        let show = ScreenCommand {
            command: ScreenSubcommands::Show(ScreenShowCommand {
                screen_id: 1,
                project: None,
                tab: None,
                output: OutputFormat::Json,
            }),
        };
        assert!(show.execute().await.is_err());
    }
}
