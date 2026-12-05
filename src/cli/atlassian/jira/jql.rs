//! CLI commands that help write JQL: checking a query, and listing the
//! fields, functions and values it can name.

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jql_check::JqlCheck;
use crate::atlassian::jql_reference::{JqlField, JqlFunction, JqlSuggestion};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;

/// Checks JQL queries and looks up what they can name.
#[derive(Parser)]
pub struct JqlCommand {
    /// The JQL subcommand to execute.
    #[command(subcommand)]
    pub command: JqlSubcommands,
}

/// JQL subcommands.
#[derive(Subcommand)]
pub enum JqlSubcommands {
    /// Checks a JQL query with Jira's parser, without searching (mirrors the `jira_jql_check` MCP tool).
    ///
    /// Lists Jira's errors, such as a syntax error or an unknown field, project
    /// or value, which `jira search` would refuse the query for, and its
    /// warnings, such as for a user that does not exist, which a search does
    /// not report. Exits non-zero when there is an error. `-o yaml` or
    /// `-o json` gives `{query, valid, errors, warnings}`. Jira Cloud only.
    Check(CheckCommand),
    /// Lists the fields a JQL query can name (mirrors the `jira_jql_fields` MCP tool).
    ///
    /// FIELD is how a query writes it, and OPERATORS what a query can do with
    /// it. SORT marks the fields `ORDER BY` can name, and SUGGEST those Jira
    /// says have values for `jira jql suggest`.
    Fields(FieldsCommand),
    /// Lists the functions a JQL query can call (mirrors the `jira_jql_functions` MCP tool).
    ///
    /// LIST marks the functions that return a list, for `in` and `not in`.
    Functions(FunctionsCommand),
    /// Suggests values for a field in a JQL query (mirrors the `jira_jql_suggest` MCP tool).
    ///
    /// VALUE is what to put in the query, quoted where it needs to be. For a
    /// field that holds people it is an account ID (a user name on Server and
    /// Data Center), with the person's name beside it. Jira Cloud gives 15
    /// suggestions at most and does not say whether there are others: narrow
    /// them with TEXT. It gives none when TEXT matches nothing, and for a
    /// field that it does not know or that offers no suggestions.
    Suggest(SuggestCommand),
}

impl JqlCommand {
    /// Executes the JQL command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            JqlSubcommands::Check(cmd) => cmd.execute().await,
            JqlSubcommands::Fields(cmd) => cmd.execute().await,
            JqlSubcommands::Functions(cmd) => cmd.execute().await,
            JqlSubcommands::Suggest(cmd) => cmd.execute().await,
        }
    }
}

/// Checks a JQL query with Jira's parser.
#[derive(Parser)]
pub struct CheckCommand {
    /// The JQL query, quoted as one argument.
    pub jql: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl CheckCommand {
    /// Checks the query and displays what Jira says of it.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_check_jql(&client, &self.jql, &self.output).await
    }
}

/// Lists the fields a JQL query can name.
#[derive(Parser)]
pub struct FieldsCommand {
    /// Only fields containing this text, in how a query writes them or in
    /// their names (any case).
    #[arg(long)]
    pub search: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl FieldsCommand {
    /// Fetches and displays the fields.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_jql_fields(&client, self.search.as_deref(), &self.output).await
    }
}

/// Lists the functions a JQL query can call.
#[derive(Parser)]
pub struct FunctionsCommand {
    /// Only functions containing this text, in how a query writes them or in
    /// their names (any case).
    #[arg(long)]
    pub search: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl FunctionsCommand {
    /// Fetches and displays the functions.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_jql_functions(&client, self.search.as_deref(), &self.output).await
    }
}

/// Suggests values for a field in a JQL query.
#[derive(Parser)]
pub struct SuggestCommand {
    /// The field, as a query writes it (see `jira jql fields`), e.g. `status`.
    pub field: String,

    /// Only values matching this text, as Jira matches it: usually those
    /// starting with it.
    pub text: Option<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl SuggestCommand {
    /// Fetches and displays the suggestions.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_jql_suggest(&client, &self.field, self.text.as_deref(), &self.output).await
    }
}

/// Checks `jql`, displays the result, and fails if Jira reports an error.
async fn run_check_jql(client: &AtlassianClient, jql: &str, output: &OutputFormat) -> Result<()> {
    let check = client.check_jql(jql).await?;
    print_listing(&check, output, || check_listing(&check))?;
    if !check.valid {
        bail!("The JQL query is invalid");
    }
    Ok(())
}

/// Fetches, filters, and displays the JQL fields.
async fn run_jql_fields(
    client: &AtlassianClient,
    search: Option<&str>,
    output: &OutputFormat,
) -> Result<()> {
    let mut fields = client.get_jql_reference().await?.fields;
    if let Some(search) = search {
        fields.retain(|field| field.matches(search));
    }
    print_listing(&fields, output, || fields_listing(&fields))
}

/// Fetches, filters, and displays the JQL functions.
async fn run_jql_functions(
    client: &AtlassianClient,
    search: Option<&str>,
    output: &OutputFormat,
) -> Result<()> {
    let mut functions = client.get_jql_reference().await?.functions;
    if let Some(search) = search {
        functions.retain(|function| function.matches(search));
    }
    print_listing(&functions, output, || functions_listing(&functions))
}

/// Fetches and displays suggested values.
async fn run_jql_suggest(
    client: &AtlassianClient,
    field: &str,
    text: Option<&str>,
    output: &OutputFormat,
) -> Result<()> {
    let suggestions = client.get_jql_suggestions(field, text).await?;
    let narrowed = text.is_some_and(|text| !text.trim().is_empty());
    print_listing(&suggestions, output, || {
        suggestions_listing(&suggestions, narrowed)
    })
}

/// Jira's errors and then its warnings, one to a row.
fn check_listing(check: &JqlCheck) -> Listing {
    let errors = check.errors.iter().map(|message| ("error", message));
    let warnings = check.warnings.iter().map(|message| ("warning", message));
    let rows = errors
        .chain(warnings)
        .map(|(severity, message)| vec![Cell::new(severity), Cell::new(message)]);
    Listing::new(Table::new(["SEVERITY", "MESSAGE"]).rows(rows)).empty_text("The query is valid.")
}

/// The Java class names Jira gives as types, without their packages and
/// outer classes in `table`.
fn short_types(types: &[String]) -> Cell {
    let short: Vec<&str> = types
        .iter()
        .map(|name| name.rsplit(['.', '$']).next().unwrap_or(name))
        .collect();
    Cell::new(types.join(", ")).shown_as(short.join(", "))
}

/// The JQL fields as a listing.
fn fields_listing(fields: &[JqlField]) -> Listing {
    let columns = [
        Column::new("FIELD"),
        Column::new("NAME"),
        Column::new("TYPE"),
        Column::new("OPERATORS"),
        Column::new("SORT"),
        Column::new("SUGGEST"),
        Column::new("DEPRECATED").when_filled(),
    ];
    let rows = fields.iter().map(|field| {
        vec![
            Cell::new(&field.value),
            Cell::new(&field.display_name),
            short_types(&field.types),
            Cell::new(field.operators.join(", ")),
            Cell::mark(field.orderable),
            Cell::mark(field.suggestions),
            Cell::optional(field.deprecated.then_some("yes")),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text("No fields found.")
}

/// The JQL functions as a listing.
fn functions_listing(functions: &[JqlFunction]) -> Listing {
    let rows = functions.iter().map(|function| {
        vec![
            Cell::new(&function.value),
            Cell::mark(function.is_list),
            short_types(&function.types),
        ]
    });
    Listing::new(Table::new(["FUNCTION", "LIST", "TYPE"]).rows(rows))
        .empty_text("No functions found.")
}

/// The suggested values as a listing. `narrowed` says text was given, which
/// may be why there are none.
fn suggestions_listing(suggestions: &[JqlSuggestion], narrowed: bool) -> Listing {
    let rows = suggestions.iter().map(|suggestion| {
        vec![
            Cell::new(&suggestion.value),
            Cell::new(&suggestion.display_name),
        ]
    });
    let empty = if narrowed {
        "No suggestions match the text. Jira also gives none for a field it does not know \
         or that offers none: see `jira jql fields`."
    } else {
        "No suggestions. Jira gives none for a field it does not know or that offers none: \
         see `jira jql fields`."
    };
    Listing::new(Table::new(["VALUE", "NAME"]).rows(rows)).empty_text(empty)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jql_check::test_support::mount_jql_check;
    use crate::atlassian::jql_reference::test_support::{mount_reference, mount_suggestions};
    use wiremock::MockServer;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn check(errors: &[&str], warnings: &[&str]) -> JqlCheck {
        JqlCheck {
            query: "a = 1".to_string(),
            valid: errors.is_empty(),
            errors: errors.iter().map(ToString::to_string).collect(),
            warnings: warnings.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn a_check_lists_errors_before_warnings() {
        let listing = check_listing(&check(&["No field."], &["No user."]));
        assert_eq!(
            listing.table_view(),
            "SEVERITY  MESSAGE\n\
             --------  -------\n\
             error     No field.\n\
             warning   No user.\n"
        );
        assert_eq!(
            check_listing(&check(&[], &[])).table_view(),
            "The query is valid.\n"
        );
    }

    #[test]
    fn fields_show_short_types_and_only_a_deprecation_that_is_there() {
        let mut field = JqlField {
            value: "status".to_string(),
            display_name: "status".to_string(),
            custom_field_id: None,
            types: vec!["com.atlassian.Status".to_string()],
            operators: vec!["=".to_string(), "in".to_string()],
            orderable: true,
            searchable: true,
            suggestions: false,
            deprecated: false,
        };
        let listing = fields_listing(std::slice::from_ref(&field));
        let table = listing.table_view();
        assert!(!table.contains("DEPRECATED"), "{table}");
        assert!(!table.contains("com.atlassian"), "{table}");
        assert!(table.contains("Status  =, in      yes   -"), "{table}");
        // `plain` keeps the types whole.
        assert!(listing.plain_view().contains("com.atlassian.Status"));
        field.deprecated = true;
        let table = fields_listing(&[field]).table_view();
        assert!(table.contains("DEPRECATED"), "{table}");
        assert_eq!(fields_listing(&[]).table_view(), "No fields found.\n");
    }

    #[test]
    fn functions_drop_the_outer_class_of_a_type() {
        let listing = functions_listing(&[JqlFunction {
            value: "breached()".to_string(),
            display_name: "breached()".to_string(),
            is_list: false,
            types: vec!["com.atlassian.SlaTypes$SlaType".to_string()],
        }]);
        assert_eq!(
            listing.table_view(),
            "FUNCTION    LIST  TYPE\n\
             ----------  ----  ----\n\
             breached()  -     SlaType\n"
        );
        assert_eq!(functions_listing(&[]).table_view(), "No functions found.\n");
    }

    #[test]
    fn no_suggestions_says_where_to_look() {
        for (narrowed, start) in [
            (false, "No suggestions."),
            (true, "No suggestions match the text."),
        ] {
            let empty = suggestions_listing(&[], narrowed).table_view();
            assert!(empty.starts_with(start), "{empty}");
            assert!(empty.contains("jira jql fields"), "{empty}");
        }
    }

    #[tokio::test]
    async fn a_valid_query_succeeds_with_its_warnings() {
        for output in [OutputFormat::Table, OutputFormat::Jsonl] {
            let server = MockServer::start().await;
            mount_jql_check(&server, &[], &["No user."]).await;
            run_check_jql(&mock_client(&server.uri()), "a = 1", &output)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn an_invalid_query_fails_the_command() {
        let server = MockServer::start().await;
        mount_jql_check(&server, &["No field."], &[]).await;
        let err = run_check_jql(&mock_client(&server.uri()), "a = 1", &OutputFormat::Json)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "The JQL query is invalid");
    }

    #[tokio::test]
    async fn fields_and_functions_are_listed_and_searched() {
        for search in [None, Some("stat")] {
            let server = MockServer::start().await;
            mount_reference(&server).await;
            run_jql_fields(&mock_client(&server.uri()), search, &OutputFormat::Table)
                .await
                .unwrap();
            let server = MockServer::start().await;
            mount_reference(&server).await;
            run_jql_functions(&mock_client(&server.uri()), search, &OutputFormat::Yaml)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn suggestions_are_listed() {
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": "Done", "displayName": "Done"}]),
        )
        .await;
        run_jql_suggest(
            &mock_client(&server.uri()),
            "status",
            Some("Do"),
            &OutputFormat::Table,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn api_errors_fail_each_command() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let table = OutputFormat::Table;
        assert!(run_check_jql(&client, "a = 1", &table).await.is_err());
        assert!(run_jql_fields(&client, None, &table).await.is_err());
        assert!(run_jql_functions(&client, None, &table).await.is_err());
        assert!(run_jql_suggest(&client, "status", None, &table)
            .await
            .is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn every_subcommand_needs_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        for args in [
            &["jql", "check", "a = 1"][..],
            &["jql", "fields"],
            &["jql", "functions"],
            &["jql", "suggest", "status", "Do"],
        ] {
            let cmd = JqlCommand::try_parse_from(args).unwrap();
            assert!(cmd.execute().await.is_err(), "{args:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn every_subcommand_runs_from_jira() {
        let server = MockServer::start().await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let run = |args: &'static [&'static str]| {
            crate::cli::atlassian::jira::JiraCommand::try_parse_from(args)
                .unwrap()
                .execute()
        };
        mount_jql_check(&server, &[], &[]).await;
        run(&["jira", "jql", "check", "a = 1"]).await.unwrap();
        for args in [&["jira", "jql", "fields"], &["jira", "jql", "functions"]] {
            server.reset().await;
            mount_reference(&server).await;
            run(args).await.unwrap();
        }
        mount_suggestions(&server, serde_json::json!([])).await;
        run(&["jira", "jql", "suggest", "status"]).await.unwrap();
    }
}
