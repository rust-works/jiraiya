//! CLI commands for JIRA screen schemes and issue type screen schemes:
//! `jira screen-scheme` and `jira issue-type-screen-scheme`. Their writes go
//! through [`super::screen_admin`].

use std::io::{self, Write};

use anyhow::Result;
use clap::{ArgGroup, Parser, Subcommand};

use super::screen_admin::{apply, DryRunArg, GuardArgs};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_scheme::JiraSchemeRef;
use crate::atlassian::jira_screen_scheme_write::{
    JiraIssueTypeScreenSchemeDetail, JiraIssueTypeScreenSchemeList, JiraScreenSchemeList,
};
use crate::atlassian::jira_screen_write::{ScreenChange, ScreenSlot};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Parses a screen ID, or `none` for the scheme's default screen.
fn parse_slot(value: &str) -> Result<ScreenSlot, String> {
    if value.eq_ignore_ascii_case("none") {
        return Ok(ScreenSlot::Default);
    }
    value
        .parse()
        .map(ScreenSlot::Screen)
        .map_err(|_| format!("{value:?} is neither a screen ID nor `none`"))
}

/// Parses `ISSUE_TYPE_ID=SCREEN_SCHEME_ID`.
fn parse_mapping(value: &str) -> Result<(String, u64), String> {
    let (issue_type, scheme) = value
        .split_once('=')
        .ok_or_else(|| format!("{value:?} is not ISSUE_TYPE_ID=SCREEN_SCHEME_ID"))?;
    let scheme = scheme
        .trim()
        .parse()
        .map_err(|_| format!("{scheme:?} is not a screen scheme ID"))?;
    Ok((issue_type.trim().to_string(), scheme))
}

/// Lists, creates, changes and deletes screen schemes.
#[derive(Parser)]
pub struct ScreenSchemeCommand {
    /// The screen scheme subcommand to execute.
    #[command(subcommand)]
    pub command: ScreenSchemeSubcommands,
}

/// Screen scheme subcommands.
#[derive(Subcommand)]
pub enum ScreenSchemeSubcommands {
    /// Lists the screen schemes of company-managed projects and their screens (mirrors the `jira_screen_scheme_list` MCP tool).
    ///
    /// Requires the Administer Jira global permission. Jira Cloud only.
    List(SchemeListCommand),
    /// Creates a screen scheme (mirrors the `jira_screen_scheme_create` MCP tool).
    ///
    /// An operation given no screen of its own shows the default screen.
    Create(SchemeCreateCommand),
    /// Changes a screen scheme's name, description or screens (mirrors the `jira_screen_scheme_update` MCP tool).
    ///
    /// The projects it reaches are named before it is asked about.
    Update(SchemeUpdateCommand),
    /// Deletes a screen scheme no issue type screen scheme maps (mirrors the `jira_screen_scheme_delete` MCP tool).
    Delete(SchemeDeleteCommand),
}

impl ScreenSchemeCommand {
    /// Executes the screen scheme command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ScreenSchemeSubcommands::List(cmd) => cmd.execute().await,
            ScreenSchemeSubcommands::Create(cmd) => {
                let change = ScreenChange::CreateScreenScheme {
                    name: cmd.name,
                    description: cmd.description,
                    default: cmd.default,
                    create: cmd.create,
                    edit: cmd.edit,
                    view: cmd.view,
                };
                apply(change, cmd.guard.into()).await
            }
            ScreenSchemeSubcommands::Update(cmd) => {
                let change = ScreenChange::UpdateScreenScheme {
                    scheme: cmd.scheme_id,
                    name: cmd.name,
                    description: cmd.description,
                    default: cmd.default,
                    create: cmd.create,
                    edit: cmd.edit,
                    view: cmd.view,
                };
                apply(change, cmd.guard).await
            }
            ScreenSchemeSubcommands::Delete(cmd) => {
                let change = ScreenChange::DeleteScreenScheme {
                    scheme: cmd.scheme_id,
                };
                apply(change, cmd.guard).await
            }
        }
    }
}

/// Lists screen schemes.
#[derive(Parser)]
pub struct SchemeListCommand {
    /// Substring to match anywhere in a scheme name, ignoring case.
    #[arg(long, value_name = "TEXT")]
    pub query: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl SchemeListCommand {
    /// Lists the schemes.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_screen_scheme_list(
            &client,
            self.query.as_deref(),
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Creates a screen scheme.
#[derive(Parser)]
pub struct SchemeCreateCommand {
    /// Name of the new screen scheme.
    #[arg(long)]
    pub name: String,

    /// Scheme description.
    #[arg(long)]
    pub description: Option<String>,

    /// Screen ID of the default screen.
    #[arg(long, value_name = "SCREEN_ID")]
    pub default: u64,

    /// Screen ID of the create screen (default: the default screen).
    #[arg(long, value_name = "SCREEN_ID")]
    pub create: Option<u64>,

    /// Screen ID of the edit screen (default: the default screen).
    #[arg(long, value_name = "SCREEN_ID")]
    pub edit: Option<u64>,

    /// Screen ID of the view screen (default: the default screen).
    #[arg(long, value_name = "SCREEN_ID")]
    pub view: Option<u64>,

    #[command(flatten)]
    pub guard: DryRunArg,
}

/// Changes a screen scheme.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["name", "description", "default", "create", "edit", "view"])
        .required(true)
        .multiple(true)
))]
pub struct SchemeUpdateCommand {
    /// Numeric screen scheme ID (from `jira screen-scheme list`).
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// New name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    /// Screen ID of the new default screen.
    #[arg(long, value_name = "SCREEN_ID")]
    pub default: Option<u64>,

    /// Screen ID of the create screen, or `none` to use the default screen.
    #[arg(long, value_name = "SCREEN_ID", value_parser = parse_slot)]
    pub create: Option<ScreenSlot>,

    /// Screen ID of the edit screen, or `none` to use the default screen.
    #[arg(long, value_name = "SCREEN_ID", value_parser = parse_slot)]
    pub edit: Option<ScreenSlot>,

    /// Screen ID of the view screen, or `none` to use the default screen.
    #[arg(long, value_name = "SCREEN_ID", value_parser = parse_slot)]
    pub view: Option<ScreenSlot>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Deletes a screen scheme.
#[derive(Parser)]
pub struct SchemeDeleteCommand {
    /// Numeric screen scheme ID (from `jira screen-scheme list`).
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Lists, shows, writes and assigns issue type screen schemes.
#[derive(Parser)]
pub struct IssueTypeScreenSchemeCommand {
    /// The issue type screen scheme subcommand to execute.
    #[command(subcommand)]
    pub command: IssueTypeScreenSchemeSubcommands,
}

/// Issue type screen scheme subcommands.
#[derive(Subcommand)]
pub enum IssueTypeScreenSchemeSubcommands {
    /// Lists the issue type screen schemes of company-managed projects (mirrors the `jira_issue_type_screen_scheme_list` MCP tool).
    ///
    /// Requires the Administer Jira global permission. Jira Cloud only.
    List(SchemeListCommand),
    /// Shows one scheme's screen scheme for each issue type, and its projects (mirrors the `jira_issue_type_screen_scheme_get` MCP tool).
    Show(ShowCommand),
    /// Creates an issue type screen scheme (mirrors the `jira_issue_type_screen_scheme_create` MCP tool).
    ///
    /// `--map` gives an issue type a screen scheme of its own; every other
    /// type gets `--default`.
    Create(ItssCreateCommand),
    /// Changes a scheme's name or description (mirrors the `jira_issue_type_screen_scheme_update` MCP tool).
    Update(ItssUpdateCommand),
    /// Changes the screen scheme of the issue types not mapped (mirrors the `jira_issue_type_screen_scheme_set_default` MCP tool).
    SetDefault(SetDefaultCommand),
    /// Gives issue types screen schemes of their own (mirrors the `jira_issue_type_screen_scheme_map` MCP tool).
    ///
    /// An issue type that already has one is refused: unmap it first.
    Map(MapCommand),
    /// Returns issue types to the default screen scheme (mirrors the `jira_issue_type_screen_scheme_unmap` MCP tool).
    Unmap(UnmapCommand),
    /// Deletes a scheme no project uses (mirrors the `jira_issue_type_screen_scheme_delete` MCP tool).
    Delete(ItssDeleteCommand),
    /// Gives a company-managed project an issue type screen scheme (mirrors the `jira_issue_type_screen_scheme_assign` MCP tool).
    ///
    /// The project's create, edit and view screens become those of the
    /// scheme.
    Assign(AssignCommand),
}

impl IssueTypeScreenSchemeCommand {
    /// Executes the issue type screen scheme command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            IssueTypeScreenSchemeSubcommands::List(cmd) => {
                let (client, _instance_url) = create_client()?;
                run_itss_list(
                    &client,
                    cmd.query.as_deref(),
                    &cmd.output,
                    &mut io::stdout(),
                )
                .await
            }
            IssueTypeScreenSchemeSubcommands::Show(cmd) => {
                let (client, _instance_url) = create_client()?;
                run_itss_show(&client, cmd.scheme_id, &cmd.output, &mut io::stdout()).await
            }
            IssueTypeScreenSchemeSubcommands::Create(cmd) => {
                let change = ScreenChange::CreateIssueTypeScreenScheme {
                    name: cmd.name,
                    description: cmd.description,
                    default: cmd.default,
                    mappings: cmd.mappings,
                };
                apply(change, cmd.guard.into()).await
            }
            IssueTypeScreenSchemeSubcommands::Update(cmd) => {
                let change = ScreenChange::UpdateIssueTypeScreenScheme {
                    scheme: cmd.scheme_id,
                    name: cmd.name,
                    description: cmd.description,
                };
                apply(change, cmd.guard).await
            }
            IssueTypeScreenSchemeSubcommands::SetDefault(cmd) => {
                let change = ScreenChange::SetDefaultScreenScheme {
                    scheme: cmd.scheme_id,
                    screen_scheme: cmd.screen_scheme_id,
                };
                apply(change, cmd.guard).await
            }
            IssueTypeScreenSchemeSubcommands::Map(cmd) => {
                let change = ScreenChange::MapIssueTypes {
                    scheme: cmd.scheme_id,
                    mappings: cmd.mappings,
                };
                apply(change, cmd.guard).await
            }
            IssueTypeScreenSchemeSubcommands::Unmap(cmd) => {
                let change = ScreenChange::UnmapIssueTypes {
                    scheme: cmd.scheme_id,
                    issue_types: cmd.issue_types,
                };
                apply(change, cmd.guard).await
            }
            IssueTypeScreenSchemeSubcommands::Delete(cmd) => {
                let change = ScreenChange::DeleteIssueTypeScreenScheme {
                    scheme: cmd.scheme_id,
                };
                apply(change, cmd.guard).await
            }
            IssueTypeScreenSchemeSubcommands::Assign(cmd) => {
                let change = ScreenChange::AssignIssueTypeScreenScheme {
                    scheme: cmd.scheme_id,
                    project: cmd.project,
                };
                apply(change, cmd.guard).await
            }
        }
    }
}

/// Shows one issue type screen scheme.
#[derive(Parser)]
pub struct ShowCommand {
    /// Numeric scheme ID (from `jira issue-type-screen-scheme list`).
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// Creates an issue type screen scheme.
#[derive(Parser)]
pub struct ItssCreateCommand {
    /// Name of the new scheme.
    #[arg(long)]
    pub name: String,

    /// Scheme description.
    #[arg(long)]
    pub description: Option<String>,

    /// Screen scheme ID for the issue types not mapped.
    #[arg(long, value_name = "SCREEN_SCHEME_ID")]
    pub default: u64,

    /// An issue type's own screen scheme; repeat for several.
    #[arg(long = "map", value_name = "ISSUE_TYPE_ID=SCREEN_SCHEME_ID", value_parser = parse_mapping)]
    pub mappings: Vec<(String, u64)>,

    #[command(flatten)]
    pub guard: DryRunArg,
}

/// Changes an issue type screen scheme's name or description.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["name", "description"])
        .required(true)
        .multiple(true)
))]
pub struct ItssUpdateCommand {
    /// Numeric scheme ID.
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// New name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Changes the default screen scheme of an issue type screen scheme.
#[derive(Parser)]
pub struct SetDefaultCommand {
    /// Numeric scheme ID.
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// Screen scheme ID.
    #[arg(value_name = "SCREEN_SCHEME_ID")]
    pub screen_scheme_id: u64,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Maps issue types to screen schemes.
#[derive(Parser)]
pub struct MapCommand {
    /// Numeric scheme ID.
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// Each an issue type and its screen scheme.
    #[arg(required = true, value_name = "ISSUE_TYPE_ID=SCREEN_SCHEME_ID", value_parser = parse_mapping)]
    pub mappings: Vec<(String, u64)>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Unmaps issue types.
#[derive(Parser)]
pub struct UnmapCommand {
    /// Numeric scheme ID.
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// Issue type IDs.
    #[arg(required = true, value_name = "ISSUE_TYPE_ID")]
    pub issue_types: Vec<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Deletes an issue type screen scheme.
#[derive(Parser)]
pub struct ItssDeleteCommand {
    /// Numeric scheme ID.
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Assigns an issue type screen scheme to a project.
#[derive(Parser)]
pub struct AssignCommand {
    /// Numeric scheme ID.
    #[arg(value_name = "SCHEME_ID")]
    pub scheme_id: u64,

    /// Project key, numeric ID, or URL.
    #[arg(value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub project: String,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl JsonlSerialize for JiraScreenSchemeList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.screen_schemes.iter(), out)
    }
}

impl JsonlSerialize for JiraIssueTypeScreenSchemeList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.issue_type_screen_schemes.iter(), out)
    }
}

impl JsonlSerialize for JiraIssueTypeScreenSchemeDetail {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// `Name (ID)`.
fn label(reference: &JiraSchemeRef) -> String {
    match &reference.name {
        Some(name) => format!("{name} ({})", reference.id),
        None => reference.id.to_string(),
    }
}

/// Lists screen schemes and writes them to `out`.
async fn run_screen_scheme_list(
    client: &AtlassianClient,
    query: Option<&str>,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client.list_jira_screen_schemes(query).await?;
    write_listing(&result, output, out, || {
        let columns = ["ID", "NAME", "DEFAULT", "CREATE", "EDIT", "VIEW"].map(Column::new);
        let rows = result.screen_schemes.iter().map(|s| {
            let mut row = vec![Cell::new(s.id.to_string()), Cell::new(&s.name)];
            row.extend(
                [
                    &s.default_screen,
                    &s.create_screen,
                    &s.edit_screen,
                    &s.view_screen,
                ]
                .map(|screen| Cell::optional(screen.as_ref().map(label).as_deref())),
            );
            row
        });
        Listing::new(Table::new(columns).rows(rows)).empty_text("No screen schemes found.")
    })
}

/// Lists issue type screen schemes and writes them to `out`.
async fn run_itss_list(
    client: &AtlassianClient,
    query: Option<&str>,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client.list_jira_issue_type_screen_schemes(query).await?;
    write_listing(&result, output, out, || {
        let columns = ["ID", "NAME", "DESCRIPTION"].map(Column::new);
        let rows = result.issue_type_screen_schemes.iter().map(|s| {
            vec![
                Cell::new(s.id.to_string()),
                Cell::new(&s.name),
                Cell::optional(s.description.as_deref()),
            ]
        });
        Listing::new(Table::new(columns).rows(rows))
            .empty_text("No issue type screen schemes found.")
    })
}

/// Shows one issue type screen scheme and writes it to `out`.
async fn run_itss_show(
    client: &AtlassianClient,
    id: u64,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let detail = client.get_jira_issue_type_screen_scheme(id).await?;
    write_listing(&detail, output, out, || itss_listing(&detail))
}

/// One issue type screen scheme: its mappings, under its name and projects.
fn itss_listing(detail: &JiraIssueTypeScreenSchemeDetail) -> Listing {
    let columns = ["ISSUE TYPE", "ID", "SCREEN SCHEME"].map(Column::new);
    let rows = detail.mappings.iter().map(|m| {
        vec![
            Cell::optional(m.issue_type.as_deref()),
            Cell::new(&m.issue_type_id),
            Cell::new(label(&m.screen_scheme)),
        ]
    });
    let projects = if detail.projects.is_empty() {
        "none".to_string()
    } else {
        detail.projects.join(", ")
    };
    let mut listing = Listing::new(Table::new(columns).rows(rows))
        .empty_text("It maps no screen scheme.")
        .maybe_note(Some(format!(
            "Scheme {} {}. Projects: {}.",
            detail.scheme.id,
            terminal::line(&detail.scheme.name),
            terminal::line(&projects)
        )));
    for note in &detail.notes {
        listing = listing.maybe_note(Some(terminal::line(note)));
    }
    listing
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_screen_reach::tests::{client, mount_failure, site};
    use crate::test_support::atlassian_env::AtlassianEnvGuard;

    fn scheme(line: &str) -> ScreenSchemeCommand {
        ScreenSchemeCommand::try_parse_from(line.split_whitespace()).unwrap()
    }

    fn itss(line: &str) -> IssueTypeScreenSchemeCommand {
        IssueTypeScreenSchemeCommand::try_parse_from(line.split_whitespace()).unwrap()
    }

    #[test]
    fn screens_and_mappings_are_parsed() {
        assert_eq!(parse_slot("None"), Ok(ScreenSlot::Default));
        assert_eq!(parse_slot("12"), Ok(ScreenSlot::Screen(12)));
        assert!(parse_slot("x").is_err());
        assert_eq!(parse_mapping(" 3 = 50 "), Ok(("3".to_string(), 50)));
        assert!(parse_mapping("3").is_err());
        assert!(parse_mapping("3=x").is_err());
    }

    #[tokio::test]
    async fn each_scheme_command_runs_against_the_configured_site() {
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");
        for line in [
            "screen-scheme list",
            "screen-scheme list --query Bug -o json",
            "screen-scheme create --name New --default 10 --create 11 --dry-run",
            "screen-scheme update 50 --create none --edit 11 --dry-run",
            "screen-scheme delete 52 --dry-run",
        ] {
            let result = scheme(line).execute().await;
            assert!(result.is_ok(), "{line}: {result:?}");
        }
        for line in [
            "itss list",
            "itss list -o jsonl",
            "itss show 20",
            "itss show 20 -o jsonl",
            "itss create --name New --default 50 --map 1=51 --dry-run",
            "itss update 20 --name New --dry-run",
            "itss set-default 20 52 --dry-run",
            "itss map 20 1=52 --dry-run",
            "itss unmap 20 3 --dry-run",
            "itss delete 22 --dry-run",
            "itss assign 21 WEB --dry-run",
        ] {
            let result = itss(line).execute().await;
            assert!(result.is_ok(), "{line}: {result:?}");
        }
    }

    #[tokio::test]
    async fn screen_schemes_are_tabled_with_their_screens() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{ "id": 10, "name": "Bug screen" }, { "id": 11 }, { "id": 12 }]
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_screen_scheme_list(&client(&server), None, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Bug screen (10)"), "{out}");
        assert!(out.contains("11"), "{out}");
    }

    #[tokio::test]
    async fn an_issue_type_screen_scheme_shows_mappings_and_projects() {
        let server = site().await;
        let mut out = Vec::new();
        run_itss_show(&client(&server), 20, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Task"), "{out}");
        assert!(out.contains("default"), "{out}");

        let detail = client(&server)
            .get_jira_issue_type_screen_scheme(22)
            .await
            .unwrap();
        itss_listing(&detail);

        mount_failure(&server, "/rest/api/3/issuetypescreenscheme/20/project", 500).await;
        let mut out = Vec::new();
        run_itss_show(&client(&server), 20, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
    }
}
