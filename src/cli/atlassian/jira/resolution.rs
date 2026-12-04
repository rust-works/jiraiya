//! CLI commands for JIRA issue resolutions.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::JiraResolution;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;

/// Lists JIRA issue resolutions.
#[derive(Parser)]
pub struct ResolutionCommand {
    /// The resolution subcommand to execute.
    #[command(subcommand)]
    pub command: ResolutionSubcommands,
}

/// Resolution subcommands.
#[derive(Subcommand)]
pub enum ResolutionSubcommands {
    /// Lists resolutions, the names `transition execute --resolution` takes (mirrors the `jira_resolution_list` MCP tool).
    List(ListCommand),
}

impl ResolutionCommand {
    /// Executes the resolution command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ResolutionSubcommands::List(cmd) => cmd.execute().await,
        }
    }
}

/// Lists JIRA issue resolutions.
#[derive(Parser)]
pub struct ListCommand {
    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays resolutions.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_resolutions(&client, &self.output).await
    }
}

/// Fetches and displays resolutions.
async fn run_list_resolutions(client: &AtlassianClient, output: &OutputFormat) -> Result<()> {
    let resolutions = client.get_resolutions().await?;
    print_listing(&resolutions, output, || resolutions_listing(&resolutions))
}

/// The resolutions as a listing.
fn resolutions_listing(resolutions: &[JiraResolution]) -> Listing {
    // Server and Data Center do not say which is the default, so `table`
    // leaves the column out there.
    let columns = [
        Column::new("ID"),
        Column::new("DEFAULT").when_filled(),
        Column::new("NAME"),
    ];
    let rows = resolutions.iter().map(|r| {
        let default = r.is_default.map(Cell::mark);
        vec![
            Cell::new(&r.id),
            default.unwrap_or_else(|| Cell::optional(None::<String>)),
            Cell::new(&r.name),
        ]
    });
    let table = Table::new(columns).full_rule().rows(rows);
    Listing::new(table).empty_text("No resolutions found.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[test]
    fn resolutions_listing_without_defaults_drops_the_column() {
        let fixed = JiraResolution {
            id: "1".to_string(),
            name: "Fixed".to_string(),
            description: None,
            is_default: None,
        };
        let listing = resolutions_listing(&[fixed]);
        assert_eq!(
            listing.table_view(),
            "ID  NAME\n\
             --  -----\n\
             1   Fixed\n"
        );
        // `csv` and `plain` have it all the same, empty.
        assert_eq!(listing.csv_view(), "\"ID\",DEFAULT,NAME\r\n1,,Fixed\r\n");
        assert_eq!(listing.plain_view(), "1\t\tFixed\n");
        assert_eq!(
            resolutions_listing(&[]).csv_view(),
            "\"ID\",DEFAULT,NAME\r\n"
        );
    }

    #[test]
    fn resolutions_listing_table() {
        let resolutions = [
            JiraResolution {
                id: "1".to_string(),
                name: "Fixed".to_string(),
                description: None,
                is_default: Some(true),
            },
            JiraResolution {
                id: "10000".to_string(),
                name: "Won't Do".to_string(),
                description: Some("Not doing it.".to_string()),
                is_default: Some(false),
            },
        ];
        assert_eq!(
            resolutions_listing(&resolutions).csv_view(),
            "\"ID\",DEFAULT,NAME\r\n1,yes,Fixed\r\n10000,no,Won't Do\r\n"
        );
        assert_eq!(
            resolutions_listing(&resolutions).table_view(),
            "ID     DEFAULT  NAME\n\
             -----  -------  --------\n\
             1      yes      Fixed\n\
             10000  -        Won't Do\n"
        );
    }

    #[test]
    fn resolutions_listing_empty() {
        assert_eq!(
            resolutions_listing(&[]).table_view(),
            "No resolutions found.\n"
        );
    }

    #[tokio::test]
    async fn run_list_resolutions_outputs() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/resolution/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": "1", "name": "Fixed", "isDefault": true}]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        run_list_resolutions(&client, &OutputFormat::Table)
            .await
            .unwrap();
        run_list_resolutions(&client, &OutputFormat::Jsonl)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_list_resolutions_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/resolution/search"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = run_list_resolutions(&client, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn resolution_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = ResolutionCommand {
            command: ResolutionSubcommands::List(ListCommand {
                output: OutputFormat::Table,
            }),
        };
        assert!(cmd.execute().await.is_err());
    }
}
