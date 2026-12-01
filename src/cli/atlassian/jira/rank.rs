//! CLI command for ranking JIRA issues, and the pieces the backlog and board
//! move commands share with it: the issue list, the rank position and the
//! per-issue report.

use std::io::Write;

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{AgileIssueResults, RankPosition};
use crate::cli::atlassian::format::{write_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Ranks issues before or after another issue, keeping their given order
/// (mirrors the `jira_issue_rank` MCP tool).
#[derive(Parser)]
pub struct RankCommand {
    /// Comma-separated issue keys or IDs, in the order they should end up
    /// (e.g., "PROJ-1,PROJ-2"). Each may be an issue URL.
    #[arg(long, value_parser = pasted_url::issue_keys)]
    pub issues: String,

    /// Ranks the issues immediately before this issue. Also takes the issue's URL.
    #[arg(
        long,
        value_name = "KEY",
        value_parser = pasted_url::nonempty_issue_key,
        conflicts_with = "after",
        required_unless_present = "after"
    )]
    pub before: Option<String>,

    /// Ranks the issues immediately after this issue. Also takes the issue's URL.
    #[arg(
        long,
        value_name = "KEY",
        value_parser = pasted_url::nonempty_issue_key,
    )]
    pub after: Option<String>,

    /// Output format for the per-issue results.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl RankCommand {
    /// Ranks the issues.
    pub async fn execute(self) -> Result<()> {
        let issues = parse_issue_list(&self.issues)?;
        let position = rank_position(self.before, self.after)
            .ok_or_else(|| anyhow::anyhow!("Pass --before KEY or --after KEY."))?;
        let (client, _instance_url) = create_client()?;
        run_rank(
            &client,
            &issues,
            &position,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// `--before`/`--after` for a board move that can also rank the moved issues.
/// Commands that flatten it must have a `board_id` argument.
#[derive(Parser, Default)]
pub struct RankArgs {
    /// Ranks the moved issues immediately before this issue (needs `--board-id`).
    /// Also takes the issue's URL.
    #[arg(
        long,
        value_name = "KEY",
        value_parser = pasted_url::nonempty_issue_key,
        conflicts_with = "after",
        requires = "board_id"
    )]
    pub before: Option<String>,

    /// Ranks the moved issues immediately after this issue (needs `--board-id`).
    /// Also takes the issue's URL.
    #[arg(
        long,
        value_name = "KEY",
        value_parser = pasted_url::nonempty_issue_key,
        requires = "board_id"
    )]
    pub after: Option<String>,
}

impl RankArgs {
    /// The position the flags name, if any.
    pub fn position(self) -> Option<RankPosition> {
        rank_position(self.before, self.after)
    }
}

/// The rank position named by a `before` or `after` issue. With both, `before`
/// wins; the CLI and MCP callers reject that combination first.
pub(crate) fn rank_position(before: Option<String>, after: Option<String>) -> Option<RankPosition> {
    before
        .map(RankPosition::Before)
        .or_else(|| after.map(RankPosition::After))
}

/// Splits a comma-separated issue list, failing when it names no issue.
pub(crate) fn parse_issue_list(input: &str) -> Result<Vec<String>> {
    let issues: Vec<String> = input
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if issues.is_empty() {
        anyhow::bail!("No issues given. Use --issues KEY1,KEY2,...");
    }
    Ok(issues)
}

/// Ranks `issues` and reports the result.
async fn run_rank(
    client: &AtlassianClient,
    issues: &[String],
    position: &RankPosition,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let refs: Vec<&str> = issues.iter().map(String::as_str).collect();
    let results = client.rank_issues(&refs, position).await?;
    let done = match position {
        RankPosition::Before(anchor) => format!("ranked before {anchor}"),
        RankPosition::After(anchor) => format!("ranked after {anchor}"),
    };
    report_issue_results(&results, output, &done, out)
}

/// Writes the outcome of a move or rank, `done` saying what happened to the
/// issues that succeeded ("moved to the backlog"). Fails, after writing the
/// report, when any issue was not moved or ranked.
pub(crate) fn report_issue_results(
    results: &AgileIssueResults,
    output: &OutputFormat,
    done: &str,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    write_listing(results, output, out, || {
        issue_results_listing(results, done)
    })?;
    if results.failed > 0 {
        anyhow::bail!(
            "{} of {} issue(s) were not {done}",
            results.failed,
            results.issues.len()
        );
    }
    Ok(())
}

/// The outcome of a move or rank as a listing: `table` counts the issues that
/// succeeded and lists the others; `csv` and `plain` show a row per issue.
fn issue_results_listing(results: &AgileIssueResults, done: &str) -> Listing {
    let mut text = format!("{} issue(s) {done}.\n", results.succeeded);
    for failure in results.issues.iter().filter(|r| !r.ok) {
        let errors = terminal::line(&failure.errors.join("; "));
        text.push_str(&format!("{}: {errors}\n", failure.issue));
    }
    let rows = results.issues.iter().map(|r| {
        vec![
            Cell::new(&r.issue),
            Cell::mark(r.ok),
            Cell::new(r.errors.join("; ")),
        ]
    });
    Listing::new(Table::new(["ISSUE", "OK", "ERRORS"]).rows(rows)).text(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::AgileIssueResult;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn results(outcomes: &[(&str, bool)]) -> AgileIssueResults {
        let issues: Vec<AgileIssueResult> = outcomes
            .iter()
            .map(|(issue, ok)| AgileIssueResult {
                issue: (*issue).to_string(),
                ok: *ok,
                errors: if *ok { vec![] } else { vec!["busy".into()] },
            })
            .collect();
        let succeeded = issues.iter().filter(|r| r.ok).count() as u32;
        AgileIssueResults {
            succeeded,
            failed: issues.len() as u32 - succeeded,
            issues,
        }
    }

    #[test]
    fn parse_issue_list_trims_and_drops_blanks() {
        assert_eq!(
            parse_issue_list(" PROJ-1, ,PROJ-2,").unwrap(),
            ["PROJ-1", "PROJ-2"]
        );
    }

    #[test]
    fn parse_issue_list_rejects_an_empty_list() {
        assert!(parse_issue_list(" , ").is_err());
    }

    #[test]
    fn rank_position_maps_the_flags() {
        assert_eq!(
            rank_position(Some("A".into()), None),
            Some(RankPosition::Before("A".into()))
        );
        assert_eq!(
            rank_position(None, Some("B".into())),
            Some(RankPosition::After("B".into()))
        );
        assert_eq!(rank_position(None, None), None);
        assert_eq!(RankArgs::default().position(), None);
    }

    #[test]
    fn report_issue_results_summarises_success() {
        let mut out = Vec::new();
        report_issue_results(
            &results(&[("PROJ-1", true), ("PROJ-2", true)]),
            &OutputFormat::Table,
            "moved to the backlog",
            &mut out,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2 issue(s) moved to the backlog.\n"
        );
    }

    #[test]
    fn report_issue_results_lists_failures_and_fails() {
        let mut out = Vec::new();
        let err = report_issue_results(
            &results(&[("PROJ-1", true), ("PROJ-2", false)]),
            &OutputFormat::Table,
            "ranked before PROJ-9",
            &mut out,
        )
        .unwrap_err();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1 issue(s) ranked before PROJ-9.\nPROJ-2: busy\n"
        );
        assert_eq!(
            err.to_string(),
            "1 of 2 issue(s) were not ranked before PROJ-9"
        );
    }

    #[test]
    fn report_issue_results_writes_json_and_still_fails_on_failures() {
        let mut out = Vec::new();
        let err = report_issue_results(
            &results(&[("PROJ-2", false)]),
            &OutputFormat::Json,
            "ranked",
            &mut out,
        );
        assert!(err.is_err());
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["failed"], 1);
        assert_eq!(json["issues"][0]["errors"][0], "busy");
    }

    #[test]
    fn report_issue_results_writes_one_jsonl_line_per_issue() {
        let mut out = Vec::new();
        report_issue_results(
            &results(&[("PROJ-1", true), ("PROJ-2", true)]),
            &OutputFormat::Jsonl,
            "ranked",
            &mut out,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn run_rank_sends_the_issues_and_the_anchor() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issues": ["PROJ-1", "PROJ-2"],
                "rankAfterIssue": "PROJ-9"
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_rank(
            &mock_client(&server.uri()),
            &["PROJ-1".into(), "PROJ-2".into()],
            &RankPosition::After("PROJ-9".into()),
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2 issue(s) ranked after PROJ-9.\n"
        );
    }

    #[tokio::test]
    async fn run_rank_before_an_issue_says_so() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/agile/1.0/issue/rank"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issues": ["PROJ-3"],
                "rankBeforeIssue": "PROJ-1"
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        run_rank(
            &mock_client(&server.uri()),
            &["PROJ-3".into()],
            &RankPosition::Before("PROJ-1".into()),
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1 issue(s) ranked before PROJ-1.\n"
        );
    }

    #[test]
    fn rank_command_requires_a_position() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            rank: RankCommand,
        }
        assert!(Cli::try_parse_from(["x", "--issues", "A"]).is_err());
        assert!(
            Cli::try_parse_from(["x", "--issues", "A", "--before", "B", "--after", "C"]).is_err()
        );
        assert!(Cli::try_parse_from(["x", "--issues", "A", "--before", ""]).is_err());
        let cli = Cli::try_parse_from(["x", "--issues", "A", "--after", "C"]).unwrap();
        assert_eq!(cli.rank.after.as_deref(), Some("C"));
    }
}
