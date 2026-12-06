//! CLI commands for JIRA Cloud workflows: listing/searching workflows and
//! inspecting one workflow's statuses and transitions.

use std::io::{self, Write};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_workflow_screen::{
    JiraWorkflow, JiraWorkflowList, JiraWorkflowTransition, WorkflowListOptions,
    WorkflowScopeFilter, WorkflowSelector,
};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Lists, searches and inspects JIRA Cloud workflows.
#[derive(Parser)]
pub struct WorkflowCommand {
    /// The workflow subcommand to execute.
    #[command(subcommand)]
    pub command: WorkflowSubcommands,
}

/// Workflow scope filter accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WorkflowScopeArg {
    /// Company-managed (`GLOBAL`) workflows.
    Global,
    /// Team-managed (`PROJECT`) workflows.
    Project,
}

impl From<WorkflowScopeArg> for WorkflowScopeFilter {
    fn from(arg: WorkflowScopeArg) -> Self {
        match arg {
            WorkflowScopeArg::Global => Self::Global,
            WorkflowScopeArg::Project => Self::Project,
        }
    }
}

/// JIRA workflow subcommands.
#[derive(Subcommand)]
pub enum WorkflowSubcommands {
    /// Lists or searches JIRA Cloud workflows (mirrors the `jira_workflow_list` MCP tool).
    ///
    /// Filter by name substring (`--query`), `--project` (key, numeric ID, or
    /// URL), `--scope` (`global` or `project`), or active state (`--active` /
    /// `--inactive`). Pass `--transitions` to include transition definitions on
    /// every workflow in the listing. Requires Administer Jira for global
    /// workflows, or Administer projects / View (read-only) workflow for
    /// project-scoped workflows. Jira Cloud only.
    List(WorkflowListCommand),
    /// Shows one JIRA Cloud workflow with its statuses and transitions (mirrors the `jira_workflow_get` MCP tool).
    ///
    /// Pass a workflow name or UUID, or pass `--project` and `--issue-type`
    /// together to inspect the workflow mapped to that project and issue type.
    /// Shows resolved status names, categories, transition paths, transition
    /// screen IDs, and rule keys. Jira Cloud only.
    Show(WorkflowShowCommand),
}

impl WorkflowCommand {
    /// Executes the workflow command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WorkflowSubcommands::List(cmd) => cmd.execute().await,
            WorkflowSubcommands::Show(cmd) => cmd.execute().await,
        }
    }
}

/// Lists or searches JIRA Cloud workflows.
#[derive(Parser)]
pub struct WorkflowListCommand {
    /// Substring to match anywhere in a workflow name, ignoring case.
    #[arg(long, value_name = "TEXT")]
    pub query: Option<String>,

    /// Filter to workflows associated with this project (key, numeric ID, or URL).
    #[arg(long, value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Filter by workflow scope (`global` or `project`).
    #[arg(long, value_enum)]
    pub scope: Option<WorkflowScopeArg>,

    /// Include only active workflows.
    #[arg(long, conflicts_with = "inactive")]
    pub active: bool,

    /// Include only inactive workflows.
    #[arg(long, conflicts_with = "active")]
    pub inactive: bool,

    /// Expand transitions on each workflow in the response.
    #[arg(long)]
    pub transitions: bool,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl WorkflowListCommand {
    /// Fetches and prints matching workflows.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        let options = self.options();
        run_workflow_list(client, &options, &self.output, &mut io::stdout()).await
    }

    fn options(&self) -> WorkflowListOptions {
        let is_active = if self.active {
            Some(true)
        } else if self.inactive {
            Some(false)
        } else {
            None
        };
        WorkflowListOptions {
            query: self.query.clone(),
            project: self.project.clone(),
            scope: self.scope.map(Into::into),
            is_active,
            include_transitions: self.transitions,
            limit: self.limit,
        }
    }
}

/// Shows one JIRA Cloud workflow with its statuses and transitions.
#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("workflow_selector")
        .required(true)
        .args(["workflow", "project"]),
))]
pub struct WorkflowShowCommand {
    /// Workflow name or UUID (from `jira workflow list`). Mutually exclusive with `--project`.
    #[arg(value_name = "WORKFLOW", conflicts_with_all = ["project", "issue_type"])]
    pub workflow: Option<String>,

    /// Project key, numeric ID, or URL. Must be paired with `--issue-type`.
    #[arg(long, value_name = "PROJECT", requires = "issue_type", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Issue type ID or name in `--project` (e.g. `Task`). Must be paired with `--project`.
    #[arg(long = "issue-type", value_name = "TYPE", requires = "project")]
    pub issue_type: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl WorkflowShowCommand {
    /// Fetches and prints the workflow graph.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        let selector = self.selector()?;
        run_workflow_show(client, &selector, &self.output, &mut io::stdout()).await
    }

    fn selector(&self) -> Result<WorkflowSelector> {
        match (&self.workflow, &self.project, &self.issue_type) {
            (Some(wf), None, None) => Ok(WorkflowSelector::NameOrId(wf.clone())),
            (None, Some(project), Some(issue_type)) => Ok(WorkflowSelector::ProjectAndIssueType {
                project: project.clone(),
                issue_type: issue_type.clone(),
            }),
            _ => bail!("Pass either WORKFLOW or both `--project` and `--issue-type`."),
        }
    }
}

impl JsonlSerialize for JiraWorkflowList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.workflows.iter(), out)
    }
}

impl JsonlSerialize for JiraWorkflow {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// Fetches workflows and writes the formatted output to `out`.
async fn run_workflow_list(
    client: &AtlassianClient,
    options: &WorkflowListOptions,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client.list_jira_workflows(options).await?;
    write_listing(&result, output, out, || workflows_listing(&result))
}

/// Fetches one workflow and writes the formatted output to `out`.
async fn run_workflow_show(
    client: &AtlassianClient,
    selector: &WorkflowSelector,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let workflow = client.get_jira_workflow(selector).await?;
    write_listing(&workflow, output, out, || workflow_listing(&workflow))
}

/// Formats a workflow's scope label.
fn format_workflow_scope(workflow: &JiraWorkflow) -> Option<String> {
    match (
        workflow.scope_type.as_deref(),
        workflow.scope_project_id.as_deref(),
    ) {
        (Some(kind), Some(proj)) => Some(format!("{kind} ({proj})")),
        (Some(kind), None) => Some(kind.to_string()),
        _ => None,
    }
}

/// Workflow search results as a listing.
fn workflows_listing(result: &JiraWorkflowList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("SCOPE"),
        Column::new("STATUSES"),
        Column::new("TRANSITIONS").when_filled(),
        Column::new("DESCRIPTION"),
    ];
    let rows = result.workflows.iter().map(|wf| {
        let scope = format_workflow_scope(wf);
        let transitions_count = wf.transitions.as_ref().map(|t| t.len().to_string());
        vec![
            Cell::new(&wf.id),
            Cell::new(&wf.name),
            Cell::optional(scope.as_deref()),
            Cell::new(wf.statuses.len().to_string()),
            Cell::optional(transitions_count.as_deref()),
            Cell::optional(wf.description.as_deref()),
        ]
    });
    let noun = if result.total == 1 {
        "workflow"
    } else {
        "workflows"
    };
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No workflows found.")
        .maybe_note(result.has_more.then(|| {
            format!(
                "Showing the first {} {noun}; more exist (raise --limit, or 0 for all).",
                result.total
            )
        }))
}

/// Formats the source side of a workflow transition for display.
fn format_transition_from(transition: &JiraWorkflowTransition) -> String {
    if !transition.from_statuses.is_empty() {
        return transition
            .from_statuses
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }
    match transition.transition_type.as_str() {
        "INITIAL" => "(initial)".to_string(),
        "GLOBAL" => "(any)".to_string(),
        _ => "-".to_string(),
    }
}

/// One workflow: `table` shows metadata, statuses table, and transitions table;
/// `csv` and `plain` show one row per field, status, and transition.
fn workflow_listing(workflow: &JiraWorkflow) -> Listing {
    let scope_str = format_workflow_scope(workflow);
    let editable_str = workflow.is_editable.map(|b| if b { "yes" } else { "no" });
    let version_str = workflow.version_number.map(|v| v.to_string());

    let fields = [
        ("ID", Some(workflow.id.as_str())),
        ("Name", Some(workflow.name.as_str())),
        ("Description", workflow.description.as_deref()),
        ("Scope", scope_str.as_deref()),
        ("Editable", editable_str),
        ("Version", version_str.as_deref()),
        ("Created", workflow.created.as_deref()),
        ("Updated", workflow.updated.as_deref()),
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

    text.push_str("\nStatuses:\n");
    if workflow.statuses.is_empty() {
        text.push_str("No statuses.\n");
    } else {
        let status_rows = workflow.statuses.iter().map(|s| {
            let name = if s.deprecated {
                format!("{} (deprecated)", s.name)
            } else {
                s.name.clone()
            };
            vec![
                Cell::optional(s.id.as_deref()),
                Cell::new(name),
                Cell::optional(s.status_category.as_deref()),
            ]
        });
        text.push_str(
            &Table::new(["ID", "NAME", "CATEGORY"])
                .rows(status_rows)
                .text(),
        );
    }

    text.push_str("\nTransitions:\n");
    let transitions = workflow.transitions.as_deref().unwrap_or(&[]);
    if transitions.is_empty() {
        text.push_str("No transitions.\n");
    } else {
        let tr_rows = transitions.iter().map(|tr| {
            let from = format_transition_from(tr);
            let to = tr.to_status.as_ref().map(|s| s.name.as_str());
            vec![
                Cell::new(&tr.id),
                Cell::new(&tr.name),
                Cell::new(&tr.transition_type),
                Cell::new(from),
                Cell::optional(to),
                Cell::optional(tr.screen_id.as_deref()),
            ]
        });
        text.push_str(
            &Table::new(["ID", "NAME", "TYPE", "FROM", "TO", "SCREEN"])
                .rows(tr_rows)
                .text(),
        );
    }

    let mut table = Table::fields(
        fields
            .into_iter()
            .filter_map(|(label, value)| value.map(|v| (label, Cell::new(v)))),
    );
    for s in &workflow.statuses {
        let mut parts = vec![s.name.clone()];
        if let Some(id) = &s.id {
            parts.push(format!("id {id}"));
        }
        if let Some(cat) = &s.status_category {
            parts.push(cat.clone());
        }
        if s.deprecated {
            parts.push("deprecated".to_string());
        }
        table.push(vec!["Status".into(), parts.join(", ").into()]);
    }
    for tr in transitions {
        let from = format_transition_from(tr);
        let to = tr.to_status.as_ref().map_or("-", |s| s.name.as_str());
        let mut detail = format!(
            "{} (#{}, {}): {from} -> {to}",
            tr.name, tr.id, tr.transition_type
        );
        if let Some(screen) = &tr.screen_id {
            detail.push_str(&format!(" [screen {screen}]"));
        }
        table.push(vec!["Transition".into(), detail.into()]);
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
    async fn run_workflow_list_renders_table_jsonl_and_truncation_note() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": false,
                "statuses": [{ "id": "1", "name": "To Do", "statusReference": "s1" }],
                "values": [{
                    "id": "wf-1",
                    "name": "Software Workflow",
                    "description": "Main",
                    "scope": { "type": "GLOBAL" },
                    "statuses": [{ "statusReference": "s1" }],
                    "transitions": [{ "id": "1", "name": "Create", "type": "INITIAL", "toStatusReference": "s1" }]
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let opts = WorkflowListOptions {
            include_transitions: true,
            limit: 1,
            ..WorkflowListOptions::default()
        };
        let mut out = Vec::new();
        run_workflow_list(&client, &opts, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("TRANSITIONS"));
        assert!(text.contains("Software Workflow"));
        assert!(text.contains("Showing the first 1 workflow; more exist"));

        let mut jsonl_out = Vec::new();
        run_workflow_list(&client, &opts, &OutputFormat::Jsonl, &mut jsonl_out)
            .await
            .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert!(jsonl.contains("\"name\":\"Software Workflow\""));
    }

    #[tokio::test]
    async fn run_workflow_list_empty_and_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 0,
                "isLast": true,
                "statuses": [],
                "values": []
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let opts = WorkflowListOptions::default();
        let mut out = Vec::new();
        run_workflow_list(&client, &opts, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "No workflows found."
        );

        let mut json_out = Vec::new();
        run_workflow_list(&client, &opts, &OutputFormat::Json, &mut json_out)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(v["total"], 0);
    }

    #[tokio::test]
    async fn run_workflow_show_renders_table_plain_and_jsonl() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [
                    { "id": "1", "name": "To Do", "statusCategory": "TODO", "statusReference": "s1" },
                    { "id": "2", "name": "Done", "statusCategory": "DONE", "statusReference": "s2" }
                ],
                "workflows": [{
                    "id": "wf-1",
                    "name": "Simple Workflow",
                    "description": "Line 1",
                    "scope": { "type": "PROJECT", "project": { "id": "10001" } },
                    "isEditable": true,
                    "version": { "versionNumber": 2 },
                    "created": "2025-01-01T00:00:00Z",
                    "updated": "2025-01-02T00:00:00Z",
                    "statuses": [
                        { "statusReference": "s1" },
                        { "statusReference": "s2", "deprecated": true }
                    ],
                    "transitions": [
                        { "id": "1", "name": "Create", "type": "INITIAL", "toStatusReference": "s1" },
                        { "id": "2", "name": "Any to Done", "type": "GLOBAL", "toStatusReference": "s2" },
                        {
                            "id": "3",
                            "name": "Finish",
                            "type": "DIRECTED",
                            "links": [{ "fromStatusReference": "s1" }],
                            "toStatusReference": "s2",
                            "transitionScreen": {
                                "ruleKey": "system:screen",
                                "parameters": { "screenId": "10050" }
                            }
                        },
                        { "id": "4", "name": "Custom", "type": "OTHER", "toStatusReference": "s2" }
                    ]
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let sel = WorkflowSelector::NameOrId("Simple Workflow".to_string());

        let mut table_out = Vec::new();
        run_workflow_show(&client, &sel, &OutputFormat::Table, &mut table_out)
            .await
            .unwrap();
        let text = String::from_utf8(table_out).unwrap();
        assert!(text.contains("Simple Workflow"));
        assert!(text.contains("PROJECT (10001)"));
        assert!(text.contains("Done (deprecated)"));
        assert!(text.contains("(initial)"));
        assert!(text.contains("(any)"));
        assert!(text.contains("10050"));

        let mut plain_out = Vec::new();
        run_workflow_show(&client, &sel, &OutputFormat::Plain, &mut plain_out)
            .await
            .unwrap();
        let plain = String::from_utf8(plain_out).unwrap();
        assert!(plain.contains("Status\tDone, id 2, DONE, deprecated"));
        assert!(plain.contains("Transition\tFinish (#3, DIRECTED): To Do -> Done [screen 10050]"));

        let mut jsonl_out = Vec::new();
        run_workflow_show(&client, &sel, &OutputFormat::Jsonl, &mut jsonl_out)
            .await
            .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert!(jsonl.contains("\"id\":\"wf-1\""));
    }

    #[tokio::test]
    async fn run_workflow_show_empty_statuses_and_transitions() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": [{ "id": "wf-empty", "name": "Empty", "isEditable": false }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_workflow_show(
            &client,
            &WorkflowSelector::NameOrId("Empty".to_string()),
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("No statuses."));
        assert!(text.contains("No transitions."));
        assert!(text.contains("Editable:    no"));
    }

    #[test]
    fn workflow_command_options_and_selector_validation() {
        let list_active = WorkflowListCommand {
            query: None,
            project: None,
            scope: Some(WorkflowScopeArg::Global),
            active: true,
            inactive: false,
            transitions: false,
            limit: 50,
            output: OutputFormat::Table,
        };
        assert_eq!(list_active.options().is_active, Some(true));
        assert_eq!(
            list_active.options().scope,
            Some(WorkflowScopeFilter::Global)
        );

        let list_inactive = WorkflowListCommand {
            query: None,
            project: None,
            scope: Some(WorkflowScopeArg::Project),
            active: false,
            inactive: true,
            transitions: false,
            limit: 50,
            output: OutputFormat::Table,
        };
        assert_eq!(list_inactive.options().is_active, Some(false));
        assert_eq!(
            list_inactive.options().scope,
            Some(WorkflowScopeFilter::Project)
        );

        let by_name = WorkflowShowCommand {
            workflow: Some("jira".to_string()),
            project: None,
            issue_type: None,
            output: OutputFormat::Table,
        };
        assert_eq!(
            by_name.selector().unwrap(),
            WorkflowSelector::NameOrId("jira".to_string())
        );

        let by_pair = WorkflowShowCommand {
            workflow: None,
            project: Some("PROJ".to_string()),
            issue_type: Some("Task".to_string()),
            output: OutputFormat::Table,
        };
        assert_eq!(
            by_pair.selector().unwrap(),
            WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: "Task".to_string(),
            }
        );

        let invalid = WorkflowShowCommand {
            workflow: None,
            project: Some("PROJ".to_string()),
            issue_type: None,
            output: OutputFormat::Table,
        };
        assert!(invalid.selector().is_err());
    }

    #[tokio::test]
    async fn workflow_commands_execute_with_dispatches_through_client() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 0,
                "isLast": true,
                "statuses": [],
                "values": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": [{ "id": "wf-1", "name": "jira" }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let list_cmd = WorkflowListCommand {
            query: None,
            project: None,
            scope: None,
            active: false,
            inactive: false,
            transitions: false,
            limit: 50,
            output: OutputFormat::Json,
        };
        assert!(list_cmd.execute_with(&client).await.is_ok());

        let show_cmd = WorkflowShowCommand {
            workflow: Some("jira".to_string()),
            project: None,
            issue_type: None,
            output: OutputFormat::Json,
        };
        assert!(show_cmd.execute_with(&client).await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn workflow_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let list = WorkflowCommand {
            command: WorkflowSubcommands::List(WorkflowListCommand {
                query: None,
                project: None,
                scope: None,
                active: false,
                inactive: false,
                transitions: false,
                limit: 50,
                output: OutputFormat::Json,
            }),
        };
        assert!(list.execute().await.is_err());

        let show = WorkflowCommand {
            command: WorkflowSubcommands::Show(WorkflowShowCommand {
                workflow: Some("jira".to_string()),
                project: None,
                issue_type: None,
                output: OutputFormat::Json,
            }),
        };
        assert!(show.execute().await.is_err());
    }
}
