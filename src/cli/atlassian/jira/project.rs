//! CLI commands for JIRA projects: listing them, and reading one project's
//! details, issue types, statuses and create screen. The commands that change
//! a project are in [`super::project_admin`].

use std::io::{self, Write};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_group_role::{
    JiraGlobalRoleList, JiraProjectRole, JiraProjectRoleList, JiraRoleActor,
};
use crate::atlassian::jira_types::{
    CreateMeta, JiraIssueType, JiraIssueTypeStatuses, JiraProjectDetails, JiraProjectList,
};
use crate::cli::atlassian::format::{
    print_listing, write_items_jsonl, write_listing, write_scalar_jsonl, Cell, Column,
    JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::project_admin::{
    ArchiveProjectCommand, CreateCommand, DeleteCommand, RestoreCommand, UpdateCommand,
};
use crate::cli::atlassian::jira::scheme::SchemesCommand;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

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
    ///
    /// Introspects which fields are required, their types, and allowed values —
    /// the pre-flight alternative to attempting a create and recovering from the
    /// HTTP 400.
    CreateMeta(CreateMetaCommand),
    /// Shows the schemes a company-managed project uses (mirrors the `jira_project_schemes` MCP tool).
    ///
    /// Names the workflow, issue type, issue type screen, field, permission,
    /// notification and issue security schemes by ID, and the workflow and
    /// the create, edit and view screens of each issue type. A team-managed project has no such
    /// schemes and is refused. Requires the Administer Jira global permission.
    /// Jira Cloud only.
    Schemes(SchemesCommand),
    /// Lists a project's roles or all global project roles (mirrors the `jira_project_roles` MCP tool).
    ///
    /// Pass a project key/URL to list the roles available in that project, or
    /// `--global` to list all global project role definitions (requires the
    /// Administer Jira global permission). Jira Cloud only.
    Roles(RolesCommand),
    /// Shows a project role's details and actors (mirrors the `jira_project_role_get` MCP tool).
    ///
    /// ROLE may be a numeric role ID or a role name (matched ignoring case).
    /// Lists the user and group actors assigned to the role in that project.
    /// Jira Cloud only.
    Role(RoleCommand),
    /// Creates a project (mirrors the `jira_project_create` MCP tool).
    ///
    /// The type, or a template, says what kind of project it is; without a
    /// template Jira picks the type's default, which for `software` is
    /// company-managed. The lead is you unless `--lead` says otherwise.
    ///
    /// `--shared-with` gives the new project the schemes of a company-managed
    /// one, and the `--*-scheme` flags name existing schemes by ID. Sharing is
    /// not copying: a later change to a shared workflow or screen changes
    /// every project that uses it. The priority scheme is not shared, as Jira's
    /// create takes none. Jira takes no `--template` with `--shared-with` or a
    /// workflow, issue type, issue type screen or field scheme.
    ///
    /// Requires the Administer Jira global permission. Jira Cloud only.
    Create(CreateCommand),
    /// Updates a project's name, description, URL, lead or default assignee (mirrors the `jira_project_update` MCP tool).
    ///
    /// Only what you pass is changed. Requires the Administer Projects
    /// permission in the project. Jira Cloud only.
    Update(UpdateCommand),
    /// Moves a project to the trash, or deletes it for good (mirrors the `jira_project_delete` MCP tool).
    ///
    /// The trash keeps a project for 60 days, during which `jira project
    /// restore` brings it back; `--permanent` deletes it and everything in it
    /// at once, which cannot be undone. Asks first unless `--force`. An
    /// archived project is refused; restore it first. Requires the Administer Jira global
    /// permission. Jira Cloud only.
    Delete(DeleteCommand),
    /// Archives a project (mirrors the `jira_project_archive` MCP tool).
    ///
    /// The project and its issues are taken out of use until `jira project
    /// restore` brings them back. Asks first unless `--force`. Requires the
    /// Administer Jira global permission and, for archiving, a Premium or
    /// Enterprise plan. Jira Cloud only. Not tested against a site.
    Archive(ArchiveProjectCommand),
    /// Restores a project from the trash or the archive (mirrors the `jira_project_restore` MCP tool).
    ///
    /// An archived project is asked about first, unless `--force`; restoring
    /// one is not tested against a site. Jira Cloud only.
    Restore(RestoreCommand),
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
            ProjectSubcommands::Schemes(cmd) => cmd.execute().await,
            ProjectSubcommands::Roles(cmd) => cmd.execute().await,
            ProjectSubcommands::Role(cmd) => cmd.execute().await,
            ProjectSubcommands::Create(cmd) => cmd.execute().await,
            ProjectSubcommands::Update(cmd) => cmd.execute().await,
            ProjectSubcommands::Delete(cmd) => cmd.execute().await,
            ProjectSubcommands::Archive(cmd) => cmd.execute().await,
            ProjectSubcommands::Restore(cmd) => cmd.execute().await,
        }
    }
}

/// Lists all accessible JIRA projects.
#[derive(Parser)]
pub struct ListCommand {
    /// Filter by key or name: projects whose key or name contains this text,
    /// in any case. A blank value filters nothing.
    #[arg(long, value_name = "TEXT")]
    pub query: Option<String>,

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
        run_list_projects(&client, self.query.as_deref(), self.limit, &self.output).await
    }
}

/// Fetches and displays projects.
async fn run_list_projects(
    client: &AtlassianClient,
    query: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.search_projects(query, limit).await?;
    print_listing(&result, output, || projects_listing(&result))
}

/// The projects as a listing.
fn projects_listing(result: &JiraProjectList) -> Listing {
    let columns = [
        Column::new("KEY").min_width(3),
        Column::new("TYPE"),
        Column::new("LEAD"),
        Column::new("NAME"),
    ];
    let rows = result.projects.iter().map(|project| {
        vec![
            Cell::new(&project.key),
            Cell::optional(project.project_type.as_deref()),
            Cell::optional(project.lead.as_deref()),
            Cell::new(&project.name),
        ]
    });
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No projects found.")
        .maybe_note(result.truncation_note())
}

/// Shows one project's details.
#[derive(Parser)]
pub struct ReadCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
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
    print_listing(&details, output, || project_listing(&details))
}

/// A project: `table` shows its details, then its issue types as a table;
/// `csv` and `plain` show one row per field, and one per issue type.
fn project_listing(project: &JiraProjectDetails) -> Listing {
    let fields = [
        ("Key", Some(project.key.as_str())),
        ("Name", Some(project.name.as_str())),
        ("ID", Some(project.id.as_str())),
        ("Type", project.project_type.as_deref()),
        ("Style", project.style.as_deref()),
        ("Lead", project.lead.as_deref()),
        ("Description", project.description.as_deref()),
    ];
    let mut text = String::new();
    for (label, value) in fields {
        // Continuation lines of a multi-line value stay under the value column,
        // and only the description may have them.
        let value = value.unwrap_or("-");
        let value = if label == "Description" {
            terminal::indented(value, 13)
        } else {
            terminal::line(value)
        };
        text.push_str(&format!("{:<13}{value}\n", format!("{label}:")));
    }
    text.push_str("\nIssue types:\n");
    text.push_str(&issue_types_table_text(&project.issue_types));

    let mut table = Table::fields(fields.map(|(label, value)| (label, Cell::optional(value))));
    for t in &project.issue_types {
        table.push(vec![
            "Issue type".into(),
            format!("{} (ID {})", t.name, t.id).into(),
        ]);
    }
    Listing::new(table).text(text)
}

/// The issue types as the project view shows them.
fn issue_types_table_text(types: &[JiraIssueType]) -> String {
    if types.is_empty() {
        format!("{NO_ISSUE_TYPES}\n")
    } else {
        issue_types_table(types).text()
    }
}

/// Lists the issue types you may create in a project.
#[derive(Parser)]
pub struct IssueTypesCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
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
    print_listing(&types, output, || issue_types_listing(&types))
}

/// What the issue type listings say when there are none.
const NO_ISSUE_TYPES: &str = "No issue types found.";

/// The issue types as a table.
fn issue_types_table(types: &[JiraIssueType]) -> Table {
    let rows = types.iter().map(|t| {
        vec![
            Cell::new(&t.id),
            Cell::optional(t.hierarchy_level.map(|l| l.to_string())),
            Cell::mark(t.subtask),
            Cell::new(&t.name),
        ]
    });
    Table::new(["ID", "LEVEL", "SUBTASK", "NAME"])
        .full_rule()
        .rows(rows)
}

/// The issue types as a listing.
fn issue_types_listing(types: &[JiraIssueType]) -> Listing {
    Listing::new(issue_types_table(types)).empty_text(NO_ISSUE_TYPES)
}

/// Lists a project's statuses by issue type.
#[derive(Parser)]
pub struct StatusesCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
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
    print_listing(&by_type, output, || statuses_listing(&by_type))
}

/// The statuses as a listing, one row per issue type and status.
fn statuses_listing(by_type: &[JiraIssueTypeStatuses]) -> Listing {
    let rows = by_type.iter().flat_map(|t| {
        t.statuses.iter().map(|s| {
            vec![
                Cell::new(&t.issue_type),
                Cell::new(&s.id),
                Cell::optional(s.category.as_deref()),
                Cell::new(&s.name),
            ]
        })
    });
    let table = Table::new(["ISSUE TYPE", "ID", "CATEGORY", "STATUS"])
        .full_rule()
        .rows(rows);
    Listing::new(table).empty_text("No statuses found.")
}

/// Shows the create-screen fields for a project + issue type.
#[derive(Parser)]
pub struct CreateMetaCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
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
    print_listing(&meta, output, || create_meta_listing(&meta))
}

/// The create-screen fields as a listing.
fn create_meta_listing(meta: &CreateMeta) -> Listing {
    let columns = [
        Column::new("REQUIRED"),
        Column::new("FIELD ID"),
        Column::new("TYPE"),
        Column::new("NAME"),
        Column::new("ALLOWED"),
    ];
    let rows = meta.fields.iter().map(|field| {
        vec![
            Cell::mark(field.required),
            Cell::new(&field.field_id),
            Cell::new(&field.schema_type),
            Cell::new(&field.name),
            allowed_cell(field),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text(format!(
        "No create-screen fields found for {} / {}.",
        meta.project, meta.issue_type
    ))
}

/// A field's allowed values for the `ALLOWED` column: all of them in `csv` and
/// `plain`, and in `table` the first few, with a count of the rest.
fn allowed_cell(field: &crate::atlassian::jira_types::CreateMetaField) -> Cell {
    allowed_values_cell(&field.allowed_values)
}

/// Formats normalized allowed values for the `ALLOWED` column: all of them in
/// `csv` and `plain`, and in `table` the first few with a count of the rest.
pub(crate) fn allowed_values_cell(
    allowed_values: &[crate::atlassian::jira_types::CreateMetaAllowedValue],
) -> Cell {
    const MAX_SHOWN: usize = 3;
    if allowed_values.is_empty() {
        return Cell::optional(None::<String>);
    }
    let values: Vec<&str> = allowed_values
        .iter()
        .map(|v| v.value.as_deref().unwrap_or("?"))
        .collect();
    let cell = Cell::new(values.join(", "));
    match values.len().checked_sub(MAX_SHOWN) {
        Some(more) if more > 0 => {
            cell.shown_as(format!("{} (+{more} more)", values[..MAX_SHOWN].join(", ")))
        }
        _ => cell,
    }
}

/// Lists a project's roles or all global project roles.
#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("role_scope")
        .required(true)
        .args(["project", "global"]),
))]
pub struct RolesCommand {
    /// Project key (e.g., "PROJ"). Mutually exclusive with `--global`.
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// List all global project roles instead of one project's roles (requires
    /// Administer Jira). Mutually exclusive with PROJECT.
    #[arg(long)]
    pub global: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl RolesCommand {
    /// Fetches and prints the roles.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        run_roles(
            client,
            self.project.as_deref(),
            self.global,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

impl JsonlSerialize for JiraProjectRoleList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.roles.iter(), out)
    }
}

impl JsonlSerialize for JiraGlobalRoleList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.roles.iter(), out)
    }
}

impl JsonlSerialize for JiraProjectRole {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// Fetches and writes either a project's roles or global roles.
async fn run_roles(
    client: &AtlassianClient,
    project: Option<&str>,
    global: bool,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    match (project, global) {
        (Some(project), false) => {
            let result = client.list_project_roles(project).await?;
            write_listing(&result, output, out, || project_roles_listing(&result))
        }
        (None, true) => {
            let result = client.list_global_roles().await?;
            write_listing(&result, output, out, || global_roles_listing(&result))
        }
        _ => bail!("Pass either PROJECT or `--global`, not both."),
    }
}

/// Project roles as a listing.
fn project_roles_listing(result: &JiraProjectRoleList) -> Listing {
    let rows = result
        .roles
        .iter()
        .map(|r| vec![Cell::new(r.id.to_string()), Cell::new(&r.name)]);
    Listing::new(Table::new(["ID", "NAME"]).rows(rows)).empty_text("No project roles found.")
}

/// Global roles as a listing.
fn global_roles_listing(result: &JiraGlobalRoleList) -> Listing {
    let rows = result.roles.iter().map(|r| {
        vec![
            Cell::new(r.id.to_string()),
            Cell::new(&r.name),
            Cell::optional(r.description.as_deref()),
        ]
    });
    Listing::new(Table::new(["ID", "NAME", "DESCRIPTION"]).rows(rows))
        .empty_text("No global roles found.")
}

/// Shows one project role's details and actors.
#[derive(Parser)]
pub struct RoleCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
    pub project: String,

    /// Numeric role ID or role name (matched ignoring case).
    pub role: String,

    /// Exclude inactive user accounts from the actors list.
    #[arg(long)]
    pub exclude_inactive: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl RoleCommand {
    /// Fetches and prints the project role and its actors.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        run_project_role(
            client,
            &self.project,
            &self.role,
            self.exclude_inactive,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Fetches and writes one project role and its actors.
async fn run_project_role(
    client: &AtlassianClient,
    project: &str,
    role: &str,
    exclude_inactive: bool,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client
        .resolve_project_role(project, role, exclude_inactive)
        .await?;
    write_listing(&result, output, out, || project_role_listing(&result))
}

/// Short actor type label for tables.
fn actor_kind(actor: &JiraRoleActor) -> &str {
    match actor.actor_type.as_str() {
        "atlassian-user-role-actor" => "user",
        "atlassian-group-role-actor" => "group",
        other => other,
    }
}

/// Identifier of an actor (account ID for a user, group ID or name for a group).
fn actor_identifier(actor: &JiraRoleActor) -> Option<&str> {
    actor
        .account_id
        .as_deref()
        .or(actor.group_id.as_deref())
        .or(actor.group_name.as_deref())
}

/// One project role: `table` shows its metadata and actors table; `csv` and
/// `plain` show one row per field and one per actor.
fn project_role_listing(role: &JiraProjectRole) -> Listing {
    let id_str = role.id.to_string();
    let scope_str = match (role.scope_type.as_deref(), role.scope_project.as_deref()) {
        (Some(kind), Some(proj)) => Some(format!("{kind} ({proj})")),
        (Some(kind), None) => Some(kind.to_string()),
        _ => None,
    };
    let fields = [
        ("ID", Some(id_str.as_str())),
        ("Name", Some(role.name.as_str())),
        ("Description", role.description.as_deref()),
        ("Scope", scope_str.as_deref()),
    ];
    let mut text = String::new();
    for (label, value) in fields {
        let value = value.unwrap_or("-");
        let value = if label == "Description" {
            terminal::indented(value, 13)
        } else {
            terminal::line(value)
        };
        text.push_str(&format!("{:<13}{value}\n", format!("{label}:")));
    }
    text.push_str("\nActors:\n");
    if role.actors.is_empty() {
        text.push_str("No actors assigned.\n");
    } else {
        let actor_rows = role.actors.iter().map(|a| {
            vec![
                Cell::new(actor_kind(a)),
                Cell::new(&a.display_name),
                Cell::optional(actor_identifier(a)),
            ]
        });
        text.push_str(
            &Table::new(["TYPE", "NAME", "IDENTIFIER"])
                .rows(actor_rows)
                .text(),
        );
    }

    let mut table = Table::fields(fields.map(|(label, value)| (label, Cell::optional(value))));
    for actor in &role.actors {
        let detail = match actor_identifier(actor) {
            Some(id) => format!("{} ({}, {id})", actor.display_name, actor_kind(actor)),
            None => format!("{} ({})", actor.display_name, actor_kind(actor)),
        };
        table.push(vec!["Actor".into(), detail.into()]);
    }
    Listing::new(table).text(text)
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
    fn projects_listing_without_projects() {
        let result = JiraProjectList {
            projects: vec![],
            total: 0,
            has_more: false,
        };
        assert_eq!(
            projects_listing(&result).table_view(),
            "No projects found.\n"
        );
    }

    #[test]
    fn projects_listing_orders_its_columns() {
        let result = JiraProjectList {
            projects: vec![
                sample_project("PROJ", "My Project", Some("software"), Some("Alice")),
                sample_project("OPS", "Operations", Some("business"), None),
            ],
            total: 2,
            has_more: false,
        };
        assert_eq!(
            projects_listing(&result).csv_view(),
            "KEY,TYPE,LEAD,NAME\r\nPROJ,software,Alice,My Project\r\n\
             OPS,business,,Operations\r\n"
        );
    }

    #[test]
    fn projects_listing_notes_further_projects() {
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
        let table = projects_listing(&result).table_view();
        assert!(table.contains("\n\nShowing 1 of 100 projects."), "{table}");
    }

    #[test]
    fn projects_listing_all_fields_none() {
        let result = JiraProjectList {
            projects: vec![sample_project("X", "Minimal", None, None)],
            total: 1,
            has_more: false,
        };
        assert_eq!(
            projects_listing(&result).table_view(),
            "KEY  TYPE  LEAD  NAME\n---  ----  ----  ----\nX    -     -     Minimal\n"
        );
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
        assert!(run_list_projects(&client, None, 50, &OutputFormat::Table)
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
        assert!(run_list_projects(&client, None, 50, &OutputFormat::Json)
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
        let err = run_list_projects(&client, None, 50, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn project_list_command_sends_the_query_flag() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/search"))
            .and(wiremock::matchers::query_param("query", "Web Shop"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "total": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        ProjectCommand::try_parse_from(["project", "list", "--query", "Web Shop"])
            .unwrap()
            .execute()
            .await
            .unwrap();
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn project_command_list_variant() {
        let cmd = ProjectCommand {
            command: ProjectSubcommands::List(ListCommand {
                query: None,
                limit: 50,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, ProjectSubcommands::List(_)));
    }

    #[test]
    fn list_command_defaults() {
        let cmd = ListCommand {
            query: None,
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
    fn create_meta_listing_without_fields() {
        let meta = CreateMeta {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            fields: vec![],
        };
        assert_eq!(
            create_meta_listing(&meta).table_view(),
            "No create-screen fields found for PROJ / Task.\n"
        );
    }

    #[test]
    fn create_meta_listing_orders_its_columns() {
        let meta = CreateMeta {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            fields: vec![
                sample_field("summary", "Summary", true, vec![]),
                sample_field(
                    "customfield_1",
                    "Work Type",
                    false,
                    vec!["Planned", "Unplanned"],
                ),
            ],
        };
        assert_eq!(
            create_meta_listing(&meta).csv_view(),
            "REQUIRED,FIELD ID,TYPE,NAME,ALLOWED\r\nyes,summary,option,Summary,\r\n\
             no,customfield_1,option,Work Type,\"Planned, Unplanned\"\r\n"
        );
    }

    #[test]
    fn allowed_values_are_cut_after_three_in_the_table_only() {
        let meta = CreateMeta {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            fields: vec![sample_field(
                "cf",
                "Sprint",
                false,
                vec!["A", "B", "C", "D", "E"],
            )],
        };
        let listing = create_meta_listing(&meta);
        assert!(listing.table_view().ends_with("A, B, C (+2 more)\n"));
        assert!(listing.plain_view().ends_with("A, B, C, D, E\n"));
    }

    #[test]
    fn allowed_values_show_a_dash_when_there_are_none() {
        let meta = CreateMeta {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            fields: vec![sample_field("summary", "Summary", true, vec![])],
        };
        assert!(create_meta_listing(&meta).table_view().ends_with("  -\n"));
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
    fn project_listing_lists_details_then_issue_types() {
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
        let listing = project_listing(&project);
        assert_eq!(
            listing.csv_view(),
            "FIELD,VALUE\r\nKey,PROJ\r\nName,Project\r\nID,10002\r\nType,software\r\n\
             Style,\r\nLead,Alice\r\nDescription,\"What we build.\nAnd why.\"\r\n\
             Issue type,Epic (ID 10112)\r\n"
        );
        assert_eq!(
            listing.table_view(),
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
    fn issue_types_listing_table_and_empty() {
        let listing = issue_types_listing(&[
            issue_type("1", "Task", false, Some(0)),
            issue_type("2", "Subtask", true, None),
        ]);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",LEVEL,SUBTASK,NAME\r\n1,0,no,Task\r\n2,,yes,Subtask\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID  LEVEL  SUBTASK  NAME\n\
             --  -----  -------  -------\n\
             1   0      -        Task\n\
             2   -      yes      Subtask\n"
        );
        assert_eq!(
            issue_types_listing(&[]).table_view(),
            "No issue types found.\n"
        );
        assert_eq!(issue_types_table_text(&[]), "No issue types found.\n");
    }

    #[test]
    fn statuses_listing_one_row_per_type_and_status() {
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
            statuses_listing(&by_type).csv_view(),
            "ISSUE TYPE,ID,CATEGORY,STATUS\r\nTask,10,new,To Do\r\nTask,11,done,Done\r\n\
             Bug,12,,Triage\r\n"
        );
        assert_eq!(
            statuses_listing(&by_type).table_view(),
            "ISSUE TYPE  ID  CATEGORY  STATUS\n\
             ----------  --  --------  ------\n\
             Task        10  new       To Do\n\
             Task        11  done      Done\n\
             Bug         12  -         Triage\n"
        );
        assert_eq!(statuses_listing(&[]).table_view(), "No statuses found.\n");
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

    #[tokio::test]
    async fn run_roles_project_and_global_and_validation() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ/role"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "Developers": "https://example.atlassian.net/rest/api/3/project/10000/role/10002"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/role"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    { "id": 10001, "name": "Administrators", "description": "Admins" }
                ])),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();

        let mut proj_out = Vec::new();
        run_roles(
            &client,
            Some("PROJ"),
            false,
            &OutputFormat::Table,
            &mut proj_out,
        )
        .await
        .unwrap();
        let proj_text = String::from_utf8(proj_out).unwrap();
        assert!(proj_text.contains("10002"));
        assert!(proj_text.contains("Developers"));

        let mut global_out = Vec::new();
        run_roles(&client, None, true, &OutputFormat::Table, &mut global_out)
            .await
            .unwrap();
        let global_text = String::from_utf8(global_out).unwrap();
        assert!(global_text.contains("10001"));
        assert!(global_text.contains("Administrators"));
        assert!(global_text.contains("Admins"));

        let mut proj_jsonl = Vec::new();
        run_roles(
            &client,
            Some("PROJ"),
            false,
            &OutputFormat::Jsonl,
            &mut proj_jsonl,
        )
        .await
        .unwrap();
        assert!(String::from_utf8(proj_jsonl)
            .unwrap()
            .contains("\"name\":\"Developers\""));

        let mut global_jsonl = Vec::new();
        run_roles(&client, None, true, &OutputFormat::Jsonl, &mut global_jsonl)
            .await
            .unwrap();
        assert!(String::from_utf8(global_jsonl)
            .unwrap()
            .contains("\"name\":\"Administrators\""));

        let mut err_out = Vec::new();
        assert!(run_roles(
            &client,
            Some("PROJ"),
            true,
            &OutputFormat::Table,
            &mut err_out
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn run_project_role_renders_metadata_and_actors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/role/10002",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 10002,
                    "name": "Developers",
                    "description": "Project devs",
                    "scope": { "type": "PROJECT", "project": { "key": "PROJ" } },
                    "actors": [
                        {
                            "id": 1,
                            "displayName": "Alice",
                            "type": "atlassian-user-role-actor",
                            "actorUser": { "accountId": "acc-1" }
                        },
                        {
                            "id": 2,
                            "displayName": "jira-devs",
                            "type": "atlassian-group-role-actor",
                            "actorGroup": { "name": "jira-devs", "groupId": "grp-1" }
                        }
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_project_role(
            &client,
            "PROJ",
            "10002",
            false,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Developers"));
        assert!(text.contains("PROJECT (PROJ)"));
        assert!(text.contains("user"));
        assert!(text.contains("acc-1"));
        assert!(text.contains("group"));
        assert!(text.contains("grp-1"));

        let mut csv_out = Vec::new();
        run_project_role(
            &client,
            "PROJ",
            "10002",
            false,
            &OutputFormat::Csv,
            &mut csv_out,
        )
        .await
        .unwrap();
        let csv = String::from_utf8(csv_out).unwrap();
        assert!(csv.contains("Actor"));
        assert!(csv.contains("Alice (user, acc-1)"));

        let mut jsonl_out = Vec::new();
        run_project_role(
            &client,
            "PROJ",
            "10002",
            false,
            &OutputFormat::Jsonl,
            &mut jsonl_out,
        )
        .await
        .unwrap();
        assert!(String::from_utf8(jsonl_out)
            .unwrap()
            .contains("\"name\":\"Developers\""));
    }

    #[test]
    fn project_role_listing_handles_empty_actors_and_unknown_actor_type() {
        let empty = JiraProjectRole {
            id: 1,
            name: "Empty".to_string(),
            description: None,
            scope_type: Some("GLOBAL".to_string()),
            scope_project: None,
            actors: vec![],
        };
        let mut out = Vec::new();
        write_listing(&empty, &OutputFormat::Table, &mut out, || {
            project_role_listing(&empty)
        })
        .unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("No actors assigned."));

        let custom = JiraProjectRole {
            id: 2,
            name: "Custom".to_string(),
            description: None,
            scope_type: None,
            scope_project: None,
            actors: vec![JiraRoleActor {
                id: None,
                display_name: "Bot".to_string(),
                actor_type: "custom-actor".to_string(),
                account_id: None,
                group_name: None,
                group_id: None,
            }],
        };
        let mut csv_out = Vec::new();
        write_listing(&custom, &OutputFormat::Csv, &mut csv_out, || {
            project_role_listing(&custom)
        })
        .unwrap();
        assert!(String::from_utf8(csv_out)
            .unwrap()
            .contains("Bot (custom-actor)"));
    }

    #[tokio::test]
    async fn role_commands_execute_with_dispatches_through_client() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ/role"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/role/10002",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 10002,
                    "name": "Developers",
                    "actors": []
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let roles_cmd = RolesCommand {
            project: Some("PROJ".to_string()),
            global: false,
            output: OutputFormat::Json,
        };
        assert!(roles_cmd.execute_with(&client).await.is_ok());

        let role_cmd = RoleCommand {
            project: "PROJ".to_string(),
            role: "10002".to_string(),
            exclude_inactive: false,
            output: OutputFormat::Json,
        };
        assert!(role_cmd.execute_with(&client).await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn project_command_execute_roles_propagates_create_client_error() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        let roles = ProjectCommand {
            command: ProjectSubcommands::Roles(RolesCommand {
                project: Some("PROJ".to_string()),
                global: false,
                output: OutputFormat::Json,
            }),
        };
        assert!(roles.execute().await.is_err());

        let role = ProjectCommand {
            command: ProjectSubcommands::Role(RoleCommand {
                project: "PROJ".to_string(),
                role: "10002".to_string(),
                exclude_inactive: false,
                output: OutputFormat::Json,
            }),
        };
        assert!(role.execute().await.is_err());
    }
}
