//! CLI command for checking the authenticated user's permitted Confluence
//! operations on a content item or space.

use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{
    ConfluenceApi, ConfluencePermissionTarget, ConfluencePermissionsCheck,
};
use crate::atlassian::confluence_types::{ConfluenceContentType, ConfluenceSpaceOperation};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Checks the authenticated user's permitted operations on Confluence content or a space.
#[derive(Parser)]
pub struct PermissionsCommand {
    /// ID of a page, blog post, folder, whiteboard, database, or Smart Link.
    /// Also takes the page's or blog post's URL.
    #[arg(
        value_parser = pasted_url::content_id,
        conflicts_with = "space",
        required_unless_present = "space"
    )]
    pub id: Option<String>,

    /// Space key or numeric ID to check instead of a content item (e.g., ENG).
    /// Also takes a URL in the space.
    #[arg(
        long,
        value_parser = pasted_url::space_key,
        conflicts_with = "id",
        required_unless_present = "id"
    )]
    pub space: Option<String>,

    /// Operation(s) to test (`<operation>` or `<operation>:<target_type>`, e.g. `update` or `create:page`).
    /// Repeatable and comma-separated.
    #[arg(long = "operation", value_name = "OP", value_delimiter = ',')]
    pub operations: Vec<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl PermissionsCommand {
    /// Fetches and displays the authenticated user's permitted operations.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result so tests can exercise dispatch
    /// and client-creation errors without touching process-global env.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let target =
            ConfluencePermissionTarget::from_options(self.id.as_deref(), self.space.as_deref())?;
        let (client, _instance_url) = client?;
        let api = ConfluenceApi::new(client);
        run_permissions(
            &api,
            &target,
            &self.operations,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Checks Confluence permissions and writes the formatted output.
async fn run_permissions(
    api: &ConfluenceApi,
    target: &ConfluencePermissionTarget,
    operations: &[String],
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let check = api.get_permissions(target, operations).await?;
    write_listing(&check, output, writer, || permissions_listing(&check))
}

/// Human-readable label describing the checked Confluence target.
fn target_label(check: &ConfluencePermissionsCheck) -> String {
    if check.target_type == "space" {
        return match &check.space_key {
            Some(key) => format!(
                "space {} ({})",
                terminal::line(key),
                terminal::line(&check.id)
            ),
            None => format!("space {}", terminal::line(&check.id)),
        };
    }
    let noun = if check.target_type == ConfluenceContentType::BlogPost.as_str() {
        ConfluenceContentType::BlogPost.noun()
    } else if check.target_type == "embed" {
        "Smart Link"
    } else {
        check.target_type.as_str()
    };
    format!("{noun} {}", terminal::line(&check.id))
}

/// Groups operations by target type, preserving Confluence's order.
fn group_operations(operations: &[ConfluenceSpaceOperation]) -> Vec<(&str, Vec<&str>)> {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for op in operations {
        if let Some((_, ops)) = groups.iter_mut().find(|(t, _)| *t == op.target_type) {
            ops.push(op.operation.as_str());
        } else {
            groups.push((op.target_type.as_str(), vec![op.operation.as_str()]));
        }
    }
    groups
}

/// Formats a [`ConfluencePermissionsCheck`] as a listing.
fn permissions_listing(check: &ConfluencePermissionsCheck) -> Listing {
    let label = target_label(check);

    if !check.checks.is_empty() {
        let columns = [
            Column::new("OPERATION"),
            Column::new("TARGET TYPE"),
            Column::new("ALLOWED"),
        ];
        let rows = check.checks.iter().map(|entry| {
            vec![
                Cell::new(&entry.operation),
                Cell::optional(entry.target_type.as_deref()),
                Cell::mark(entry.allowed),
            ]
        });
        let table = Table::new(columns).rows(rows);
        let mut text = format!("Permissions on {label}:\n\n");
        text.push_str(&table.text());
        let summary = if check.all_allowed == Some(true) {
            "All requested operations are permitted."
        } else {
            "Some requested operations are not permitted."
        };
        text.push('\n');
        text.push_str(summary);
        text.push('\n');
        return Listing::new(table).text(text);
    }

    let columns = [Column::new("TARGET TYPE"), Column::new("OPERATION")];
    let rows = check
        .operations
        .iter()
        .map(|entry| vec![Cell::new(&entry.target_type), Cell::new(&entry.operation)]);
    let table = Table::new(columns).rows(rows);

    if check.operations.is_empty() {
        return Listing::new(table)
            .empty_text(format!("No permitted operations reported for {label}."));
    }

    let mut text = format!("Permitted operations on {label}:\n");
    let groups = group_operations(&check.operations);
    let width = groups
        .iter()
        .map(|(target, _)| terminal::line(target).len())
        .max()
        .unwrap_or(0);
    for (target, ops) in groups {
        let clean_target = terminal::line(target);
        let clean_ops: Vec<String> = ops.into_iter().map(terminal::line).collect();
        text.push_str(&format!(
            "  {clean_target:<width$}  {}\n",
            clean_ops.join(", ")
        ));
    }
    Listing::new(table).text(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::confluence_api::ConfluenceOperationCheck;

    #[test]
    fn parses_cli_flags_and_pasted_urls() {
        let by_id = PermissionsCommand::try_parse_from([
            "permissions",
            "https://example.atlassian.net/wiki/spaces/ENG/pages/12345/Title",
            "--operation",
            "update,delete",
            "-o",
            "yaml",
        ])
        .unwrap();
        assert_eq!(by_id.id.as_deref(), Some("12345"));
        assert!(by_id.space.is_none());
        assert_eq!(by_id.operations, vec!["update", "delete"]);
        assert!(matches!(by_id.output, OutputFormat::Yaml));

        let by_space = PermissionsCommand::try_parse_from([
            "permissions",
            "--space",
            "https://example.atlassian.net/wiki/spaces/ENG/overview",
            "--operation",
            "create:page",
        ])
        .unwrap();
        assert!(by_space.id.is_none());
        assert_eq!(by_space.space.as_deref(), Some("ENG"));
        assert_eq!(by_space.operations, vec!["create:page"]);

        // Neither or both fails clap parsing.
        assert!(PermissionsCommand::try_parse_from(["permissions"]).is_err());
        assert!(
            PermissionsCommand::try_parse_from(["permissions", "12345", "--space", "ENG"]).is_err()
        );
    }

    #[test]
    fn permissions_listing_formats_full_list_checks_empty_and_target_labels() {
        let full = ConfluencePermissionsCheck {
            target_type: "space".to_string(),
            id: "101".to_string(),
            space_key: Some("ENG".to_string()),
            all_allowed: None,
            checks: vec![],
            operations: vec![
                ConfluenceSpaceOperation {
                    operation: "read".to_string(),
                    target_type: "space".to_string(),
                },
                ConfluenceSpaceOperation {
                    operation: "create".to_string(),
                    target_type: "page".to_string(),
                },
                ConfluenceSpaceOperation {
                    operation: "delete".to_string(),
                    target_type: "page".to_string(),
                },
            ],
        };
        let table = permissions_listing(&full).table_view();
        assert!(
            table.contains("Permitted operations on space ENG (101):"),
            "{table}"
        );
        assert!(table.contains("create, delete"), "{table}");

        let mut csv = Vec::new();
        write_listing(&full, &OutputFormat::Csv, &mut csv, || {
            permissions_listing(&full)
        })
        .unwrap();
        let csv = String::from_utf8(csv).unwrap();
        assert!(csv.contains("page,create"), "{csv}");
        assert!(csv.contains("page,delete"), "{csv}");

        let mut jsonl = Vec::new();
        write_listing(&full, &OutputFormat::Jsonl, &mut jsonl, || {
            permissions_listing(&full)
        })
        .unwrap();
        let jsonl = String::from_utf8(jsonl).unwrap();
        assert_eq!(jsonl.lines().count(), 1);
        assert!(jsonl.contains("\"target_type\":\"space\""), "{jsonl}");

        let checked = ConfluencePermissionsCheck {
            target_type: "blogpost".to_string(),
            id: "200".to_string(),
            space_key: None,
            all_allowed: Some(false),
            checks: vec![
                ConfluenceOperationCheck {
                    operation: "update".to_string(),
                    target_type: None,
                    allowed: true,
                },
                ConfluenceOperationCheck {
                    operation: "delete".to_string(),
                    target_type: Some("blogpost".to_string()),
                    allowed: false,
                },
            ],
            operations: vec![],
        };
        let checked_table = permissions_listing(&checked).table_view();
        assert!(
            checked_table.contains("Permissions on blog post 200:"),
            "{checked_table}"
        );
        assert!(
            checked_table.contains("Some requested operations are not permitted."),
            "{checked_table}"
        );

        let all_ok = ConfluencePermissionsCheck {
            target_type: "embed".to_string(),
            id: "300".to_string(),
            space_key: None,
            all_allowed: Some(true),
            checks: vec![ConfluenceOperationCheck {
                operation: "read".to_string(),
                target_type: None,
                allowed: true,
            }],
            operations: vec![],
        };
        let all_ok_table = permissions_listing(&all_ok).table_view();
        assert!(
            all_ok_table.contains("Permissions on Smart Link 300:"),
            "{all_ok_table}"
        );
        assert!(
            all_ok_table.contains("All requested operations are permitted."),
            "{all_ok_table}"
        );

        let empty_space_id = ConfluencePermissionsCheck {
            target_type: "space".to_string(),
            id: "101".to_string(),
            space_key: None,
            all_allowed: None,
            checks: vec![],
            operations: vec![],
        };
        assert_eq!(
            permissions_listing(&empty_space_id).table_view(),
            "No permitted operations reported for space 101.\n"
        );
    }

    #[tokio::test]
    async fn run_permissions_writes_json_for_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/operations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "operations": [
                    {"operation": "read", "targetType": "page"},
                    {"operation": "update", "targetType": "page"}
                ]
            })))
            .mount(&server)
            .await;

        let api = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        );
        let mut out = Vec::new();
        run_permissions(
            &api,
            &ConfluencePermissionTarget::Content("12345".to_string()),
            &["update".to_string()],
            &OutputFormat::Json,
            &mut out,
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["target_type"], "page");
        assert_eq!(parsed["id"], "12345");
        assert_eq!(parsed["all_allowed"], true);
        assert_eq!(parsed["checks"][0]["operation"], "update");
        assert_eq!(parsed["checks"][0]["allowed"], true);
    }

    #[tokio::test]
    async fn execute_with_propagates_client_and_validation_errors() {
        let cmd = PermissionsCommand {
            id: Some("12345".to_string()),
            space: None,
            operations: vec![],
            output: OutputFormat::Table,
        };
        let err = cmd
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no credentials"));

        let missing = PermissionsCommand {
            id: None,
            space: None,
            operations: vec![],
            output: OutputFormat::Table,
        };
        let err = missing
            .execute_with(Err(anyhow::anyhow!("should not run")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("content ID or a space"));
    }
}
