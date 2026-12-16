//! CLI commands for JIRA Cloud workflows: listing/searching workflows,
//! inspecting one workflow's statuses, transitions and rules, exporting it,
//! and listing the rules it may use. The commands that write workflows are in
//! [`super::workflow_write`].

use std::collections::BTreeMap;
use std::io::{self, Write};

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};

use super::workflow_write::{
    WorkflowCopyCommand, WorkflowCreateCommand, WorkflowDeleteCommand, WorkflowUpdateCommand,
    WorkflowValidateCommand,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_workflow_screen::{
    workflow_export_json, JiraWorkflow, JiraWorkflowCapabilities, JiraWorkflowCapabilityRule,
    JiraWorkflowConditionGroup, JiraWorkflowList, JiraWorkflowRule, JiraWorkflowTransition,
    WorkflowListOptions, WorkflowScopeFilter, WorkflowSelector,
};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::{create_client, output_text};
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_eprintln, Document};

/// Lists, inspects, exports and writes JIRA Cloud workflows, and lists the rules they may use.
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
    /// screen IDs, and each transition's rules with their parameters:
    /// conditions as a tree of `ALL` and `ANY` groups, validators,
    /// post-functions, triggers, screen rules and properties. Jira Cloud only.
    Show(WorkflowShowCommand),
    /// Exports one JIRA Cloud workflow as JSON (mirrors the `jira_workflow_export` MCP tool).
    ///
    /// Writes what `POST /rest/api/3/workflows` returns for the workflow, its
    /// `statuses` and `workflows`, with every field Jira sent: rule IDs and
    /// parameters, condition groups, properties, layouts, transition ports and
    /// the version. Rule parameters hold IDs of one site (fields, screens,
    /// groups, accounts), so an export is directly reusable only on the site it
    /// came from. Jira Cloud only.
    Export(WorkflowExportCommand),
    /// Lists the rules a JIRA Cloud workflow may use (mirrors the `jira_workflow_capabilities` MCP tool).
    ///
    /// Lists the conditions, validators, post-functions, screen rules and
    /// triggers that Atlassian, Connect apps and Forge apps offer for a
    /// workflow. Jira answers for a workflow, or for a project and issue type
    /// together, not for a project alone. The `system:validate-field-value`
    /// validator says what it checks in its `ruleType` parameter:
    /// `fieldRequired`, `fieldChanged`, `fieldHasSingleValue`,
    /// `fieldMatchesRegularExpression`, `dateFieldComparison` or
    /// `windowDateComparison`. Jira Cloud only.
    Capabilities(WorkflowCapabilitiesCommand),
    /// Copies a JIRA Cloud workflow (mirrors the `jira_workflow_copy` MCP tool).
    ///
    /// The copy has the source's statuses, transitions and rules, and no
    /// project uses it. It is the simplest way to get a workflow of your own
    /// with the same rules. Name the source, or the project and issue type it
    /// serves. The copy keeps the source's transition screens, so editing one
    /// changes both workflows: the output lists them. `--copy-screens` gives it
    /// screens of its own: each is copied once, as `jira screen copy` does, and
    /// named `<source screen> (<NAME>)`. That is several requests; if one
    /// fails, what was made is named and nothing is deleted. Jira Cloud only.
    Copy(WorkflowCopyCommand),
    /// Creates a JIRA Cloud workflow from a definition (mirrors the `jira_workflow_create` MCP tool).
    ///
    /// The definition is what `jira workflow export` writes: `statuses` and one
    /// workflow. Its IDs of one site (statuses, fields, screens, groups) must
    /// exist on this one. A status with an `id` must be given as the site has
    /// it, since Jira would otherwise change it for every workflow that uses
    /// it; a status without an `id` is created. A field jiraiya does not know, or
    /// a value of the wrong shape, is refused, since Jira ignores some without a
    /// word. Jira Cloud only.
    Create(WorkflowCreateCommand),
    /// Replaces a JIRA Cloud workflow with an edited export of it (mirrors the `jira_workflow_update` MCP tool).
    ///
    /// Export the workflow, edit the file and pass it here. The statuses and
    /// transitions in the file replace the workflow's, so a transition or rule
    /// left out is removed, and a description left out is cleared. The change
    /// applies at once to every project using the workflow: what changes and
    /// those projects are shown before you are asked. A file exported before
    /// the workflow last changed is refused. A status with an `id` must be
    /// given as the site has it. To move issues out of a status that is
    /// removed, add Jira's `statusMappings` or `defaultStatusMappings` to the
    /// workflow in the file. Jira Cloud only.
    Update(WorkflowUpdateCommand),
    /// Validates a JIRA Cloud workflow definition without writing it (mirrors the `jira_workflow_validate` MCP tool).
    ///
    /// Prints the errors and warnings Jira gives for the definition as a new
    /// workflow (`--for create`) or as the update of the workflow it was
    /// exported from (`--for update`), and what jiraiya itself would refuse.
    /// Fails when there is an error. Jira Cloud only.
    Validate(WorkflowValidateCommand),
    /// Deletes an inactive JIRA Cloud workflow (mirrors the `jira_workflow_delete` MCP tool).
    ///
    /// A workflow that a project or a workflow scheme uses is refused, with
    /// their names. A deleted workflow cannot be restored. Statuses it used
    /// stay on the site. Needs the Administer Jira permission. Jira Cloud only.
    Delete(WorkflowDeleteCommand),
}

impl WorkflowCommand {
    /// Executes the workflow command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WorkflowSubcommands::List(cmd) => cmd.execute().await,
            WorkflowSubcommands::Show(cmd) => cmd.execute().await,
            WorkflowSubcommands::Export(cmd) => cmd.execute().await,
            WorkflowSubcommands::Capabilities(cmd) => cmd.execute().await,
            WorkflowSubcommands::Copy(cmd) => cmd.execute().await,
            WorkflowSubcommands::Create(cmd) => cmd.execute().await,
            WorkflowSubcommands::Update(cmd) => cmd.execute().await,
            WorkflowSubcommands::Validate(cmd) => cmd.execute().await,
            WorkflowSubcommands::Delete(cmd) => cmd.execute().await,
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

/// The arguments that name one workflow.
#[derive(Args)]
#[command(group(
    clap::ArgGroup::new("workflow_selector")
        .required(true)
        .args(["workflow", "project"]),
))]
pub struct WorkflowSelectorArgs {
    /// Workflow name or UUID (from `jira workflow list`). Mutually exclusive with `--project`.
    #[arg(value_name = "WORKFLOW", conflicts_with_all = ["project", "issue_type"])]
    pub workflow: Option<String>,

    /// Project key, numeric ID, or URL. Must be paired with `--issue-type`.
    #[arg(long, value_name = "PROJECT", requires = "issue_type", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Issue type ID or name in `--project` (e.g. `Task`). Must be paired with `--project`.
    #[arg(long = "issue-type", value_name = "TYPE", requires = "project")]
    pub issue_type: Option<String>,
}

impl WorkflowSelectorArgs {
    pub(super) fn selector(&self) -> Result<WorkflowSelector> {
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

/// Shows one JIRA Cloud workflow with its statuses and transitions.
#[derive(Parser)]
pub struct WorkflowShowCommand {
    /// The workflow to show.
    #[command(flatten)]
    pub target: WorkflowSelectorArgs,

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
        let selector = self.target.selector()?;
        run_workflow_show(client, &selector, &self.output, &mut io::stdout()).await
    }
}

/// Exports one JIRA Cloud workflow as JSON.
#[derive(Parser)]
pub struct WorkflowExportCommand {
    /// The workflow to export.
    #[command(flatten)]
    pub target: WorkflowSelectorArgs,

    /// Output file (writes to stdout if omitted).
    #[arg(long = "out-file", value_name = "PATH")]
    pub out_file: Option<String>,
}

impl WorkflowExportCommand {
    /// Fetches and writes the workflow.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        let selector = self.target.selector()?;
        run_workflow_export(client, &selector, self.out_file.as_deref()).await
    }
}

/// Lists the rules a JIRA Cloud workflow may use.
#[derive(Parser)]
pub struct WorkflowCapabilitiesCommand {
    /// The workflow whose rules to list.
    #[command(flatten)]
    pub target: WorkflowSelectorArgs,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl WorkflowCapabilitiesCommand {
    /// Fetches and prints the available rules.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        let selector = self.target.selector()?;
        run_workflow_capabilities(client, &selector, &self.output, &mut io::stdout()).await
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

impl JsonlSerialize for JiraWorkflowCapabilities {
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

/// Exports one workflow to `out_file` or standard output.
async fn run_workflow_export(
    client: &AtlassianClient,
    selector: &WorkflowSelector,
    out_file: Option<&str>,
) -> Result<()> {
    let export = client.export_jira_workflow(selector).await?;
    output_text(&workflow_export_json(&export)?, Document::Json, out_file)?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    Ok(())
}

/// Fetches the rules a workflow may use and writes the formatted output to
/// `out`.
async fn run_workflow_capabilities(
    client: &AtlassianClient,
    selector: &WorkflowSelector,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let capabilities = client.get_jira_workflow_capabilities(selector).await?;
    // Only the rows need the rules read; the serialized formats print what Jira
    // sent, whatever its shape.
    let rules = match output {
        OutputFormat::Table | OutputFormat::Csv | OutputFormat::Plain => capabilities.rules()?,
        OutputFormat::Json | OutputFormat::Yaml | OutputFormat::Yamls | OutputFormat::Jsonl => {
            Vec::new()
        }
    };
    write_listing(&capabilities, output, out, || capabilities_listing(&rules))
}

/// The available rules as a listing.
fn capabilities_listing(rules: &[JiraWorkflowCapabilityRule]) -> Listing {
    let columns = [
        Column::new("RULE KEY"),
        Column::new("TYPE"),
        Column::new("SOURCE"),
        Column::new("INITIAL"),
        Column::new("NAME"),
        Column::new("TRIGGER TYPE").when_filled(),
        Column::new("INCOMPATIBLE").when_filled(),
        Column::new("DESCRIPTION"),
    ];
    let rows = rules.iter().map(|rule| {
        let initial = rule
            .initial_transition
            .map(|b| if b { "yes" } else { "no" });
        let incompatible = (!rule.incompatible_rule_keys.is_empty())
            .then(|| rule.incompatible_rule_keys.join(", "));
        vec![
            Cell::new(&rule.rule_key),
            Cell::new(&rule.rule_type),
            Cell::new(rule.source),
            Cell::optional(initial),
            Cell::new(&rule.name),
            Cell::optional(rule.trigger_type.as_deref()),
            Cell::optional(incompatible.as_deref()),
            Cell::new(&rule.description),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text("No rules available.")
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

/// The rules of a transition that are not a condition tree, each with the
/// label it is shown under.
fn transition_rules(
    transition: &JiraWorkflowTransition,
) -> [(&'static str, &'static str, &[JiraWorkflowRule]); 4] {
    [
        ("Validators", "Validator", transition.validators.as_slice()),
        ("Post functions", "Post function", &transition.actions),
        ("Triggers", "Trigger", &transition.triggers),
        ("Screen rule", "Screen rule", transition.screen.as_slice()),
    ]
}

/// Whether a transition has anything to show under "Rules".
fn has_rules(transition: &JiraWorkflowTransition) -> bool {
    transition.conditions.is_some()
        || transition_rules(transition)
            .iter()
            .any(|(_, _, rules)| !rules.is_empty())
        || !transition.properties.is_empty()
        || transition.custom_issue_event_id.is_some()
}

/// Appends `name: value`, one line each, indented by `indent` spaces.
fn push_entries(text: &mut String, entries: &BTreeMap<String, String>, indent: usize) {
    for (name, value) in entries {
        let value = if value.is_empty() {
            "\"\"".to_string()
        } else {
            terminal::indented(value, indent + 2)
        };
        text.push_str(&format!(
            "{:indent$}{}: {value}\n",
            "",
            terminal::line(name)
        ));
    }
}

/// Appends a rule's key and, indented below it, its parameters.
fn push_rule(text: &mut String, rule: &JiraWorkflowRule, indent: usize) {
    text.push_str(&format!(
        "{:indent$}{}\n",
        "",
        terminal::line(&rule.rule_key)
    ));
    push_entries(text, &rule.parameters, indent + 2);
}

/// Appends a condition group as a tree.
fn push_condition_group(text: &mut String, group: &JiraWorkflowConditionGroup, indent: usize) {
    let operation = group.operation.as_deref().unwrap_or("GROUP");
    text.push_str(&format!(
        "{:indent$}{} of:\n",
        "",
        terminal::line(operation)
    ));
    for rule in &group.conditions {
        push_rule(text, rule, indent + 2);
    }
    for nested in &group.condition_groups {
        push_condition_group(text, nested, indent + 2);
    }
}

/// The "Rules" section of the `table` form; empty when no transition has any.
fn rules_text(transitions: &[JiraWorkflowTransition]) -> String {
    let mut text = String::new();
    for tr in transitions.iter().filter(|tr| has_rules(tr)) {
        text.push_str(&format!(
            "{} (#{})\n",
            terminal::line(&tr.name),
            terminal::line(&tr.id)
        ));
        if let Some(group) = &tr.conditions {
            text.push_str("  Conditions:\n");
            push_condition_group(&mut text, group, 4);
        }
        for (heading, _, rules) in transition_rules(tr) {
            if rules.is_empty() {
                continue;
            }
            text.push_str(&format!("  {heading}:\n"));
            for rule in rules {
                push_rule(&mut text, rule, 4);
            }
        }
        if !tr.properties.is_empty() {
            text.push_str("  Properties:\n");
            push_entries(&mut text, &tr.properties, 4);
        }
        if let Some(event) = &tr.custom_issue_event_id {
            text.push_str(&format!("  Custom event: {}\n", terminal::line(event)));
        }
    }
    text
}

/// A map as a JSON object, which keeps its names and values apart on one line.
fn json_object(entries: &BTreeMap<String, String>) -> String {
    serde_json::Value::Object(
        entries
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect(),
    )
    .to_string()
}

/// A rule on one line: its key, then its parameters.
fn rule_line(rule: &JiraWorkflowRule) -> String {
    if rule.parameters.is_empty() {
        return rule.rule_key.clone();
    }
    format!("{} {}", rule.rule_key, json_object(&rule.parameters))
}

/// A condition tree on one line, such as `ALL(a, ANY(b, c))`.
fn condition_expression(group: &JiraWorkflowConditionGroup) -> String {
    let parts: Vec<String> = group
        .conditions
        .iter()
        .map(rule_line)
        .chain(group.condition_groups.iter().map(condition_expression))
        .collect();
    format!(
        "{}({})",
        group.operation.as_deref().unwrap_or("GROUP"),
        parts.join(", ")
    )
}

/// One workflow: `table` shows metadata, a statuses table, a transitions table
/// and each transition's rules; `csv` and `plain` show one row per field,
/// status, transition and rule, and one per condition tree.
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
        ("Version ID", workflow.version_id.as_deref()),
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

    let rules = rules_text(transitions);
    if !rules.is_empty() {
        text.push_str("\nRules:\n");
        text.push_str(&rules);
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
    for tr in transitions {
        let name = format!("{} (#{})", tr.name, tr.id);
        if let Some(group) = &tr.conditions {
            let detail = format!("{name}: {}", condition_expression(group));
            table.push(vec!["Condition".into(), detail.into()]);
        }
        for (_, label, rules) in transition_rules(tr) {
            for rule in rules {
                let detail = format!("{name}: {}", rule_line(rule));
                table.push(vec![label.into(), detail.into()]);
            }
        }
        if !tr.properties.is_empty() {
            let detail = format!("{name}: {}", json_object(&tr.properties));
            table.push(vec!["Properties".into(), detail.into()]);
        }
        if let Some(event) = &tr.custom_issue_event_id {
            let detail = format!("{name}: {event}");
            table.push(vec!["Custom event".into(), detail.into()]);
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
    use crate::atlassian::jira_workflow_screen::test_fixtures::WORKFLOW_READ_RESPONSE;

    fn target(
        workflow: Option<&str>,
        project: Option<&str>,
        issue_type: Option<&str>,
    ) -> WorkflowSelectorArgs {
        WorkflowSelectorArgs {
            workflow: workflow.map(String::from),
            project: project.map(String::from),
            issue_type: issue_type.map(String::from),
        }
    }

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

    async fn shown(server: &MockServer, output: OutputFormat) -> String {
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_workflow_show(
            &client,
            &WorkflowSelector::NameOrId("Gate Workflow".to_string()),
            &output,
            &mut out,
        )
        .await
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    async fn gate_workflow_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(WORKFLOW_READ_RESPONSE, "application/json"),
            )
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn run_workflow_show_lists_each_rule_with_its_parameters() {
        let server = gate_workflow_server().await;

        let table = shown(&server, OutputFormat::Table).await;
        assert!(table.contains("Version ID:  f010ac1b-3dd3-43a3-aa66-0ee8a447f76e"));
        let rules = table.split_once("\nRules:\n").unwrap().1;
        assert_eq!(
            rules,
            "Done (#41)
  Conditions:
    ALL of:
      system:restrict-issue-transition
        accountIds: allow-assignee
        roleIds: \"\"
      ANY of:
        system:restrict-from-all-users
          restrictMode: users
        system:block-in-progress-approval
        ALL of:
          system:separation-of-duties
            fromStatusId: 3
            toStatusId: 10017
  Validators:
    system:validate-field-value
      errorMessage: Sign off \"first\"
        then retry
      fieldKey: customfield_10918
      regexp: ^Approved$
      ruleType: fieldMatchesRegularExpression
  Post functions:
    system:update-field
      field: resolution
      mode: replace
      value: 10000
  Triggers:
    system:development-triggers
      enabledTriggers: branch-created-trigger
  Screen rule:
    system:transition-screen
      screenId: 10021
  Properties:
    jira.i18n.title: gh.workflow.preset.done
    opsbar-sequence: 0
  Custom event: 12
"
        );

        let plain = shown(&server, OutputFormat::Plain).await;
        for line in [
            "Condition\tDone (#41): ALL(system:restrict-issue-transition \
             {\"accountIds\":\"allow-assignee\",\"roleIds\":\"\"}, \
             ANY(system:restrict-from-all-users {\"restrictMode\":\"users\"}, \
             system:block-in-progress-approval, \
             ALL(system:separation-of-duties \
             {\"fromStatusId\":\"3\",\"toStatusId\":\"10017\"})))",
            "Validator\tDone (#41): system:validate-field-value \
             {\"errorMessage\":\"Sign off \\\"first\\\"\\nthen retry\",",
            "Post function\tDone (#41): system:update-field {\"field\":\"resolution\",",
            "Trigger\tDone (#41): system:development-triggers {\"enabledTriggers\":",
            "Screen rule\tDone (#41): system:transition-screen {\"screenId\":\"10021\"}",
            "Properties\tDone (#41): {\"jira.i18n.title\":\"gh.workflow.preset.done\",",
            "Custom event\tDone (#41): 12",
        ] {
            assert!(plain.contains(line), "{line} is not in:\n{plain}");
        }

        let csv = shown(&server, OutputFormat::Csv).await;
        assert!(csv.contains("fieldMatchesRegularExpression"), "{csv}");

        for format in [OutputFormat::Json, OutputFormat::Jsonl, OutputFormat::Yaml] {
            let serialized = shown(&server, format).await;
            let value: serde_json::Value = serde_norway::from_str(&serialized).unwrap();
            let transition = &value["transitions"][0];
            assert_eq!(
                transition["validators"][0]["parameters"]["fieldKey"],
                "customfield_10918"
            );
            assert_eq!(
                transition["conditions"]["condition_groups"][0]["operation"],
                "ANY"
            );
        }
    }

    #[tokio::test]
    async fn run_workflow_export_writes_the_response_to_a_file() {
        let server = gate_workflow_server().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.json");

        let command = WorkflowExportCommand {
            target: target(Some("Gate Workflow"), None, None),
            out_file: Some(path.to_string_lossy().into_owned()),
        };
        command.execute_with(&client).await.unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let sent: serde_json::Value = serde_json::from_str(WORKFLOW_READ_RESPONSE).unwrap();
        assert_eq!(written, sent);

        let to_stdout = WorkflowExportCommand {
            target: target(Some("Gate Workflow"), None, None),
            out_file: None,
        };
        to_stdout.execute_with(&client).await.unwrap();
    }

    #[tokio::test]
    async fn run_workflow_capabilities_lists_rules_and_keeps_every_field() {
        let server = gate_workflow_server().await;
        let body = serde_json::json!({
            "editorScope": "GLOBAL",
            "systemRules": [
                { "ruleKey": "system:a", "ruleType": "Condition", "name": "A", "description": "a",
                  "isAvailableForInitialTransition": false,
                  "incompatibleRuleKeys": ["system:b", "system:c"] },
                { "ruleKey": "system:b", "ruleType": "Validator", "name": "B", "description": "b" }
            ],
            "triggerRules": [{ "ruleKey": "system:development-triggers", "availableTypes": [
                { "type": "branch-created-trigger", "name": "Branch created", "description": "c" }
            ]}],
            "futureField": 1
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/capabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let selector = WorkflowSelector::NameOrId("Gate Workflow".to_string());
        let run = |output: OutputFormat| {
            let client = &client;
            let selector = &selector;
            async move {
                let mut out = Vec::new();
                run_workflow_capabilities(client, selector, &output, &mut out)
                    .await
                    .unwrap();
                String::from_utf8(out).unwrap()
            }
        };

        let table = run(OutputFormat::Table).await;
        for text in [
            "RULE KEY",
            "TRIGGER TYPE",
            "INCOMPATIBLE",
            "system:b, system:c",
            "branch-created-trigger",
        ] {
            assert!(table.contains(text), "{text} is not in:\n{table}");
        }
        let plain = run(OutputFormat::Plain).await;
        assert!(
            plain.contains("system:a\tCondition\tsystem\tno\tA"),
            "{plain}"
        );
        for format in [OutputFormat::Json, OutputFormat::Jsonl, OutputFormat::Yaml] {
            let serialized = run(format).await;
            let value: serde_json::Value = serde_norway::from_str(&serialized).unwrap();
            assert_eq!(value, body);
        }

        let command = WorkflowCapabilitiesCommand {
            target: target(Some("Gate Workflow"), None, None),
            output: OutputFormat::Json,
        };
        command.execute_with(&client).await.unwrap();
    }

    #[tokio::test]
    async fn run_workflow_capabilities_serializes_what_the_table_cannot_read() {
        let server = gate_workflow_server().await;
        let body = serde_json::json!({ "systemRules": "not a list" });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/capabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let selector = WorkflowSelector::NameOrId("Gate Workflow".to_string());

        for format in [
            OutputFormat::Json,
            OutputFormat::Yaml,
            OutputFormat::Yamls,
            OutputFormat::Jsonl,
        ] {
            let mut out = Vec::new();
            run_workflow_capabilities(&client, &selector, &format, &mut out)
                .await
                .unwrap();
            let value: serde_json::Value =
                serde_norway::from_str(String::from_utf8(out).unwrap().trim_start_matches("---"))
                    .unwrap();
            assert_eq!(value, body, "{format:?}");
        }
        for format in [OutputFormat::Table, OutputFormat::Csv, OutputFormat::Plain] {
            let mut out = Vec::new();
            let result = run_workflow_capabilities(&client, &selector, &format, &mut out).await;
            assert!(result.is_err(), "{format:?}");
        }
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
        assert!(!text.contains("Rules:"));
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

        let by_name = target(Some("jira"), None, None);
        assert_eq!(
            by_name.selector().unwrap(),
            WorkflowSelector::NameOrId("jira".to_string())
        );

        let by_pair = target(None, Some("PROJ"), Some("Task"));
        assert_eq!(
            by_pair.selector().unwrap(),
            WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: "Task".to_string(),
            }
        );

        let invalid = target(None, Some("PROJ"), None);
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
            target: target(Some("jira"), None, None),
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
                target: target(Some("jira"), None, None),
                output: OutputFormat::Json,
            }),
        };
        assert!(show.execute().await.is_err());

        let export = WorkflowCommand {
            command: WorkflowSubcommands::Export(WorkflowExportCommand {
                target: target(Some("jira"), None, None),
                out_file: None,
            }),
        };
        assert!(export.execute().await.is_err());

        let capabilities = WorkflowCommand {
            command: WorkflowSubcommands::Capabilities(WorkflowCapabilitiesCommand {
                target: target(Some("jira"), None, None),
                output: OutputFormat::Json,
            }),
        };
        assert!(capabilities.execute().await.is_err());
    }
}
