//! `jira sprint report`: what a sprint committed to, completed and carried
//! over.

use std::io::Write;

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_sprint_report::{
    Bucket, OtherSprint, SprintOutcome, SprintReport, SprintReportIssue, SprintReportOptions,
    DEFAULT_SCAN_LIMIT,
};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::sprint::SprintChoice;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Reports a sprint's outcome.
#[derive(Parser)]
pub struct ReportCommand {
    /// Which sprint to report on; one that has not started is refused.
    #[command(flatten)]
    pub sprint: SprintChoice,

    /// Also searches these projects for issues removed from the sprint,
    /// besides the board's: one removed and then moved elsewhere. Repeatable,
    /// or comma-separated. Also takes a project's URL.
    #[arg(long = "project", value_delimiter = ',', value_parser = pasted_url::project_key)]
    pub projects: Vec<String>,

    /// Estimation field ID (e.g. `customfield_10016`) or display name, in
    /// place of the one the board estimates with.
    #[arg(long, value_name = "FIELD")]
    pub points_field: Option<String>,

    /// Most recently updated issues of those projects to search for removed
    /// ones, 0 for all of them. Reaching it makes the report incomplete.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_SCAN_LIMIT)]
    pub scan_limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ReportCommand {
    /// Builds and prints the report.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let sprint_id = self.sprint.resolve(&client).await?;
        let options = SprintReportOptions {
            projects: self.projects,
            points_field: self.points_field,
            scan_limit: self.scan_limit,
        };
        run_sprint_report(
            &client,
            sprint_id,
            &options,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Builds the report of sprint `sprint_id` and writes it.
async fn run_sprint_report(
    client: &AtlassianClient,
    sprint_id: u64,
    options: &SprintReportOptions,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let report = client.sprint_report(sprint_id, options).await?;
    write_listing(&report, output, out, || report_listing(&report))
}

/// An estimate, or `-`.
fn estimate_cell(value: Option<f64>) -> Cell {
    Cell::optional(value.map(|v| v.to_string()))
}

/// Whether an issue was committed, already done at the start, or added.
fn scope(issue: &SprintReportIssue) -> &'static str {
    if issue.committed {
        "committed"
    } else if issue.done_before_start {
        "done_before_start"
    } else {
        "added"
    }
}

/// The sprints' IDs, separated by spaces.
fn sprint_ids(sprints: &[OtherSprint]) -> String {
    sprints
        .iter()
        .map(|s| s.id.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The later sprints an issue is in now, or `backlog` for one that left the
/// sprint, or was left undone in a closed one, and is in none.
fn moved_to(report: &SprintReport, issue: &SprintReportIssue) -> String {
    if !issue.later_sprints.is_empty() {
        return sprint_ids(&issue.later_sprints);
    }
    let left = issue.outcome == SprintOutcome::Removed
        || (issue.outcome == SprintOutcome::NotCompleted && report.sprint.state == "closed");
    if left {
        "backlog".to_string()
    } else {
        String::new()
    }
}

/// The issues as rows.
fn issues_table(report: &SprintReport) -> Table {
    let mut table = Table::new([
        Column::new("KEY"),
        Column::new("OUTCOME"),
        Column::new("SCOPE"),
        Column::new("STATUS"),
        Column::new("AT ENTRY").right().when_filled(),
        Column::new("ESTIMATE").right().when_filled(),
        Column::new("FROM").when_filled(),
        Column::new("MOVED TO").when_filled(),
        Column::new("SUMMARY"),
    ]);
    for issue in &report.issues {
        table.push(vec![
            Cell::new(&issue.key),
            Cell::new(issue.outcome.as_str()),
            Cell::new(scope(issue)),
            Cell::new(&issue.status),
            estimate_cell(issue.estimate_at_entry),
            estimate_cell(issue.estimate),
            Cell::new(sprint_ids(&issue.earlier_sprints)),
            Cell::new(moved_to(report, issue)),
            Cell::new(&issue.summary),
        ]);
    }
    table
}

/// The figures as rows.
fn summary_table(report: &SprintReport) -> Table {
    let summary = &report.summary;
    let estimated = report.estimate.is_some();
    let unit = report.estimate.as_ref().map_or("points", |e| e.unit);
    let mut columns = vec![Column::new(""), Column::new("ISSUES").right()];
    if estimated {
        columns.push(Column::new(unit.to_uppercase()).right());
        columns.push(Column::new("UNESTIMATED").right().when_filled());
    }
    let mut table = Table::new(columns);
    let mut row = |name: &str, bucket: &Bucket| {
        let mut cells = vec![Cell::new(name), Cell::new(bucket.issues.to_string())];
        if estimated {
            cells.push(estimate_cell(bucket.points));
            cells.push(if bucket.unestimated == 0 {
                Cell::default()
            } else {
                Cell::new(bucket.unestimated.to_string())
            });
        }
        table.push(cells);
    };
    let left = if report.sprint.state == "closed" {
        "Not completed (carried over)"
    } else {
        "Not completed"
    };
    row("Committed at start", &summary.committed);
    row("  completed", &summary.committed_completed);
    row(
        "Done before start (not committed)",
        &summary.done_before_start,
    );
    row("Added after start", &summary.added);
    row("Removed after start", &summary.removed);
    row("Completed", &summary.completed);
    row(
        "Completed outside the sprint",
        &summary.completed_outside_sprint,
    );
    row(left, &summary.not_completed);
    row("Carried in from earlier sprints", &summary.carried_in);
    row("In the sprint at end", &summary.final_scope);
    let category = &summary.by_status_category;
    row("  To Do", &category.to_do);
    row("  In Progress", &category.in_progress);
    row("  Done", &category.done);
    if category.unknown.issues > 0 {
        row("  Unknown category", &category.unknown);
    }
    table
}

/// The report as `table` shows it.
fn report_text(report: &SprintReport) -> String {
    let sprint = &report.sprint;
    let mut text = format!(
        "Sprint {} ({}) on board {}, {}\nFrom {} to {}\n",
        sprint.id,
        terminal::line(&sprint.name),
        report.board_id,
        terminal::line(&sprint.state),
        report.start,
        report.end,
    );
    for reason in &report.incomplete_reasons {
        text.push_str(&format!("INCOMPLETE: {}\n", terminal::line(reason)));
    }
    for warning in &report.warnings {
        text.push_str(&format!("Warning: {}\n", terminal::line(warning)));
    }
    text.push('\n');
    text.push_str(&summary_table(report).text());
    if let Some(change) = report.summary.estimate_change.filter(|c| *c != 0.0) {
        text.push_str(&format!("Changed estimates: {change:+}\n"));
    }
    text.push('\n');
    if report.issues.is_empty() {
        text.push_str("No issues were in the sprint.\n");
    } else {
        text.push_str(&issues_table(report).text());
    }
    if !report.subtasks_not_counted.is_empty() {
        text.push_str(&format!(
            "\nSub-tasks not counted: {}\n",
            report.subtasks_not_counted.join(", ")
        ));
    }
    text.push_str(&format!(
        "\nSearched for removed issues: {} (updated since {})\nWhat this report cannot know:\n",
        report.scanned.projects.join(", "),
        report.scanned.updated_since,
    ));
    for limitation in &report.limitations {
        text.push_str(&format!("  - {limitation}\n"));
    }
    text
}

/// The report as text, and a row per issue in `csv` and `plain`, with what
/// makes it incomplete on stderr.
fn report_listing(report: &SprintReport) -> Listing {
    let mut listing = Listing::new(issues_table(report)).text(report_text(report));
    for reason in &report.incomplete_reasons {
        listing = listing.note(format!("INCOMPLETE: {reason}"));
    }
    for warning in &report.warnings {
        listing = listing.note(format!("Warning: {warning}"));
    }
    listing
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::atlassian::format::Columnar;
    use crate::test_support::sprint_report::site;

    async fn output_of(options: &SprintReportOptions, output: OutputFormat) -> String {
        let server = site().await;
        let client = AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap();
        let mut out = Vec::new();
        run_sprint_report(&client, 42, options, &output, &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn the_table_shows_the_figures_the_issues_and_the_limits() {
        let text = output_of(&SprintReportOptions::default(), OutputFormat::Table).await;
        for part in [
            "Sprint 42 (Sprint 42) on board 3, closed",
            "Done before start (not committed)",
            "Not completed (carried over)",
            "Changed estimates: +5",
            "MOVED TO",
            "backlog",
            "Sub-tasks not counted: PROJ-6",
            "Searched for removed issues: PROJ (updated since 2026-01-03)",
            "What this report cannot know:",
        ] {
            assert!(text.contains(part), "{part:?} is not in\n{text}");
        }
        assert!(!text.contains("INCOMPLETE"), "{text}");
    }

    #[tokio::test]
    async fn an_incomplete_report_says_so_in_each_format() {
        let options = SprintReportOptions {
            scan_limit: 2,
            ..SprintReportOptions::default()
        };
        let text = output_of(&options, OutputFormat::Table).await;
        assert!(text.contains("INCOMPLETE: Only the 2"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&output_of(&options, OutputFormat::Json).await).unwrap();
        assert_eq!(json["complete"], false);
        // One line, so that no format drops whether it is complete.
        let jsonl = output_of(&options, OutputFormat::Jsonl).await;
        assert_eq!(jsonl.lines().count(), 1, "{jsonl}");
        let csv = output_of(&options, OutputFormat::Csv).await;
        assert!(csv.starts_with("KEY,OUTCOME,SCOPE,STATUS"), "{csv}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_command_reports_the_sprint_it_is_given() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = site().await;
        let _home = guard.set_credentials(&server.uri());

        let command = ReportCommand::try_parse_from(["report", "--sprint-id", "42"]).unwrap();
        command.execute().await.unwrap();

        let asked = server.received_requests().await.unwrap();
        assert!(asked
            .iter()
            .any(|r| r.url.path() == "/rest/agile/1.0/sprint/42"));
    }

    #[tokio::test]
    async fn an_active_sprint_shows_its_unestimated_issues_and_warnings() {
        let server = site().await;
        let client = AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap();
        let options = SprintReportOptions {
            points_field: Some("timeoriginalestimate".to_string()),
            ..SprintReportOptions::default()
        };
        let mut report = client.sprint_report(42, &options).await.unwrap();
        report.sprint.state = "active".to_string();
        report.issues[0].committed = false;
        report.issues[0].done_before_start = true;
        report.warnings.push("Mind this".to_string());

        let mut out = Vec::new();
        let mut err = Vec::new();
        report_listing(&report)
            .write(Columnar::Csv, &mut out, &mut err)
            .unwrap();
        assert_eq!(String::from_utf8(err).unwrap(), "Warning: Mind this\n");

        let text = report_text(&report);
        assert!(text.contains("UNESTIMATED"), "{text}");
        assert!(text.contains("SECONDS"), "{text}");
        assert!(text.contains("done_before_start"), "{text}");
        assert!(!text.contains("carried over"), "{text}");
    }

    #[tokio::test]
    async fn a_report_without_issues_or_estimates_has_a_line_for_it() {
        let server = site().await;
        let client = AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap();
        let mut report = client
            .sprint_report(42, &SprintReportOptions::default())
            .await
            .unwrap();
        report.issues.clear();
        report.estimate = None;
        report.warnings.push("Mind this".to_string());
        report.summary.by_status_category.unknown.issues = 1;
        let text = report_text(&report);
        assert!(text.contains("No issues were in the sprint."), "{text}");
        assert!(text.contains("Warning: Mind this"), "{text}");
        assert!(text.contains("Unknown category"), "{text}");
        assert!(!text.contains("UNESTIMATED"), "{text}");
    }
}
