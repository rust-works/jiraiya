//! CLI commands for JIRA field metadata.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{JiraField, JiraFieldOption};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::field_admin::{
    AssociateCommand, ContextCommand, CreateCommand, OptionCommand, RestoreCommand, SchemeCommand,
    TrashCommand, UpdateCommand,
};

/// Manages JIRA fields, their contexts and options, field schemes and
/// associations.
#[derive(Parser)]
pub struct FieldCommand {
    /// The field subcommand to execute.
    #[command(subcommand)]
    pub command: FieldSubcommands,
}

/// Field subcommands.
#[derive(Subcommand)]
pub enum FieldSubcommands {
    /// Lists all field definitions (mirrors the `jira_field_list` MCP tool).
    List(ListCommand),
    /// Shows options for a custom field (mirrors the `jira_field_options` MCP tool).
    Options(OptionsCommand),
    /// Creates a custom field (mirrors the `jira_field_create` MCP tool).
    ///
    /// Jira gives it a context for all projects, and no project has it until
    /// it is associated (`jira field associate`). Asks first when a custom field
    /// of this name exists.
    Create(CreateCommand),
    /// Changes a custom field's name, description or searcher (mirrors the `jira_field_update` MCP tool).
    Update(UpdateCommand),
    /// Moves a custom field to the trash (mirrors the `jira_field_trash` MCP tool).
    ///
    /// No project has the field while it is there. Jira deletes a trashed field
    /// for good after 60 days; jiraiya never deletes one itself.
    Trash(TrashCommand),
    /// Restores a custom field from the trash (mirrors the `jira_field_restore` MCP tool).
    Restore(RestoreCommand),
    /// Manages a custom field's contexts.
    Context(ContextCommand),
    /// Adds, changes and deletes a custom field's options (`options` lists them).
    Option(OptionCommand),
    /// Makes fields available to projects (mirrors the `jira_field_associate` MCP tool).
    ///
    /// Jira adds the field to each project's field scheme, so every other
    /// project of that scheme gets it too. They are named before the question,
    /// and with `--dry-run`. Company-managed projects on Jira Cloud only.
    Associate(AssociateCommand),
    /// Manages field schemes: which fields projects have, and which are required.
    Scheme(SchemeCommand),
}

impl FieldCommand {
    /// Executes the field command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            FieldSubcommands::List(cmd) => cmd.execute().await,
            FieldSubcommands::Options(cmd) => cmd.execute().await,
            FieldSubcommands::Create(cmd) => cmd.execute().await,
            FieldSubcommands::Update(cmd) => cmd.execute().await,
            FieldSubcommands::Trash(cmd) => cmd.execute().await,
            FieldSubcommands::Restore(cmd) => cmd.execute().await,
            FieldSubcommands::Context(cmd) => cmd.execute().await,
            FieldSubcommands::Option(cmd) => cmd.execute().await,
            FieldSubcommands::Associate(cmd) => cmd.execute().await,
            FieldSubcommands::Scheme(cmd) => cmd.execute().await,
        }
    }
}

/// Lists all field definitions.
#[derive(Parser)]
pub struct ListCommand {
    /// Filter fields by name (case-insensitive substring match).
    #[arg(long)]
    pub search: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays field definitions.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_fields(&client, self.search.as_deref(), &self.output).await
    }
}

/// Shows options for a custom field.
#[derive(Parser)]
pub struct OptionsCommand {
    /// Field ID (e.g., "customfield_10001").
    #[arg(long)]
    pub field_id: String,

    /// Context ID. Required when the field has several contexts; a field with
    /// one uses it.
    #[arg(long)]
    pub context_id: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl OptionsCommand {
    /// Fetches and displays field options.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_field_options(
            &client,
            &self.field_id,
            self.context_id.as_deref(),
            &self.output,
        )
        .await
    }
}

/// Fetches, filters, and displays field definitions.
async fn run_list_fields(
    client: &AtlassianClient,
    search: Option<&str>,
    output: &OutputFormat,
) -> Result<()> {
    let fields = client.get_fields().await?;
    let filtered = filter_fields(&fields, search);
    print_listing(&filtered, output, || fields_listing(&filtered))
}

/// Fetches and displays options for a custom field.
async fn run_field_options(
    client: &AtlassianClient,
    field_id: &str,
    context_id: Option<&str>,
    output: &OutputFormat,
) -> Result<()> {
    let options = client.get_field_options(field_id, context_id).await?;
    print_listing(&options, output, || options_listing(&options))
}

/// Filters fields by a case-insensitive substring match on the name.
fn filter_fields<'a>(fields: &'a [JiraField], search: Option<&str>) -> Vec<&'a JiraField> {
    match search {
        Some(query) => {
            let query_lower = query.to_lowercase();
            fields
                .iter()
                .filter(|f| f.name.to_lowercase().contains(&query_lower))
                .collect()
        }
        None => fields.iter().collect(),
    }
}

/// The field definitions as a listing.
fn fields_listing(fields: &[&JiraField]) -> Listing {
    let rows = fields.iter().map(|field| {
        vec![
            Cell::new(&field.id),
            Cell::new(if field.custom { "yes" } else { "no" }),
            Cell::optional(field.schema_type.as_deref()),
            Cell::new(&field.name),
        ]
    });
    Listing::new(Table::new(["ID", "CUSTOM", "TYPE", "NAME"]).rows(rows))
        .empty_text("No fields found.")
}

/// The field options as a listing. The `PARENT` column shows each child's
/// parent value (or `id <ID>` for a parent not in the listing); `table` has it
/// only when some option has a parent.
fn options_listing(options: &[JiraFieldOption]) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("PARENT").when_filled(),
        Column::new("VALUE"),
    ];
    let rows = options.iter().map(|option| {
        let parent = option
            .parent_value
            .clone()
            .or_else(|| option.parent_id.as_ref().map(|id| format!("id {id}")));
        let value = if option.disabled {
            Cell::new(format!("{} (disabled)", option.value))
        } else {
            Cell::new(&option.value)
        };
        vec![Cell::new(&option.id), Cell::optional(parent), value]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text("No options found.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample_field(id: &str, name: &str, custom: bool, schema_type: Option<&str>) -> JiraField {
        sample_field_full(id, name, custom, schema_type, None)
    }

    fn sample_field_full(
        id: &str,
        name: &str,
        custom: bool,
        schema_type: Option<&str>,
        schema_custom: Option<&str>,
    ) -> JiraField {
        JiraField {
            id: id.to_string(),
            name: name.to_string(),
            custom,
            schema_type: schema_type.map(String::from),
            schema_custom: schema_custom.map(String::from),
            project_id: None,
        }
    }

    fn sample_option(id: &str, value: &str) -> JiraFieldOption {
        JiraFieldOption {
            id: id.to_string(),
            value: value.to_string(),
            disabled: false,
            parent_id: None,
            parent_value: None,
        }
    }

    // ── filter_fields ──────────────────────────────────────────────

    #[test]
    fn filter_no_query_returns_all() {
        let fields = vec![
            sample_field("summary", "Summary", false, Some("string")),
            sample_field("customfield_10001", "Story Points", true, Some("number")),
        ];
        let result = filter_fields(&fields, None);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn filter_by_name_case_insensitive() {
        let fields = vec![
            sample_field("summary", "Summary", false, Some("string")),
            sample_field("customfield_10001", "Story Points", true, Some("number")),
            sample_field("status", "Status", false, Some("status")),
        ];
        let result = filter_fields(&fields, Some("story"));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "customfield_10001");
    }

    #[test]
    fn filter_no_match() {
        let fields = vec![sample_field("summary", "Summary", false, None)];
        let result = filter_fields(&fields, Some("nonexistent"));
        assert!(result.is_empty());
    }

    // ── print_fields ───────────────────────────────────────────────

    #[test]
    fn fields_listing_without_fields() {
        assert_eq!(fields_listing(&[]).table_view(), "No fields found.\n");
    }

    #[test]
    fn fields_listing_orders_its_columns() {
        let fields = [
            sample_field("summary", "Summary", false, Some("string")),
            sample_field("customfield_10001", "Story Points", true, Some("number")),
        ];
        let refs: Vec<&JiraField> = fields.iter().collect();
        assert_eq!(
            fields_listing(&refs).csv_view(),
            "\"ID\",CUSTOM,TYPE,NAME\r\nsummary,no,string,Summary\r\n\
             customfield_10001,yes,number,Story Points\r\n"
        );
    }

    #[test]
    fn fields_listing_without_a_schema() {
        let fields = [sample_field("labels", "Labels", false, None)];
        let refs: Vec<&JiraField> = fields.iter().collect();
        assert_eq!(
            fields_listing(&refs).table_view(),
            "ID      CUSTOM  TYPE  NAME\n------  ------  ----  ----\n\
             labels  no      -     Labels\n"
        );
    }

    // ── print_options ──────────────────────────────────────────────

    #[test]
    fn options_listing_orders_its_columns() {
        let options = vec![
            sample_option("1", "High"),
            sample_option("2", "Medium"),
            sample_option("3", "Low"),
        ];
        assert_eq!(
            options_listing(&options).csv_view(),
            "\"ID\",PARENT,VALUE\r\n1,,High\r\n2,,Medium\r\n3,,Low\r\n"
        );
        assert_eq!(options_listing(&[]).csv_view(), "\"ID\",PARENT,VALUE\r\n");
    }

    #[test]
    fn format_options_empty() {
        assert_eq!(options_listing(&[]).table_view(), "No options found.\n");
    }

    #[test]
    fn format_options_plain_select_has_no_parent_column() {
        let options = vec![sample_option("1", "High"), sample_option("22", "Low")];
        assert_eq!(
            options_listing(&options).table_view(),
            "ID  VALUE\n\
             --  -----\n\
             1   High\n\
             22  Low\n"
        );
    }

    #[test]
    fn format_options_marks_disabled_options() {
        let mut retired = sample_option("2", "Retired");
        retired.disabled = true;
        let options = vec![sample_option("1", "Current"), retired];
        assert_eq!(
            options_listing(&options).table_view(),
            "ID  VALUE\n\
             --  -----\n\
             1   Current\n\
             2   Retired (disabled)\n"
        );
    }

    #[test]
    fn format_options_shows_each_child_options_parent() {
        let mut child = sample_option("11", "Sydney");
        child.parent_id = Some("1".to_string());
        child.parent_value = Some("Australia".to_string());
        // A parent missing from the listing still shows its ID.
        let mut orphan = sample_option("12", "Lyon");
        orphan.parent_id = Some("9".to_string());
        orphan.disabled = true;
        let options = vec![sample_option("1", "Australia"), child, orphan];
        assert_eq!(
            options_listing(&options).table_view(),
            "ID  PARENT     VALUE\n\
             --  ---------  -----\n\
             1   -          Australia\n\
             11  Australia  Sydney\n\
             12  id 9       Lyon (disabled)\n"
        );
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn field_command_list_variant() {
        let cmd = FieldCommand {
            command: FieldSubcommands::List(ListCommand {
                search: None,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, FieldSubcommands::List(_)));
    }

    #[test]
    fn field_command_options_variant() {
        let cmd = FieldCommand {
            command: FieldSubcommands::Options(OptionsCommand {
                field_id: "customfield_10001".to_string(),
                context_id: None,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, FieldSubcommands::Options(_)));
    }

    #[test]
    fn list_command_with_search() {
        let cmd = ListCommand {
            search: Some("story".to_string()),
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.search.as_deref(), Some("story"));
    }

    #[test]
    fn options_command_with_context() {
        let cmd = OptionsCommand {
            field_id: "customfield_10001".to_string(),
            context_id: Some("12345".to_string()),
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.context_id.as_deref(), Some("12345"));
    }

    // ── run_list_fields / run_field_options ────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_list_fields_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "summary", "name": "Summary", "custom": false}
                ])),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_fields(&client, None, &OutputFormat::Table)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_fields_with_filter() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "summary", "name": "Summary", "custom": false},
                    {"id": "customfield_1", "name": "Story Points", "custom": true}
                ])),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_fields(&client, Some("story"), &OutputFormat::Json)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_fields_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_fields(&client, None, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"));
    }

    #[tokio::test]
    async fn run_field_options_with_context_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context/12345/option",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": "1", "value": "Option A"}]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_field_options(
            &client,
            "customfield_10001",
            Some("12345"),
            &OutputFormat::Table
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_field_options_auto_discovery() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{"id": "12345", "name": "Default"}]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/field/customfield_10001/context/12345/option",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": []})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_field_options(&client, "customfield_10001", None, &OutputFormat::Json)
                .await
                .is_ok()
        );
    }
}
