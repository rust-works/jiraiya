//! CLI command for the JIRA Cloud issue picker (`GET /rest/api/3/issue/picker`).

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_picker::{IssuePickerOptions, IssuePickerResult};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Suggests JIRA Cloud issues from partial text or an issue key.
#[derive(Parser)]
pub struct PickCommand {
    /// Partial text or issue key to match. Omit to show recent history suggestions.
    pub query: Option<String>,

    /// Restrict the Current Search section with a JQL expression.
    #[arg(long, value_name = "JQL")]
    pub jql: Option<String>,

    /// Issue key to exclude from suggestions (also takes an issue URL).
    #[arg(long, value_name = "KEY", value_parser = pasted_url::issue_key)]
    pub exclude_issue: Option<String>,

    /// Scope suggestions to one project (key, numeric project ID, or project URL).
    #[arg(long, value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Exclude sub-tasks from suggestions.
    #[arg(long)]
    pub no_subtasks: bool,

    /// Exclude the parent issue when `--exclude-issue` is a sub-task.
    #[arg(long)]
    pub no_subtask_parent: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl PickCommand {
    /// Fetches and displays issue picker suggestions.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let options = self.to_options();
        run_pick_issues(&client, &options, &self.output).await
    }

    /// Converts CLI flags into [`IssuePickerOptions`].
    fn to_options(&self) -> IssuePickerOptions {
        IssuePickerOptions {
            query: self.query.clone(),
            current_jql: self.jql.clone(),
            current_issue_key: self.exclude_issue.clone(),
            project: self.project.clone(),
            show_sub_tasks: self.no_subtasks.then_some(false),
            show_sub_task_parent: self.no_subtask_parent.then_some(false),
        }
    }
}

/// Fetches and displays issue picker suggestions.
async fn run_pick_issues(
    client: &AtlassianClient,
    options: &IssuePickerOptions,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.pick_issues(options).await?;
    print_listing(&result, output, || picker_listing(&result))
}

/// The picker suggestions as a listing.
fn picker_listing(result: &IssuePickerResult) -> Listing {
    let columns = [
        Column::new("SECTION"),
        Column::new("KEY"),
        Column::new("SUMMARY"),
    ];
    let rows = result.sections.iter().flat_map(|section| {
        section.issues.iter().map(move |issue| {
            vec![
                Cell::new(&section.label),
                Cell::new(&issue.key),
                Cell::new(&issue.summary),
            ]
        })
    });
    Listing::new(Table::new(columns).full_rule().rows(rows)).empty_text("No matching issues found.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_picker::{IssuePickerIssue, IssuePickerSection};

    #[test]
    fn picker_listing_formats_table_plain_csv_and_empty() {
        let result = IssuePickerResult {
            sections: vec![
                IssuePickerSection {
                    id: "hs".to_string(),
                    label: "History Search".to_string(),
                    sub: Some("Showing 1 of 1".to_string()),
                    msg: None,
                    issues: vec![IssuePickerIssue {
                        id: Some("10001".to_string()),
                        key: "PROJ-1".to_string(),
                        summary: "Fix login bug".to_string(),
                    }],
                },
                IssuePickerSection {
                    id: "cs".to_string(),
                    label: "Current Search".to_string(),
                    sub: None,
                    msg: None,
                    issues: vec![IssuePickerIssue {
                        id: Some("10002".to_string()),
                        key: "PROJ-2".to_string(),
                        summary: "Add labels".to_string(),
                    }],
                },
            ],
        };
        let listing = picker_listing(&result);
        assert_eq!(
            listing.table_view(),
            "SECTION         KEY     SUMMARY\n\
             --------------  ------  -------------\n\
             History Search  PROJ-1  Fix login bug\n\
             Current Search  PROJ-2  Add labels\n"
        );
        assert_eq!(
            listing.plain_view(),
            "History Search\tPROJ-1\tFix login bug\nCurrent Search\tPROJ-2\tAdd labels\n"
        );
        assert_eq!(
            listing.csv_view(),
            "SECTION,KEY,SUMMARY\r\nHistory Search,PROJ-1,Fix login bug\r\nCurrent Search,PROJ-2,Add labels\r\n"
        );

        let empty = IssuePickerResult { sections: vec![] };
        assert_eq!(
            picker_listing(&empty).table_view(),
            "No matching issues found.\n"
        );
    }

    #[test]
    fn to_options_maps_flags() {
        let cmd = PickCommand {
            query: Some("login".to_string()),
            jql: Some("project = PROJ".to_string()),
            exclude_issue: Some("PROJ-9".to_string()),
            project: Some("PROJ".to_string()),
            no_subtasks: true,
            no_subtask_parent: true,
            output: OutputFormat::Table,
        };
        assert_eq!(
            cmd.to_options(),
            IssuePickerOptions {
                query: Some("login".to_string()),
                current_jql: Some("project = PROJ".to_string()),
                current_issue_key: Some("PROJ-9".to_string()),
                project: Some("PROJ".to_string()),
                show_sub_tasks: Some(false),
                show_sub_task_parent: Some(false),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pick_execute_drives_create_client_and_outputs() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/picker"))
            .and(wiremock::matchers::query_param("query", "login"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "sections": [{
                        "id": "hs",
                        "label": "History Search",
                        "issues": [{
                            "id": "10001",
                            "key": "PROJ-1",
                            "summaryText": "Fix login bug"
                        }]
                    }]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        crate::cli::atlassian::jira::JiraCommand {
            command: crate::cli::atlassian::jira::JiraSubcommands::Pick(PickCommand {
                query: Some("login".to_string()),
                jql: None,
                exclude_issue: None,
                project: None,
                no_subtasks: false,
                no_subtask_parent: false,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        }
        .execute()
        .await
        .unwrap();

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        run_pick_issues(
            &client,
            &IssuePickerOptions {
                query: Some("login".to_string()),
                ..Default::default()
            },
            &OutputFormat::Jsonl,
        )
        .await
        .unwrap();
    }
}
