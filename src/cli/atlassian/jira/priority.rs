//! CLI commands for JIRA issue priorities.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::JiraPriority;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Lists JIRA issue priorities.
#[derive(Parser)]
pub struct PriorityCommand {
    /// The priority subcommand to execute.
    #[command(subcommand)]
    pub command: PrioritySubcommands,
}

/// Priority subcommands.
#[derive(Subcommand)]
pub enum PrioritySubcommands {
    /// Lists priorities, or those of one project (mirrors the `jira_priority_list` MCP tool).
    List(ListCommand),
}

impl PriorityCommand {
    /// Executes the priority command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            PrioritySubcommands::List(cmd) => cmd.execute().await,
        }
    }
}

/// Lists JIRA issue priorities.
#[derive(Parser)]
pub struct ListCommand {
    /// Only the priorities of this project (e.g., "PROJ"). On Server and Data
    /// Center this needs Data Center 9 or later.
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays priorities.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_priorities(&client, self.project.as_deref(), &self.output).await
    }
}

/// Fetches and displays priorities.
async fn run_list_priorities(
    client: &AtlassianClient,
    project: Option<&str>,
    output: &OutputFormat,
) -> Result<()> {
    let priorities = client.get_priorities(project).await?;
    print_listing(&priorities, output, || priorities_listing(&priorities))
}

/// The priorities as a listing.
fn priorities_listing(priorities: &[JiraPriority]) -> Listing {
    // Server and Data Center do not say which is the default, so `table`
    // leaves the column out there.
    let columns = [
        Column::new("ID"),
        Column::new("DEFAULT").when_filled(),
        Column::new("NAME"),
    ];
    let rows = priorities.iter().map(|p| {
        let default = p.is_default.map(Cell::mark);
        vec![
            Cell::new(&p.id),
            default.unwrap_or_else(|| Cell::optional(None::<String>)),
            Cell::new(&p.name),
        ]
    });
    let table = Table::new(columns).full_rule().rows(rows);
    Listing::new(table).empty_text("No priorities found.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn priority(id: &str, name: &str, is_default: bool) -> JiraPriority {
        JiraPriority {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            is_default: Some(is_default),
        }
    }

    #[test]
    fn priorities_listing_table() {
        let listing = priorities_listing(&[
            priority("1", "Highest", false),
            priority("3", "Medium", true),
        ]);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",DEFAULT,NAME\r\n1,no,Highest\r\n3,yes,Medium\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID  DEFAULT  NAME\n\
             --  -------  -------\n\
             1   -        Highest\n\
             3   yes      Medium\n"
        );
    }

    #[test]
    fn priorities_listing_without_defaults_drops_the_column() {
        let mut major = priority("3", "Major", false);
        major.is_default = None;
        let listing = priorities_listing(&[major]);
        assert_eq!(
            listing.table_view(),
            "ID  NAME\n\
             --  -----\n\
             3   Major\n"
        );
        // `csv` and `plain` have it all the same, empty.
        assert_eq!(listing.csv_view(), "\"ID\",DEFAULT,NAME\r\n3,,Major\r\n");
        assert_eq!(listing.plain_view(), "3\t\tMajor\n");
        assert_eq!(
            priorities_listing(&[]).csv_view(),
            "\"ID\",DEFAULT,NAME\r\n"
        );
    }

    #[test]
    fn priorities_listing_empty() {
        assert_eq!(
            priorities_listing(&[]).table_view(),
            "No priorities found.\n"
        );
    }

    async fn search_server(project_id: Option<&str>) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let mut search = wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/priority/search"));
        if let Some(id) = project_id {
            search = search.and(wiremock::matchers::query_param("projectId", id));
        }
        search
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": "1", "name": "High", "isDefault": true}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn run_list_priorities_table_output() {
        let server = search_server(None).await;
        let client = mock_client(&server.uri());
        run_list_priorities(&client, None, &OutputFormat::Table)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_list_priorities_of_a_project_as_json() {
        let server = search_server(Some("10002")).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/PROJ"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10002", "key": "PROJ", "name": "P"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_list_priorities(&client, Some("PROJ"), &OutputFormat::Json)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_list_priorities_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/priority/search"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_list_priorities(&client, None, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn priority_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = PriorityCommand {
            command: PrioritySubcommands::List(ListCommand {
                project: None,
                output: OutputFormat::Table,
            }),
        };
        assert!(cmd.execute().await.is_err());
    }
}
