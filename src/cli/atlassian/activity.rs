//! CLI command for generating a cross-product standup / user activity report.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::activity::{
    fetch_activity, ActivityOptions, ActivityReport, JiraIssueActivity, DEFAULT_CLI_LIMIT,
    DEFAULT_SINCE,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::JiraChangelogItem;
use crate::atlassian::search::SearchSource;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::InstanceArg;
use crate::utils::{terminal, time};

/// Generates a standup / user activity report across Jira and Confluence.
#[derive(Parser)]
pub struct ActivityCommand {
    /// Start of the activity window: a relative duration (`30m`, `2h`, `1d`,
    /// `2w`), a date (`YYYY-MM-DD`, midnight UTC), or an RFC 3339 timestamp
    /// (default: `1d`).
    #[arg(long, value_name = "DUR_OR_TS")]
    pub since: Option<String>,

    /// End of the activity window: same forms as `--since`; a date-only
    /// `YYYY-MM-DD` is inclusive through end-of-day UTC. Default: now.
    #[arg(long, value_name = "DUR_OR_TS")]
    pub until: Option<String>,

    /// Products to include, comma-separated (`jira`, `confluence`). Default:
    /// both.
    #[arg(
        long = "source",
        value_enum,
        value_delimiter = ',',
        value_name = "SOURCE"
    )]
    pub sources: Vec<SearchSource>,

    /// Target Atlassian Cloud account ID (default: authenticated user).
    #[arg(long, value_name = "ACCOUNT_ID")]
    pub account_id: Option<String>,

    /// Filter Jira activity by project key. Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Filter Confluence activity by space key. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Maximum number of items returned per section, 0 for unlimited (default:
    /// 25).
    #[arg(long, default_value_t = DEFAULT_CLI_LIMIT)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,

    /// `--instance`, per-invocation site override.
    #[command(flatten)]
    pub instance: InstanceArg,
}

impl ActivityCommand {
    /// Executes the activity report command and prints the results.
    pub async fn execute(self) -> Result<()> {
        self.instance.apply();
        self.execute_with(create_client).await
    }

    /// Runs with an injected client factory (DI seam), validating flags before
    /// loading credentials.
    async fn execute_with(
        self,
        client: impl FnOnce() -> Result<(AtlassianClient, String)>,
    ) -> Result<()> {
        let options = ActivityOptions {
            since: self.since.as_deref().or(Some(DEFAULT_SINCE)),
            until: self.until.as_deref(),
            sources: &self.sources,
            account_id: self.account_id.as_deref(),
            project: self.project.as_deref(),
            space: self.space.as_deref(),
            limit: self.limit,
        };
        options.validate()?;
        let (client, _instance_url) = client()?;
        run_activity(&client, &options, &self.output).await
    }
}

/// Runs the activity query against `client` and prints the report in `output`
/// format.
async fn run_activity(
    client: &AtlassianClient,
    options: &ActivityOptions<'_>,
    output: &OutputFormat,
) -> Result<()> {
    let report = fetch_activity(client, options).await?;
    print_listing(&report, output, || activity_listing(&report))
}

/// Longest worklog comment snippet shown in `-o table`, in characters.
const TABLE_COMMENT_CHARS: usize = 160;

/// Truncates a multi-line comment onto a single line for `-o table`.
fn table_snippet(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > TABLE_COMMENT_CHARS {
        let cut: String = line.chars().take(TABLE_COMMENT_CHARS).collect();
        format!("{}…", cut.trim_end())
    } else {
        line
    }
}

/// Formats one Jira changelog item concisely (e.g. `status: To Do -> Done`).
fn format_change_item(item: &JiraChangelogItem) -> String {
    let from = item.from_string.as_deref().map_or("", str::trim);
    let to = item.to_string.as_deref().map_or("", str::trim);
    match (from.is_empty(), to.is_empty()) {
        (false, false) => format!("{}: {from} -> {to}", item.field),
        (true, false) => format!("{}: {to}", item.field),
        (false, true) => format!("{}: cleared {from}", item.field),
        (true, true) => format!("{}: changed", item.field),
    }
}

/// Compact one-line summary of what the user did on a Jira issue, for `csv`
/// and `plain` columns.
fn issue_detail_summary(issue: &JiraIssueActivity) -> String {
    let mut parts = Vec::new();
    if issue.created_by_user {
        parts.push("created".to_string());
    }
    for change in &issue.changes {
        for item in &change.items {
            parts.push(format_change_item(item));
        }
    }
    parts.join("; ")
}

/// Builds the activity report as a [`Listing`]:
///
/// - `-o table`: multi-section standup view (Jira issues with indented change
///   summaries, Worklogs with total time, Confluence edits);
/// - `-o csv` / `-o plain`: one unified table with fixed columns
///   (`SOURCE`, `KIND`, `ID`, `CONTAINER`, `TIMESTAMP`, `TITLE`, `DETAIL`,
///   `URL`).
fn activity_listing(report: &ActivityReport) -> Listing {
    let mut flat = Table::new([
        Column::new("SOURCE"),
        Column::new("KIND"),
        Column::new("ID"),
        Column::new("CONTAINER"),
        Column::new("TIMESTAMP"),
        Column::new("TITLE"),
        Column::new("DETAIL"),
        Column::new("URL"),
    ]);

    for issue in &report.jira_issues {
        flat.push(vec![
            Cell::new("jira"),
            Cell::new("issue"),
            Cell::new(&issue.key),
            Cell::optional(issue.project.as_deref()),
            Cell::optional(issue.activity_at.as_deref()),
            Cell::new(&issue.summary),
            Cell::new(issue_detail_summary(issue)),
            Cell::new(issue.url.clone().unwrap_or_default()),
        ]);
    }

    for wl in &report.worklogs {
        let detail = match wl
            .comment
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(comment) => format!("{} ({comment})", wl.time_spent),
            None => wl.time_spent.clone(),
        };
        flat.push(vec![
            Cell::new("jira"),
            Cell::new("worklog"),
            Cell::new(&wl.issue_key),
            Cell::optional(wl.project.as_deref()),
            Cell::new(&wl.started),
            Cell::new(&wl.issue_summary),
            Cell::new(detail),
            Cell::new(wl.issue_url.clone().unwrap_or_default()),
        ]);
    }

    for item in &report.confluence_content {
        flat.push(vec![
            Cell::new("confluence"),
            Cell::new(&item.content_type),
            Cell::new(&item.id),
            Cell::optional(item.space_key.as_deref()),
            Cell::optional(item.last_modified.as_deref()),
            Cell::new(&item.title),
            Cell::new(""),
            Cell::new(item.url.clone().unwrap_or_default()),
        ]);
    }

    let note = report.any_has_more().then(|| {
        "Some sections were truncated; raise --limit, or pass 0 for all, to see more.".to_string()
    });

    let table_text = render_standup_table(report, note.as_deref());
    Listing::new(flat).text(table_text).maybe_note(note)
}

/// Renders the human-readable multi-section standup view for `-o table`.
fn render_standup_table(report: &ActivityReport, truncation_note: Option<&str>) -> String {
    let since = time::rfc3339_secs(report.since);
    let until = time::rfc3339_secs(report.until);
    let who = report.user.as_ref().and_then(|u| {
        u.display_name
            .as_deref()
            .or(u.account_id.as_deref())
            .map(terminal::line)
    });

    let mut out = String::new();
    match who {
        Some(name) => out.push_str(&format!("Activity for {name} ({since} .. {until})\n")),
        None => out.push_str(&format!("Activity ({since} .. {until})\n")),
    }

    if report.is_empty() {
        out.push_str("\nNo activity found.\n");
        return out;
    }

    if !report.jira_issues.is_empty() {
        out.push_str(&format!("\nJira issues ({}):\n", report.jira_issues.len()));
        let mut t = Table::new([
            Column::new("KEY"),
            Column::new("STATUS"),
            Column::new("UPDATED").min_width(10),
            Column::new("SUMMARY"),
        ]);
        for issue in &report.jira_issues {
            let updated_cell = match issue.activity_at.as_deref() {
                Some(ts) if !ts.is_empty() => Cell::new(ts).shown_as(ts.get(..10).unwrap_or(ts)),
                _ => Cell::optional(None::<&str>),
            };
            let mut detail = String::new();
            if issue.created_by_user {
                detail.push_str("    created\n");
            }
            for change in &issue.changes {
                for item in &change.items {
                    detail.push_str(&format!(
                        "    {}\n",
                        terminal::line(&table_snippet(&format_change_item(item)))
                    ));
                }
            }
            if let Some(url) = issue.url.as_deref() {
                detail.push_str(&format!("    {}\n", terminal::line(url)));
            }
            t.push_with_detail(
                vec![
                    Cell::new(&issue.key),
                    Cell::optional(issue.status.as_deref()),
                    updated_cell,
                    Cell::new(&issue.summary),
                ],
                detail,
            );
        }
        out.push_str(&t.text());
    }

    if !report.worklogs.is_empty() {
        out.push_str(&format!(
            "\nWorklogs ({}, total {}):\n",
            report.worklogs.len(),
            report.total_time_spent
        ));
        let mut t = Table::new([
            Column::new("ISSUE"),
            Column::new("STARTED").min_width(10),
            Column::new("SPENT").right(),
            Column::new("SUMMARY"),
        ]);
        for wl in &report.worklogs {
            let started_cell = Cell::new(&wl.started)
                .shown_as(wl.started.get(..10).unwrap_or(wl.started.as_str()));
            let mut detail = String::new();
            if let Some(comment) = wl
                .comment
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                detail.push_str(&format!(
                    "    {}\n",
                    terminal::line(&table_snippet(comment))
                ));
            }
            t.push_with_detail(
                vec![
                    Cell::new(&wl.issue_key),
                    started_cell,
                    Cell::new(&wl.time_spent),
                    Cell::new(&wl.issue_summary),
                ],
                detail,
            );
        }
        out.push_str(&t.text());
    }

    if !report.confluence_content.is_empty() {
        out.push_str(&format!(
            "\nConfluence ({}):\n",
            report.confluence_content.len()
        ));
        let mut t = Table::new([
            Column::new("TYPE"),
            Column::new("ID"),
            Column::new("SPACE"),
            Column::new("MODIFIED").min_width(10),
            Column::new("TITLE"),
        ]);
        for item in &report.confluence_content {
            let modified_cell = match item.last_modified.as_deref() {
                Some(ts) if !ts.is_empty() => Cell::new(ts).shown_as(ts.get(..10).unwrap_or(ts)),
                _ => Cell::optional(None::<&str>),
            };
            let mut detail = String::new();
            if let Some(url) = item.url.as_deref() {
                detail.push_str(&format!("    {}\n", terminal::line(url)));
            }
            t.push_with_detail(
                vec![
                    Cell::new(&item.content_type),
                    Cell::new(&item.id),
                    Cell::optional(item.space_key.as_deref()),
                    modified_cell,
                    Cell::new(&item.title),
                ],
                detail,
            );
        }
        out.push_str(&t.text());
    }

    if let Some(note) = truncation_note {
        out.push_str(&format!("\n{note}\n"));
    }

    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::activity::{
        ActivitySources, ActivityUser, ConfluenceActivity, ConfluenceActivitySourceSummary,
        JiraActivityChange, JiraActivitySourceSummary, WorklogActivity,
    };
    use crate::atlassian::blog_date;
    use crate::cli::atlassian::format::Columnar;
    use jiff::Timestamp;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ALICE_ID: &str = "0123456789abcdef01234567";

    fn sample_ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn parses_cli_flags_and_pasted_urls() {
        let cmd = ActivityCommand::try_parse_from([
            "activity",
            "--since",
            "7d",
            "--until",
            "2026-11-30",
            "--source",
            "jira,confluence",
            "--account-id",
            ALICE_ID,
            "--project",
            "https://example.atlassian.net/projects/PROJ/summary",
            "--space",
            "https://example.atlassian.net/wiki/spaces/ENG/overview",
            "--limit",
            "10",
            "-o",
            "json",
            "--instance",
            "https://example.atlassian.net",
        ])
        .unwrap();
        assert_eq!(cmd.since.as_deref(), Some("7d"));
        assert_eq!(cmd.until.as_deref(), Some("2026-11-30"));
        assert_eq!(cmd.sources, [SearchSource::Jira, SearchSource::Confluence]);
        assert_eq!(cmd.account_id.as_deref(), Some(ALICE_ID));
        assert_eq!(cmd.project.as_deref(), Some("PROJ"));
        assert_eq!(cmd.space.as_deref(), Some("ENG"));
        assert_eq!(cmd.limit, 10);
        assert!(matches!(cmd.output, OutputFormat::Json));
        assert_eq!(
            cmd.instance.instance.as_deref(),
            Some("https://example.atlassian.net")
        );
    }

    #[test]
    fn format_change_item_and_table_snippet_handle_all_cases() {
        assert_eq!(
            format_change_item(&JiraChangelogItem {
                field: "status".to_string(),
                from_string: Some("To Do".to_string()),
                to_string: Some("Done".to_string()),
            }),
            "status: To Do -> Done"
        );
        assert_eq!(
            format_change_item(&JiraChangelogItem {
                field: "labels".to_string(),
                from_string: None,
                to_string: Some("backend".to_string()),
            }),
            "labels: backend"
        );
        assert_eq!(
            format_change_item(&JiraChangelogItem {
                field: "assignee".to_string(),
                from_string: Some("Alice".to_string()),
                to_string: Some(String::new()),
            }),
            "assignee: cleared Alice"
        );
        assert_eq!(
            format_change_item(&JiraChangelogItem {
                field: "description".to_string(),
                from_string: None,
                to_string: None,
            }),
            "description: changed"
        );

        assert_eq!(table_snippet("a\n  b\tc"), "a b c");
        let long = "word ".repeat(60);
        let cut = table_snippet(&long);
        assert!(cut.ends_with('…'), "{cut}");
        assert!(cut.chars().count() <= TABLE_COMMENT_CHARS + 1);
    }

    #[test]
    fn listing_renders_empty_and_populated_reports_across_formats() {
        let empty = ActivityReport {
            since: sample_ts("2026-11-29T12:00:00Z"),
            until: sample_ts("2026-11-30T12:00:00Z"),
            user: None,
            jira_issues: vec![],
            worklogs: vec![],
            total_time_spent_seconds: 0,
            total_time_spent: "0m".to_string(),
            confluence_content: vec![],
            sources: ActivitySources::default(),
        };
        let empty_listing = activity_listing(&empty);
        let empty_table = empty_listing.table_view();
        assert!(
            empty_table.contains("Activity (2026-11-29T12:00:00Z .. 2026-11-30T12:00:00Z)"),
            "{empty_table}"
        );
        assert!(empty_table.contains("No activity found."), "{empty_table}");
        assert_eq!(
            empty_listing.csv_view(),
            "SOURCE,KIND,ID,CONTAINER,TIMESTAMP,TITLE,DETAIL,URL\r\n"
        );
        assert_eq!(empty_listing.plain_view(), "");

        let full = ActivityReport {
            since: sample_ts("2026-11-29T12:00:00Z"),
            until: sample_ts("2026-11-30T12:00:00Z"),
            user: Some(ActivityUser {
                account_id: Some(ALICE_ID.to_string()),
                display_name: Some("Alice".to_string()),
            }),
            jira_issues: vec![JiraIssueActivity {
                key: "PROJ-1".to_string(),
                summary: "Fix auth".to_string(),
                issue_type: Some("Bug".to_string()),
                status: Some("In Progress".to_string()),
                project: Some("PROJ".to_string()),
                url: Some("https://example.atlassian.net/browse/PROJ-1".to_string()),
                created_by_user: true,
                activity_at: Some("2026-11-30T10:00:00.000Z".to_string()),
                changes: vec![JiraActivityChange {
                    id: "c1".to_string(),
                    created: "2026-11-30T10:00:00.000Z".to_string(),
                    items: vec![JiraChangelogItem {
                        field: "status".to_string(),
                        from_string: Some("To Do".to_string()),
                        to_string: Some("In Progress".to_string()),
                    }],
                }],
            }],
            worklogs: vec![
                WorklogActivity {
                    issue_key: "PROJ-1".to_string(),
                    issue_summary: "Fix auth".to_string(),
                    project: Some("PROJ".to_string()),
                    issue_url: Some("https://example.atlassian.net/browse/PROJ-1".to_string()),
                    id: "w1".to_string(),
                    started: "2026-11-30T09:30:00.000+0000".to_string(),
                    time_spent: "1h 30m".to_string(),
                    time_spent_seconds: 5400,
                    comment: Some("Investigated token refresh".to_string()),
                    comment_unrendered: None,
                },
                WorklogActivity {
                    issue_key: "PROJ-2".to_string(),
                    issue_summary: "Review PR".to_string(),
                    project: Some("PROJ".to_string()),
                    issue_url: None,
                    id: "w2".to_string(),
                    started: "2026-11-30T08:00:00.000+0000".to_string(),
                    time_spent: "30m".to_string(),
                    time_spent_seconds: 1800,
                    comment: None,
                    comment_unrendered: None,
                },
            ],
            total_time_spent_seconds: 7200,
            total_time_spent: "2h".to_string(),
            confluence_content: vec![ConfluenceActivity {
                id: "501".to_string(),
                content_type: "page".to_string(),
                title: "Auth Design".to_string(),
                space_key: Some("ENG".to_string()),
                url: Some("https://example.atlassian.net/wiki/spaces/ENG/pages/501".to_string()),
                last_modified: Some("2026-11-30T11:00:00.000Z".to_string()),
                parent_id: None,
                parent_title: None,
            }],
            sources: ActivitySources {
                jira: Some(JiraActivitySourceSummary {
                    issues_returned: 1,
                    issues_has_more: true,
                    worklogs_returned: 2,
                    worklogs_has_more: false,
                    error: None,
                }),
                confluence: Some(ConfluenceActivitySourceSummary {
                    returned: 1,
                    has_more: false,
                    error: None,
                }),
            },
        };

        let listing = activity_listing(&full);
        let table = listing.table_view();
        assert!(table.contains("Activity for Alice"), "{table}");
        assert!(table.contains("Jira issues (1):"), "{table}");
        assert!(table.contains("    created\n"), "{table}");
        assert!(
            table.contains("    status: To Do -> In Progress\n"),
            "{table}"
        );
        assert!(table.contains("Worklogs (2, total 2h):"), "{table}");
        assert!(
            table.contains("    Investigated token refresh\n"),
            "{table}"
        );
        assert!(table.contains("Confluence (1):"), "{table}");
        assert!(table.contains("Some sections were truncated"), "{table}");

        let csv = listing.csv_view();
        assert!(csv.contains("jira,issue,PROJ-1,PROJ,"), "{csv}");
        assert!(csv.contains("jira,worklog,PROJ-1,PROJ,"), "{csv}");
        assert!(csv.contains("confluence,page,501,ENG,"), "{csv}");

        let (plain, note) = listing.rendered(Columnar::Plain);
        assert_eq!(plain.lines().count(), 4);
        assert!(note.contains("Some sections were truncated"), "{note}");
    }

    #[tokio::test]
    async fn execute_with_validates_before_creating_client() {
        let cmd = ActivityCommand::try_parse_from(["activity", "--since", "bogus"]).unwrap();
        let err = cmd
            .execute_with(|| panic!("client factory must not be called for invalid --since"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid --since"), "{err}");
    }

    #[tokio::test]
    async fn execute_with_runs_against_mock_server_in_table_json_and_jsonl() {
        let _now = blog_date::fix_now(sample_ts("2026-11-30T12:00:00Z"));
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "content": {"id": "9", "type": "page", "title": "Standup Notes", "space": {"key": "ENG"}},
                    "lastModified": "2026-11-30T10:00:00.000Z"
                }]
            })))
            .mount(&server)
            .await;

        for format in ["table", "json", "jsonl"] {
            let uri = server.uri();
            let cmd = ActivityCommand::try_parse_from([
                "activity",
                "--source",
                "confluence",
                "-o",
                format,
            ])
            .unwrap();
            cmd.execute_with(move || {
                Ok((
                    AtlassianClient::new(&uri, "user@test.com", "token").unwrap(),
                    uri,
                ))
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn execute_loads_credentials_and_runs_activity() {
        let _now = blog_date::fix_now(sample_ts("2026-11-30T12:00:00Z"));
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        ActivityCommand::try_parse_from(["activity", "--source", "confluence"])
            .unwrap()
            .execute()
            .await
            .unwrap();
    }
}
