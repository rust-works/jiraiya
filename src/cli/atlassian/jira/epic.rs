//! CLI commands for JIRA Cloud epic progress and hierarchy views.

use std::io::Write;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_epic::{
    CrossProjectDependency, EpicChildIssue, EpicHierarchyItem, EpicHierarchyReport, EpicProgress,
    EpicProgressOptions, EpicTarget,
};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, Cell, Column, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Shows JIRA Cloud epic progress, hierarchy and cross-project dependencies.
#[derive(Parser)]
pub struct EpicCommand {
    /// The epic subcommand to execute.
    #[command(subcommand)]
    pub command: EpicSubcommands,
}

/// Epic subcommands.
#[derive(Subcommand)]
pub enum EpicSubcommands {
    /// Shows epic children, status-category and points progress, and cross-project dependencies (mirrors the `jira_epic_progress` MCP tool).
    ///
    /// Select epics by one of three ways: pass one or more epic keys (or issue URLs),
    /// `--project` to inspect every epic in a project, or `--board-id` to inspect the
    /// epics on an agile board (optionally filtered with `--done true|false`).
    ///
    /// Progress counts each epic's direct children by Jira status category (`To Do`,
    /// `In Progress`, `Done`) and sums story points when a story-points field exists
    /// (auto-detected from Jira's fields, or overridden with `--points-field`). Pass
    /// `--include-subtasks` to also fetch sub-tasks beneath each child issue. Issue links
    /// pointing into another project are reported as cross-project dependencies.
    ///
    /// Jira Cloud only.
    Progress(ProgressCommand),
}

impl EpicCommand {
    /// Executes the epic command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            EpicSubcommands::Progress(cmd) => cmd.execute().await,
        }
    }
}

/// Shows epic progress, hierarchy and cross-project dependencies.
#[derive(Parser)]
pub struct ProgressCommand {
    /// Epic (or parent) issue keys to inspect. Each may be an issue URL.
    #[arg(
        value_name = "KEY",
        value_parser = pasted_url::nonempty_issue_key,
        conflicts_with_all = ["project", "board_id", "done", "limit"]
    )]
    pub keys: Vec<String>,

    /// Inspect all epics in this project (key or ID). Also takes the project's URL.
    #[arg(
        long,
        value_parser = pasted_url::project_key,
        conflicts_with_all = ["board_id", "done"]
    )]
    pub project: Option<String>,

    /// Inspect the epics on this agile board. Also takes the board's URL.
    #[arg(long, value_parser = pasted_url::board_id)]
    pub board_id: Option<u64>,

    /// With `--board-id`, keep only epics that are done (`true`) or not done (`false`).
    #[arg(long, value_name = "BOOL", requires = "board_id")]
    pub done: Option<bool>,

    /// Also fetch sub-tasks of each epic's direct children.
    #[arg(long)]
    pub include_subtasks: bool,

    /// Story-points field ID (e.g. `customfield_10016`) or display name (e.g. `"Story Points"`).
    /// Omit to auto-detect Jira's story-points custom fields.
    #[arg(long, value_name = "FIELD")]
    pub points_field: Option<String>,

    /// Maximum number of epics for `--project` or `--board-id`, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ProgressCommand {
    /// Builds the [`EpicTarget`] from the CLI flags, validating that a selector was given.
    fn target(&self) -> Result<EpicTarget> {
        if !self.keys.is_empty() {
            Ok(EpicTarget::Keys(self.keys.clone()))
        } else if let Some(project) = &self.project {
            Ok(EpicTarget::Project {
                key: project.clone(),
                limit: self.limit,
            })
        } else if let Some(board_id) = self.board_id {
            Ok(EpicTarget::Board {
                board_id,
                done: self.done,
                limit: self.limit,
            })
        } else {
            bail!("Provide one or more epic keys, `--project <KEY>`, or `--board-id <ID>`")
        }
    }

    /// Executes the epic progress command.
    pub async fn execute(self) -> Result<()> {
        let target = self.target()?;
        let options = EpicProgressOptions {
            include_subtasks: self.include_subtasks,
            points_field: self.points_field,
        };
        let (client, _instance_url) = create_client()?;
        run_epic_progress(
            &client,
            &target,
            &options,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

impl JsonlSerialize for EpicHierarchyReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.epics.iter(), out)
    }
}

/// Fetches and renders the epic progress and hierarchy report.
async fn run_epic_progress(
    client: &AtlassianClient,
    target: &EpicTarget,
    options: &EpicProgressOptions,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let report = client.get_epic_hierarchy(target, options).await?;
    write_listing(&report, output, out, || epic_listing(&report))?;
    if !report.missing_keys.is_empty() {
        bail!(
            "Jira returned no issue for {}: not found or no permission to see it",
            report.missing_keys.join(", ")
        );
    }
    Ok(())
}

/// Formats a floating-point number without a trailing `.0` when integral.
fn format_number(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{}", value.round() as i64)
    } else {
        format!("{value}")
    }
}

/// Formats `done/total (pct%)` for issue counts.
fn format_issue_progress(progress: &EpicProgress) -> String {
    format!(
        "{}/{} done ({}%)",
        progress.done,
        progress.total,
        format_number(progress.percent_done)
    )
}

/// Formats `done/total pts (pct%)` when story points are tracked.
fn format_points_progress(progress: &EpicProgress) -> Option<String> {
    let pts = progress.points.as_ref()?;
    Some(format!(
        "{}/{} pts ({}%)",
        format_number(pts.done),
        format_number(pts.total),
        format_number(pts.percent_done)
    ))
}

/// Builds the [`Listing`] for `table`, `csv` and `plain`.
///
/// `csv` and `plain` emit a fixed-column per-epic table. `table` renders a
/// summary table followed by each epic's hierarchy tree and cross-project
/// dependencies.
fn epic_listing(report: &EpicHierarchyReport) -> Listing {
    let columns = [
        Column::new("KEY"),
        Column::new("PROJECT"),
        Column::new("STATUS"),
        Column::new("DONE").right(),
        Column::new("IN_PROGRESS").right(),
        Column::new("TODO").right(),
        Column::new("OTHER").right(),
        Column::new("TOTAL").right(),
        Column::new("PCT_DONE").right(),
        Column::new("POINTS_DONE").right(),
        Column::new("POINTS_TOTAL").right(),
        Column::new("DEPS").right(),
        Column::new("SUMMARY"),
    ];
    let rows = report.epics.iter().map(|epic| {
        let (pts_done, pts_total) = match &epic.progress.points {
            Some(pts) => (
                Cell::new(format_number(pts.done)),
                Cell::new(format_number(pts.total)),
            ),
            None => (
                Cell::optional(None::<String>),
                Cell::optional(None::<String>),
            ),
        };
        vec![
            Cell::new(&epic.key),
            Cell::new(&epic.project),
            Cell::optional(epic.status.as_deref()),
            Cell::new(epic.progress.done.to_string()),
            Cell::new(epic.progress.in_progress.to_string()),
            Cell::new(epic.progress.todo.to_string()),
            Cell::new(epic.progress.other.to_string()),
            Cell::new(epic.progress.total.to_string()),
            Cell::new(format_number(epic.progress.percent_done)),
            pts_done,
            pts_total,
            Cell::new(epic.cross_project_dependencies.len().to_string()),
            Cell::new(&epic.summary),
        ]
    });
    let table = Table::new(columns).rows(rows);
    let text = render_table_text(report);
    Listing::new(table).text(text)
}

/// Renders the human-readable `-o table` view: summary table + per-epic trees + dependencies.
fn render_table_text(report: &EpicHierarchyReport) -> String {
    let mut out = String::new();
    let missing_line = |keys: &[String]| {
        keys.iter()
            .map(|k| terminal::line(k))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if report.epics.is_empty() {
        out.push_str("No epics found.\n");
        if !report.missing_keys.is_empty() {
            out.push_str(&format!(
                "Missing keys: {}\n",
                missing_line(&report.missing_keys)
            ));
        }
        return out;
    }

    let show_points = report.summary.points.is_some();
    let mut summary_cols = vec![
        Column::new("KEY"),
        Column::new("STATUS"),
        Column::new("DONE").right(),
        Column::new("IN PROG").right(),
        Column::new("TODO").right(),
        Column::new("TOTAL").right(),
        Column::new("PCT").right(),
    ];
    if show_points {
        summary_cols.push(Column::new("POINTS").right());
    }
    summary_cols.push(Column::new("DEPS").right());
    summary_cols.push(Column::new("SUMMARY"));

    let summary_rows = report.epics.iter().map(|epic| {
        let mut row = vec![
            Cell::new(&epic.key),
            Cell::optional(epic.status.as_deref()),
            Cell::new(epic.progress.done.to_string()),
            Cell::new(epic.progress.in_progress.to_string()),
            Cell::new(epic.progress.todo.to_string()),
            Cell::new(epic.progress.total.to_string()),
            Cell::new(format!("{}%", format_number(epic.progress.percent_done))),
        ];
        if show_points {
            let cell = epic.progress.points.as_ref().map_or_else(
                || Cell::optional(None::<String>),
                |pts| {
                    Cell::new(format!(
                        "{}/{}",
                        format_number(pts.done),
                        format_number(pts.total)
                    ))
                },
            );
            row.push(cell);
        }
        row.push(Cell::new(epic.cross_project_dependencies.len().to_string()));
        row.push(Cell::new(&epic.summary));
        row
    });
    out.push_str(&Table::new(summary_cols).rows(summary_rows).text());

    for epic in &report.epics {
        out.push('\n');
        render_epic_block(epic, &mut out);
    }

    if !report.missing_keys.is_empty() {
        out.push_str(&format!(
            "\nMissing keys: {}\n",
            missing_line(&report.missing_keys)
        ));
    }
    if let Some(note) = report.truncation_note() {
        out.push_str(&format!("\n{note}\n"));
    }
    out
}

/// Appends one epic's hierarchy block (header, optional parent, children, sub-tasks, deps).
fn render_epic_block(epic: &EpicHierarchyItem, out: &mut String) {
    let status = epic
        .status
        .as_deref()
        .map(|s| format!(" [{}]", terminal::line(s)))
        .unwrap_or_default();
    let pts = format_points_progress(&epic.progress)
        .map(|s| format!("  {s}"))
        .unwrap_or_default();
    out.push_str(&format!(
        "{}  {}{status}  {}{pts}\n",
        terminal::line(&epic.key),
        terminal::line(&epic.summary),
        format_issue_progress(&epic.progress),
    ));
    if let Some(parent) = &epic.parent {
        let ptype = parent
            .issue_type
            .as_deref()
            .map(|t| format!(" ({})", terminal::line(t)))
            .unwrap_or_default();
        let psummary = parent
            .summary
            .as_deref()
            .map(|s| format!(" — {}", terminal::line(s)))
            .unwrap_or_default();
        out.push_str(&format!(
            "  Parent: {}{ptype}{psummary}\n",
            terminal::line(&parent.key)
        ));
    }
    if epic.children.is_empty() {
        out.push_str("  (no children)\n");
    } else {
        let child_count = epic.children.len();
        for (idx, child) in epic.children.iter().enumerate() {
            let is_last = idx + 1 == child_count;
            let branch = if is_last { "└─" } else { "├─" };
            render_child_line(out, "  ", branch, child);
            let sub_prefix = if is_last { "     " } else { "  │  " };
            let sub_count = child.subtasks.len();
            for (sidx, sub) in child.subtasks.iter().enumerate() {
                let sbranch = if sidx + 1 == sub_count {
                    "└─"
                } else {
                    "├─"
                };
                render_child_line(out, sub_prefix, sbranch, sub);
            }
        }
    }
    if let Some(sub_prog) = &epic.subtask_progress {
        let sub_pts = format_points_progress(sub_prog)
            .map(|s| format!("  {s}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  Sub-tasks: {}{sub_pts}\n",
            format_issue_progress(sub_prog)
        ));
    }
    if !epic.cross_project_dependencies.is_empty() {
        out.push_str("  Cross-project dependencies:\n");
        for dep in &epic.cross_project_dependencies {
            render_dependency_line(out, dep);
        }
    }
}

/// Appends one formatted child/subtask tree line.
fn render_child_line(out: &mut String, indent: &str, branch: &str, child: &EpicChildIssue) {
    let status = child
        .status
        .as_deref()
        .map_or_else(|| "-".to_string(), terminal::line);
    let issue_type = child
        .issue_type
        .as_deref()
        .map(|t| format!("  {}", terminal::line(t)))
        .unwrap_or_default();
    let assignee = child
        .assignee
        .as_deref()
        .map(|a| format!("  {}", terminal::line(a)))
        .unwrap_or_default();
    let pts = child
        .points
        .map(|p| format!("  {} pts", format_number(p)))
        .unwrap_or_default();
    let xproj = if child.cross_project {
        format!("  [project {}]", terminal::line(&child.project))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "{indent}{branch} {}  [{status}]{issue_type}{assignee}{pts}  {}{xproj}\n",
        terminal::line(&child.key),
        terminal::line(&child.summary),
    ));
}

/// Appends one cross-project dependency line.
fn render_dependency_line(out: &mut String, dep: &CrossProjectDependency) {
    let target_status = dep
        .target_status
        .as_deref()
        .map(|s| format!(" [{}]", terminal::line(s)))
        .unwrap_or_default();
    let target_summary = dep
        .target_summary
        .as_deref()
        .map(|s| format!(" {}", terminal::line(s)))
        .unwrap_or_default();
    out.push_str(&format!(
        "    {} {} {}{target_status}{target_summary}\n",
        terminal::line(&dep.source_key),
        terminal::line(&dep.relationship),
        terminal::line(&dep.target_key),
    ));
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_epic::{EpicParentRef, PointsProgress};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cloud_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn sample_report() -> EpicHierarchyReport {
        EpicHierarchyReport {
            source: "project ALPHA".into(),
            points_fields: vec!["customfield_10016".into()],
            total_epics: 2,
            has_more: true,
            summary: EpicProgress {
                total: 2,
                todo: 1,
                in_progress: 0,
                done: 1,
                other: 0,
                percent_done: 50.0,
                points: Some(PointsProgress {
                    total: 8.5,
                    todo: 3.5,
                    in_progress: 0.0,
                    done: 5.0,
                    other: 0.0,
                    percent_done: 58.8,
                    estimated_issues: 2,
                    unestimated_issues: 0,
                }),
            },
            cross_project_dependency_count: 1,
            epics: vec![EpicHierarchyItem {
                key: "ALPHA-1".into(),
                summary: "Auth overhaul".into(),
                project: "ALPHA".into(),
                issue_type: Some("Epic".into()),
                status: Some("In Progress".into()),
                status_category: Some("indeterminate".into()),
                assignee: Some("Alice".into()),
                assignee_account_id: Some("acc-1".into()),
                parent: Some(EpicParentRef {
                    key: "INIT-1".into(),
                    summary: Some("Security".into()),
                    issue_type: Some("Initiative".into()),
                }),
                points: Some(13.0),
                progress: EpicProgress {
                    total: 2,
                    todo: 1,
                    in_progress: 0,
                    done: 1,
                    other: 0,
                    percent_done: 50.0,
                    points: Some(PointsProgress {
                        total: 8.5,
                        todo: 3.5,
                        in_progress: 0.0,
                        done: 5.0,
                        other: 0.0,
                        percent_done: 58.8,
                        estimated_issues: 2,
                        unestimated_issues: 0,
                    }),
                },
                subtask_progress: Some(EpicProgress {
                    total: 1,
                    todo: 0,
                    in_progress: 0,
                    done: 1,
                    other: 0,
                    percent_done: 100.0,
                    points: Some(PointsProgress {
                        total: 2.0,
                        todo: 0.0,
                        in_progress: 0.0,
                        done: 2.0,
                        other: 0.0,
                        percent_done: 100.0,
                        estimated_issues: 1,
                        unestimated_issues: 0,
                    }),
                }),
                children: vec![
                    EpicChildIssue {
                        key: "ALPHA-2".into(),
                        summary: "Design tokens".into(),
                        project: "ALPHA".into(),
                        issue_type: Some("Story".into()),
                        status: Some("Done".into()),
                        status_category: Some("done".into()),
                        assignee: Some("Bob".into()),
                        assignee_account_id: Some("acc-2".into()),
                        points: Some(5.0),
                        cross_project: false,
                        subtasks: vec![EpicChildIssue {
                            key: "ALPHA-3".into(),
                            summary: "Write spec".into(),
                            project: "ALPHA".into(),
                            issue_type: Some("Sub-task".into()),
                            status: Some("Done".into()),
                            status_category: Some("done".into()),
                            assignee: None,
                            assignee_account_id: None,
                            points: Some(2.0),
                            cross_project: false,
                            subtasks: vec![],
                        }],
                    },
                    EpicChildIssue {
                        key: "BETA-4".into(),
                        summary: "Update SDK".into(),
                        project: "BETA".into(),
                        issue_type: Some("Task".into()),
                        status: Some("To Do".into()),
                        status_category: Some("new".into()),
                        assignee: None,
                        assignee_account_id: None,
                        points: Some(3.5),
                        cross_project: true,
                        subtasks: vec![],
                    },
                ],
                cross_project_dependencies: vec![CrossProjectDependency {
                    link_id: "L-1".into(),
                    source_key: "ALPHA-2".into(),
                    source_project: "ALPHA".into(),
                    link_type: "Blocks".into(),
                    direction: "outward".into(),
                    relationship: "blocks".into(),
                    target_key: "INFRA-9".into(),
                    target_project: "INFRA".into(),
                    target_summary: Some("Provision gateway".into()),
                    target_status: Some("To Do".into()),
                    target_status_category: Some("new".into()),
                }],
            }],
            missing_keys: vec!["GONE-1".into()],
        }
    }

    #[test]
    fn clap_parsing_accepts_each_target_and_rejects_conflicts() {
        let cmd = ProgressCommand::try_parse_from(["progress", "PROJ-1", "PROJ-2"]).unwrap();
        assert_eq!(
            cmd.target().unwrap(),
            EpicTarget::Keys(vec!["PROJ-1".into(), "PROJ-2".into()])
        );

        let cmd = ProgressCommand::try_parse_from([
            "progress",
            "--project",
            "PROJ",
            "--include-subtasks",
            "--points-field",
            "Story Points",
            "--limit",
            "10",
        ])
        .unwrap();
        assert_eq!(
            cmd.target().unwrap(),
            EpicTarget::Project {
                key: "PROJ".into(),
                limit: 10
            }
        );
        assert!(cmd.include_subtasks);
        assert_eq!(cmd.points_field.as_deref(), Some("Story Points"));

        let cmd =
            ProgressCommand::try_parse_from(["progress", "--board-id", "5", "--done", "false"])
                .unwrap();
        assert_eq!(
            cmd.target().unwrap(),
            EpicTarget::Board {
                board_id: 5,
                done: Some(false),
                limit: 50
            }
        );

        // No selector fails in target()
        let empty = ProgressCommand::try_parse_from(["progress"]).unwrap();
        assert!(empty.target().is_err());

        // Conflicts rejected by clap
        assert!(ProgressCommand::try_parse_from(["progress", "PROJ-1", "--project", "P"]).is_err());
        assert!(ProgressCommand::try_parse_from(["progress", "PROJ-1", "--limit", "5"]).is_err());
        assert!(
            ProgressCommand::try_parse_from(["progress", "--project", "P", "--board-id", "1"])
                .is_err()
        );
        assert!(ProgressCommand::try_parse_from(["progress", "--done", "true"]).is_err());
    }

    #[test]
    fn listing_renders_table_csv_and_jsonl() {
        let report = sample_report();
        let listing = epic_listing(&report);
        let table = listing.table_view();
        assert!(table.contains("ALPHA-1"), "{table}");
        assert!(table.contains("Auth overhaul"), "{table}");
        assert!(
            table.contains("Parent: INIT-1 (Initiative) — Security"),
            "{table}"
        );
        assert!(table.contains("├─ ALPHA-2"), "{table}");
        assert!(table.contains("└─ ALPHA-3"), "{table}");
        assert!(table.contains("[project BETA]"), "{table}");
        assert!(
            table.contains("Sub-tasks: 1/1 done (100%)  2/2 pts (100%)"),
            "{table}"
        );
        assert!(
            table.contains("ALPHA-2 blocks INFRA-9 [To Do] Provision gateway"),
            "{table}"
        );
        assert!(table.contains("Missing keys: GONE-1"), "{table}");
        assert!(table.contains("Showing 1 of 2 epics"), "{table}");

        let mut csv = Vec::new();
        write_listing(&report, &OutputFormat::Csv, &mut csv, || {
            epic_listing(&report)
        })
        .unwrap();
        let csv_str = String::from_utf8(csv).unwrap();
        assert!(
            csv_str.starts_with(
                "KEY,PROJECT,STATUS,DONE,IN_PROGRESS,TODO,OTHER,TOTAL,PCT_DONE,POINTS_DONE,POINTS_TOTAL,DEPS,SUMMARY"
            ),
            "{csv_str}"
        );
        assert!(
            csv_str.contains("ALPHA-1,ALPHA,In Progress,1,0,1,0,2,50,5,8.5,1,Auth overhaul"),
            "{csv_str}"
        );

        let mut jsonl = Vec::new();
        report.write_jsonl(&mut jsonl).unwrap();
        let jsonl_str = String::from_utf8(jsonl).unwrap();
        assert_eq!(jsonl_str.lines().count(), 1);
        assert!(jsonl_str.contains("\"key\":\"ALPHA-1\""));
    }

    #[test]
    fn empty_report_renders_clean_message_with_optional_missing_keys() {
        let mut report = sample_report();
        report.epics.clear();
        report.summary.points = None;
        let table = epic_listing(&report).table_view();
        assert_eq!(table, "No epics found.\nMissing keys: GONE-1\n");

        report.missing_keys.clear();
        let table = epic_listing(&report).table_view();
        assert_eq!(table, "No epics found.\n");
    }

    #[test]
    fn epic_without_children_or_points_renders_cleanly() {
        let mut report = sample_report();
        report.summary.points = None;
        report.epics[0].progress.points = None;
        report.epics[0].subtask_progress = None;
        report.epics[0].children.clear();
        report.epics[0].parent = None;
        report.epics[0].cross_project_dependencies.clear();
        report.missing_keys.clear();
        report.has_more = false;
        report.total_epics = 1;

        let table = epic_listing(&report).table_view();
        assert!(table.contains("(no children)"), "{table}");
        assert!(!table.contains("POINTS"), "{table}");
    }

    #[tokio::test]
    async fn run_epic_progress_writes_output_and_errors_on_missing_keys() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "10",
                        "key": "P-1",
                        "fields": {
                            "summary": "My epic",
                            "project": {"key": "P"},
                            "status": {"name": "To Do", "statusCategory": {"key": "new"}}
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/MISS-1"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({})))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "issues": [] })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut out = Vec::new();
        let err = run_epic_progress(
            &client,
            &EpicTarget::Keys(vec!["P-1".into(), "MISS-1".into()]),
            &EpicProgressOptions::default(),
            &OutputFormat::Json,
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("MISS-1"), "{err:#}");
        let json_out = String::from_utf8(out).unwrap();
        assert!(json_out.contains("\"P-1\""), "{json_out}");
        assert!(json_out.contains("\"MISS-1\""), "{json_out}");

        // Success path (no missing keys) and table rendering with last-child subtasks.
        let mut ok_out = Vec::new();
        run_epic_progress(
            &client,
            &EpicTarget::Keys(vec!["P-1".into()]),
            &EpicProgressOptions::default(),
            &OutputFormat::Table,
            &mut ok_out,
        )
        .await
        .unwrap();
        assert!(String::from_utf8(ok_out).unwrap().contains("P-1"));

        let mut report = sample_report();
        // Exercise last-child subtask indent and multiple subtasks under one child,
        // plus an epic with None points when summary has points.
        let sub = report.epics[0].children[0].subtasks[0].clone();
        report.epics[0].children[0].subtasks.push(sub.clone());
        report.epics[0].children[1].subtasks.push(sub);
        let mut second = report.epics[0].clone();
        second.key = "ALPHA-9".into();
        second.progress.points = None;
        report.epics.push(second);
        let rendered = epic_listing(&report).table_view();
        assert!(rendered.contains("├─ ALPHA-3"), "{rendered}");
        assert!(rendered.contains("     └─ ALPHA-3"), "{rendered}");
    }
}
