//! CLI command for inspecting an issue's editable fields and allowed values.

use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::IssueEditMeta;
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::project::allowed_values_cell;
use crate::cli::atlassian::pasted_url;

/// Shows the edit-screen fields and allowed values for a JIRA issue.
#[derive(Parser)]
pub struct EditMetaCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Filter fields by name or field ID (case-insensitive substring match).
    /// A blank value filters nothing.
    #[arg(long)]
    pub search: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl EditMetaCommand {
    /// Fetches and displays edit-screen field metadata for the issue.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result so tests can exercise dispatch
    /// and client-creation errors without touching process-global env.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_edit_meta(
            &client,
            &self.key,
            self.search.as_deref(),
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Fetches, optionally filters, and writes edit-screen field metadata.
async fn run_edit_meta(
    client: &AtlassianClient,
    key: &str,
    search: Option<&str>,
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let trimmed = search.map(str::trim).filter(|q| !q.is_empty());
    let meta = client
        .get_issue_edit_meta(key)
        .await?
        .filter_search(trimmed);
    write_listing(&meta, output, writer, || edit_meta_listing(&meta, trimmed))
}

/// The edit-screen fields as a listing.
fn edit_meta_listing(meta: &IssueEditMeta, search: Option<&str>) -> Listing {
    let columns = [
        Column::new("REQUIRED"),
        Column::new("FIELD ID"),
        Column::new("TYPE"),
        Column::new("NAME"),
        Column::new("ALLOWED"),
    ];
    let rows = meta.fields.iter().map(|field| {
        vec![
            Cell::mark(field.required),
            Cell::new(&field.field_id),
            Cell::new(&field.schema_type),
            Cell::new(&field.name),
            allowed_values_cell(&field.allowed_values),
        ]
    });
    let empty_text = match search {
        Some(query) => format!(
            "No editable fields matching {query:?} found for {}.",
            meta.key
        ),
        None => format!("No editable fields found for {}.", meta.key),
    };
    Listing::new(Table::new(columns).rows(rows)).empty_text(empty_text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::jira_types::{CreateMetaAllowedValue, IssueEditMetaField};

    fn allowed(value: &str) -> CreateMetaAllowedValue {
        CreateMetaAllowedValue {
            id: Some("1".to_string()),
            value: Some(value.to_string()),
            children: vec![],
        }
    }

    fn sample_field(
        id: &str,
        name: &str,
        required: bool,
        allowed_vals: Vec<&str>,
    ) -> IssueEditMetaField {
        IssueEditMetaField {
            field_id: id.to_string(),
            name: name.to_string(),
            required,
            schema_type: "string".to_string(),
            items: None,
            custom: None,
            operations: vec!["set".to_string()],
            allowed_values: allowed_vals.into_iter().map(allowed).collect(),
            default_value: None,
        }
    }

    #[test]
    fn edit_meta_listing_without_fields() {
        let meta = IssueEditMeta {
            key: "PROJ-1".to_string(),
            fields: vec![],
        };
        assert_eq!(
            edit_meta_listing(&meta, None).table_view(),
            "No editable fields found for PROJ-1.\n"
        );
        assert_eq!(
            edit_meta_listing(&meta, Some("nope")).table_view(),
            "No editable fields matching \"nope\" found for PROJ-1.\n"
        );
    }

    #[test]
    fn edit_meta_listing_orders_columns_and_truncates_allowed_in_table_only() {
        let meta = IssueEditMeta {
            key: "PROJ-1".to_string(),
            fields: vec![
                sample_field("summary", "Summary", true, vec![]),
                sample_field(
                    "priority",
                    "Priority",
                    false,
                    vec!["Highest", "High", "Medium", "Low", "Lowest"],
                ),
            ],
        };
        let listing = edit_meta_listing(&meta, None);
        let table = listing.table_view();
        assert!(table.contains("Highest, High, Medium (+2 more)"), "{table}");
        assert!(table.contains("yes"), "{table}");
        assert_eq!(
            listing.csv_view(),
            "REQUIRED,FIELD ID,TYPE,NAME,ALLOWED\r\n\
             yes,summary,string,Summary,\r\n\
             no,priority,string,Priority,\"Highest, High, Medium, Low, Lowest\"\r\n"
        );
        assert!(listing
            .plain_view()
            .contains("Highest, High, Medium, Low, Lowest"));
    }

    async fn mount_editmeta(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "summary": {
                            "name": "Summary",
                            "required": true,
                            "schema": { "type": "string" },
                            "operations": ["set"]
                        },
                        "priority": {
                            "name": "Priority",
                            "required": false,
                            "schema": { "type": "priority" },
                            "operations": ["set"],
                            "allowedValues": [
                                { "id": "1", "name": "High" },
                                { "id": "3", "name": "Medium" }
                            ]
                        },
                        "labels": {
                            "name": "Labels",
                            "required": false,
                            "schema": { "type": "array", "items": "string" },
                            "operations": ["add", "set", "remove"]
                        }
                    }
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_edit_meta_all_formats_and_search() {
        let server = wiremock::MockServer::start().await;
        mount_editmeta(&server).await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();

        let mut table_out = Vec::new();
        run_edit_meta(
            &client,
            "PROJ-1",
            None,
            &OutputFormat::Table,
            &mut table_out,
        )
        .await
        .unwrap();
        let table = String::from_utf8(table_out).unwrap();
        assert!(table.contains("REQUIRED"));
        assert!(table.contains("Summary"));
        assert!(table.contains("High, Medium"));

        let mut json_out = Vec::new();
        run_edit_meta(
            &client,
            "PROJ-1",
            Some("priority"),
            &OutputFormat::Json,
            &mut json_out,
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(parsed["key"], "PROJ-1");
        assert_eq!(parsed["fields"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["fields"][0]["field_id"], "priority");
        assert_eq!(
            parsed["fields"][0]["operations"],
            serde_json::json!(["set"])
        );

        let mut yaml_out = Vec::new();
        run_edit_meta(&client, "PROJ-1", None, &OutputFormat::Yaml, &mut yaml_out)
            .await
            .unwrap();
        let yaml = String::from_utf8(yaml_out).unwrap();
        assert!(yaml.contains("key: PROJ-1"));
        assert!(yaml.contains("field_id: labels"));

        let mut jsonl_out = Vec::new();
        run_edit_meta(
            &client,
            "PROJ-1",
            None,
            &OutputFormat::Jsonl,
            &mut jsonl_out,
        )
        .await
        .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert_eq!(jsonl.lines().count(), 3);
        let first: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
        assert_eq!(first["field_id"], "summary");
    }

    #[tokio::test]
    async fn run_edit_meta_reads_v2_on_server_dc() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "summary": {
                            "name": "Summary",
                            "required": true,
                            "schema": { "type": "string" },
                            "operations": ["set"]
                        }
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let mut out = Vec::new();
        run_edit_meta(&client, "PROJ-1", None, &OutputFormat::Json, &mut out)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["fields"][0]["field_id"], "summary");
    }

    #[tokio::test]
    async fn run_edit_meta_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        let err = run_edit_meta(&client, "NOPE-1", None, &OutputFormat::Table, &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[tokio::test]
    async fn execute_with_dispatches_and_propagates_client_error() {
        let server = wiremock::MockServer::start().await;
        mount_editmeta(&server).await;

        let cmd = EditMetaCommand {
            key: "PROJ-1".to_string(),
            search: Some("summary".to_string()),
            output: OutputFormat::Json,
        };
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        cmd.execute_with(Ok((client, server.uri()))).await.unwrap();

        let err_cmd = EditMetaCommand {
            key: "PROJ-1".to_string(),
            search: None,
            output: OutputFormat::Table,
        };
        let err = err_cmd
            .execute_with(Err(anyhow::anyhow!("missing credentials")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing credentials"), "{err}");
    }

    #[test]
    fn edit_meta_command_parses_url_and_search() {
        let cmd = EditMetaCommand::try_parse_from([
            "edit-meta",
            "https://example.atlassian.net/browse/PROJ-99",
            "--search",
            "priority",
            "-o",
            "yaml",
        ])
        .unwrap();
        crate::cli::atlassian::pasted_url::take_parsed_urls();
        assert_eq!(cmd.key, "PROJ-99");
        assert_eq!(cmd.search.as_deref(), Some("priority"));
        assert!(matches!(cmd.output, OutputFormat::Yaml));
    }
}
