//! CLI commands for JIRA project components.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{
    JiraComponent, JiraComponentAssigneeType, JiraComponentEdit, JiraComponentLeadChange,
    JiraNewComponent,
};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Manages JIRA project components.
#[derive(Parser)]
pub struct ComponentCommand {
    /// The component subcommand to execute.
    #[command(subcommand)]
    pub command: ComponentSubcommands,
}

/// Component subcommands.
#[derive(Subcommand)]
pub enum ComponentSubcommands {
    /// Lists components for a project (mirrors the `jira_component_list` MCP tool).
    List(ListCommand),
    /// Creates a new project component (mirrors the `jira_component_create` MCP tool).
    Create(CreateCommand),
    /// Updates a component's name, description, lead or assignee type (mirrors the `jira_component_update` MCP tool).
    Update(UpdateCommand),
    /// Deletes a component (mirrors the `jira_component_delete` MCP tool).
    Delete(DeleteCommand),
}

impl ComponentCommand {
    /// Executes the component command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ComponentSubcommands::List(cmd) => cmd.execute().await,
            ComponentSubcommands::Create(cmd) => cmd.execute().await,
            ComponentSubcommands::Update(cmd) => cmd.execute().await,
            ComponentSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists components for a JIRA project.
#[derive(Parser)]
pub struct ListCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays components.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let components = client.get_project_components(&self.project).await?;
        print_listing(&components, &self.output, || {
            components_listing(&components)
        })
    }
}

/// Creates a component on a JIRA project.
#[derive(Parser)]
pub struct CreateCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: String,

    /// Component name.
    #[arg(long)]
    pub name: String,

    /// Component description.
    #[arg(long)]
    pub description: Option<String>,

    /// Component lead: an account ID (a user name on Jira Server and Data
    /// Center) or `me`.
    #[arg(long, value_name = "USER")]
    pub lead: Option<String>,

    /// Whom new issues of the component are assigned by default.
    #[arg(long, value_enum, ignore_case = true)]
    pub assignee_type: Option<CliComponentAssigneeType>,
}

impl CreateCommand {
    /// Creates the component.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let new = JiraNewComponent {
            name: &self.name,
            description: self.description.as_deref(),
            lead: self.lead.as_deref(),
            assignee_type: self.assignee_type.map(Into::into),
        };
        run_create_component(&client, &self.project, &new, &mut std::io::stdout()).await
    }
}

/// Creates a component and writes its name and ID to `out`.
async fn run_create_component(
    client: &AtlassianClient,
    project: &str,
    new: &JiraNewComponent<'_>,
    out: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    let component = client.create_component_with(project, new).await?;
    safe_writeln!(
        out,
        "Created component {} (id: {}).",
        terminal::line(&component.name),
        component.id
    )?;
    Ok(())
}

/// Updates a JIRA component.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Component ID (from `component list`).
    pub component_id: String,

    /// New component name.
    #[arg(long)]
    pub name: Option<String>,

    /// New component description.
    #[arg(long)]
    pub description: Option<String>,

    /// New component lead: an account ID (a user name on Jira Server and Data
    /// Center) or `me`.
    #[arg(long, value_name = "USER", conflicts_with = "clear_lead")]
    pub lead: Option<String>,

    /// Removes the component's lead.
    #[arg(long)]
    pub clear_lead: bool,

    /// Whom new issues of the component are assigned by default.
    #[arg(long, value_enum, ignore_case = true)]
    pub assignee_type: Option<CliComponentAssigneeType>,
}

impl UpdateCommand {
    /// Updates the component.
    pub async fn execute(self) -> Result<()> {
        // Refused before credentials are asked for.
        let edit = self.edit()?;
        let (client, _instance_url) = create_client()?;
        run_update_component(&client, &self.component_id, &edit, &mut std::io::stdout()).await
    }

    /// The changes the flags ask for.
    fn edit(&self) -> Result<JiraComponentEdit<'_>> {
        let lead = JiraComponentLeadChange::from_request(self.lead.as_deref(), self.clear_lead)
            .context("Pass --lead or --clear-lead, not both.")?;
        let edit = JiraComponentEdit {
            name: self.name.as_deref(),
            description: self.description.as_deref(),
            lead,
            assignee_type: self.assignee_type.map(Into::into),
        };
        if edit == JiraComponentEdit::default() {
            anyhow::bail!(
                "Nothing to update: pass --name, --description, --lead, --clear-lead and/or \
                 --assignee-type."
            );
        }
        Ok(edit)
    }
}

/// Makes the changes of `edit` to a component and confirms it to `out`.
async fn run_update_component(
    client: &AtlassianClient,
    component_id: &str,
    edit: &JiraComponentEdit<'_>,
    out: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    client.edit_component(component_id, edit).await?;
    safe_writeln!(out, "Updated component {component_id}.")?;
    Ok(())
}

/// Whom Jira assigns a component's new issues by default. Jira's own
/// spellings, as `component list` shows them, are accepted too.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum CliComponentAssigneeType {
    /// The project's default assignee.
    #[value(alias = "PROJECT_DEFAULT")]
    ProjectDefault,
    /// The component's lead.
    #[value(alias = "COMPONENT_LEAD")]
    ComponentLead,
    /// The project's lead.
    #[value(alias = "PROJECT_LEAD")]
    ProjectLead,
    /// Nobody.
    Unassigned,
}

impl From<CliComponentAssigneeType> for JiraComponentAssigneeType {
    fn from(value: CliComponentAssigneeType) -> Self {
        match value {
            CliComponentAssigneeType::ProjectDefault => Self::ProjectDefault,
            CliComponentAssigneeType::ComponentLead => Self::ComponentLead,
            CliComponentAssigneeType::ProjectLead => Self::ProjectLead,
            CliComponentAssigneeType::Unassigned => Self::Unassigned,
        }
    }
}

/// Deletes a JIRA component.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Component ID (from `component list`).
    pub component_id: String,

    /// Reassign issues referencing this component to this component id before
    /// deleting (otherwise the references are dropped).
    #[arg(long)]
    pub move_issues_to: Option<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the
    /// component to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        path_segment("component ID", &self.component_id)?;
        if !self.force || self.dry_run {
            // Read the component first, so the prompt and the dry run name it
            // and a missing ID fails here (rust-works/jiraiya#490).
            let target = client.component_delete_target(&self.component_id).await?;
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");
            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &prompt,
                    dry_run_message: &dry_run_message,
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;
            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Nothing is deleted if it changed while the question waited
            // (rust-works/jiraiya#728).
            target.recheck(client.component_delete_target(&self.component_id).await)?;
        }

        client
            .delete_component(&self.component_id, self.move_issues_to.as_deref())
            .await?;
        safe_writeln!(writer, "Deleted component {}.", self.component_id)?;
        Ok(())
    }
}

/// The components as a listing.
fn components_listing(components: &[JiraComponent]) -> Listing {
    let columns = [
        Column::new("ID").min_width(12),
        Column::new("NAME").min_width(30),
        Column::new("DESCRIPTION"),
        // After the description, so that earlier columns keep their places.
        Column::new("LEAD").when_filled(),
        Column::new("ASSIGNEE TYPE").when_filled(),
        Column::new("APPLIED ASSIGNEE TYPE").data_only(),
    ];
    let rows = components.iter().map(|c| {
        let assignee_type = Cell::new(c.assignee_type.clone().unwrap_or_default());
        vec![
            Cell::new(&c.id),
            Cell::new(&c.name),
            Cell::new(c.description.clone().unwrap_or_default()),
            // A lead Jira names without a display name is shown by its ID.
            Cell::new(
                c.lead
                    .as_ref()
                    .or(c.lead_account_id.as_ref())
                    .or(c.lead_user_name.as_ref())
                    .cloned()
                    .unwrap_or_default(),
            ),
            match (c.assignee_type.as_deref(), c.assignee_fallback()) {
                (Some(kept), Some(real)) => {
                    assignee_type.shown_as(format!("{kept} (applies {real})"))
                }
                _ => assignee_type,
            },
            Cell::new(c.real_assignee_type.clone().unwrap_or_default()),
        ]
    });
    Listing::new(Table::new(columns).without_rule().rows(rows)).empty_text("No components.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[test]
    fn component_command_list_variant() {
        let cmd = ComponentCommand {
            command: ComponentSubcommands::List(ListCommand {
                project: "PROJ".to_string(),
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, ComponentSubcommands::List(_)));
    }

    #[test]
    fn component_command_delete_variant() {
        let cmd = ComponentCommand {
            command: ComponentSubcommands::Delete(DeleteCommand {
                component_id: "10000".to_string(),
                move_issues_to: None,
                force: false,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, ComponentSubcommands::Delete(_)));
    }

    #[test]
    fn components_listing_empty_and_populated() {
        assert_eq!(components_listing(&[]).table_view(), "No components.\n");
        let listing = components_listing(&[
            JiraComponent {
                id: "1".to_string(),
                name: "Backend".to_string(),
                description: Some("Server".to_string()),
                ..JiraComponent::default()
            },
            JiraComponent {
                id: "2".to_string(),
                name: "UI".to_string(),
                ..JiraComponent::default()
            },
        ]);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",NAME,DESCRIPTION,LEAD,ASSIGNEE TYPE,APPLIED ASSIGNEE TYPE\r\n\
             1,Backend,Server,,,\r\n2,UI,,,,\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID            NAME                            DESCRIPTION\n\
             1             Backend                         Server\n\
             2             UI\n"
        );
    }

    #[test]
    fn components_listing_shows_leads_and_assignee_types() {
        let component = |id: &str, kept: &str, real: &str| JiraComponent {
            id: id.to_string(),
            name: "API".to_string(),
            assignee_type: Some(kept.to_string()),
            real_assignee_type: Some(real.to_string()),
            ..JiraComponent::default()
        };
        let listing = components_listing(&[
            JiraComponent {
                lead: Some("Alice".to_string()),
                lead_account_id: Some("a1".to_string()),
                ..component("1", "COMPONENT_LEAD", "COMPONENT_LEAD")
            },
            JiraComponent {
                lead_account_id: Some("b2".to_string()),
                ..component("2", "UNASSIGNED", "UNASSIGNED")
            },
            JiraComponent {
                lead_user_name: Some("carol".to_string()),
                ..component("3", "PROJECT_LEAD", "PROJECT_LEAD")
            },
            component("4", "COMPONENT_LEAD", "PROJECT_DEFAULT"),
        ]);
        let csv = listing.csv_view();
        for row in [
            "1,API,,Alice,COMPONENT_LEAD,COMPONENT_LEAD\r\n",
            "2,API,,b2,UNASSIGNED,UNASSIGNED\r\n",
            "3,API,,carol,PROJECT_LEAD,PROJECT_LEAD\r\n",
            "4,API,,,COMPONENT_LEAD,PROJECT_DEFAULT\r\n",
        ] {
            assert!(csv.contains(row), "{row:?} not in {csv:?}");
        }
        let table = listing.table_view();
        assert!(table.lines().next().unwrap().ends_with("ASSIGNEE TYPE"));
        assert!(
            table.contains("COMPONENT_LEAD (applies PROJECT_DEFAULT)"),
            "{table}"
        );
        assert!(!table.contains("APPLIED"), "{table}");
    }

    #[tokio::test]
    async fn update_with_no_fields_errors_before_client() {
        let err = update_command(&["10000"]).execute().await.unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    /// `component update` as parsed from `args`.
    fn update_command(args: &[&str]) -> UpdateCommand {
        UpdateCommand::try_parse_from(std::iter::once("update").chain(args.iter().copied()))
            .unwrap()
    }

    #[tokio::test]
    async fn run_create_and_update_confirm_what_they_did() {
        let server = wiremock::MockServer::start().await;
        for (verb, at) in [
            ("POST", "/rest/api/3/component"),
            ("PUT", "/rest/api/3/component/10000"),
        ] {
            wiremock::Mock::given(wiremock::matchers::method(verb))
                .and(wiremock::matchers::path(at))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "10000", "name": "Backend"})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let mut out = Vec::<u8>::new();
        let new = JiraNewComponent {
            name: "Backend",
            ..JiraNewComponent::default()
        };
        run_create_component(&client, "PROJ", &new, &mut out)
            .await
            .unwrap();
        let command = update_command(&["10000", "--name", "Backend"]);
        run_update_component(&client, "10000", &command.edit().unwrap(), &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Created component Backend (id: 10000).\nUpdated component 10000.\n"
        );
    }

    #[test]
    fn assignee_types_parse_in_either_spelling() {
        for (written, sent) in [
            ("project-default", "PROJECT_DEFAULT"),
            ("PROJECT_DEFAULT", "PROJECT_DEFAULT"),
            ("component-lead", "COMPONENT_LEAD"),
            ("component_lead", "COMPONENT_LEAD"),
            ("PROJECT_LEAD", "PROJECT_LEAD"),
            ("project-lead", "PROJECT_LEAD"),
            ("UNASSIGNED", "UNASSIGNED"),
            ("unassigned", "UNASSIGNED"),
        ] {
            let parsed = update_command(&["1", "--assignee-type", written])
                .assignee_type
                .unwrap();
            assert_eq!(JiraComponentAssigneeType::from(parsed).as_str(), sent);
        }
        assert!(
            UpdateCommand::try_parse_from(["update", "1", "--assignee-type", "nobody"]).is_err()
        );
    }

    #[test]
    fn lead_and_clear_lead_conflict() {
        assert!(
            UpdateCommand::try_parse_from(["update", "1", "--lead", "me", "--clear-lead"]).is_err()
        );
    }

    /// A command built without clap's check is refused all the same.
    #[tokio::test]
    async fn update_with_a_lead_and_its_removal_errors_before_client() {
        let mut cmd = update_command(&["1", "--lead", "me"]);
        cmd.clear_lead = true;
        let err = cmd.execute().await.unwrap_err();
        assert_eq!(err.to_string(), "Pass --lead or --clear-lead, not both.");
    }

    #[tokio::test]
    async fn create_and_update_execute_send_the_lead_and_assignee_type() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        let lead = "123456:00000000-0000-0000-0000-00000000000a";
        let component = serde_json::json!({
            "id": "10000", "name": "Backend",
            "lead": {"accountId": lead, "displayName": "Alice"},
            "assigneeType": "COMPONENT_LEAD", "realAssigneeType": "COMPONENT_LEAD",
        });
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .and(wiremock::matchers::query_param("accountId", lead))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"accountId": lead})),
            )
            .expect(2)
            .mount(&server)
            .await;
        for (verb, at, body) in [
            (
                "POST",
                "/rest/api/3/component",
                serde_json::json!({
                    "project": "PROJ", "name": "Backend",
                    "leadAccountId": lead, "assigneeType": "COMPONENT_LEAD",
                }),
            ),
            (
                "PUT",
                "/rest/api/3/component/10000",
                serde_json::json!({"leadAccountId": lead, "assigneeType": "COMPONENT_LEAD"}),
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method(verb))
                .and(wiremock::matchers::path(at))
                .and(wiremock::matchers::body_json(body))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&component))
                .expect(1)
                .mount(&server)
                .await;
        }
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        CreateCommand::try_parse_from([
            "create",
            "--project",
            "PROJ",
            "--name",
            "Backend",
            "--lead",
            lead,
            "--assignee-type",
            "component-lead",
        ])
        .unwrap()
        .execute()
        .await
        .unwrap();
        update_command(&["10000", "--lead", lead, "--assignee-type", "COMPONENT_LEAD"])
            .execute()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_component_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/component/10000"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            component_id: "10000".to_string(),
            move_issues_to: None,
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Deleted component 10000."));
    }

    /// A server whose component 10000 is "Backend" in PROJ, for the read a
    /// delete's prompt and dry run make (rust-works/jiraiya#490).
    async fn server_with_component() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/component/10000",
            serde_json::json!({"id": "10000", "name": "Backend", "project": "PROJ"}),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn delete_component_dry_run_names_the_component_and_deletes_nothing() {
        let server = server_with_component().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            component_id: "10000".to_string(),
            move_issues_to: None,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(out, "Would delete component 10000 (Backend in PROJ).\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a component that does not exist fails before
    /// the prompt.
    #[tokio::test]
    async fn delete_component_of_a_missing_id_fails_before_asking() {
        let server = wiremock::MockServer::start().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            component_id: "99999".to_string(),
            move_issues_to: None,
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Component 99999 does not exist"),
            "{err}"
        );
        assert!(output.is_empty(), "asked anyway");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── execute() end-to-end (drives create_client + the API call) ──

    #[tokio::test]
    async fn list_execute_drives_create_client_and_gets() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/components",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "10000", "name": "Backend", "description": "Server"}
                ])),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        ListCommand {
            project: "PROJ".to_string(),
            output: OutputFormat::Table,
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn create_execute_drives_create_client_and_posts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/component"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Backend"
                })),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Create` dispatch arm is covered too.
        ComponentCommand {
            command: ComponentSubcommands::Create(CreateCommand {
                project: "PROJ".to_string(),
                name: "Backend".to_string(),
                description: Some("Server side".to_string()),
                lead: None,
                assignee_type: None,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_execute_drives_create_client_and_puts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/component/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Renamed"
                })),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Update` dispatch arm is covered too.
        ComponentCommand {
            command: ComponentSubcommands::Update(UpdateCommand {
                component_id: "10000".to_string(),
                name: Some("Renamed".to_string()),
                description: Some("New desc".to_string()),
                lead: None,
                clear_lead: false,
                assignee_type: None,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn delete_execute_wrapper_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/component/10000"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // `--force` skips the prompt, so the public execute() wrapper (which
        // wires up real stdin/stdout) does not read stdin. Routed through the
        // parent so the `Delete` dispatch arm is covered too.
        ComponentCommand {
            command: ComponentSubcommands::Delete(DeleteCommand {
                component_id: "10000".to_string(),
                move_issues_to: None,
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// Answering the prompt "y" takes the `GuardOutcome::Proceed` arm — the
    /// `--force` tests skip the guard block entirely.
    #[tokio::test]
    async fn delete_component_prompt_yes_calls_delete() {
        let server = server_with_component().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/component/10000"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            component_id: "10000".to_string(),
            move_issues_to: None,
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete component 10000 (Backend in PROJ)? [y/N] "));
        assert!(out.contains("Deleted component 10000."));
    }

    /// A failing writer makes the guard's own `writeln` fail, covering the `?`
    /// propagation on `guard_destructive_with_io`.
    #[tokio::test]
    async fn delete_component_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = server_with_component().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            component_id: "10000".to_string(),
            move_issues_to: None,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// rust-works/jiraiya#728: nothing is deleted when the component changed while
    /// the question waited.
    #[tokio::test]
    async fn a_component_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/component/10000",
            serde_json::json!({"id": "10000", "name": "Backend"}),
            serde_json::json!({"id": "10000", "name": "Frontend"}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteCommand {
            component_id: "10000".to_string(),
            move_issues_to: None,
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Component 10000 was not deleted: its name changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }
}
