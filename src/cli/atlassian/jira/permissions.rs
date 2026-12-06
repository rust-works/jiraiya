//! CLI command for checking the authenticated user's JIRA permissions.

use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_permissions::{JiraPermissionTarget, JiraPermissionsCheck};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Checks the authenticated user's JIRA permissions.
#[derive(Parser)]
pub struct PermissionsCommand {
    /// Project key or numeric ID to scope the check to (e.g., PROJ).
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key, conflicts_with = "issue")]
    pub project: Option<String>,

    /// Issue key or numeric ID to scope the check to (e.g., PROJ-123).
    /// Also takes the issue's URL.
    #[arg(long, value_parser = pasted_url::issue_key, conflicts_with = "project")]
    pub issue: Option<String>,

    /// Permission key(s) to check (e.g., EDIT_ISSUES, DELETE_ISSUES).
    /// Repeatable and comma-separated. Omit to check the standard set for the chosen scope.
    #[arg(
        short = 'p',
        long = "permission",
        value_name = "KEY",
        value_delimiter = ','
    )]
    pub permissions: Vec<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl PermissionsCommand {
    /// Fetches and displays the authenticated user's JIRA permissions.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result so tests can exercise dispatch
    /// and client-creation errors without touching process-global env.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let target =
            JiraPermissionTarget::from_options(self.project.as_deref(), self.issue.as_deref())?;
        let (client, _instance_url) = client?;
        run_permissions(
            &client,
            &target,
            &self.permissions,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Checks Jira permissions and writes the formatted output.
async fn run_permissions(
    client: &AtlassianClient,
    target: &JiraPermissionTarget,
    permissions: &[String],
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let check = client.get_my_permissions(target, permissions).await?;
    write_listing(&check, output, writer, || permissions_listing(&check))
}

/// Formats a [`JiraPermissionsCheck`] as a listing.
fn permissions_listing(check: &JiraPermissionsCheck) -> Listing {
    let columns = [
        Column::new("KEY"),
        Column::new("ALLOWED"),
        Column::new("TYPE"),
        Column::new("NAME"),
    ];
    let rows = check.permissions.iter().map(|perm| {
        vec![
            Cell::new(&perm.key),
            Cell::mark(perm.have_permission),
            Cell::new(&perm.permission_type),
            Cell::new(&perm.name),
        ]
    });
    let table = Table::new(columns).rows(rows);

    let scope_label = match (&check.project, &check.issue) {
        (Some(project), _) => format!("project {}", terminal::line(project)),
        (_, Some(issue)) => format!("issue {}", terminal::line(issue)),
        (None, None) => "global scope".to_string(),
    };

    if check.permissions.is_empty() {
        return Listing::new(table)
            .empty_text(format!("No permissions returned for {scope_label}."));
    }

    let mut text = format!("Permissions for {scope_label}:\n\n");
    text.push_str(&table.text());
    Listing::new(table).text(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_permissions::JiraPermission;

    #[test]
    fn parses_cli_flags_and_pasted_urls() {
        let cmd = PermissionsCommand::try_parse_from([
            "permissions",
            "--project",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards",
            "-p",
            "EDIT_ISSUES,DELETE_ISSUES",
            "--permission",
            "BROWSE_PROJECTS",
            "-o",
            "yaml",
        ])
        .unwrap();
        assert_eq!(cmd.project.as_deref(), Some("PROJ"));
        assert!(cmd.issue.is_none());
        assert_eq!(
            cmd.permissions,
            vec!["EDIT_ISSUES", "DELETE_ISSUES", "BROWSE_PROJECTS"]
        );
        assert!(matches!(cmd.output, OutputFormat::Yaml));

        let by_issue = PermissionsCommand::try_parse_from([
            "permissions",
            "--issue",
            "https://example.atlassian.net/browse/PROJ-42",
        ])
        .unwrap();
        assert_eq!(by_issue.issue.as_deref(), Some("PROJ-42"));

        assert!(PermissionsCommand::try_parse_from([
            "permissions",
            "--project",
            "PROJ",
            "--issue",
            "PROJ-1",
        ])
        .is_err());
    }

    #[test]
    fn permissions_listing_renders_table_csv_and_empty_states() {
        let check = JiraPermissionsCheck {
            project: Some("PROJ".to_string()),
            issue: None,
            all_allowed: false,
            permissions: vec![
                JiraPermission {
                    key: "EDIT_ISSUES".to_string(),
                    name: "Edit Issues".to_string(),
                    permission_type: "PROJECT".to_string(),
                    description: Some("Edit issues".to_string()),
                    have_permission: true,
                    deprecated_key: false,
                },
                JiraPermission {
                    key: "DELETE_ISSUES".to_string(),
                    name: "Delete Issues".to_string(),
                    permission_type: "PROJECT".to_string(),
                    description: None,
                    have_permission: false,
                    deprecated_key: false,
                },
            ],
        };
        let listing = permissions_listing(&check);
        let table = listing.table_view();
        assert!(table.contains("Permissions for project PROJ:"), "{table}");
        assert!(table.contains("EDIT_ISSUES"), "{table}");
        assert!(table.contains("yes"), "{table}");
        assert!(table.contains("DELETE_ISSUES"), "{table}");

        let mut csv = Vec::new();
        write_listing(&check, &OutputFormat::Csv, &mut csv, || {
            permissions_listing(&check)
        })
        .unwrap();
        let csv = String::from_utf8(csv).unwrap();
        assert!(csv.contains("EDIT_ISSUES,yes,PROJECT,Edit Issues"), "{csv}");
        assert!(
            csv.contains("DELETE_ISSUES,no,PROJECT,Delete Issues"),
            "{csv}"
        );

        let mut jsonl = Vec::new();
        write_listing(&check, &OutputFormat::Jsonl, &mut jsonl, || {
            permissions_listing(&check)
        })
        .unwrap();
        let jsonl = String::from_utf8(jsonl).unwrap();
        assert_eq!(jsonl.lines().count(), 1);
        assert!(jsonl.contains("\"all_allowed\":false"), "{jsonl}");

        let empty = JiraPermissionsCheck {
            project: None,
            issue: Some("PROJ-1".to_string()),
            all_allowed: false,
            permissions: vec![],
        };
        assert_eq!(
            permissions_listing(&empty).table_view(),
            "No permissions returned for issue PROJ-1.\n"
        );

        let global_empty = JiraPermissionsCheck {
            project: None,
            issue: None,
            all_allowed: false,
            permissions: vec![],
        };
        assert_eq!(
            permissions_listing(&global_empty).table_view(),
            "No permissions returned for global scope.\n"
        );
    }

    #[tokio::test]
    async fn run_permissions_writes_json_and_table() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", "EDIT_ISSUES"))
            .and(query_param("issueKey", "PROJ-7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "permissions": {
                    "EDIT_ISSUES": {
                        "key": "EDIT_ISSUES",
                        "name": "Edit Issues",
                        "type": "PROJECT",
                        "havePermission": true
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap();
        let mut out = Vec::new();
        run_permissions(
            &client,
            &JiraPermissionTarget::Issue("PROJ-7".to_string()),
            &["EDIT_ISSUES".to_string()],
            &OutputFormat::Json,
            &mut out,
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["issue"], "PROJ-7");
        assert_eq!(parsed["all_allowed"], true);
        assert_eq!(parsed["permissions"][0]["key"], "EDIT_ISSUES");
    }

    #[tokio::test]
    async fn execute_with_propagates_client_and_validation_errors() {
        let cmd = PermissionsCommand {
            project: Some("PROJ".to_string()),
            issue: None,
            permissions: vec![],
            output: OutputFormat::Table,
        };
        let err = cmd
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no credentials"));

        let bad = PermissionsCommand {
            project: Some("PROJ".to_string()),
            issue: Some("PROJ-1".to_string()),
            permissions: vec![],
            output: OutputFormat::Table,
        };
        let err = bad
            .execute_with(Err(anyhow::anyhow!("should not run")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not both"));
    }
}
