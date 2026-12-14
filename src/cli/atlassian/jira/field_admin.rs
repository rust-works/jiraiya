//! CLI commands that write JIRA custom fields, their contexts and options,
//! field schemes and field associations. Each builds a [`FieldChange`], which
//! is planned, shown or confirmed, and sent in one place ([`run_change`]).

use std::io::{self, BufRead, Write};

use anyhow::{bail, Context, Result};
use clap::{ArgGroup, Args, Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_field_scheme::{JiraFieldScheme, JiraFieldSchemeDetail};
use crate::atlassian::jira_field_write::{FieldChange, FieldWrite, JiraFieldContext};
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::ask;
use crate::utils::terminal::{self, safe_writeln};

/// The `--dry-run` of a write that only adds.
#[derive(Args, Clone, Copy, Debug, Default)]
pub struct DryRunArg {
    /// Reads what the change touches and prints the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

/// The flags of a write that may replace or remove configuration.
#[derive(Args, Clone, Copy, Debug, Default)]
pub struct GuardArgs {
    /// Skips the confirmation prompt. What the change reaches is still
    /// printed.
    #[arg(long)]
    pub force: bool,

    /// Reads what the change touches and prints the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl From<DryRunArg> for GuardArgs {
    fn from(arg: DryRunArg) -> Self {
        Self {
            force: false,
            dry_run: arg.dry_run,
        }
    }
}

/// Plans `change`, then shows it (`--dry-run`), or asks where it is to be
/// confirmed, plans it again, and sends it.
async fn run_change(
    client: &AtlassianClient,
    change: &FieldChange,
    guard: GuardArgs,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let plan = client.plan_field_change(change).await?;
    if guard.dry_run {
        safe_writeln!(writer, "Would {}.", terminal::line(&plan.action))?;
        write_notes(writer, &plan)?;
        safe_writeln!(writer, "\n{} {}", plan.method, plan.path)?;
        if let Some(body) = &plan.body {
            safe_writeln!(
                writer,
                "{}",
                terminal::json(&serde_json::to_string_pretty(body)?)
            )?;
        }
        return Ok(());
    }
    if plan.confirm {
        // What it reaches is said before anything is asked or sent.
        write_notes(writer, &plan)?;
        if !guard.force {
            let prompt = format!("{}? [y/N] ", capitalised(&plan.action));
            if !ask(&prompt, reader, writer)? {
                return Ok(());
            }
            let again = client
                .plan_field_change(change)
                .await
                .context("Failed to check the change again, so nothing was changed")?;
            if again != plan {
                bail!(
                    "What this would change or reach changed while the question waited, so \
                     nothing was changed; run the command again to see how it stands"
                );
            }
        }
    }
    let written = client.send_field_write(&plan).await?;
    let id = written
        .id
        .map(|id| format!(" (id: {id})"))
        .unwrap_or_default();
    safe_writeln!(
        writer,
        "{}{}.",
        terminal::line(&plan.done),
        terminal::line(&id)
    )?;
    for option in &written.options {
        safe_writeln!(
            writer,
            "  {}  {}",
            terminal::line(&option.id),
            terminal::line(&option.value)
        )?;
    }
    if !plan.confirm {
        write_notes(writer, &plan)?;
    }
    Ok(())
}

/// The notes of `plan`, a line each.
fn write_notes(writer: &mut (dyn Write + Send), plan: &FieldWrite) -> Result<()> {
    for note in &plan.notes {
        safe_writeln!(writer, "  {}", terminal::line(note))?;
    }
    Ok(())
}

/// Runs `change` against the site, on the terminal.
async fn apply(change: FieldChange, guard: GuardArgs) -> Result<()> {
    let (client, _instance_url) = create_client()?;
    let mut reader = io::BufReader::new(io::stdin());
    let mut writer = io::stdout();
    run_change(&client, &change, guard, &mut reader, &mut writer).await
}

/// Creates a custom field.
#[derive(Parser)]
pub struct CreateCommand {
    /// Name of the new field.
    #[arg(long)]
    pub name: String,

    /// Field type: `select`, `multiselect`, `radiobuttons`, `multicheckboxes`,
    /// `cascadingselect`, `textfield`, `textarea`, `float`, `datepicker`,
    /// `datetime`, `userpicker`, `multiuserpicker`, `grouppicker`,
    /// `multigrouppicker`, `version`, `multiversion`, `project`, `labels`,
    /// `url`, `readonlyfield`, `importid`, or the full key of an app's type.
    #[arg(long = "type", value_name = "TYPE")]
    pub field_type: String,

    /// Field description.
    #[arg(long)]
    pub description: Option<String>,

    /// Searcher that makes the field searchable, by short or full key, or
    /// `none` (default: the type's own).
    #[arg(long)]
    pub searcher: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl CreateCommand {
    /// The change the flags ask for.
    fn change(self) -> FieldChange {
        FieldChange::CreateField {
            name: self.name,
            field_type: self.field_type,
            description: self.description,
            searcher: self.searcher,
        }
    }

    /// Creates the field.
    pub async fn execute(self) -> Result<()> {
        let guard = self.guard;
        apply(self.change(), guard).await
    }
}

/// Changes a custom field's name, description or searcher.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["name", "description", "searcher"])
        .required(true)
        .multiple(true)
))]
pub struct UpdateCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// New name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    /// New searcher, by short or full key.
    #[arg(long)]
    pub searcher: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl UpdateCommand {
    /// Updates the field.
    pub async fn execute(self) -> Result<()> {
        let change = FieldChange::UpdateField {
            field: self.field,
            name: self.name,
            description: self.description,
            searcher: self.searcher,
        };
        apply(change, self.guard).await
    }
}

/// Moves a custom field to the trash.
#[derive(Parser)]
pub struct TrashCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl TrashCommand {
    /// Trashes the field.
    pub async fn execute(self) -> Result<()> {
        apply(FieldChange::TrashField { field: self.field }, self.guard).await
    }
}

/// Restores a custom field from the trash.
#[derive(Parser)]
pub struct RestoreCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    #[command(flatten)]
    pub guard: DryRunArg,
}

impl RestoreCommand {
    /// Restores the field.
    pub async fn execute(self) -> Result<()> {
        let guard = self.guard.into();
        apply(FieldChange::RestoreField { field: self.field }, guard).await
    }
}

/// Adds fields to the field schemes of projects.
#[derive(Parser)]
pub struct AssociateCommand {
    /// Field IDs (e.g., "customfield_10001"), at most 50.
    #[arg(required = true)]
    pub fields: Vec<String>,

    /// Project key or ID; repeat for several.
    /// Also takes the project's URL.
    #[arg(long = "project", required = true, value_parser = pasted_url::project_key)]
    pub projects: Vec<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl AssociateCommand {
    /// Associates the fields.
    pub async fn execute(self) -> Result<()> {
        let change = FieldChange::Associate {
            fields: self.fields,
            projects: self.projects,
        };
        apply(change, self.guard).await
    }
}

/// Manages the contexts of a custom field: which projects and issue types
/// each set of options and default value is for.
#[derive(Parser)]
pub struct ContextCommand {
    /// The context subcommand to execute.
    #[command(subcommand)]
    pub command: ContextSubcommands,
}

/// Context subcommands.
#[derive(Subcommand)]
pub enum ContextSubcommands {
    /// Lists a custom field's contexts (mirrors the `jira_field_context_list` MCP tool).
    List(ContextListCommand),
    /// Creates a context (mirrors the `jira_field_context_create` MCP tool).
    ///
    /// A new context has no options. Projects moved into it from the field's
    /// global context can pick none until they are added, so that is
    /// confirmed first. Company-managed projects on Jira Cloud only.
    Create(ContextCreateCommand),
    /// Renames a context or changes its description (mirrors the `jira_field_context_update` MCP tool).
    Update(ContextUpdateCommand),
    /// Deletes a context with its options (mirrors the `jira_field_context_delete` MCP tool).
    ///
    /// Jira does not delete a field's global context.
    Delete(ContextDeleteCommand),
    /// Moves projects into a context (mirrors the `jira_field_context_add_project` MCP tool).
    AddProject(ContextProjectCommand),
    /// Moves projects out of a context (mirrors the `jira_field_context_remove_project` MCP tool).
    RemoveProject(ContextProjectCommand),
}

impl ContextCommand {
    /// Executes the context command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ContextSubcommands::List(cmd) => cmd.execute().await,
            ContextSubcommands::Create(cmd) => {
                let guard = cmd.guard;
                apply(cmd.change(), guard).await
            }
            ContextSubcommands::Update(cmd) => {
                let change = FieldChange::UpdateContext {
                    field: cmd.field,
                    context: cmd.context,
                    name: cmd.name,
                    description: cmd.description,
                };
                apply(change, cmd.guard).await
            }
            ContextSubcommands::Delete(cmd) => {
                let change = FieldChange::DeleteContext {
                    field: cmd.field,
                    context: cmd.context,
                };
                apply(change, cmd.guard).await
            }
            ContextSubcommands::AddProject(cmd) => {
                let change = FieldChange::AddContextProjects {
                    field: cmd.field,
                    context: cmd.context,
                    projects: cmd.projects,
                };
                apply(change, cmd.guard).await
            }
            ContextSubcommands::RemoveProject(cmd) => {
                let change = FieldChange::RemoveContextProjects {
                    field: cmd.field,
                    context: cmd.context,
                    projects: cmd.projects,
                };
                apply(change, cmd.guard).await
            }
        }
    }
}

/// Lists a custom field's contexts.
#[derive(Parser)]
pub struct ContextListCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ContextListCommand {
    /// Lists the contexts.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let contexts = client.list_jira_field_contexts(&self.field).await?;
        print_listing(&contexts, &self.output, || contexts_listing(&contexts))
    }
}

/// The contexts as a listing.
fn contexts_listing(contexts: &[JiraFieldContext]) -> Listing {
    let rows = contexts.iter().map(|context| {
        let projects = if context.global {
            "all".to_string()
        } else {
            context.projects.join(", ")
        };
        let issue_types = if context.any_issue_type {
            "all".to_string()
        } else {
            context.issue_types.join(", ")
        };
        vec![
            Cell::new(&context.id),
            Cell::new(projects),
            Cell::new(issue_types),
            Cell::new(&context.name),
        ]
    });
    Listing::new(Table::new(["ID", "PROJECTS", "ISSUE TYPES", "NAME"]).rows(rows))
        .empty_text("No contexts found.")
}

/// Creates a context of a custom field.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("applies_to")
        .args(["projects", "all_projects"])
        .required(true)
))]
pub struct ContextCreateCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Name of the context.
    #[arg(long)]
    pub name: String,

    /// Context description.
    #[arg(long)]
    pub description: Option<String>,

    /// Project key or ID the context is for; repeat for several.
    /// Also takes the project's URL.
    #[arg(long = "project", value_parser = pasted_url::project_key)]
    pub projects: Vec<String>,

    /// Makes the context apply to all projects.
    #[arg(long)]
    pub all_projects: bool,

    /// Issue type ID the context is limited to; repeat for several.
    #[arg(long = "issue-type", value_name = "ID")]
    pub issue_types: Vec<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl ContextCreateCommand {
    /// The change the flags ask for.
    fn change(self) -> FieldChange {
        FieldChange::CreateContext {
            field: self.field,
            name: self.name,
            description: self.description,
            projects: self.projects,
            all_projects: self.all_projects,
            issue_types: self.issue_types,
        }
    }
}

/// Renames a context or changes its description.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["name", "description"])
        .required(true)
        .multiple(true)
))]
pub struct ContextUpdateCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Context ID.
    pub context: String,

    /// New name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Deletes a context with its options.
#[derive(Parser)]
pub struct ContextDeleteCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Context ID.
    pub context: String,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Moves projects into or out of a context.
#[derive(Parser)]
pub struct ContextProjectCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Context ID.
    pub context: String,

    /// Project key or ID; repeat for several.
    /// Also takes the project's URL.
    #[arg(long = "project", required = true, value_parser = pasted_url::project_key)]
    pub projects: Vec<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Adds, changes and deletes the options of a custom field's context. `jira
/// field options` lists them.
#[derive(Parser)]
pub struct OptionCommand {
    /// The option subcommand to execute.
    #[command(subcommand)]
    pub command: OptionSubcommands,
}

/// Option subcommands.
#[derive(Subcommand)]
pub enum OptionSubcommands {
    /// Adds options to a context (mirrors the `jira_field_option_add` MCP tool).
    ///
    /// Asks first when a project picks from the context, naming them.
    Add(OptionAddCommand),
    /// Renames, disables or enables an option (mirrors the `jira_field_option_update` MCP tool).
    Update(OptionUpdateCommand),
    /// Deletes an option (mirrors the `jira_field_option_delete` MCP tool).
    ///
    /// Jira clears a deleted option from every issue that has it. Disabling it
    /// (`option update --disable`) keeps those values.
    Delete(OptionDeleteCommand),
}

impl OptionCommand {
    /// Executes the option command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            OptionSubcommands::Add(cmd) => {
                let guard = cmd.guard;
                let change = FieldChange::AddOptions {
                    field: cmd.field,
                    context: cmd.context_id,
                    values: cmd.values,
                    parent: cmd.parent,
                    disabled: cmd.disabled,
                };
                apply(change, guard).await
            }
            OptionSubcommands::Update(cmd) => {
                let guard = cmd.guard;
                apply(cmd.change(), guard).await
            }
            OptionSubcommands::Delete(cmd) => {
                let change = FieldChange::DeleteOption {
                    field: cmd.field,
                    context: cmd.context_id,
                    option: cmd.option,
                };
                apply(change, cmd.guard).await
            }
        }
    }
}

/// Adds options to a context.
#[derive(Parser)]
pub struct OptionAddCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Value of a new option; repeat for several, in the order they are to
    /// have.
    #[arg(long = "value", required = true)]
    pub values: Vec<String>,

    /// Context ID. Required when the field has several contexts.
    #[arg(long)]
    pub context_id: Option<String>,

    /// Option ID to add these under, in a cascading select.
    #[arg(long, value_name = "OPTION_ID")]
    pub parent: Option<String>,

    /// Adds the options disabled.
    #[arg(long)]
    pub disabled: bool,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Renames, disables or enables an option.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["value", "disable", "enable"])
        .required(true)
        .multiple(true)
))]
pub struct OptionUpdateCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Option ID, from `jira field options`.
    pub option: String,

    /// New value; issues that have the option show it.
    #[arg(long)]
    pub value: Option<String>,

    /// Disables the option: issues keep it, but it is not offered.
    #[arg(long, conflicts_with = "enable")]
    pub disable: bool,

    /// Enables a disabled option.
    #[arg(long)]
    pub enable: bool,

    /// Context ID. Required when the field has several contexts.
    #[arg(long)]
    pub context_id: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl OptionUpdateCommand {
    /// The change the flags ask for.
    fn change(self) -> FieldChange {
        FieldChange::UpdateOption {
            field: self.field,
            context: self.context_id,
            option: self.option,
            value: self.value,
            disabled: (self.disable || self.enable).then_some(self.disable),
        }
    }
}

/// Deletes an option.
#[derive(Parser)]
pub struct OptionDeleteCommand {
    /// Custom field ID (e.g., "customfield_10001").
    pub field: String,

    /// Option ID, from `jira field options`.
    pub option: String,

    /// Context ID. Required when the field has several contexts.
    #[arg(long)]
    pub context_id: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Manages field schemes: which fields projects have, and which are required.
/// They replace field configurations.
#[derive(Parser)]
pub struct SchemeCommand {
    /// The field scheme subcommand to execute.
    #[command(subcommand)]
    pub command: SchemeSubcommands,
}

/// Field scheme subcommands.
#[derive(Subcommand)]
pub enum SchemeSubcommands {
    /// Lists field schemes (mirrors the `jira_field_scheme_list` MCP tool).
    List(SchemeListCommand),
    /// Shows a field scheme's projects and fields (mirrors the `jira_field_scheme_get` MCP tool).
    Show(SchemeShowCommand),
    /// Copies a field scheme (mirrors the `jira_field_scheme_clone` MCP tool).
    Clone(SchemeCloneCommand),
    /// Moves projects to a field scheme (mirrors the `jira_field_scheme_assign` MCP tool).
    ///
    /// Lists the fields the projects would lose, gain, or find changed, and
    /// asks first. Company-managed projects on Jira Cloud only.
    Assign(SchemeAssignCommand),
    /// Makes a field required or optional in a scheme, or sets its description there (mirrors the `jira_field_scheme_set` MCP tool).
    ///
    /// Every project of the scheme is affected; they are named first.
    Set(SchemeSetCommand),
    /// Removes fields from a scheme, which hides them in its projects (mirrors the `jira_field_scheme_remove_field` MCP tool).
    ///
    /// Every project of the scheme is affected; they are named first. What the
    /// scheme said of a field (required, description) is dropped with it.
    RemoveField(SchemeRemoveFieldCommand),
}

impl SchemeCommand {
    /// Executes the field scheme command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            SchemeSubcommands::List(cmd) => cmd.execute().await,
            SchemeSubcommands::Show(cmd) => cmd.execute().await,
            SchemeSubcommands::Clone(cmd) => {
                let guard = cmd.guard.into();
                let change = FieldChange::CloneScheme {
                    scheme: cmd.scheme,
                    name: cmd.name,
                    description: cmd.description,
                };
                apply(change, guard).await
            }
            SchemeSubcommands::Assign(cmd) => {
                let change = FieldChange::AssignScheme {
                    scheme: cmd.scheme,
                    projects: cmd.projects,
                };
                apply(change, cmd.guard).await
            }
            SchemeSubcommands::Set(cmd) => {
                let guard = cmd.guard;
                apply(cmd.change(), guard).await
            }
            SchemeSubcommands::RemoveField(cmd) => {
                let change = FieldChange::RemoveSchemeFields {
                    scheme: cmd.scheme,
                    fields: cmd.fields,
                };
                apply(change, cmd.guard).await
            }
        }
    }
}

/// Lists field schemes.
#[derive(Parser)]
pub struct SchemeListCommand {
    /// Only the scheme this project (key or ID) uses.
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl SchemeListCommand {
    /// Lists the schemes.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let schemes = client
            .list_jira_field_schemes(self.project.as_deref())
            .await?;
        print_listing(&schemes, &self.output, || schemes_listing(&schemes))
    }
}

/// The field schemes as a listing.
fn schemes_listing(schemes: &[JiraFieldScheme]) -> Listing {
    let rows = schemes.iter().map(|scheme| {
        vec![
            Cell::new(&scheme.id),
            Cell::mark(scheme.default),
            Cell::optional(scheme.field_count.map(|n| n.to_string())),
            Cell::new(&scheme.name),
        ]
    });
    Listing::new(Table::new(["ID", "DEFAULT", "FIELDS", "NAME"]).rows(rows))
        .empty_text("No field schemes found.")
}

/// Shows a field scheme's projects and fields.
#[derive(Parser)]
pub struct SchemeShowCommand {
    /// Field scheme ID.
    pub scheme: String,

    /// Only this field ID.
    #[arg(long)]
    pub field: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl SchemeShowCommand {
    /// Shows the scheme.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let detail = client
            .get_jira_field_scheme(&self.scheme, self.field.as_deref())
            .await?;
        print_listing(&detail, &self.output, || scheme_listing(&detail))
    }
}

/// A field scheme's fields as a listing, its projects as a footnote.
fn scheme_listing(detail: &JiraFieldSchemeDetail) -> Listing {
    let rows = detail.fields.iter().map(|field| {
        let issue_types = if field.issue_types.is_empty() {
            "all".to_string()
        } else {
            field.issue_types.join(", ")
        };
        let overrides: Vec<&str> = field
            .overrides
            .iter()
            .map(|o| o.issue_type.as_str())
            .collect();
        vec![
            Cell::new(&field.field_id),
            Cell::mark(field.required),
            Cell::new(issue_types),
            Cell::optional((!overrides.is_empty()).then(|| overrides.join(", "))),
            Cell::optional(field.name.as_deref()),
            Cell::optional(field.description.as_deref()),
        ]
    });
    let projects: Vec<&str> = detail.projects.iter().map(|p| p.key.as_str()).collect();
    let projects = if projects.is_empty() {
        "none".to_string()
    } else {
        projects.join(", ")
    };
    Listing::new(
        Table::new([
            "FIELD",
            "REQUIRED",
            "ISSUE TYPES",
            "OVERRIDES",
            "NAME",
            "DESCRIPTION",
        ])
        .rows(rows),
    )
    .empty_text("No fields found.")
    .note(format!(
        "Field scheme {} {:?}{}; used by: {projects}.",
        detail.scheme.id,
        detail.scheme.name,
        if detail.scheme.default {
            " (default)"
        } else {
            ""
        }
    ))
}

/// Copies a field scheme.
#[derive(Parser)]
pub struct SchemeCloneCommand {
    /// ID of the field scheme to copy.
    pub scheme: String,

    /// Name of the copy.
    #[arg(long)]
    pub name: String,

    /// Description of the copy.
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: DryRunArg,
}

/// Moves projects to a field scheme.
#[derive(Parser)]
pub struct SchemeAssignCommand {
    /// Field scheme ID.
    pub scheme: String,

    /// Project key or ID; repeat for several.
    /// Also takes the project's URL.
    #[arg(long = "project", required = true, value_parser = pasted_url::project_key)]
    pub projects: Vec<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Changes what a field scheme says of a field.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["required", "optional", "description"])
        .required(true)
        .multiple(true)
))]
pub struct SchemeSetCommand {
    /// Field scheme ID.
    pub scheme: String,

    /// Field ID, custom or system.
    #[arg(long)]
    pub field: String,

    /// Makes the field required.
    #[arg(long, conflicts_with = "optional")]
    pub required: bool,

    /// Makes the field optional.
    #[arg(long)]
    pub optional: bool,

    /// The field's description in this scheme; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl SchemeSetCommand {
    /// The change the flags ask for.
    fn change(self) -> FieldChange {
        FieldChange::SetSchemeField {
            scheme: self.scheme,
            field: self.field,
            required: (self.required || self.optional).then_some(self.required),
            description: self.description,
        }
    }
}

/// Removes fields from a field scheme.
#[derive(Parser)]
pub struct SchemeRemoveFieldCommand {
    /// Field scheme ID.
    pub scheme: String,

    /// Field ID; repeat for several.
    #[arg(long = "field", required = true)]
    pub fields: Vec<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::field_site::{last_body, site, writes};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn parse<C: Parser>(args: &[&str]) -> C {
        C::try_parse_from(std::iter::once("cmd").chain(args.iter().copied())).unwrap()
    }

    fn refused<C: Parser>(args: &[&str]) -> bool {
        C::try_parse_from(std::iter::once("cmd").chain(args.iter().copied())).is_err()
    }

    fn guard(force: bool, dry_run: bool) -> GuardArgs {
        GuardArgs { force, dry_run }
    }

    /// Runs `change` with `input` as the answer; what was printed, and the
    /// error if it failed.
    async fn run(
        server: &MockServer,
        change: &FieldChange,
        guard: GuardArgs,
        input: &str,
    ) -> (String, Option<String>) {
        let mut reader = Cursor::new(input.as_bytes().to_vec());
        let mut out = Vec::<u8>::new();
        let result = run_change(&client(server), change, guard, &mut reader, &mut out).await;
        (
            String::from_utf8(out).unwrap(),
            result.err().map(|e| format!("{e:#}")),
        )
    }

    fn association() -> FieldChange {
        FieldChange::Associate {
            fields: vec!["summary".to_string()],
            projects: vec!["OWN".to_string()],
        }
    }

    async fn takes_association(server: &MockServer) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/field/association"))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_dry_run_shows_the_reach_and_sends_nothing() {
        let server = site().await;
        let (out, error) = run(&server, &association(), guard(true, true), "").await;
        assert_eq!(error, None);
        assert!(
            out.starts_with("Would associate \"Summary\" (summary) with OWN.\n"),
            "{out}"
        );
        assert!(out.contains("field(s) too: OTHER."), "{out}");
        assert!(
            out.contains("\nPUT /rest/api/3/field/association\n{"),
            "{out}"
        );
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn the_reach_is_printed_before_the_question_and_only_y_sends() {
        let server = site().await;
        takes_association(&server).await;

        let (out, error) = run(&server, &association(), guard(false, false), "n\n").await;
        assert_eq!(error, None);
        let asked = out.find("Associate \"Summary\"").unwrap();
        assert!(out.find("field(s) too: OTHER.").unwrap() < asked, "{out}");
        assert!(out.ends_with("Cancelled.\n"), "{out}");

        let (_, error) = run(&server, &association(), guard(false, false), "").await;
        assert!(error.unwrap().contains("Not confirmed"));
        assert!(writes(&server).await.is_empty());

        let (out, error) = run(&server, &association(), guard(false, false), "y\n").await;
        assert_eq!(error, None);
        assert!(
            out.ends_with("Associated \"Summary\" (summary) with OWN.\n"),
            "{out}"
        );
        assert_eq!(writes(&server).await, ["PUT /rest/api/3/field/association"]);
    }

    #[tokio::test]
    async fn force_skips_the_question_but_still_says_the_reach() {
        let server = site().await;
        takes_association(&server).await;
        let (out, error) = run(&server, &association(), guard(true, false), "").await;
        assert_eq!(error, None);
        assert!(out.contains("field(s) too: OTHER."), "{out}");
        assert!(!out.contains("[y/N]"), "{out}");
        assert_eq!(writes(&server).await.len(), 1);
    }

    /// Another project joining the scheme while the question waits stops the
    /// write.
    #[tokio::test]
    async fn a_reach_that_changed_while_asked_sends_nothing() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/config/fieldschemes/7/projects"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{"id": "10001", "key": "OWN"}],
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        let (_, error) = run(&server, &association(), guard(false, false), "y\n").await;
        assert!(error.unwrap().contains("changed while the question waited"));
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_addition_names_its_projects_asks_and_lists_its_options() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field/customfield_1/context/100/option"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "options": [{"id": "9", "value": "Maybe"}],
            })))
            .mount(&server)
            .await;
        let change = FieldChange::AddOptions {
            field: "customfield_1".to_string(),
            context: Some("100".to_string()),
            values: vec!["Maybe".to_string()],
            parent: None,
            disabled: false,
        };
        let (out, error) = run(&server, &change, guard(false, false), "y\n").await;
        assert_eq!(error, None);
        assert!(out.starts_with("  This reaches every project"), "{out}");
        assert!(out.contains("OWN, OTHER."), "{out}");
        assert!(
            out.ends_with(
                "? [y/N] Added the option(s) \"Maybe\" to context 100 of customfield_1.\n  \
                 9  Maybe\n"
            ),
            "{out}"
        );
        assert_eq!(
            last_body(&server).await,
            serde_json::json!({"options": [{"value": "Maybe"}]})
        );
    }

    #[tokio::test]
    async fn a_create_prints_its_id_then_its_notes() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "customfield_7"})),
            )
            .mount(&server)
            .await;
        let command: CreateCommand = parse(&["--name", "New", "--type", "float"]);
        let (out, error) = run(&server, &command.change(), guard(false, false), "").await;
        assert_eq!(error, None);
        assert!(
            out.starts_with(
                "Created the float custom field \"New\" (id: customfield_7).\n  Jira gives it"
            ),
            "{out}"
        );
    }

    #[test]
    fn flags_become_changes() {
        let create: ContextCreateCommand = parse(&[
            "customfield_1",
            "--name",
            "c",
            "--project",
            "https://x.atlassian.net/browse/OWN",
            "--issue-type",
            "3",
        ]);
        assert_eq!(
            create.change(),
            FieldChange::CreateContext {
                field: "customfield_1".to_string(),
                name: "c".to_string(),
                description: None,
                projects: vec!["OWN".to_string()],
                all_projects: false,
                issue_types: vec!["3".to_string()],
            }
        );
        assert!(refused::<ContextCreateCommand>(&["f", "--name", "c"]));
        assert!(refused::<ContextCreateCommand>(&[
            "f",
            "--name",
            "c",
            "--project",
            "A",
            "--all-projects"
        ]));

        for (flag, disabled) in [("--disable", Some(true)), ("--enable", Some(false))] {
            let update: OptionUpdateCommand = parse(&["f", "1", flag]);
            assert!(matches!(
                update.change(),
                FieldChange::UpdateOption { disabled: d, .. } if d == disabled
            ));
        }
        let renamed: OptionUpdateCommand = parse(&["f", "1", "--value", "v"]);
        assert!(matches!(
            renamed.change(),
            FieldChange::UpdateOption { disabled: None, .. }
        ));
        assert!(refused::<OptionUpdateCommand>(&["f", "1"]));
        assert!(refused::<OptionUpdateCommand>(&[
            "f",
            "1",
            "--disable",
            "--enable"
        ]));

        for (flag, required) in [("--required", Some(true)), ("--optional", Some(false))] {
            let set: SchemeSetCommand = parse(&["7", "--field", "summary", flag]);
            assert!(matches!(
                set.change(),
                FieldChange::SetSchemeField { required: r, .. } if r == required
            ));
        }
        let described: SchemeSetCommand = parse(&["7", "--field", "s", "--description", ""]);
        assert!(matches!(
            described.change(),
            FieldChange::SetSchemeField { required: None, .. }
        ));
        assert!(refused::<SchemeSetCommand>(&["7", "--field", "summary"]));
        assert!(refused::<UpdateCommand>(&["customfield_1"]));
        assert!(refused::<ContextUpdateCommand>(&["customfield_1", "1"]));
        assert!(refused::<AssociateCommand>(&["customfield_1"]));
        assert!(refused::<AssociateCommand>(&["--project", "A"]));
    }

    #[tokio::test]
    async fn contexts_schemes_and_a_scheme_as_listings() {
        let server = site().await;
        let client = client(&server);
        let contexts = client
            .list_jira_field_contexts("customfield_1")
            .await
            .unwrap();
        assert_eq!(
            contexts_listing(&contexts).csv_view(),
            "\"ID\",PROJECTS,ISSUE TYPES,NAME\r\n100,all,all,Everyone\r\n200,OWN,3,Ours\r\n"
        );
        let schemes = client.list_jira_field_schemes(None).await.unwrap();
        assert_eq!(
            schemes_listing(&schemes).csv_view(),
            "\"ID\",DEFAULT,FIELDS,NAME\r\n1,yes,1,Default\r\n7,no,2,Ours\r\n"
        );
        let detail = client.get_jira_field_scheme("7", None).await.unwrap();
        let table = scheme_listing(&detail).table_view();
        assert!(table.contains("customfield_2"), "{table}");
        assert!(
            table.contains("Field scheme 7 \"Ours\"; used by: OWN, OTHER."),
            "{table}"
        );
        let default = client.get_jira_field_scheme("1", None).await.unwrap();
        assert!(scheme_listing(&default)
            .table_view()
            .contains("(default); used by: NEW, OLD."));
    }

    /// Each leaf reaches the site through `execute`, with a dry run so that
    /// nothing is written.
    #[tokio::test]
    async fn every_leaf_runs() {
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let field = "customfield_1";
        let leaves: &[&[&str]] = &[
            &["create", "--name", "n", "--type", "float", "--dry-run"],
            &["update", field, "--name", "n", "--dry-run"],
            &["trash", field, "--dry-run"],
            &["restore", "customfield_8", "--dry-run"],
            &["context", "list", field],
            &[
                "context",
                "create",
                field,
                "--name",
                "n",
                "--all-projects",
                "--dry-run",
            ],
            &[
                "context",
                "update",
                field,
                "200",
                "--name",
                "n",
                "--dry-run",
            ],
            &["context", "delete", field, "200", "--dry-run"],
            &[
                "context",
                "add-project",
                field,
                "200",
                "--project",
                "NEW",
                "--dry-run",
            ],
            &[
                "context",
                "remove-project",
                field,
                "200",
                "--project",
                "OWN",
                "--dry-run",
            ],
            &[
                "option",
                "add",
                field,
                "--value",
                "v",
                "--context-id",
                "100",
                "--dry-run",
            ],
            &[
                "option",
                "update",
                field,
                "1",
                "--disable",
                "--context-id",
                "100",
                "--dry-run",
            ],
            &[
                "option",
                "delete",
                field,
                "1",
                "--context-id",
                "100",
                "--dry-run",
            ],
            &["associate", field, "--project", "OWN", "--dry-run"],
            &["scheme", "list"],
            &["scheme", "show", "7"],
            &["scheme", "show", "7", "-o", "jsonl"],
            &["scheme", "clone", "7", "--name", "n", "--dry-run"],
            &["scheme", "assign", "7", "--project", "NEW", "--dry-run"],
            &[
                "scheme",
                "set",
                "7",
                "--field",
                "customfield_2",
                "--required",
                "--dry-run",
            ],
            &[
                "scheme",
                "remove-field",
                "7",
                "--field",
                "customfield_2",
                "--dry-run",
            ],
        ];
        for leaf in leaves {
            let command: crate::cli::atlassian::jira::field::FieldCommand = parse(leaf);
            let result = command.execute().await;
            // Removing OWN, the only project, is refused beside a global
            // context.
            assert_eq!(
                result.is_err(),
                leaf.contains(&"remove-project"),
                "{leaf:?}"
            );
        }
        assert!(writes(&server).await.is_empty());
    }
}
