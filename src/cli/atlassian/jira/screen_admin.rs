//! CLI commands that write JIRA screens, their tabs and the fields on them.
//!
//! Each builds a [`ScreenChange`], which is planned, shown or confirmed, and
//! sent in one place ([`run_change`]). The screen scheme commands of
//! [`super::screen_scheme`] go the same way.

use std::io::{self, BufRead, Write};

use anyhow::{bail, Context, Result};
use clap::{ArgGroup, Args, Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_screen_write::{
    FieldPlacement, JiraScreenableField, ScreenChange, ScreenWrite,
};
use crate::cli::atlassian::format::{
    print_listing, write_items_jsonl, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::confirm::ask;
use crate::utils::terminal::{self, safe_writeln};

/// The `--dry-run` of a write that only creates.
#[derive(Args, Clone, Copy, Debug, Default)]
pub struct DryRunArg {
    /// Reads what the change touches and prints the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

/// The flags of a write that may be asked about.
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

/// Plans `change`, then shows it (`--dry-run`), or says what it reaches, asks
/// where it is to be confirmed, plans it again, and sends it.
pub(super) async fn run_change(
    client: &AtlassianClient,
    change: &ScreenChange,
    guard: GuardArgs,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let plan = client.plan_screen_change(change).await?;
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
    // What it reaches is said before anything is asked or sent.
    write_notes(writer, &plan)?;
    if plan.confirm && !guard.force {
        let prompt = format!("{}? [y/N] ", capitalised(&plan.action));
        if !ask(&prompt, reader, writer)? {
            return Ok(());
        }
        let again = client
            .plan_screen_change(change)
            .await
            .context("Failed to check the change again, so nothing was changed")?;
        if again != plan {
            bail!(
                "What this would change or reach changed while the question waited, so nothing \
                 was changed; run the command again to see how it stands"
            );
        }
    }
    let written = client.send_screen_write(&plan).await?;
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
    Ok(())
}

/// The notes of `plan`, a line each.
fn write_notes(writer: &mut (dyn Write + Send), plan: &ScreenWrite) -> Result<()> {
    for note in &plan.notes {
        safe_writeln!(writer, "  {}", terminal::line(note))?;
    }
    Ok(())
}

/// Runs `change` against the site, on the terminal.
pub(super) async fn apply(change: ScreenChange, guard: GuardArgs) -> Result<()> {
    let (client, _instance_url) = create_client()?;
    let mut reader = crate::cli::confirm::stdin_reader();
    let mut writer = io::stdout();
    run_change(&client, &change, guard, &mut reader, &mut writer).await
}

/// Creates a screen.
#[derive(Parser)]
pub struct CreateCommand {
    /// Name of the new screen.
    #[arg(long)]
    pub name: String,

    /// Screen description.
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: DryRunArg,
}

impl CreateCommand {
    /// Creates the screen.
    pub async fn execute(self) -> Result<()> {
        let change = ScreenChange::CreateScreen {
            name: self.name,
            description: self.description,
        };
        apply(change, self.guard.into()).await
    }
}

/// Copies a screen, with its tabs and fields.
#[derive(Parser)]
pub struct CopyCommand {
    /// Numeric ID of the screen to copy (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Name of the new screen.
    #[arg(long)]
    pub name: String,

    /// Description of the new screen (default: the source's).
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: DryRunArg,
}

impl CopyCommand {
    /// Copies the screen.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut writer = io::stdout();
        run_copy(&client, &self, &mut writer).await
    }
}

/// Reads the source screen, then shows the copy (`--dry-run`) or makes it.
pub(super) async fn run_copy(
    client: &AtlassianClient,
    command: &CopyCommand,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let plan = client
        .plan_screen_copy(
            command.screen_id,
            &command.name,
            command.description.as_deref(),
        )
        .await?;
    if command.guard.dry_run {
        safe_writeln!(writer, "Would {}.", terminal::line(&plan.action()))?;
        for note in plan.notes() {
            safe_writeln!(writer, "  {}", terminal::line(&note))?;
        }
        safe_writeln!(writer, "\n{} {}", plan.create.method, plan.create.path)?;
        if let Some(body) = &plan.create.body {
            safe_writeln!(
                writer,
                "{}",
                terminal::json(&serde_json::to_string_pretty(body)?)
            )?;
        }
        safe_writeln!(
            writer,
            "\nThen, with the new screen's ID for <new screen ID>:"
        )?;
        for step in plan.step_lines() {
            safe_writeln!(writer, "  {}", terminal::line(&step))?;
        }
        return Ok(());
    }
    let copied = client.send_screen_copy(&plan).await?;
    safe_writeln!(
        writer,
        "Copied screen {} {:?} to screen {} {:?} (id: {}): {} tab(s), {} field(s).",
        plan.source,
        terminal::line(&plan.source_name),
        copied.id,
        terminal::line(&copied.name),
        copied.id,
        copied.tabs,
        copied.fields
    )?;
    for warning in &copied.warnings {
        safe_writeln!(writer, "Warning: {}", terminal::line(warning))?;
    }
    Ok(())
}

/// Changes a screen's name or description.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .args(["name", "description"])
        .required(true)
        .multiple(true)
))]
pub struct UpdateCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// New name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl UpdateCommand {
    /// Updates the screen.
    pub async fn execute(self) -> Result<()> {
        let change = ScreenChange::UpdateScreen {
            screen: self.screen_id,
            name: self.name,
            description: self.description,
        };
        apply(change, self.guard).await
    }
}

/// Deletes a screen.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl DeleteCommand {
    /// Deletes the screen.
    pub async fn execute(self) -> Result<()> {
        let change = ScreenChange::DeleteScreen {
            screen: self.screen_id,
        };
        apply(change, self.guard).await
    }
}

/// Adds, renames, moves and deletes the tabs of a screen.
#[derive(Parser)]
pub struct TabCommand {
    /// The tab subcommand to execute.
    #[command(subcommand)]
    pub command: TabSubcommands,
}

/// Screen tab subcommands.
#[derive(Subcommand)]
pub enum TabSubcommands {
    /// Adds a tab to a screen (mirrors the `jira_screen_tab_add` MCP tool).
    ///
    /// Asks first where the screen reaches more than one project.
    Add(TabAddCommand),
    /// Renames a tab (mirrors the `jira_screen_tab_rename` MCP tool).
    Rename(TabRenameCommand),
    /// Moves a tab to another position (mirrors the `jira_screen_tab_move` MCP tool).
    Move(TabMoveCommand),
    /// Deletes a tab, taking its fields off the screen (mirrors the `jira_screen_tab_delete` MCP tool).
    Delete(TabDeleteCommand),
}

impl TabCommand {
    /// Executes the tab command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            TabSubcommands::Add(cmd) => {
                let change = ScreenChange::AddTab {
                    screen: cmd.screen_id,
                    name: cmd.name,
                };
                apply(change, cmd.guard).await
            }
            TabSubcommands::Rename(cmd) => {
                let change = ScreenChange::RenameTab {
                    screen: cmd.screen_id,
                    tab: cmd.tab,
                    name: cmd.name,
                };
                apply(change, cmd.guard).await
            }
            TabSubcommands::Move(cmd) => {
                let change = ScreenChange::MoveTab {
                    screen: cmd.screen_id,
                    tab: cmd.tab,
                    position: cmd.position,
                };
                apply(change, cmd.guard).await
            }
            TabSubcommands::Delete(cmd) => {
                let change = ScreenChange::DeleteTab {
                    screen: cmd.screen_id,
                    tab: cmd.tab,
                };
                apply(change, cmd.guard).await
            }
        }
    }
}

/// Adds a tab to a screen.
#[derive(Parser)]
pub struct TabAddCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Name of the new tab.
    #[arg(long)]
    pub name: String,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Renames a tab of a screen.
#[derive(Parser)]
pub struct TabRenameCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Tab ID or name (from `jira screen show`).
    #[arg(value_name = "TAB")]
    pub tab: String,

    /// New name.
    #[arg(long)]
    pub name: String,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Moves a tab of a screen.
#[derive(Parser)]
pub struct TabMoveCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Tab ID or name (from `jira screen show`).
    #[arg(value_name = "TAB")]
    pub tab: String,

    /// New position, 0 being the first.
    #[arg(long)]
    pub position: u32,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Deletes a tab of a screen.
#[derive(Parser)]
pub struct TabDeleteCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Tab ID or name (from `jira screen show`).
    #[arg(value_name = "TAB")]
    pub tab: String,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Adds, removes and moves the fields on a screen.
#[derive(Parser)]
pub struct ScreenFieldCommand {
    /// The field subcommand to execute.
    #[command(subcommand)]
    pub command: ScreenFieldSubcommands,
}

/// Screen field subcommands.
#[derive(Subcommand)]
pub enum ScreenFieldSubcommands {
    /// Lists the fields that can still be added to a screen (mirrors the `jira_screen_available_fields` MCP tool).
    Available(AvailableCommand),
    /// Puts a field on a tab of a screen (mirrors the `jira_screen_field_add` MCP tool).
    ///
    /// The screen may serve several projects: they are named first, and it
    /// asks where there is more than one, where they are not known, and for
    /// the Default Screen. The field goes on the screen only: no project's
    /// field configuration is changed, so issue views do not show it until it
    /// is associated there.
    Add(FieldAddCommand),
    /// Takes a field off a screen (mirrors the `jira_screen_field_remove` MCP tool).
    Remove(FieldRemoveCommand),
    /// Moves a field within its tab (mirrors the `jira_screen_field_move` MCP tool).
    Move(FieldMoveCommand),
}

impl ScreenFieldCommand {
    /// Executes the screen field command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ScreenFieldSubcommands::Available(cmd) => cmd.execute().await,
            ScreenFieldSubcommands::Add(cmd) => {
                let change = ScreenChange::AddField {
                    screen: cmd.screen_id,
                    tab: cmd.tab,
                    field: cmd.field,
                };
                apply(change, cmd.guard).await
            }
            ScreenFieldSubcommands::Remove(cmd) => {
                let change = ScreenChange::RemoveField {
                    screen: cmd.screen_id,
                    tab: cmd.tab,
                    field: cmd.field,
                };
                apply(change, cmd.guard).await
            }
            ScreenFieldSubcommands::Move(cmd) => {
                let guard = cmd.guard;
                apply(cmd.change()?, guard).await
            }
        }
    }
}

/// Lists the fields that can be added to a screen.
#[derive(Parser)]
pub struct AvailableCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl AvailableCommand {
    /// Lists the fields.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let fields = AvailableFields(
            client
                .get_jira_screen_available_fields(self.screen_id)
                .await?,
        );
        print_listing(&fields, &self.output, || available_listing(&fields.0))
    }
}

/// The available fields, a JSON line each.
#[derive(serde::Serialize)]
struct AvailableFields(Vec<JiraScreenableField>);

impl JsonlSerialize for AvailableFields {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.0.iter(), out)
    }
}

/// The fields as a listing.
fn available_listing(fields: &[JiraScreenableField]) -> Listing {
    let rows = fields
        .iter()
        .map(|field| vec![Cell::new(&field.id), Cell::new(&field.name)]);
    Listing::new(Table::new(["ID", "NAME"]).rows(rows))
        .empty_text("No field can be added to this screen.")
}

/// Puts a field on a screen.
#[derive(Parser)]
pub struct FieldAddCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Field ID (e.g., "duedate" or "customfield_10001").
    #[arg(value_name = "FIELD_ID")]
    pub field: String,

    /// Tab ID or name; may be left out when the screen has one tab.
    #[arg(long, value_name = "TAB")]
    pub tab: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Takes a field off a screen.
#[derive(Parser)]
pub struct FieldRemoveCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Field ID (e.g., "duedate" or "customfield_10001").
    #[arg(value_name = "FIELD_ID")]
    pub field: String,

    /// Tab ID or name to look on (default: whichever holds the field).
    #[arg(long, value_name = "TAB")]
    pub tab: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

/// Moves a field within its tab.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("place")
        .args(["first", "last", "earlier", "later", "after"])
        .required(true)
))]
pub struct FieldMoveCommand {
    /// Numeric screen ID (from `jira screen list`).
    #[arg(value_name = "SCREEN_ID")]
    pub screen_id: u64,

    /// Field ID (e.g., "duedate" or "customfield_10001").
    #[arg(value_name = "FIELD_ID")]
    pub field: String,

    /// To the top of the tab.
    #[arg(long)]
    pub first: bool,

    /// To the bottom of the tab.
    #[arg(long)]
    pub last: bool,

    /// One place up.
    #[arg(long)]
    pub earlier: bool,

    /// One place down.
    #[arg(long)]
    pub later: bool,

    /// Directly after this field of the same tab.
    #[arg(long, value_name = "FIELD_ID")]
    pub after: Option<String>,

    /// Tab ID or name to look on (default: whichever holds the field).
    #[arg(long, value_name = "TAB")]
    pub tab: Option<String>,

    #[command(flatten)]
    pub guard: GuardArgs,
}

impl FieldMoveCommand {
    /// The change the flags ask for.
    fn change(self) -> Result<ScreenChange> {
        let to = match (self.first, self.last, self.earlier, self.later, self.after) {
            (true, ..) => FieldPlacement::First,
            (_, true, ..) => FieldPlacement::Last,
            (_, _, true, ..) => FieldPlacement::Earlier,
            (_, _, _, true, _) => FieldPlacement::Later,
            (.., Some(after)) => FieldPlacement::After(after),
            _ => bail!("Say where the field goes."),
        };
        Ok(ScreenChange::MoveField {
            screen: self.screen_id,
            tab: self.tab,
            field: self.field,
            to,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_screen_reach::tests::{client, site};
    use crate::cli::atlassian::jira::screen::ScreenCommand;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;

    async fn run(
        server: &MockServer,
        change: &ScreenChange,
        guard: GuardArgs,
        answer: &str,
    ) -> (Result<()>, String) {
        let mut reader = io::Cursor::new(answer.as_bytes().to_vec());
        let mut out = Vec::new();
        let result = run_change(&client(server), change, guard, &mut reader, &mut out).await;
        (result, String::from_utf8(out).unwrap())
    }

    fn remove() -> ScreenChange {
        ScreenChange::RemoveField {
            screen: 10,
            tab: None,
            field: "labels".to_string(),
        }
    }

    async fn mount_delete(server: &MockServer, times: u64) {
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields/labels"))
            .respond_with(ResponseTemplate::new(204))
            .expect(times)
            .mount(server)
            .await;
    }

    const ASK: GuardArgs = GuardArgs {
        force: false,
        dry_run: false,
    };

    #[tokio::test]
    async fn a_dry_run_shows_the_request_and_sends_nothing() {
        let server = site().await;
        mount_delete(&server, 0).await;
        let guard = GuardArgs {
            force: true,
            dry_run: true,
        };
        let (result, out) = run(&server, &remove(), guard, "").await;
        result.unwrap();
        for expected in [
            "Would remove field labels (Labels)",
            "  It reaches project WEB.",
            "DELETE /rest/api/3/screens/10/tabs/101/fields/labels",
        ] {
            assert!(out.contains(expected), "{expected}: {out}");
        }

        let create = ScreenChange::CreateScreen {
            name: "New".to_string(),
            description: None,
        };
        let (result, out) = run(&server, &create, guard, "").await;
        result.unwrap();
        assert!(out.contains("\"name\": \"New\""), "{out}");
    }

    #[tokio::test]
    async fn a_removal_is_sent_only_once_confirmed() {
        let server = site().await;
        mount_delete(&server, 0).await;
        let (result, out) = run(&server, &remove(), ASK, "n\n").await;
        result.unwrap();
        assert!(out.contains("Cancelled."), "{out}");
        // What it reaches is said before the question.
        let reach = out.find("It reaches project WEB.").unwrap();
        assert!(reach < out.find("[y/N]").unwrap(), "{out}");
        let (result, _) = run(&server, &remove(), ASK, "").await;
        assert!(result.is_err());

        server.reset().await;
        let server = site().await;
        mount_delete(&server, 2).await;
        let (result, out) = run(&server, &remove(), ASK, "y\n").await;
        result.unwrap();
        assert!(out.contains("Removed field labels"), "{out}");
        let forced = GuardArgs {
            force: true,
            dry_run: false,
        };
        let (result, out) = run(&server, &remove(), forced, "").await;
        result.unwrap();
        assert!(out.contains("It reaches project WEB."), "{out}");
        assert!(!out.contains("[y/N]"), "{out}");
    }

    #[tokio::test]
    async fn a_reach_that_changes_during_the_question_stops_the_write() {
        let server = site().await;
        mount_delete(&server, 0).await;
        // The first answer for the scheme's projects, then another.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme/20/project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "values": [{ "id": "1001", "key": "WEB" }, { "id": "1007", "key": "NEW" }]
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        let (result, _) = run(&server, &remove(), ASK, "y\n").await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("changed while the question waited"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_addition_to_one_project_is_sent_without_asking() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "id": 102, "name": "More" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let add = ScreenChange::AddTab {
            screen: 10,
            name: "More".to_string(),
        };
        let (result, out) = run(&server, &add, ASK, "").await;
        result.unwrap();
        assert!(out.contains("It reaches project WEB."), "{out}");
        assert!(out.contains("(id: 102)"), "{out}");
    }

    fn copy_command(line: &str) -> CopyCommand {
        CopyCommand::try_parse_from(line.split_whitespace()).unwrap()
    }

    #[tokio::test]
    async fn a_copy_dry_run_shows_the_plan_and_sends_no_write() {
        let server = site().await;
        let mut out = Vec::new();
        run_copy(
            &client(&server),
            &copy_command("copy 10 --name Copy --dry-run"),
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        for expected in [
            "Would copy screen 10 \"Bug screen\" to a new screen \"Copy\".",
            "2 tab(s) and 3 field(s)",
            "tab \"General\": Summary (summary), Due date (duedate)",
            "POST /rest/api/3/screens\n",
            "\"name\": \"Copy\"",
            "\"description\": \"About it\"",
            "POST /rest/api/3/screens/<new screen ID>/tabs {\"name\":\"Extra\"}",
        ] {
            assert!(out.contains(expected), "{expected}: {out}");
        }
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn a_copy_is_made_and_reported() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{ "id": 400, "name": "Field Tab" }])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        for (at, body) in [
            (
                "/rest/api/3/screens/40/tabs",
                json!([{ "id": 400, "name": "General" }, { "id": 401, "name": "Extra" }]),
            ),
            (
                "/rest/api/3/screens/40/tabs/400/fields",
                json!([{ "id": "summary", "name": "Summary" }, { "id": "duedate", "name": "Due date" }]),
            ),
            (
                "/rest/api/3/screens/40/tabs/401/fields",
                json!([{ "id": "labels", "name": "Labels" }]),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/screens/40/tabs/400"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 401 })))
            .mount(&server)
            .await;
        for tab in [400, 401] {
            Mock::given(method("POST"))
                .and(path(format!("/rest/api/3/screens/40/tabs/{tab}/fields")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "x" })))
                .mount(&server)
                .await;
        }
        let mut out = Vec::new();
        run_copy(
            &client(&server),
            &copy_command("copy 10 --name Copy"),
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(
                "Copied screen 10 \"Bug screen\" to screen 40 \"Copy\" (id: 40): 2 tab(s), 3 \
                 field(s)."
            ),
            "{out}"
        );
        assert!(!out.contains("Warning"), "{out}");
    }

    #[tokio::test]
    async fn a_copy_that_reads_back_differently_is_made_and_says_so() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .mount(&server)
            .await;
        // The new screen starts with the tab the source has, and reads back with none.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!([{ "id": 400, "name": "Only" }])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_copy(
            &client(&server),
            &copy_command("copy 11 --name Copy"),
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Copied screen 11"), "{out}");
        assert!(
            out.contains("Warning: Read back, the new screen's tabs"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_copy_without_a_name_is_refused_before_any_write() {
        let server = site().await;
        let command = CopyCommand {
            screen_id: 10,
            name: "  ".to_string(),
            description: None,
            guard: DryRunArg::default(),
        };
        let mut out = Vec::new();
        let error = run_copy(&client(&server), &command, &mut out)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("name must not be empty"),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn parse(line: &str) -> ScreenCommand {
        ScreenCommand::try_parse_from(line.split_whitespace()).unwrap()
    }

    #[tokio::test]
    async fn each_screen_command_runs_against_the_configured_site() {
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");
        for line in [
            "screen create --name New --description d --dry-run",
            "screen copy 10 --name New --description d --dry-run",
            "screen update 10 --name New --dry-run",
            "screen tab add 10 --name More --dry-run",
            "screen tab rename 10 Extra --name More --dry-run",
            "screen tab move 10 Extra --position 0 --dry-run",
            "screen tab delete 10 Extra --dry-run",
            "screen field available 10",
            "screen field available 10 -o jsonl",
            "screen field add 10 environment --tab Extra --dry-run",
            "screen field remove 10 labels --dry-run",
            "screen field move 10 summary --first --dry-run",
        ] {
            let result = parse(line).execute().await;
            assert!(result.is_ok(), "{line}: {result:?}");
        }
        let error = parse("screen delete 10 --dry-run")
            .execute()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("is in use"), "{error}");
    }

    #[test]
    fn a_field_move_takes_exactly_one_place() {
        for (flags, expected) in [
            ("--first", FieldPlacement::First),
            ("--last", FieldPlacement::Last),
            ("--earlier", FieldPlacement::Earlier),
            ("--later", FieldPlacement::Later),
            (
                "--after duedate",
                FieldPlacement::After("duedate".to_string()),
            ),
        ] {
            let line = format!("move 10 summary {flags}");
            let command = FieldMoveCommand::try_parse_from(line.split_whitespace()).unwrap();
            let ScreenChange::MoveField { to, .. } = command.change().unwrap() else {
                panic!("not a move");
            };
            assert_eq!(to, expected);
        }
        for flags in ["", "--first --last"] {
            let line = format!("move 10 summary {flags}");
            assert!(FieldMoveCommand::try_parse_from(line.split_whitespace()).is_err());
        }
    }
}
