//! CLI commands for the schemes of company-managed JIRA Cloud projects:
//! `jira project schemes` and `jira workflow-scheme`.

use std::io::{self, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use super::scheme_write::{
    SchemeAssignCommand, SchemeCreateCommand, SchemeDeleteCommand, SchemeUpdateCommand,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_scheme::{
    JiraProjectSchemes, JiraSchemeRef, JiraWorkflowRef, JiraWorkflowScheme, JiraWorkflowSchemeList,
};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Shows the schemes a project uses.
#[derive(Parser)]
pub struct SchemesCommand {
    /// Project key, numeric ID, or URL.
    #[arg(value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub project: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl SchemesCommand {
    /// Fetches and prints the project's schemes.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_project_schemes(&client, &self.project, &self.output, &mut io::stdout()).await
    }
}

/// Lists, shows, writes and assigns JIRA Cloud workflow schemes.
#[derive(Parser)]
pub struct WorkflowSchemeCommand {
    /// The workflow scheme subcommand to execute.
    #[command(subcommand)]
    pub command: WorkflowSchemeSubcommands,
}

/// Workflow scheme subcommands.
#[derive(Subcommand)]
pub enum WorkflowSchemeSubcommands {
    /// Lists the workflow schemes of company-managed projects (mirrors the `jira_workflow_scheme_list` MCP tool).
    ///
    /// Each comes with the name of its default workflow. `show` names the
    /// workflow of each issue type, and `jira project schemes` says which
    /// scheme a project uses. Requires the Administer Jira global permission.
    /// Jira Cloud only.
    List(ListCommand),
    /// Shows one workflow scheme's default workflow and issue type mappings (mirrors the `jira_workflow_scheme_get` MCP tool).
    ///
    /// Issue types that are not listed use the default workflow. Requires the
    /// Administer Jira global permission. Jira Cloud only.
    Show(ShowCommand),
    /// Creates a workflow scheme (mirrors the `jira_workflow_scheme_create` MCP tool).
    ///
    /// Without `--default-workflow`, issue types that are not mapped follow
    /// Jira's own `jira` workflow. A new scheme does nothing until `assign`
    /// gives it to a project. `--dry-run` reads the workflows and issue types
    /// and prints the request without sending it. Requires the Administer Jira
    /// global permission. Jira Cloud only.
    Create(Box<SchemeCreateCommand>),
    /// Changes a workflow scheme (mirrors the `jira_workflow_scheme_update` MCP tool).
    ///
    /// Only what is given changes; the rest of the scheme is kept. There is no
    /// draft: the change applies at once to every project using the scheme, so
    /// they are named before you are asked, and `--dry-run` shows them too.
    ///
    /// When an issue type's new workflow lacks a status of its old one, Jira
    /// asks where that status's issues go, whether or not there are any: give
    /// `--move-status OLD=NEW` for each, as the refusal and `--dry-run` list
    /// them. Jira may then move issues in a task, which is waited for unless
    /// `--no-wait`; the command fails when the task fails or has not finished
    /// in time. For a scheme no project uses Jira refuses those moves, so such
    /// a change is refused there: delete the scheme and create it anew.
    /// Requires the Administer Jira global permission. Jira Cloud only,
    /// company-managed schemes.
    Update(Box<SchemeUpdateCommand>),
    /// Deletes a workflow scheme no project uses (mirrors the `jira_workflow_scheme_delete` MCP tool).
    ///
    /// A scheme in use is refused, naming the projects. Asks for confirmation.
    /// Requires the Administer Jira global permission. Jira Cloud only.
    Delete(SchemeDeleteCommand),
    /// Gives a project a workflow scheme (mirrors the `jira_workflow_scheme_assign` MCP tool).
    ///
    /// Jira does this only while the project has no issues, so assign the
    /// scheme before creating any. A project that has issues is refused:
    /// jiraiya does not move issues to another scheme (Jira's project
    /// settings do). Replaces the project's scheme, so asks for confirmation.
    /// Requires the Administer Jira global permission. Jira Cloud only,
    /// company-managed projects.
    Assign(SchemeAssignCommand),
}

impl WorkflowSchemeCommand {
    /// Executes the workflow scheme command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WorkflowSchemeSubcommands::List(cmd) => cmd.execute().await,
            WorkflowSchemeSubcommands::Show(cmd) => cmd.execute().await,
            WorkflowSchemeSubcommands::Create(cmd) => cmd.execute().await,
            WorkflowSchemeSubcommands::Update(cmd) => cmd.execute().await,
            WorkflowSchemeSubcommands::Delete(cmd) => cmd.execute().await,
            WorkflowSchemeSubcommands::Assign(cmd) => cmd.execute().await,
        }
    }
}

/// Lists workflow schemes.
#[derive(Parser)]
pub struct ListCommand {
    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and prints workflow schemes.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list(&client, self.limit, &self.output, &mut io::stdout()).await
    }
}

/// Shows one workflow scheme.
#[derive(Parser)]
pub struct ShowCommand {
    /// Numeric workflow scheme ID (from `jira workflow-scheme list` or `jira
    /// project schemes`).
    #[arg(value_name = "ID")]
    pub id: u64,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShowCommand {
    /// Fetches and prints the workflow scheme.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_show(&client, self.id, &self.output, &mut io::stdout()).await
    }
}

impl JsonlSerialize for JiraProjectSchemes {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraWorkflowSchemeList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.workflow_schemes.iter(), out)
    }
}

impl JsonlSerialize for JiraWorkflowScheme {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

async fn run_project_schemes(
    client: &AtlassianClient,
    project: &str,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let schemes = client.get_jira_project_schemes(project).await?;
    write_listing(&schemes, output, out, || project_schemes_listing(&schemes))
}

async fn run_list(
    client: &AtlassianClient,
    limit: u32,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client.list_jira_workflow_schemes(limit).await?;
    write_listing(&result, output, out, || workflow_schemes_listing(&result))
}

async fn run_show(
    client: &AtlassianClient,
    id: u64,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let scheme = client.get_jira_workflow_scheme(id).await?;
    write_listing(&scheme, output, out, || workflow_scheme_listing(&scheme))
}

/// A screen or scheme as one table cell: its name and ID.
fn labelled(reference: Option<&JiraSchemeRef>) -> Cell {
    Cell::optional(reference.map(|r| match &r.name {
        Some(name) => format!("{name} ({})", r.id),
        None => r.id.to_string(),
    }))
}

/// One row of the flat (`csv` and `plain`) form of a project's schemes.
fn flat_row(kind: &str, issue_type: &str, id: Option<String>, name: Option<&str>) -> Vec<Cell> {
    vec![
        Cell::new(kind),
        Cell::new(issue_type),
        Cell::optional(id),
        Cell::optional(name),
    ]
}

/// A project's schemes: `table` shows the schemes and then a row per issue
/// type; `csv` and `plain` show one row for each scheme, workflow and screen.
fn project_schemes_listing(result: &JiraProjectSchemes) -> Listing {
    let schemes = &result.schemes;
    let numbered =
        |r: &Option<JiraSchemeRef>| r.as_ref().map(|r| (Some(r.id.to_string()), r.name.clone()));
    let kinds = [
        (
            "Workflow scheme",
            schemes
                .workflow_scheme
                .as_ref()
                .map(|s| (s.id.map(|id| id.to_string()), Some(s.name.clone()))),
        ),
        ("Issue type scheme", numbered(&schemes.issue_type_scheme)),
        (
            "Issue type screen scheme",
            numbered(&schemes.issue_type_screen_scheme),
        ),
        ("Field scheme", numbered(&schemes.field_scheme)),
        ("Permission scheme", numbered(&schemes.permission_scheme)),
        (
            "Notification scheme",
            numbered(&schemes.notification_scheme),
        ),
        (
            "Issue security scheme",
            numbered(&schemes.issue_security_scheme),
        ),
    ];

    let mut table = Table::new(["KIND", "ISSUE TYPE", "ID", "NAME"]);
    for (kind, value) in &kinds {
        if let Some((id, name)) = value {
            table.push(flat_row(kind, "", id.clone(), name.as_deref()));
        }
    }
    for t in &result.issue_types {
        if let Some(JiraWorkflowRef { id, name }) = &t.workflow {
            table.push(flat_row("Workflow", &t.name, id.clone(), Some(name)));
        }
        for (kind, reference) in [
            ("Screen scheme", &t.screen_scheme),
            ("Create screen", &t.create_screen),
            ("Edit screen", &t.edit_screen),
            ("View screen", &t.view_screen),
        ] {
            if let Some(r) = reference {
                table.push(flat_row(
                    kind,
                    &t.name,
                    Some(r.id.to_string()),
                    r.name.as_deref(),
                ));
            }
        }
    }

    let mut text = format!(
        "Project: {} ({})\n\n",
        terminal::line(&schemes.project_key),
        terminal::line(&schemes.project_name)
    );
    let scheme_rows = kinds.iter().map(|(kind, value)| {
        let (id, name) = value.clone().unwrap_or_default();
        vec![Cell::new(*kind), Cell::optional(id), Cell::optional(name)]
    });
    text.push_str(
        &Table::new(["SCHEME", "ID", "NAME"])
            .rows(scheme_rows)
            .text(),
    );
    text.push_str("\nIssue types:\n");
    let type_rows = result.issue_types.iter().map(|t| {
        vec![
            Cell::new(&t.name),
            Cell::optional(t.workflow.as_ref().map(|w| w.name.clone())),
            labelled(t.create_screen.as_ref()),
            labelled(t.edit_screen.as_ref()),
            labelled(t.view_screen.as_ref()),
        ]
    });
    if result.issue_types.is_empty() {
        text.push_str("No issue types.\n");
    } else {
        text.push_str(
            &Table::new([
                "ISSUE TYPE",
                "WORKFLOW",
                "CREATE SCREEN",
                "EDIT SCREEN",
                "VIEW SCREEN",
            ])
            .rows(type_rows)
            .text(),
        );
    }
    for note in &schemes.notes {
        text.push_str(&format!("\n{}\n", terminal::line(note)));
    }

    schemes
        .notes
        .iter()
        .fold(Listing::new(table), Listing::note)
        .text(text)
}

fn workflow_schemes_listing(result: &JiraWorkflowSchemeList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("DEFAULT WORKFLOW"),
        Column::new("MAPPED TYPES"),
        Column::new("DESCRIPTION"),
    ];
    let rows = result.workflow_schemes.iter().map(|s| {
        vec![
            Cell::new(s.id.to_string()),
            Cell::new(&s.name),
            Cell::optional(s.default_workflow.as_deref()),
            Cell::new(s.issue_type_mappings.len().to_string()),
            Cell::optional(s.description.as_deref()),
        ]
    });
    let noun = if result.total == 1 {
        "workflow scheme"
    } else {
        "workflow schemes"
    };
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No workflow schemes found.")
        .maybe_note(result.has_more.then(|| {
            format!(
                "Showing the first {} {noun}; more exist (raise --limit, or 0 for all).",
                result.total
            )
        }))
}

/// One workflow scheme: its fields, then a row per mapped issue type.
fn workflow_scheme_listing(scheme: &JiraWorkflowScheme) -> Listing {
    let id = scheme.id.to_string();
    let scope = scheme
        .scope_type
        .as_ref()
        .map(|kind| match &scheme.scope_project_id {
            Some(project) => format!("{kind} ({project})"),
            None => kind.clone(),
        });
    let version = scheme.version_number.map(|v| v.to_string());
    let default = scheme.default_workflow.as_ref();
    let fields = [
        ("ID", Some(id.as_str())),
        ("Name", Some(scheme.name.as_str())),
        ("Description", scheme.description.as_deref()),
        ("Scope", scope.as_deref()),
        ("Version", version.as_deref()),
        ("Version ID", scheme.version_id.as_deref()),
        ("Default workflow", default.map(|w| w.name.as_str())),
        ("Default workflow ID", default.and_then(|w| w.id.as_deref())),
    ];

    let mut text = String::new();
    for (label, value) in fields {
        let Some(value) = value else {
            continue;
        };
        let value = if label == "Description" {
            terminal::indented(value, 21)
        } else {
            terminal::line(value)
        };
        text.push_str(&format!("{:<21}{value}\n", format!("{label}:")));
    }

    text.push_str("\nMapped issue types:\n");
    if scheme.mappings.is_empty() {
        text.push_str("None; every issue type uses the default workflow.\n");
    } else {
        let rows = scheme.mappings.iter().map(|m| {
            vec![
                Cell::optional(m.issue_type.as_deref()),
                Cell::new(&m.issue_type_id),
                Cell::new(&m.workflow.name),
                Cell::optional(m.workflow.id.as_deref()),
            ]
        });
        text.push_str(
            &Table::new(["ISSUE TYPE", "ID", "WORKFLOW", "WORKFLOW ID"])
                .rows(rows)
                .text(),
        );
    }

    let mut table = Table::fields(
        fields
            .into_iter()
            .filter_map(|(label, value)| value.map(|v| (label, Cell::new(v)))),
    );
    for m in &scheme.mappings {
        let issue_type = m.issue_type.as_deref().unwrap_or("unknown");
        let workflow = m.workflow.id.as_deref().map_or_else(
            || m.workflow.name.clone(),
            |id| format!("{} (id {id})", m.workflow.name),
        );
        table.push(vec![
            "Mapping".into(),
            format!("{issue_type} (id {}): {workflow}", m.issue_type_id).into(),
        ]);
    }
    Listing::new(table).text(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_scheme::tests::{mount_get, mount_project, mount_resolution};
    use crate::test_support::atlassian_env::AtlassianEnvGuard;

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@example.com", "tok").unwrap()
    }

    async fn printed_schemes(client: &AtlassianClient, output: &OutputFormat) -> String {
        let mut out = Vec::new();
        run_project_schemes(client, "PROJ", output, &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn project_schemes_are_printed_in_each_form() {
        let server = MockServer::start().await;
        mount_resolution(&server).await;
        let client = client(&server);

        let table = printed_schemes(&client, &OutputFormat::Table).await;
        for said in [
            "Project: PROJ (Project)",
            "Workflow scheme",
            "PROJ workflows",
            "Field scheme",
            "Issue types:",
            "Bug flow",
            "New bug (21)",
            // A screen without a name is shown by ID.
            "22",
        ] {
            assert!(table.contains(said), "{said}: {table}");
        }

        let csv = printed_schemes(&client, &OutputFormat::Csv).await;
        for said in [
            "KIND,ISSUE TYPE,ID,NAME",
            "Workflow scheme,,500,PROJ workflows",
            "Workflow,Bug,wf-b,Bug flow",
            "Create screen,Bug,21,New bug",
            "View screen,Bug,22,",
        ] {
            assert!(csv.contains(said), "{said}: {csv}");
        }

        let jsonl = printed_schemes(&client, &OutputFormat::Jsonl).await;
        let value: serde_json::Value = serde_json::from_str(&jsonl).unwrap();
        assert_eq!(value["project_key"], "PROJ");
        assert_eq!(value["workflow_scheme"]["id"], 500);
        assert_eq!(value["issue_types"][1]["workflow"]["name"], "Default flow");
    }

    #[tokio::test]
    async fn absent_schemes_are_shown_as_absent_with_why() {
        let server = MockServer::start().await;
        mount_project(&server, "classic").await;
        for at in [
            "/rest/api/3/issuetypescheme/project",
            "/rest/api/3/issuetypescreenscheme/project",
            "/rest/api/3/config/fieldschemes/projects",
        ] {
            mount_get(
                &server,
                at,
                ResponseTemplate::new(200).set_body_json(json!({ "values": [] })),
            )
            .await;
        }
        mount_get(
            &server,
            "/rest/api/3/workflowscheme/project",
            ResponseTemplate::new(200).set_body_json(json!({ "values": [] })),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ/permissionscheme",
            ResponseTemplate::new(200).set_body_json(json!({ "id": 900, "name": "P" })),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ/notificationscheme",
            ResponseTemplate::new(404),
        )
        .await;

        let table = printed_schemes(&client(&server), &OutputFormat::Table).await;
        assert!(
            table.contains("The project has no notification scheme."),
            "{table}"
        );
        assert!(table.contains("no workflow scheme"), "{table}");
        assert!(table.contains("Notification scheme"), "{table}");
    }

    #[tokio::test]
    async fn workflow_schemes_are_listed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflowscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": false,
                "values": [{
                    "id": 500, "name": "Shared", "description": "For all",
                    "defaultWorkflow": "jira", "issueTypeMappings": { "1": "Bug flow" }
                }]
            })))
            .mount(&server)
            .await;
        let client = client(&server);

        let mut out = Vec::new();
        run_list(&client, 1, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let table = String::from_utf8(out).unwrap();
        assert!(table.contains("Shared"), "{table}");
        assert!(table.contains("first 1 workflow scheme;"), "{table}");

        let mut out = Vec::new();
        run_list(&client, 1, &OutputFormat::Jsonl, &mut out)
            .await
            .unwrap();
        let jsonl = String::from_utf8(out).unwrap();
        assert!(
            jsonl.contains(r#""issue_type_mappings":{"1":"Bug flow"}"#),
            "{jsonl}"
        );
    }

    fn a_scheme() -> JiraWorkflowScheme {
        JiraWorkflowScheme {
            id: 500,
            name: "Shared".to_string(),
            description: Some("One\nTwo".to_string()),
            scope_type: Some("PROJECT".to_string()),
            scope_project_id: Some("10001".to_string()),
            version_id: Some("v-1".to_string()),
            version_number: Some(2),
            default_workflow: Some(JiraWorkflowRef {
                id: Some("wf-d".to_string()),
                name: "Default flow".to_string(),
            }),
            mappings: vec![crate::atlassian::jira_scheme::JiraWorkflowSchemeMapping {
                issue_type_id: "1".to_string(),
                issue_type: Some("Bug".to_string()),
                workflow: JiraWorkflowRef {
                    id: Some("wf-b".to_string()),
                    name: "Bug flow".to_string(),
                },
            }],
        }
    }

    #[test]
    fn a_workflow_scheme_is_shown_with_its_mappings() {
        let mut scheme = a_scheme();
        let listing = workflow_scheme_listing(&scheme);
        let table = listing.table_view();
        for said in [
            "Scope:               PROJECT (10001)",
            "Default workflow ID: wf-d",
            "Mapped issue types:",
            "Bug flow",
        ] {
            assert!(table.contains(said), "{said}: {table}");
        }
        let csv = listing.csv_view();
        assert!(
            csv.contains("Mapping,Bug (id 1): Bug flow (id wf-b)"),
            "{csv}"
        );

        scheme.mappings.clear();
        let table = workflow_scheme_listing(&scheme).table_view();
        assert!(
            table.contains("every issue type uses the default"),
            "{table}"
        );
    }

    #[tokio::test]
    async fn a_shown_scheme_is_read_from_jira() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflowscheme/read"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": "500", "name": "Shared" }
            ])))
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_show(&client(&server), 500, &OutputFormat::Jsonl, &mut out)
            .await
            .unwrap();
        let jsonl = String::from_utf8(out).unwrap();
        assert!(jsonl.contains(r#""name":"Shared""#), "{jsonl}");
    }

    #[tokio::test]
    async fn the_commands_use_the_configured_site() {
        let server = MockServer::start().await;
        mount_resolution(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflowscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "values": [] })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetype"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");

        SchemesCommand {
            project: "PROJ".to_string(),
            output: OutputFormat::Table,
        }
        .execute()
        .await
        .unwrap();
        for command in [
            WorkflowSchemeSubcommands::List(ListCommand {
                limit: 0,
                output: OutputFormat::Table,
            }),
            WorkflowSchemeSubcommands::Show(ShowCommand {
                id: 500,
                output: OutputFormat::Table,
            }),
        ] {
            WorkflowSchemeCommand { command }.execute().await.unwrap();
        }
    }
}
