//! CLI command for computing time in status, cycle time, and lead time from
//! Jira issue changelogs.

use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_time_in_status::{
    DurationStats, IssueMetricsError, IssueTimeInStatus, TimeInStatusOptions, TimeInStatusReport,
    TimeInStatusSelection, TimeInStatusSummary,
};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Computes time in status, cycle time and lead time from JIRA issue changelogs.
#[derive(Parser)]
pub struct TimeInStatusCommand {
    /// JIRA issue keys (e.g., PROJ-1 PROJ-2 or PROJ-1,PROJ-2). Omit to use
    /// `--jql`. Each also takes the issue's URL.
    #[arg(
        value_name = "KEY",
        required_unless_present = "jql",
        value_parser = pasted_url::issue_keys
    )]
    pub keys: Vec<String>,

    /// Select issues by JQL instead of named keys.
    #[arg(long, value_name = "JQL", conflicts_with = "keys")]
    pub jql: Option<String>,

    /// Maximum number of issues to fetch with `--jql`, 0 for unlimited
    /// (default: 50).
    #[arg(long, default_value_t = 50, conflicts_with = "keys")]
    pub limit: u32,

    /// Status name(s) or ID(s) that start cycle time (repeatable or
    /// comma-separated). Defaults to Jira's "In Progress" (`indeterminate`)
    /// category.
    #[arg(long = "start-status", value_name = "STATUS", value_delimiter = ',')]
    pub start_status: Vec<String>,

    /// Status name(s) or ID(s) that complete lead and cycle time (repeatable
    /// or comma-separated). Defaults to Jira's "Done" (`done`) category.
    #[arg(long = "done-status", value_name = "STATUS", value_delimiter = ',')]
    pub done_status: Vec<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl TimeInStatusCommand {
    /// Fetches issue changelogs and displays time in status, cycle time, and
    /// lead time.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result so tests can exercise dispatch
    /// and validation without touching process-global environment variables.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let selection = self.build_selection()?;
        let options = TimeInStatusOptions {
            start_statuses: self.start_status,
            done_statuses: self.done_status,
        };
        let (client, _instance_url) = client?;
        run_time_in_status(
            &client,
            &selection,
            &options,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }

    /// Resolves positional keys (splitting commas) or `--jql` into a
    /// [`TimeInStatusSelection`].
    fn build_selection(&self) -> Result<TimeInStatusSelection> {
        if let Some(jql) = self.jql.as_deref() {
            let trimmed = jql.trim();
            if trimmed.is_empty() {
                anyhow::bail!("--jql must not be empty.");
            }
            return Ok(TimeInStatusSelection::Jql {
                query: trimmed.to_string(),
                limit: self.limit,
            });
        }
        let keys = parse_keys(&self.keys);
        if keys.is_empty() {
            anyhow::bail!(
                "No issue keys provided. Pass one or more keys (e.g. PROJ-1 PROJ-2) or --jql"
            );
        }
        Ok(TimeInStatusSelection::Keys(keys))
    }
}

/// Fetches time-in-status metrics, writes formatted output, and returns an
/// error if any requested key failed.
async fn run_time_in_status(
    client: &AtlassianClient,
    selection: &TimeInStatusSelection,
    options: &TimeInStatusOptions,
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let report = client.get_time_in_status(selection, options).await?;
    output_report(&report, output, writer)
}

/// Writes `report` in `output` format, then fails if `report.errors` is
/// non-empty so partial failures still output valid issues and exit non-zero.
fn output_report(
    report: &TimeInStatusReport,
    output: &OutputFormat,
    writer: &mut dyn Write,
) -> Result<()> {
    write_listing(report, output, writer, || time_in_status_listing(report))?;
    match failure_error(&report.errors, report.issues.len()) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Splits comma-separated tokens across positional arguments, trims, and drops
/// repeats while preserving first-seen order.
fn parse_keys(args: &[String]) -> Vec<String> {
    let mut keys = Vec::new();
    for arg in args {
        for part in arg.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !keys.iter().any(|existing: &String| existing == part) {
                keys.push(part.to_string());
            }
        }
    }
    keys
}

/// Builds the error naming failed keys, or `None` when every key succeeded.
fn failure_error(errors: &[IssueMetricsError], succeeded: usize) -> Option<anyhow::Error> {
    match errors {
        [] => None,
        [only] if succeeded == 0 => Some(anyhow::anyhow!(
            "Could not compute time in status for {}: {}",
            only.key,
            only.error
        )),
        _ => {
            let total = succeeded + errors.len();
            let mut message = format!(
                "Could not compute time in status for {} of {total} issues:",
                errors.len()
            );
            for err in errors {
                let reason = err.error.replace('\n', "\n    ");
                message.push_str(&format!("\n  {}: {reason}", err.key));
            }
            Some(anyhow::anyhow!(message))
        }
    }
}

/// Formats `report` as a [`Listing`]:
/// - `csv` and `plain` emit one row per `(issue, status)` with fixed columns.
/// - `table` renders a detailed single-issue view when one issue was returned,
///   or an issues overview plus cohort summary for multiple issues.
fn time_in_status_listing(report: &TimeInStatusReport) -> Listing {
    let mut data_table = Table::new([
        Column::new("KEY"),
        Column::new("CURRENT_STATUS"),
        Column::new("LEAD_TIME_SECONDS").right(),
        Column::new("CYCLE_TIME_SECONDS").right(),
        Column::new("STATUS"),
        Column::new("CATEGORY"),
        Column::new("DURATION"),
        Column::new("SECONDS").right(),
        Column::new("VISITS").right(),
        Column::new("CURRENT"),
    ]);

    for issue in &report.issues {
        for status in &issue.statuses {
            data_table.push(vec![
                Cell::new(&issue.key),
                Cell::new(&issue.current_status),
                Cell::optional(issue.lead_time_seconds.map(|s| s.to_string())),
                Cell::optional(issue.cycle_time_seconds.map(|s| s.to_string())),
                Cell::new(&status.status),
                Cell::optional(status.category.as_deref()),
                Cell::new(&status.duration),
                Cell::new(status.seconds.to_string()),
                Cell::new(status.visits.to_string()),
                Cell::mark(status.current),
            ]);
        }
    }

    if report.issues.is_empty() {
        return if report.errors.is_empty() {
            Listing::new(data_table).empty_text("No matching issues found.")
        } else {
            Listing::new(data_table).text(String::new())
        };
    }

    let rendered = if report.issues.len() == 1 && !report.has_more {
        render_single_issue(&report.issues[0])
    } else {
        render_multi_issue(report)
    };
    Listing::new(data_table).text(rendered)
}

/// Renders `-o table` for a single issue: metadata header + per-status table.
fn render_single_issue(issue: &IssueTimeInStatus) -> String {
    let mut out = String::new();
    let summary = terminal::line(&issue.summary);
    if summary.is_empty() {
        out.push_str(&format!("{}\n", terminal::line(&issue.key)));
    } else {
        out.push_str(&format!("{}: {summary}\n", terminal::line(&issue.key)));
    }

    let status_desc = match &issue.current_status_category {
        Some(cat) => format!("{} ({cat})", terminal::line(&issue.current_status)),
        None => terminal::line(&issue.current_status),
    };
    out.push_str(&format!("Status:     {status_desc}\n"));
    out.push_str(&format!("Created:    {}\n", issue.created));
    if let Some(started) = &issue.started_at {
        out.push_str(&format!("Started:    {started}\n"));
    }
    if let Some(completed) = &issue.completed_at {
        out.push_str(&format!("Completed:  {completed}\n"));
    }
    out.push_str(&format!(
        "Lead time:  {}\n",
        issue.lead_time.as_deref().unwrap_or("-")
    ));
    out.push_str(&format!(
        "Cycle time: {}\n",
        issue.cycle_time.as_deref().unwrap_or("-")
    ));
    out.push_str(&format!("Age:        {}\n\n", issue.age));

    let mut table = Table::new([
        Column::new("STATUS"),
        Column::new("CATEGORY").when_filled(),
        Column::new("DURATION").right(),
        Column::new("VISITS").right(),
        Column::new("CURRENT"),
    ]);
    for s in &issue.statuses {
        table.push(vec![
            Cell::new(&s.status),
            Cell::optional(s.category.as_deref()),
            Cell::new(&s.duration),
            Cell::new(s.visits.to_string()),
            Cell::mark(s.current),
        ]);
    }
    out.push_str(&table.text());
    out
}

/// Renders `-o table` for multiple issues: per-issue table + cohort summary.
fn render_multi_issue(report: &TimeInStatusReport) -> String {
    let mut out = String::new();
    let mut issues_table = Table::new([
        Column::new("KEY"),
        Column::new("STATUS"),
        Column::new("LEAD TIME").right(),
        Column::new("CYCLE TIME").right(),
        Column::new("AGE").right(),
        Column::new("SUMMARY"),
    ]);
    for issue in &report.issues {
        issues_table.push(vec![
            Cell::new(&issue.key),
            Cell::new(&issue.current_status),
            Cell::optional(issue.lead_time.as_deref()),
            Cell::optional(issue.cycle_time.as_deref()),
            Cell::new(&issue.age),
            Cell::new(&issue.summary),
        ]);
    }
    out.push_str(&issues_table.text());

    if report.has_more {
        out.push_str(&format!(
            "\nShowing {} of ~{} matching issues (pass --limit 0 for all).\n",
            report.issues.len(),
            report.total
        ));
    }

    if let Some(summary) = &report.summary {
        out.push('\n');
        out.push_str(&render_summary(summary));
    }
    out
}

/// Renders cohort lead/cycle time stats and per-status aggregates.
fn render_summary(summary: &TimeInStatusSummary) -> String {
    let mut out = format!(
        "Summary ({} issues, {} completed):\n",
        summary.issue_count, summary.completed_count
    );

    if summary.lead_time.is_some() || summary.cycle_time.is_some() {
        let mut stats_table = Table::new([
            Column::new("METRIC"),
            Column::new("COUNT").right(),
            Column::new("MIN").right(),
            Column::new("MEDIAN").right(),
            Column::new("P85").right(),
            Column::new("MEAN").right(),
            Column::new("MAX").right(),
        ]);
        if let Some(lead) = &summary.lead_time {
            stats_table.push(stats_row("Lead time", lead));
        }
        if let Some(cycle) = &summary.cycle_time {
            stats_table.push(stats_row("Cycle time", cycle));
        }
        out.push_str(&stats_table.text());
        out.push('\n');
    }

    if !summary.by_status.is_empty() {
        out.push_str("Time by status:\n");
        let mut status_table = Table::new([
            Column::new("STATUS"),
            Column::new("CATEGORY").when_filled(),
            Column::new("ISSUES").right(),
            Column::new("TOTAL").right(),
            Column::new("MEAN").right(),
            Column::new("MEDIAN").right(),
        ]);
        for s in &summary.by_status {
            status_table.push(vec![
                Cell::new(&s.status),
                Cell::optional(s.category.as_deref()),
                Cell::new(s.issue_count.to_string()),
                Cell::new(&s.total),
                Cell::new(&s.mean),
                Cell::new(&s.median),
            ]);
        }
        out.push_str(&status_table.text());
    }
    out
}

fn stats_row(label: &str, stats: &DurationStats) -> Vec<Cell> {
    vec![
        Cell::new(label),
        Cell::new(stats.count.to_string()),
        Cell::new(&stats.min),
        Cell::new(&stats.median),
        Cell::new(&stats.p85),
        Cell::new(&stats.mean),
        Cell::new(&stats.max),
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_time_in_status::{StatusAggregate, StatusDuration};

    fn sample_issue(key: &str, lead: Option<u64>, cycle: Option<u64>) -> IssueTimeInStatus {
        IssueTimeInStatus {
            key: key.into(),
            summary: format!("Summary of {key}"),
            current_status: if lead.is_some() {
                "Done".into()
            } else {
                "In Progress".into()
            },
            current_status_category: Some(if lead.is_some() {
                "done".into()
            } else {
                "indeterminate".into()
            }),
            created: "2026-04-01T00:00:00Z".into(),
            started_at: Some("2026-04-01T01:00:00Z".into()),
            completed_at: lead.map(|_| "2026-04-01T05:00:00Z".into()),
            resolution_date: None,
            age: "6h".into(),
            age_seconds: 21_600,
            lead_time: lead.map(|_| "5h".into()),
            lead_time_seconds: lead,
            cycle_time: cycle.map(|_| "4h".into()),
            cycle_time_seconds: cycle,
            transition_count: 2,
            statuses: vec![
                StatusDuration {
                    status: "To Do".into(),
                    category: Some("new".into()),
                    duration: "1h".into(),
                    seconds: 3_600,
                    visits: 1,
                    current: false,
                    first_entered: "2026-04-01T00:00:00Z".into(),
                    last_exited: Some("2026-04-01T01:00:00Z".into()),
                },
                StatusDuration {
                    status: "In Progress".into(),
                    category: Some("indeterminate".into()),
                    duration: "4h".into(),
                    seconds: 14_400,
                    visits: 1,
                    current: lead.is_none(),
                    first_entered: "2026-04-01T01:00:00Z".into(),
                    last_exited: lead.map(|_| "2026-04-01T05:00:00Z".into()),
                },
            ],
        }
    }

    #[test]
    fn parses_keys_jql_urls_and_overrides() {
        let cmd = TimeInStatusCommand::try_parse_from([
            "time-in-status",
            "https://example.atlassian.net/browse/PROJ-1",
            "PROJ-2,PROJ-3",
            "--start-status",
            "In Progress,In Review",
            "--done-status",
            "Done",
            "-o",
            "yaml",
        ])
        .unwrap();
        let selection = cmd.build_selection().unwrap();
        assert_eq!(
            selection,
            TimeInStatusSelection::Keys(vec!["PROJ-1".into(), "PROJ-2".into(), "PROJ-3".into()])
        );
        assert_eq!(cmd.start_status, vec!["In Progress", "In Review"]);
        assert_eq!(cmd.done_status, vec!["Done"]);

        let cmd = TimeInStatusCommand::try_parse_from([
            "time-in-status",
            "--jql",
            "project = PROJ",
            "--limit",
            "20",
        ])
        .unwrap();
        assert_eq!(
            cmd.build_selection().unwrap(),
            TimeInStatusSelection::Jql {
                query: "project = PROJ".into(),
                limit: 20,
            }
        );

        // --jql conflicts with positional keys; --limit conflicts with positional keys.
        assert!(
            TimeInStatusCommand::try_parse_from(["time-in-status", "PROJ-1", "--jql", "p=1"])
                .is_err()
        );
        assert!(
            TimeInStatusCommand::try_parse_from(["time-in-status", "PROJ-1", "--limit", "10"])
                .is_err()
        );
        // Neither keys nor --jql is rejected.
        assert!(TimeInStatusCommand::try_parse_from(["time-in-status"]).is_err());
    }

    #[test]
    fn rejects_blank_jql_and_empty_key_list() {
        let cmd = TimeInStatusCommand {
            keys: vec![],
            jql: Some("   ".into()),
            limit: 50,
            start_status: vec![],
            done_status: vec![],
            output: OutputFormat::Table,
        };
        assert!(cmd
            .build_selection()
            .unwrap_err()
            .to_string()
            .contains("empty"));

        let cmd = TimeInStatusCommand {
            keys: vec![" , ".into()],
            jql: None,
            limit: 50,
            start_status: vec![],
            done_status: vec![],
            output: OutputFormat::Table,
        };
        assert!(cmd
            .build_selection()
            .unwrap_err()
            .to_string()
            .contains("No issue keys"));
    }

    #[test]
    fn renders_single_and_multi_issue_outputs_across_formats() {
        let single_report = TimeInStatusReport {
            as_of: "2026-04-01T06:00:00Z".into(),
            issues: vec![sample_issue("PROJ-1", Some(18_000), Some(14_400))],
            summary: None,
            total: 1,
            has_more: false,
            errors: vec![],
        };

        let mut buf = Vec::new();
        output_report(&single_report, &OutputFormat::Table, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("PROJ-1: Summary of PROJ-1"));
        assert!(text.contains("Lead time:  5h"));
        assert!(text.contains("Cycle time: 4h"));
        assert!(text.contains("In Progress"));

        let mut csv_buf = Vec::new();
        output_report(&single_report, &OutputFormat::Csv, &mut csv_buf).unwrap();
        let csv = String::from_utf8(csv_buf).unwrap();
        assert!(csv.starts_with(
            "KEY,CURRENT_STATUS,LEAD_TIME_SECONDS,CYCLE_TIME_SECONDS,STATUS,CATEGORY,DURATION,SECONDS,VISITS,CURRENT"
        ));
        assert!(csv.contains("PROJ-1,Done,18000,14400,To Do,new,1h,3600,1,no"));

        let mut jsonl_buf = Vec::new();
        output_report(&single_report, &OutputFormat::Jsonl, &mut jsonl_buf).unwrap();
        let jsonl = String::from_utf8(jsonl_buf).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(parsed["key"], "PROJ-1");

        let multi_report = TimeInStatusReport {
            as_of: "2026-04-01T06:00:00Z".into(),
            issues: vec![
                sample_issue("PROJ-1", Some(18_000), Some(14_400)),
                sample_issue("PROJ-2", None, None),
            ],
            summary: Some(TimeInStatusSummary {
                issue_count: 2,
                completed_count: 1,
                lead_time: Some(DurationStats {
                    count: 1,
                    min: "5h".into(),
                    min_seconds: 18_000,
                    median: "5h".into(),
                    median_seconds: 18_000,
                    p85: "5h".into(),
                    p85_seconds: 18_000,
                    mean: "5h".into(),
                    mean_seconds: 18_000,
                    max: "5h".into(),
                    max_seconds: 18_000,
                }),
                cycle_time: Some(DurationStats {
                    count: 1,
                    min: "4h".into(),
                    min_seconds: 14_400,
                    median: "4h".into(),
                    median_seconds: 14_400,
                    p85: "4h".into(),
                    p85_seconds: 14_400,
                    mean: "4h".into(),
                    mean_seconds: 14_400,
                    max: "4h".into(),
                    max_seconds: 14_400,
                }),
                by_status: vec![StatusAggregate {
                    status: "In Progress".into(),
                    category: Some("indeterminate".into()),
                    issue_count: 2,
                    total: "8h".into(),
                    total_seconds: 28_800,
                    mean: "4h".into(),
                    mean_seconds: 14_400,
                    median: "4h".into(),
                    median_seconds: 14_400,
                }],
            }),
            total: 10,
            has_more: true,
            errors: vec![],
        };
        let mut multi_buf = Vec::new();
        output_report(&multi_report, &OutputFormat::Table, &mut multi_buf).unwrap();
        let multi_text = String::from_utf8(multi_buf).unwrap();
        assert!(multi_text.contains("Showing 2 of ~10 matching issues"));
        assert!(multi_text.contains("Summary (2 issues, 1 completed):"));
        assert!(multi_text.contains("Time by status:"));
    }

    #[test]
    fn partial_and_total_failures_output_first_then_return_error() {
        let partial = TimeInStatusReport {
            as_of: "2026-04-01T06:00:00Z".into(),
            issues: vec![sample_issue("PROJ-1", Some(18_000), Some(14_400))],
            summary: None,
            total: 1,
            has_more: false,
            errors: vec![IssueMetricsError {
                key: "PROJ-404".into(),
                error: "not found".into(),
            }],
        };
        let mut buf = Vec::new();
        let err = output_report(&partial, &OutputFormat::Json, &mut buf).unwrap_err();
        assert!(err.to_string().contains("1 of 2 issues"));
        assert!(err.to_string().contains("PROJ-404"));
        let written: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(written["issues"].as_array().unwrap().len(), 1);
        assert_eq!(written["errors"].as_array().unwrap().len(), 1);

        let all_failed = TimeInStatusReport {
            as_of: "2026-04-01T06:00:00Z".into(),
            issues: vec![],
            summary: None,
            total: 0,
            has_more: false,
            errors: vec![IssueMetricsError {
                key: "PROJ-404".into(),
                error: "not found".into(),
            }],
        };
        let mut empty_buf = Vec::new();
        let err = output_report(&all_failed, &OutputFormat::Table, &mut empty_buf).unwrap_err();
        assert!(err.to_string().contains("PROJ-404: not found"));
        assert!(empty_buf.is_empty());

        let empty_ok = TimeInStatusReport {
            as_of: "2026-04-01T06:00:00Z".into(),
            issues: vec![],
            summary: None,
            total: 0,
            has_more: false,
            errors: vec![],
        };
        let mut ok_buf = Vec::new();
        output_report(&empty_ok, &OutputFormat::Table, &mut ok_buf).unwrap();
        assert!(String::from_utf8(ok_buf)
            .unwrap()
            .contains("No matching issues found."));
    }

    #[tokio::test]
    async fn execute_with_propagates_client_error_and_runs_end_to_end() {
        let cmd = TimeInStatusCommand {
            keys: vec!["PROJ-1".into()],
            jql: None,
            limit: 50,
            start_status: vec![],
            done_status: vec![],
            output: OutputFormat::Json,
        };
        let err = cmd
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no credentials"));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Check",
                        "created": "2026-04-01T00:00:00.000+0000",
                        "status": {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}}
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@e.com", "tok").unwrap();
        let mut out = Vec::new();
        run_time_in_status(
            &client,
            &TimeInStatusSelection::Keys(vec!["PROJ-1".into()]),
            &TimeInStatusOptions::default(),
            &OutputFormat::Yaml,
            &mut out,
        )
        .await
        .unwrap();
        let yaml = String::from_utf8(out).unwrap();
        assert!(yaml.contains("key: PROJ-1"));

        // Exercise execute_with happy path, empty summary, no category, and multi-issue with no completions.
        let ok_cmd = TimeInStatusCommand {
            keys: vec!["PROJ-1".into()],
            jql: None,
            limit: 50,
            start_status: vec![],
            done_status: vec![],
            output: OutputFormat::Plain,
        };
        ok_cmd
            .execute_with(Ok((client, server.uri())))
            .await
            .unwrap();

        let mut bare_issue = sample_issue("PROJ-9", None, None);
        bare_issue.summary.clear();
        bare_issue.current_status_category = None;
        bare_issue.started_at = None;
        let bare_text = render_single_issue(&bare_issue);
        assert!(bare_text.starts_with("PROJ-9\n"));
        assert!(bare_text.contains("Status:     In Progress\n"));

        let open_multi = TimeInStatusReport {
            as_of: "2026-04-01T06:00:00Z".into(),
            issues: vec![bare_issue.clone(), sample_issue("PROJ-10", None, None)],
            summary: Some(TimeInStatusSummary {
                issue_count: 2,
                completed_count: 0,
                lead_time: None,
                cycle_time: None,
                by_status: vec![],
            }),
            total: 2,
            has_more: false,
            errors: vec![],
        };
        let multi_text = render_multi_issue(&open_multi);
        assert!(multi_text.contains("Summary (2 issues, 0 completed):"));
        assert!(!multi_text.contains("METRIC"));
    }
}
