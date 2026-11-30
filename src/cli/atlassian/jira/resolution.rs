//! CLI commands for JIRA issue resolutions.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::JiraResolution;
use crate::cli::atlassian::format::{format_columns, output_as, OutputFormat};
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
    if output_as(&resolutions, output)? {
        return Ok(());
    }
    print!("{}", format_resolutions(&resolutions));
    Ok(())
}

/// Formats resolutions as a table.
fn format_resolutions(resolutions: &[JiraResolution]) -> String {
    if resolutions.is_empty() {
        return "No resolutions found.\n".to_string();
    }
    // Server and Data Center do not say which is the default.
    if resolutions.iter().all(|r| r.is_default.is_none()) {
        let rows: Vec<Vec<String>> = resolutions
            .iter()
            .map(|r| vec![r.id.clone(), r.name.clone()])
            .collect();
        return format_columns(&["ID", "NAME"], &rows);
    }
    let rows: Vec<Vec<String>> = resolutions
        .iter()
        .map(|r| {
            vec![
                r.id.clone(),
                if r.is_default == Some(true) {
                    "yes"
                } else {
                    "-"
                }
                .to_string(),
                r.name.clone(),
            ]
        })
        .collect();
    format_columns(&["ID", "DEFAULT", "NAME"], &rows)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[test]
    fn format_resolutions_without_defaults_drops_the_column() {
        let fixed = JiraResolution {
            id: "1".to_string(),
            name: "Fixed".to_string(),
            description: None,
            is_default: None,
        };
        assert_eq!(
            format_resolutions(&[fixed]),
            "ID  NAME\n\
             --  -----\n\
             1   Fixed\n"
        );
    }

    #[test]
    fn format_resolutions_table() {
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
            format_resolutions(&resolutions),
            "ID     DEFAULT  NAME\n\
             -----  -------  --------\n\
             1      yes      Fixed\n\
             10000  -        Won't Do\n"
        );
    }

    #[test]
    fn format_resolutions_empty() {
        assert_eq!(format_resolutions(&[]), "No resolutions found.\n");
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
