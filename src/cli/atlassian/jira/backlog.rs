//! CLI commands for the JIRA Software backlog.

use std::io::Write;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::RankPosition;
use crate::cli::atlassian::format::OutputFormat;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::rank::{parse_issue_list, report_issue_results, RankArgs};
use crate::cli::atlassian::pasted_url;

/// Manages the JIRA Software backlog.
#[derive(Parser)]
pub struct BacklogCommand {
    /// The backlog subcommand to execute.
    #[command(subcommand)]
    pub command: BacklogSubcommands,
}

/// Backlog subcommands.
#[derive(Subcommand)]
pub enum BacklogSubcommands {
    /// Moves issues to the backlog, out of their sprints (mirrors the `jira_backlog_add` MCP tool).
    ///
    /// Without `--board-id`, the issues leave their active and future sprints.
    /// With it, they move to that board's backlog and can be ranked there.
    Add(AddCommand),
}

impl BacklogCommand {
    /// Executes the backlog command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            BacklogSubcommands::Add(cmd) => cmd.execute().await,
        }
    }
}

/// Moves issues to the backlog.
#[derive(Parser)]
pub struct AddCommand {
    /// Comma-separated issue keys or IDs (e.g., "PROJ-1,PROJ-2"). Each may be an issue URL.
    #[arg(long, value_parser = pasted_url::issue_keys)]
    pub issues: String,

    /// Moves the issues to this board's backlog (they must be on the board).
    /// Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: Option<u64>,

    /// Where to rank the moved issues (needs `--board-id`).
    #[command(flatten)]
    pub rank: RankArgs,

    /// Output format for the per-issue results.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl AddCommand {
    /// Moves the issues.
    pub async fn execute(self) -> Result<()> {
        let issues = parse_issue_list(&self.issues)?;
        let position = self.rank.position();
        let (client, _instance_url) = create_client()?;
        run_backlog_add(
            &client,
            &issues,
            self.board_id,
            position.as_ref(),
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Moves `issues` to the backlog, or to a board's backlog, and reports the
/// result.
async fn run_backlog_add(
    client: &AtlassianClient,
    issues: &[String],
    board_id: Option<u64>,
    position: Option<&RankPosition>,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let refs: Vec<&str> = issues.iter().map(String::as_str).collect();
    let (results, done) = if let Some(board_id) = board_id {
        (
            client
                .move_issues_to_board_backlog(board_id, &refs, position)
                .await?,
            format!("moved to the backlog of board {board_id}"),
        )
    } else {
        if position.is_some() {
            anyhow::bail!("Ranking while moving to the backlog needs a board ID.");
        }
        (
            client.move_issues_to_backlog(&refs).await?,
            "moved to the backlog".to_string(),
        )
    };
    report_issue_results(&results, output, &done, out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        add: AddCommand,
    }

    #[test]
    fn add_rank_flags_need_a_board() {
        use clap::Parser as _;
        assert!(Cli::try_parse_from(["x", "--issues", "A", "--before", "B"]).is_err());
        assert!(Cli::try_parse_from([
            "x",
            "--issues",
            "A",
            "--board-id",
            "1",
            "--before",
            "B",
            "--after",
            "C"
        ])
        .is_err());
        let cli =
            Cli::try_parse_from(["x", "--issues", "A", "--board-id", "1", "--after", "C"]).unwrap();
        assert_eq!(cli.add.board_id, Some(1));
        assert_eq!(cli.add.rank.after.as_deref(), Some("C"));
    }

    #[tokio::test]
    async fn run_backlog_add_without_a_board_moves_out_of_sprints() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/issue"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"issues": ["PROJ-1", "PROJ-2"]}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_backlog_add(
            &mock_client(&server.uri()),
            &["PROJ-1".into(), "PROJ-2".into()],
            None,
            None,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2 issue(s) moved to the backlog.\n"
        );
    }

    #[tokio::test]
    async fn run_backlog_add_to_a_board_ranks_the_issues() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/7/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issues": ["PROJ-1"],
                "rankBeforeIssue": "PROJ-3"
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_backlog_add(
            &mock_client(&server.uri()),
            &["PROJ-1".into()],
            Some(7),
            Some(&RankPosition::Before("PROJ-3".into())),
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1 issue(s) moved to the backlog of board 7.\n"
        );
    }

    #[tokio::test]
    async fn run_backlog_add_refuses_to_rank_without_a_board() {
        let mut out = Vec::new();
        let err = run_backlog_add(
            &mock_client("http://127.0.0.1:1"),
            &["PROJ-1".into()],
            None,
            Some(&RankPosition::After("PROJ-3".into())),
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("needs a board ID"));
    }

    #[tokio::test]
    async fn run_backlog_add_fails_when_an_issue_was_not_moved() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/agile/1.0/backlog/7/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(207).set_body_json(serde_json::json!({
                    "entries": [
                        {"issueKey": "PROJ-1", "status": 200},
                        {"issueKey": "PROJ-2", "status": 400, "errors": ["Issue is not on the board"]}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let mut out = Vec::new();
        let err = run_backlog_add(
            &mock_client(&server.uri()),
            &["PROJ-1".into(), "PROJ-2".into()],
            Some(7),
            None,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("PROJ-2: Issue is not on the board"));
        assert!(err.to_string().contains("1 of 2"));
    }
}
