//! CLI commands for JIRA project components.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::JiraComponent;
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_println, safe_writeln};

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
    /// Updates a component's name/description (mirrors the `jira_component_update` MCP tool).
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
}

impl CreateCommand {
    /// Creates the component.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let component = client
            .create_component(&self.project, &self.name, self.description.as_deref())
            .await?;
        safe_println!(
            "Created component {} (id: {}).",
            terminal::line(&component.name),
            component.id
        );
        Ok(())
    }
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
}

impl UpdateCommand {
    /// Updates the component.
    pub async fn execute(self) -> Result<()> {
        if self.name.is_none() && self.description.is_none() {
            anyhow::bail!("Nothing to update: pass --name and/or --description.");
        }
        let (client, _instance_url) = create_client()?;
        client
            .update_component(
                &self.component_id,
                self.name.as_deref(),
                self.description.as_deref(),
            )
            .await?;
        safe_println!("Updated component {}.", self.component_id);
        Ok(())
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
    ];
    let rows = components.iter().map(|c| {
        vec![
            Cell::new(&c.id),
            Cell::new(&c.name),
            Cell::new(c.description.clone().unwrap_or_default()),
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
            },
            JiraComponent {
                id: "2".to_string(),
                name: "UI".to_string(),
                description: None,
            },
        ]);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",NAME,DESCRIPTION\r\n1,Backend,Server\r\n2,UI,\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID            NAME                            DESCRIPTION\n\
             1             Backend                         Server\n\
             2             UI\n"
        );
    }

    #[tokio::test]
    async fn update_with_no_fields_errors_before_client() {
        let cmd = UpdateCommand {
            component_id: "10000".to_string(),
            name: None,
            description: None,
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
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
