//! CLI commands for JIRA projects: listing them, and reading one project's
//! details, issue types, statuses and create screen.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{
    CreateMeta, JiraIssueType, JiraIssueTypeStatuses, JiraProjectDetails, JiraProjectList,
};
use crate::cli::atlassian::format::{format_columns, output_as, OutputFormat};
use crate::cli::atlassian::helpers::create_client;

/// Manages JIRA projects.
#[derive(Parser)]
pub struct ProjectCommand {
    /// The project subcommand to execute.
    #[command(subcommand)]
    pub command: ProjectSubcommands,
}

/// Project subcommands.
#[derive(Subcommand)]
pub enum ProjectSubcommands {
    /// Lists all accessible JIRA projects (mirrors the `jira_project_list` MCP tool).
    List(ListCommand),
    /// Shows a project's details: description, type, lead and issue types (mirrors the `jira_project_read` MCP tool).
    Read(ReadCommand),
    /// Lists the issue types you may create in a project (mirrors the `jira_project_issue_types` MCP tool).
    IssueTypes(IssueTypesCommand),
    /// Lists a project's statuses by issue type (mirrors the `jira_project_statuses` MCP tool).
    Statuses(StatusesCommand),
    /// Shows the create-screen fields for a project + issue type (mirrors the `jira_project_create_meta` MCP tool).
    CreateMeta(CreateMetaCommand),
}

impl ProjectCommand {
    /// Executes the project command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ProjectSubcommands::List(cmd) => cmd.execute().await,
            ProjectSubcommands::Read(cmd) => cmd.execute().await,
            ProjectSubcommands::IssueTypes(cmd) => cmd.execute().await,
            ProjectSubcommands::Statuses(cmd) => cmd.execute().await,
            ProjectSubcommands::CreateMeta(cmd) => cmd.execute().await,
        }
    }
}

/// Lists all accessible JIRA projects.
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
    /// Fetches and displays projects.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_projects(&client, self.limit, &self.output).await
    }
}

/// Fetches and displays projects.
async fn run_list_projects(
    client: &AtlassianClient,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.get_projects(limit).await?;
    if output_as(&result, output)? {
        return Ok(());
    }
    print_projects(&result);
    Ok(())
}

/// Prints projects as a formatted table.
fn print_projects(result: &JiraProjectList) {
    if result.projects.is_empty() {
        println!("No projects found.");
        return;
    }

    let key_width = result
        .projects
        .iter()
        .map(|p| p.key.len())
        .max()
        .unwrap_or(3)
        .max(3);
    let type_width = result
        .projects
        .iter()
        .filter_map(|p| p.project_type.as_ref().map(String::len))
        .max()
        .unwrap_or(4)
        .max(4);
    let lead_width = result
        .projects
        .iter()
        .filter_map(|p| p.lead.as_ref().map(String::len))
        .max()
        .unwrap_or(4)
        .max(4);

    println!(
        "{:<key_width$}  {:<type_width$}  {:<lead_width$}  NAME",
        "KEY", "TYPE", "LEAD"
    );
    let name_sep = "-".repeat(4);
    println!(
        "{:<key_width$}  {:<type_width$}  {:<lead_width$}  {name_sep}",
        "-".repeat(key_width),
        "-".repeat(type_width),
        "-".repeat(lead_width),
    );

    for project in &result.projects {
        let ptype = project.project_type.as_deref().unwrap_or("-");
        let lead = project.lead.as_deref().unwrap_or("-");
        println!(
            "{:<key_width$}  {:<type_width$}  {:<lead_width$}  {}",
            project.key, ptype, lead, project.name
        );
    }

    if let Some(note) = result.truncation_note() {
        println!("\n{note}");
    }
}

/// Shows one project's details.
#[derive(Parser)]
pub struct ReadCommand {
    /// Project key (e.g., "PROJ").
    pub project: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ReadCommand {
    /// Fetches and displays the project.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_read_project(&client, &self.project, &self.output).await
    }
}

/// Fetches and displays one project's details.
async fn run_read_project(
    client: &AtlassianClient,
    project: &str,
    output: &OutputFormat,
) -> Result<()> {
    let details = client.get_project(project).await?;
    if output_as(&details, output)? {
        return Ok(());
    }
    print!("{}", format_project(&details));
    Ok(())
}

/// Formats a project's details, then its issue types as a table.
fn format_project(project: &JiraProjectDetails) -> String {
    let mut text = String::new();
    let mut field = |label: &str, value: Option<&str>| {
        // Continuation lines of a multi-line value stay under the value column.
        let value = value.unwrap_or("-").replace('\n', &format!("\n{:13}", ""));
        text.push_str(&format!("{label:<13}{value}\n"));
    };
    field("Key:", Some(&project.key));
    field("Name:", Some(&project.name));
    field("ID:", Some(&project.id));
    field("Type:", project.project_type.as_deref());
    field("Style:", project.style.as_deref());
    field("Lead:", project.lead.as_deref());
    field("Description:", project.description.as_deref());
    text.push_str("\nIssue types:\n");
    text.push_str(&format_issue_types(&project.issue_types));
    text
}

/// Lists the issue types you may create in a project.
#[derive(Parser)]
pub struct IssueTypesCommand {
    /// Project key (e.g., "PROJ").
    pub project: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl IssueTypesCommand {
    /// Fetches and displays the issue types.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_issue_types(&client, &self.project, &self.output).await
    }
}

/// Fetches and displays the issue types you may create in a project.
async fn run_issue_types(
    client: &AtlassianClient,
    project: &str,
    output: &OutputFormat,
) -> Result<()> {
    let types = client.get_project_issue_types(project).await?;
    if output_as(&types, output)? {
        return Ok(());
    }
    print!("{}", format_issue_types(&types));
    Ok(())
}

/// Formats issue types as a table.
fn format_issue_types(types: &[JiraIssueType]) -> String {
    if types.is_empty() {
        return "No issue types found.\n".to_string();
    }
    let rows: Vec<Vec<String>> = types
        .iter()
        .map(|t| {
            vec![
                t.id.clone(),
                t.hierarchy_level
                    .map_or_else(|| "-".to_string(), |l| l.to_string()),
                if t.subtask { "yes" } else { "-" }.to_string(),
                t.name.clone(),
            ]
        })
        .collect();
    format_columns(&["ID", "LEVEL", "SUBTASK", "NAME"], &rows)
}

/// Lists a project's statuses by issue type.
#[derive(Parser)]
pub struct StatusesCommand {
    /// Project key (e.g., "PROJ").
    pub project: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl StatusesCommand {
    /// Fetches and displays the statuses.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_statuses(&client, &self.project, &self.output).await
    }
}

/// Fetches and displays a project's statuses by issue type.
async fn run_statuses(
    client: &AtlassianClient,
    project: &str,
    output: &OutputFormat,
) -> Result<()> {
    let by_type = client.get_project_statuses(project).await?;
    if output_as(&by_type, output)? {
        return Ok(());
    }
    print!("{}", format_statuses(&by_type));
    Ok(())
}

/// Formats statuses as a table, one row per issue type and status.
fn format_statuses(by_type: &[JiraIssueTypeStatuses]) -> String {
    let rows: Vec<Vec<String>> = by_type
        .iter()
        .flat_map(|t| {
            t.statuses.iter().map(|s| {
                vec![
                    t.issue_type.clone(),
                    s.id.clone(),
                    s.category.clone().unwrap_or_else(|| "-".to_string()),
                    s.name.clone(),
                ]
            })
        })
        .collect();
    if rows.is_empty() {
        return "No statuses found.\n".to_string();
    }
    format_columns(&["ISSUE TYPE", "ID", "CATEGORY", "STATUS"], &rows)
}

/// Shows the create-screen fields for a project + issue type.
///
/// Introspects which fields are required, their types, and allowed values —
/// the pre-flight alternative to attempting a create and recovering from the
/// HTTP 400.
#[derive(Parser)]
pub struct CreateMetaCommand {
    /// Project key (e.g., "PROJ").
    #[arg(long)]
    pub project: String,

    /// Issue type name (e.g., "Task", "Bug").
    #[arg(long)]
    pub issue_type: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl CreateMetaCommand {
    /// Fetches and displays create-screen field metadata.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam). `execute`
    /// supplies the env-resolved client; tests supply one built from explicit
    /// credentials (or an `Err` to exercise the propagation path) without
    /// touching process-global env.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_create_meta(&client, &self.project, &self.issue_type, &self.output).await
    }
}

/// Fetches and displays create-screen field metadata.
async fn run_create_meta(
    client: &AtlassianClient,
    project: &str,
    issue_type: &str,
    output: &OutputFormat,
) -> Result<()> {
    let meta = client.get_project_create_meta(project, issue_type).await?;
    if output_as(&meta, output)? {
        return Ok(());
    }
    print_create_meta(&meta);
    Ok(())
}

/// Prints create-screen fields as a formatted table.
fn print_create_meta(meta: &CreateMeta) {
    if meta.fields.is_empty() {
        println!(
            "No create-screen fields found for {} / {}.",
            meta.project, meta.issue_type
        );
        return;
    }

    let id_width = meta
        .fields
        .iter()
        .map(|f| f.field_id.len())
        .max()
        .unwrap_or(8)
        .max(8);
    let type_width = meta
        .fields
        .iter()
        .map(|f| f.schema_type.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let name_width = meta
        .fields
        .iter()
        .map(|f| f.name.len())
        .max()
        .unwrap_or(4)
        .max(4);

    println!(
        "{:<8}  {:<id_width$}  {:<type_width$}  {:<name_width$}  ALLOWED",
        "REQUIRED", "FIELD ID", "TYPE", "NAME"
    );
    println!(
        "{:<8}  {:<id_width$}  {:<type_width$}  {:<name_width$}  {}",
        "-".repeat(8),
        "-".repeat(id_width),
        "-".repeat(type_width),
        "-".repeat(name_width),
        "-".repeat(7),
    );

    for field in &meta.fields {
        let required = if field.required { "yes" } else { "-" };
        println!(
            "{:<8}  {:<id_width$}  {:<type_width$}  {:<name_width$}  {}",
            required,
            field.field_id,
            field.schema_type,
            field.name,
            summarize_allowed(field),
        );
    }
}

/// Summarizes a field's allowed values for the table's `ALLOWED` column:
/// the first few display values, with a trailing count when truncated.
fn summarize_allowed(field: &crate::atlassian::jira_types::CreateMetaField) -> String {
    const MAX_SHOWN: usize = 3;
    if field.allowed_values.is_empty() {
        return "-".to_string();
    }
    let shown: Vec<&str> = field
        .allowed_values
        .iter()
        .take(MAX_SHOWN)
        .map(|v| v.value.as_deref().unwrap_or("?"))
        .collect();
    let mut summary = shown.join(", ");
    if field.allowed_values.len() > MAX_SHOWN {
        summary.push_str(&format!(
            " (+{} more)",
            field.allowed_values.len() - MAX_SHOWN
        ));
    }
    summary
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraProject;

    fn sample_project(
        key: &str,
        name: &str,
        ptype: Option<&str>,
        lead: Option<&str>,
    ) -> JiraProject {
        JiraProject {
            id: "1".to_string(),
            key: key.to_string(),
            name: name.to_string(),
            project_type: ptype.map(String::from),
            lead: lead.map(String::from),
        }
    }

    // ── print_projects ─────────────────────────────────────────────

    #[test]
    fn print_projects_empty() {
        let result = JiraProjectList {
            projects: vec![],
            total: 0,
            has_more: false,
        };
        print_projects(&result);
    }

    #[test]
    fn print_projects_with_data() {
        let result = JiraProjectList {
            projects: vec![
                sample_project("PROJ", "My Project", Some("software"), Some("Alice")),
                sample_project("OPS", "Operations", Some("business"), None),
            ],
            total: 2,
            has_more: false,
        };
        print_projects(&result);
    }

    #[test]
    fn print_projects_with_pagination() {
        let result = JiraProjectList {
            projects: vec![sample_project(
                "PROJ",
                "My Project",
                Some("software"),
                Some("Alice"),
            )],
            total: 100,
            has_more: true,
        };
        print_projects(&result);
    }

    #[test]
    fn print_projects_all_fields_none() {
        let result = JiraProjectList {
            projects: vec![sample_project("X", "Minimal", None, None)],
            total: 1,
            has_more: false,
        };
        print_projects(&result);
    }

    // ── run_list_projects ──────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_list_projects_table_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": "1", "key": "PROJ", "name": "Project", "projectTypeKey": "software"}],
                    "total": 1
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_projects(&client, 50, &OutputFormat::Table)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_projects_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_projects(&client, 50, &OutputFormat::Json)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_projects_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_projects(&client, 50, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn project_command_list_variant() {
        let cmd = ProjectCommand {
            command: ProjectSubcommands::List(ListCommand {
                limit: 50,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, ProjectSubcommands::List(_)));
    }

    #[test]
    fn list_command_defaults() {
        let cmd = ListCommand {
            limit: 50,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.limit, 50);
    }

    #[test]
    fn project_command_create_meta_variant() {
        let cmd = ProjectCommand {
            command: ProjectSubcommands::CreateMeta(CreateMetaCommand {
                project: "PROJ".to_string(),
                issue_type: "Task".to_string(),
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, ProjectSubcommands::CreateMeta(_)));
    }

    // ── print_create_meta / summarize_allowed ──────────────────────

    use crate::atlassian::jira_types::{CreateMeta, CreateMetaAllowedValue, CreateMetaField};

    fn allowed(value: &str) -> CreateMetaAllowedValue {
        CreateMetaAllowedValue {
            id: None,
            value: Some(value.to_string()),
            children: vec![],
        }
    }

    fn sample_field(id: &str, name: &str, required: bool, allowed: Vec<&str>) -> CreateMetaField {
        CreateMetaField {
            field_id: id.to_string(),
            name: name.to_string(),
            required,
            schema_type: "option".to_string(),
            items: None,
            custom: None,
            allowed_values: allowed.into_iter().map(self::allowed).collect(),
            default_value: None,
        }
    }

    #[test]
    fn print_create_meta_empty() {
        let meta = CreateMeta {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            fields: vec![],
        };
        print_create_meta(&meta);
    }

    #[test]
    fn print_create_meta_with_data() {
        let meta = CreateMeta {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            fields: vec![
                sample_field("summary", "Summary", true, vec![]),
                sample_field(
                    "customfield_1",
                    "Work Type",
                    true,
                    vec!["Planned", "Unplanned"],
                ),
            ],
        };
        print_create_meta(&meta);
    }

    #[test]
    fn summarize_allowed_truncates_after_three() {
        let field = sample_field("cf", "Sprint", false, vec!["A", "B", "C", "D", "E"]);
        let summary = summarize_allowed(&field);
        assert!(summary.contains("A, B, C"));
        assert!(summary.contains("(+2 more)"));
    }

    #[test]
    fn summarize_allowed_dash_when_empty() {
        let field = sample_field("summary", "Summary", true, vec![]);
        assert_eq!(summarize_allowed(&field), "-");
    }

    // ── run_create_meta ────────────────────────────────────────────

    #[tokio::test]
    async fn run_create_meta_table_output() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {
                    "name": "Summary",
                    "required": true,
                    "schema": {"type": "string"}
                }
            }),
        )
        .await;

        let client = mock_client(&server.uri());
        assert!(
            run_create_meta(&client, "PROJ", "Task", &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_create_meta_json_output() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", serde_json::json!({}))
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_create_meta(&client, "PROJ", "Task", &OutputFormat::Json)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_create_meta_jsonl_output() {
        // Exercises the `JsonlSerialize for CreateMeta` path (one line per field).
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {
                    "name": "Summary",
                    "required": true,
                    "schema": {"type": "string"}
                }
            }),
        )
        .await;

        let client = mock_client(&server.uri());
        assert!(
            run_create_meta(&client, "PROJ", "Task", &OutputFormat::Jsonl)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_create_meta_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_create_meta(&client, "PROJ", "Task", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── read / issue-types / statuses ──────────────────────────────

    use crate::atlassian::jira_types::JiraStatus;

    fn issue_type(id: &str, name: &str, subtask: bool, level: Option<i32>) -> JiraIssueType {
        JiraIssueType {
            id: id.to_string(),
            name: name.to_string(),
            subtask,
            hierarchy_level: level,
            description: None,
        }
    }

    #[test]
    fn format_project_lists_details_then_issue_types() {
        let project = JiraProjectDetails {
            id: "10002".to_string(),
            key: "PROJ".to_string(),
            name: "Project".to_string(),
            description: Some("What we build.\nAnd why.".to_string()),
            project_type: Some("software".to_string()),
            style: None,
            lead: Some("Alice".to_string()),
            issue_types: vec![issue_type("10112", "Epic", false, Some(1))],
        };
        assert_eq!(
            format_project(&project),
            "Key:         PROJ\n\
             Name:        Project\n\
             ID:          10002\n\
             Type:        software\n\
             Style:       -\n\
             Lead:        Alice\n\
             Description: What we build.\n\
             \x20            And why.\n\
             \n\
             Issue types:\n\
             ID     LEVEL  SUBTASK  NAME\n\
             -----  -----  -------  ----\n\
             10112  1      -        Epic\n"
        );
    }

    #[test]
    fn format_issue_types_table_and_empty() {
        assert_eq!(
            format_issue_types(&[
                issue_type("1", "Task", false, Some(0)),
                issue_type("2", "Subtask", true, None),
            ]),
            "ID  LEVEL  SUBTASK  NAME\n\
             --  -----  -------  -------\n\
             1   0      -        Task\n\
             2   -      yes      Subtask\n"
        );
        assert_eq!(format_issue_types(&[]), "No issue types found.\n");
    }

    #[test]
    fn format_statuses_one_row_per_type_and_status() {
        let status = |id: &str, name: &str, category: Option<&str>| JiraStatus {
            id: id.to_string(),
            name: name.to_string(),
            category: category.map(String::from),
        };
        let by_type = vec![
            JiraIssueTypeStatuses {
                issue_type_id: "1".to_string(),
                issue_type: "Task".to_string(),
                subtask: false,
                statuses: vec![
                    status("10", "To Do", Some("new")),
                    status("11", "Done", Some("done")),
                ],
            },
            JiraIssueTypeStatuses {
                issue_type_id: "2".to_string(),
                issue_type: "Bug".to_string(),
                subtask: false,
                statuses: vec![status("12", "Triage", None)],
            },
        ];
        assert_eq!(
            format_statuses(&by_type),
            "ISSUE TYPE  ID  CATEGORY  STATUS\n\
             ----------  --  --------  ------\n\
             Task        10  new       To Do\n\
             Task        11  done      Done\n\
             Bug         12  -         Triage\n"
        );
        assert_eq!(format_statuses(&[]), "No statuses found.\n");
    }

    #[tokio::test]
    async fn run_read_project_table_and_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "1", "key": "PROJ", "name": "P",
                    "issueTypes": [{"id": "2", "name": "Task"}]
                })),
            )
            .expect(3)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        for output in [OutputFormat::Table, OutputFormat::Json, OutputFormat::Jsonl] {
            run_read_project(&client, "PROJ", &output).await.unwrap();
        }
    }

    #[tokio::test]
    async fn run_read_project_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/NOPE"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("No project"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_read_project(&client, "NOPE", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_issue_types_table_and_yaml() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 1, "issueTypes": [{"id": "2", "name": "Task"}]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_issue_types(&client, "PROJ", &OutputFormat::Table)
            .await
            .unwrap();
        run_issue_types(&client, "PROJ", &OutputFormat::Yaml)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_issue_types_and_create_meta_read_the_v2_values_on_server_dc() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/createmeta/PROJ/issuetypes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0, "maxResults": 50, "total": 1, "isLast": true,
                    "values": [{"id": "3", "name": "Task", "subtask": false}]
                })),
            )
            .expect(3)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/createmeta/PROJ/issuetypes/3",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0, "maxResults": 50, "total": 1, "isLast": true,
                    "values": [{
                        "fieldId": "summary", "name": "Summary", "required": true,
                        "schema": {"type": "string", "system": "summary"}
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        run_issue_types(&client, "PROJ", &OutputFormat::Table)
            .await
            .unwrap();
        run_issue_types(&client, "PROJ", &OutputFormat::Yaml)
            .await
            .unwrap();
        run_create_meta(&client, "PROJ", "Task", &OutputFormat::Table)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_statuses_table_and_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/statuses",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": "2", "name": "Task",
                    "statuses": [{"id": "1", "name": "To Do", "statusCategory": {"key": "new"}}]
                }])),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_statuses(&client, "PROJ", &OutputFormat::Table)
            .await
            .unwrap();
        run_statuses(&client, "PROJ", &OutputFormat::Json)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_statuses_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/statuses",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_statuses(&client, "PROJ", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn project_command_execute_new_leaves_propagate_create_client_error() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        for command in [
            ProjectSubcommands::Read(ReadCommand {
                project: "PROJ".to_string(),
                output: OutputFormat::Table,
            }),
            ProjectSubcommands::IssueTypes(IssueTypesCommand {
                project: "PROJ".to_string(),
                output: OutputFormat::Table,
            }),
            ProjectSubcommands::Statuses(StatusesCommand {
                project: "PROJ".to_string(),
                output: OutputFormat::Table,
            }),
        ] {
            assert!(ProjectCommand { command }.execute().await.is_err());
        }
    }

    // ── execute() / execute_with() DI seam (issue #950) ────────────
    //
    // `execute_with` takes an injected client, so the happy path runs against
    // a mock without mutating process-global env. The error-path test drives
    // the production `ProjectCommand::execute` -> `CreateMetaCommand::execute`
    // -> `create_client()` wrappers with credentials cleared behind the one
    // canonical `EnvGuard`, so the env-reading dispatch + `?` propagation run.

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::auth::AtlassianCredentials;
    use crate::cli::atlassian::helpers::create_client_from;

    /// Credentials pointed at a mock server. The mock matches method + path
    /// only; the dummy email/token are never authenticated.
    fn mock_credentials(instance_url: &str) -> AtlassianCredentials {
        AtlassianCredentials {
            instance_url: instance_url.to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "test@example.com".to_string(),
                api_token: "test-token".into(),
            },
        }
    }

    #[tokio::test]
    async fn create_meta_command_execute_with_dispatches_through_client() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", serde_json::json!({}))
            .await;

        let cmd = CreateMetaCommand {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            output: OutputFormat::Yaml,
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn project_command_execute_create_meta_propagates_create_client_error() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = ProjectCommand {
            command: ProjectSubcommands::CreateMeta(CreateMetaCommand {
                project: "PROJ".to_string(),
                issue_type: "Task".to_string(),
                output: OutputFormat::Yaml,
            }),
        };
        assert!(cmd.execute().await.is_err());
    }
}
