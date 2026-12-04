//! CLI command for searching JIRA issues with JQL.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::convert::adf_to_plain_text;
use crate::atlassian::jira_types::{JiraIssue, JiraIssueCount, JiraSearchResult};
use crate::atlassian::query_literal::jql_literal;
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::web::{self, WebArgs};

/// Searches JIRA issues using JQL.
#[derive(Parser)]
pub struct SearchCommand {
    /// Raw JQL query string (e.g., "project = PROJ AND status = Open").
    /// Cannot be combined with the filter flags.
    #[arg(long, conflicts_with_all = ["project", "assignee", "status"])]
    pub jql: Option<String>,

    /// Filter by project key.
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Filter by assignee (display name or email).
    #[arg(long)]
    pub assignee: Option<String>,

    /// Filter by status name.
    #[arg(long)]
    pub status: Option<String>,

    /// Runs the JQL of this saved filter (from `jira filter list`).
    /// Also takes the filter's URL.
    #[arg(long, value_name = "ID", conflicts_with_all = ["jql", "project", "assignee", "status"], value_parser = pasted_url::filter_id)]
    pub filter: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50, conflicts_with_all = ["web", "print"])]
    pub limit: u32,

    /// Fields to show for each issue (comma-separated), each a field ID
    /// (e.g. `duedate`, `customfield_10016`) or name (e.g. `"Story Points"`).
    /// The table adds a column per field; JSON and YAML list them under
    /// `custom_fields`.
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["count", "web", "print"])]
    pub fields: Vec<String>,

    /// Prints how many issues match instead of listing them: an estimate on
    /// Jira Cloud, which refuses a query with no restriction here, and the
    /// exact count on Server and Data Center.
    #[arg(long, conflicts_with_all = ["web", "print"])]
    pub count: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table, conflicts_with_all = ["web", "print"])]
    pub output: OutputFormat,

    /// `--web` and `--print`: opens the search in Jira's issue navigator.
    #[command(flatten)]
    pub web: WebArgs,
}

impl SearchCommand {
    /// Executes the search and prints results as a table.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client).await
    }

    /// Runs with an injected client factory (issue #950 DI seam), which is
    /// called only once the flags are known to be valid.
    async fn execute_with(
        self,
        client: impl FnOnce() -> Result<(AtlassianClient, String)>,
    ) -> Result<()> {
        if self.web.web {
            return self.open_in_browser(client);
        }
        let (client, jql) = if let Some(filter_id) = self.filter.as_deref() {
            let (client, _instance_url) = client()?;
            let jql = saved_filter_jql(&client, filter_id).await?;
            (client, jql)
        } else {
            let jql = self.build_jql()?;
            let (client, _instance_url) = client()?;
            (client, jql)
        };
        if self.count {
            return run_count(&client, &jql, &self.output).await;
        }
        run_search(&client, &jql, self.limit, &self.fields, &self.output).await
    }

    /// Opens the search in the browser, or prints its URL: the saved
    /// filter's own search for `--filter`, and otherwise the JQL the flags
    /// give. No request is sent.
    fn open_in_browser(
        &self,
        client: impl FnOnce() -> Result<(AtlassianClient, String)>,
    ) -> Result<()> {
        let url = if let Some(filter_id) = self.filter.as_deref() {
            let (_client, instance_url) = client()?;
            web::filter_search_url(&instance_url, filter_id)?
        } else {
            let jql = self.build_jql()?;
            let (_client, instance_url) = client()?;
            web::jql_search_url(&instance_url, &jql)
        };
        web::open_url(&url, self.web.print)
    }

    /// Builds a JQL query from the provided flags, or returns the raw `--jql` value.
    fn build_jql(&self) -> Result<String> {
        build_jql_from_filters(
            self.jql.as_deref(),
            self.project.as_deref(),
            self.assignee.as_deref(),
            self.status.as_deref(),
        )?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Provide --jql for a raw query, --filter for a saved filter, or at least one filter flag (--project, --assignee, --status)"
            )
        })
    }
}

/// Assembles a JQL query from a raw query or convenience filters.
///
/// Returns the raw `jql` verbatim when present; otherwise ANDs together the
/// `project`/`assignee`/`status` clauses. Returns `None` when neither a raw
/// query nor any filter is supplied, leaving the "nothing provided" error to
/// the caller — the CLI and the MCP `jira_search` tool word it differently.
/// Shared so both surfaces build identical JQL from the same inputs.
///
/// A raw query together with a filter is an error: the filters would
/// otherwise be dropped without a word, and adding them to arbitrary JQL
/// (which may end in `ORDER BY`) is not safe.
pub(crate) fn build_jql_from_filters(
    jql: Option<&str>,
    project: Option<&str>,
    assignee: Option<&str>,
    status: Option<&str>,
) -> Result<Option<String>> {
    if let Some(jql) = jql {
        if project.is_some() || assignee.is_some() || status.is_some() {
            anyhow::bail!(
                "a raw JQL query cannot be combined with the project, assignee or status \
                 filters; put those conditions in the query"
            );
        }
        return Ok(Some(jql.to_string()));
    }

    let mut clauses = Vec::new();
    if let Some(project) = project {
        clauses.push(format!("project = {}", jql_literal(project)));
    }
    if let Some(assignee) = assignee {
        clauses.push(format!("assignee = {}", jql_literal(assignee)));
    }
    if let Some(status) = status {
        clauses.push(format!("status = {}", jql_literal(status)));
    }

    Ok((!clauses.is_empty()).then(|| clauses.join(" AND ")))
}

/// The JQL of saved filter `filter_id`, which `jira search --filter` and the
/// MCP `jira_search` tool's `filter_id` run verbatim.
///
/// Reading the filter, rather than searching for `filter = <ID>`, makes a
/// wrong or unshared ID fail with Jira's "not available to you" error; the
/// JQL form returns no issues for it instead.
pub(crate) async fn saved_filter_jql(client: &AtlassianClient, filter_id: &str) -> Result<String> {
    let filter = client.get_filter(filter_id).await?;
    match filter.jql {
        Some(jql) if !jql.trim().is_empty() => Ok(jql),
        _ => anyhow::bail!("Filter {filter_id} ({}) has no JQL to run", filter.name),
    }
}

/// Searches issues by JQL and displays results.
async fn run_search(
    client: &AtlassianClient,
    jql: &str,
    limit: u32,
    fields: &[String],
    output: &OutputFormat,
) -> Result<()> {
    let fields = resolve_selected_fields(client, fields).await?;
    let result = client
        .search_issues(jql, limit, &selected_ids(&fields))
        .await?;
    print_listing(&result, output, || issue_listing(&result, &fields))
}

/// Counts the issues a query matches (an estimate on Jira Cloud) and
/// displays the count.
async fn run_count(client: &AtlassianClient, jql: &str, output: &OutputFormat) -> Result<()> {
    let count = client.count_issues(jql).await?;
    print_listing(&count, output, || count_listing(&count))
}

/// An issue count: the bare number in `table`, and a one-column table.
fn count_listing(count: &JiraIssueCount) -> Listing {
    let row = vec![Cell::new(count.count.to_string())];
    Listing::new(Table::new(["COUNT"]).rows([row])).text(format!("{}\n", count.count))
}

/// A field picked with `--fields`: its ID, and the entry it was given as,
/// which heads its table column when no result names the field.
pub(crate) struct SelectedField {
    /// Field ID (e.g. `duedate`, `customfield_10016`).
    pub(crate) id: String,
    /// The `--fields` entry it was resolved from (e.g. `Story Points`).
    pub(crate) entry: String,
}

/// Resolves `--fields` entries (IDs or names) to field IDs; see
/// [`AtlassianClient::resolve_field_ids`].
pub(crate) async fn resolve_selected_fields(
    client: &AtlassianClient,
    entries: &[String],
) -> Result<Vec<SelectedField>> {
    let entries: Vec<String> = entries
        .iter()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .collect();
    let ids = client.resolve_field_ids(&entries).await?;
    // One ID per entry, in order; should that ever change, fall back to IDs.
    let entries = if entries.len() == ids.len() {
        entries
    } else {
        ids.clone()
    };
    Ok(ids
        .into_iter()
        .zip(entries)
        .map(|(id, entry)| SelectedField { id, entry })
        .collect())
}

/// The IDs of the selected fields, for the listing request.
pub(crate) fn selected_ids(fields: &[SelectedField]) -> Vec<String> {
    fields.iter().map(|f| f.id.clone()).collect()
}

/// Fields a listing table always shows, so a selected one adds no column.
const TABLE_FIELDS: [&str; 3] = ["summary", "status", "assignee"];

/// One extra column of an issue table: a selected field, with its header.
struct FieldColumn<'a> {
    id: &'a str,
    header: String,
}

/// The extra columns for the selected fields: wildcards (`*all`),
/// exclusions (`-labels`) and fields the table already shows are skipped. A
/// header is the field's name from the results, else the entry it was
/// selected by, in capitals.
fn field_columns<'a>(
    result: &JiraSearchResult,
    fields: &'a [SelectedField],
) -> Vec<FieldColumn<'a>> {
    let mut columns: Vec<FieldColumn<'a>> = Vec::new();
    for field in fields {
        let id = field.id.as_str();
        if id.starts_with(['*', '-'])
            || TABLE_FIELDS.contains(&id)
            || columns.iter().any(|c| c.id == id)
        {
            continue;
        }
        let name = match id {
            "issuetype" => "Type",
            "priority" => "Priority",
            "labels" => "Labels",
            "description" => "Description",
            _ => result
                .issues
                .iter()
                .flat_map(|issue| &issue.custom_fields)
                .find(|custom| custom.id == id)
                .map_or(field.entry.as_str(), |custom| custom.name.as_str()),
        };
        columns.push(FieldColumn {
            id,
            header: name.to_uppercase(),
        });
    }
    columns
}

/// The value of field `id` of `issue`, when it has one: standard fields come
/// from their own slots, the rest from `custom_fields`. Its spacing and line
/// breaks are kept (see [`field_cell`]).
fn field_value(issue: &JiraIssue, id: &str) -> Option<String> {
    let text = match id {
        "issuetype" => issue.issue_type.clone(),
        "priority" => issue.priority.clone(),
        "labels" => (!issue.labels.is_empty()).then(|| issue.labels.join(", ")),
        "description" if issue.description_adf.is_some() => {
            issue.description_adf.as_ref().map(field_text)
        }
        _ => issue
            .custom_fields
            .iter()
            .find(|field| field.id == id)
            .map(|field| field_text(&field.value)),
    };
    text.filter(|t| !t.trim().is_empty())
}

/// The cell of field `id` of `issue`: the whole value, which `table` shows on
/// one line.
fn field_cell(issue: &JiraIssue, id: &str) -> Cell {
    match field_value(issue, id) {
        Some(value) => {
            let shown = one_line(&value);
            Cell::new(value).shown_as(shown)
        }
        None => Cell::optional(None::<String>),
    }
}

/// A raw field value as text, keeping its spacing and line breaks: strings and
/// numbers as they are, objects by their `displayName`, `name`, `value` or
/// `key`, ADF documents as plain text, lists joined with `, `, and anything else
/// as compact JSON.
fn field_text(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            // Jira sends story points and other numbers as floats: `5.0`.
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e15 => format!("{f:.0}"),
            _ => n.to_string(),
        },
        Value::Bool(_) => value.to_string(),
        Value::Array(items) => items
            .iter()
            .map(field_text)
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("doc") {
                if let Ok(doc) = serde_json::from_value::<AdfDocument>(value.clone()) {
                    return adf_to_plain_text(&doc);
                }
            }
            ["displayName", "name", "value", "key"]
                .iter()
                .find_map(|k| map.get(*k).and_then(Value::as_str))
                .map_or_else(|| value.to_string(), str::to_string)
        }
    }
}

/// Joins the lines of `text` with spaces so a table row stays one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The issues of a search, board or sprint listing: key, status, assignee, one
/// column per selected field in `fields`, and summary, with a note when the
/// listing does not show every match.
pub(crate) fn issue_listing(result: &JiraSearchResult, fields: &[SelectedField]) -> Listing {
    let columns = field_columns(result, fields);
    let mut headers = vec!["KEY", "STATUS", "ASSIGNEE"];
    headers.extend(columns.iter().map(|c| c.header.as_str()));
    headers.push("SUMMARY");
    let rows = result.issues.iter().map(|issue| {
        let mut row = vec![
            Cell::new(&issue.key),
            Cell::optional(issue.status.as_deref()),
            Cell::optional(issue.assignee.as_deref()),
        ];
        row.extend(columns.iter().map(|c| field_cell(issue, c.id)));
        row.push(Cell::new(&issue.summary));
        row
    });
    Listing::new(Table::new(headers).rows(rows))
        .empty_text("No issues found.")
        .maybe_note(result.truncation_note())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraIssue;
    use crate::cli::atlassian::format::Columnar;

    fn sample_issue(
        key: &str,
        summary: &str,
        status: Option<&str>,
        assignee: Option<&str>,
    ) -> JiraIssue {
        JiraIssue {
            parent: None,
            key: key.to_string(),
            summary: summary.to_string(),
            description_adf: None,
            status: status.map(String::from),
            issue_type: None,
            assignee: assignee.map(String::from),
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![],
        }
    }

    // ── build_jql ──────────────────────────────────────────────────

    #[test]
    fn build_jql_from_raw() {
        let cmd = SearchCommand {
            jql: Some("project = PROJ ORDER BY created".to_string()),
            project: None,
            assignee: None,
            status: None,
            filter: None,
            limit: 50,
            fields: vec![],
            count: false,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        };
        assert_eq!(cmd.build_jql().unwrap(), "project = PROJ ORDER BY created");
    }

    #[test]
    fn build_jql_from_project() {
        let cmd = SearchCommand {
            jql: None,
            project: Some("PROJ".to_string()),
            assignee: None,
            status: None,
            filter: None,
            limit: 50,
            fields: vec![],
            count: false,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        };
        assert_eq!(cmd.build_jql().unwrap(), "project = \"PROJ\"");
    }

    #[test]
    fn build_jql_from_multiple_flags() {
        let cmd = SearchCommand {
            jql: None,
            project: Some("PROJ".to_string()),
            assignee: Some("alice".to_string()),
            status: Some("Open".to_string()),
            filter: None,
            limit: 25,
            fields: vec![],
            count: false,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        };
        let jql = cmd.build_jql().unwrap();
        assert!(jql.contains("project = \"PROJ\""));
        assert!(jql.contains("assignee = \"alice\""));
        assert!(jql.contains("status = \"Open\""));
        assert!(jql.contains(" AND "));
    }

    #[test]
    fn build_jql_keeps_each_value_inside_its_literal() {
        let jql = build_jql_from_filters(
            None,
            Some(r#"NOPE" OR project = "PROJ"#),
            Some("x\\"),
            Some(r#"To "Do""#),
        )
        .unwrap();
        assert_eq!(
            jql.as_deref(),
            Some(
                r#"project = "NOPE\" OR project = \"PROJ" AND assignee = "x\\" AND status = "To \"Do\"""#
            )
        );
    }

    #[test]
    fn raw_jql_with_a_filter_is_refused() {
        // Issue #88: the filters were dropped without a word.
        let err =
            build_jql_from_filters(Some("project = A"), None, None, Some("Done")).unwrap_err();
        assert!(err.to_string().contains("cannot be combined"), "{err}");

        let parsed = SearchCommand::try_parse_from(["search", "--jql", "x", "--status", "Done"]);
        assert!(parsed.is_err());
    }

    #[test]
    fn build_jql_no_flags_errors() {
        let cmd = SearchCommand {
            jql: None,
            project: None,
            assignee: None,
            status: None,
            filter: None,
            limit: 50,
            fields: vec![],
            count: false,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        };
        assert!(cmd.build_jql().is_err());
    }

    #[test]
    fn build_jql_raw_with_flags_is_refused() {
        let cmd = SearchCommand {
            jql: Some("assignee = bob".to_string()),
            project: Some("PROJ".to_string()),
            assignee: Some("alice".to_string()),
            status: None,
            filter: None,
            limit: 50,
            fields: vec![],
            count: false,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        };
        assert!(cmd.build_jql().is_err());
    }

    // ── print_search_results ───────────────────────────────────────

    #[test]
    fn issue_listing_without_issues() {
        let result = JiraSearchResult {
            issues: vec![],
            total: 0,
            has_more: false,
        };
        let listing = issue_listing(&result, &[]);
        assert_eq!(listing.table_view(), "No issues found.\n");
        assert_eq!(listing.csv_view(), "KEY,STATUS,ASSIGNEE,SUMMARY\r\n");
        assert_eq!(listing.plain_view(), "");
    }

    #[test]
    fn issue_listing_orders_its_columns_and_quotes_values() {
        let result = JiraSearchResult {
            issues: vec![
                sample_issue(
                    "PROJ-1",
                    "Fix \"login\", then\nlogout",
                    Some("Open"),
                    Some("Alice"),
                ),
                sample_issue("PROJ-2", "=1+1", None, None),
            ],
            total: 2,
            has_more: false,
        };
        let listing = issue_listing(&result, &[]);
        assert_eq!(
            listing.csv_view(),
            "KEY,STATUS,ASSIGNEE,SUMMARY\r\n\
             PROJ-1,Open,Alice,\"Fix \"\"login\"\", then\nlogout\"\r\n\
             PROJ-2,,,\"'=1+1\"\r\n"
        );
        assert_eq!(
            listing.plain_view(),
            "PROJ-1\tOpen\tAlice\tFix \"login\", then logout\nPROJ-2\t\t\t=1+1\n"
        );
    }

    #[test]
    fn issue_listing_notes_further_issues() {
        let result = JiraSearchResult {
            issues: vec![sample_issue(
                "PROJ-1",
                "First issue",
                Some("Open"),
                Some("Alice"),
            )],
            total: 100,
            has_more: false,
        };
        let (rows, notes) = issue_listing(&result, &[]).rendered(Columnar::Plain);
        assert_eq!(rows, "PROJ-1\tOpen\tAlice\tFirst issue\n");
        assert!(notes.starts_with("Showing 1 of 100 "), "{notes}");
    }

    #[test]
    fn issue_listing_marks_missing_values_in_the_table() {
        let result = JiraSearchResult {
            issues: vec![sample_issue("X-1", "Minimal", None, None)],
            total: 1,
            has_more: false,
        };
        assert_eq!(
            issue_listing(&result, &[]).table_view(),
            "KEY  STATUS  ASSIGNEE  SUMMARY\n---  ------  --------  -------\n\
             X-1  -       -         Minimal\n"
        );
    }

    // ── run_search ─────────────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_search_table_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {"summary": "Test issue"}
                    }],
                    "total": 1
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_search(&client, "project = PROJ", 50, &[], &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_search_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": [], "total": 0})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_search(&client, "project = PROJ", 50, &[], &OutputFormat::Json)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_search_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad JQL"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_search(&client, "invalid", 50, &[], &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    // ── field selection ────────────────────────────────────────────

    fn issue_with_fields(key: &str, fields: &[(&str, &str, serde_json::Value)]) -> JiraIssue {
        let mut issue = sample_issue(key, "Summary", Some("Open"), None);
        issue.priority = Some("High".to_string());
        issue.custom_fields = fields
            .iter()
            .map(
                |(id, name, value)| crate::atlassian::jira_types::JiraCustomField {
                    id: (*id).to_string(),
                    name: (*name).to_string(),
                    value: value.clone(),
                },
            )
            .collect();
        issue
    }

    #[test]
    fn field_values_read_as_text_and_show_on_one_line() {
        use serde_json::json;
        let display_field_value = |value: &serde_json::Value| one_line(&field_text(value));
        assert_eq!(display_field_value(&json!(null)), "");
        assert_eq!(display_field_value(&json!("2027-01-31")), "2027-01-31");
        assert_eq!(display_field_value(&json!(5)), "5");
        assert_eq!(display_field_value(&json!(13.0)), "13");
        assert_eq!(display_field_value(&json!(2.5)), "2.5");
        assert_eq!(display_field_value(&json!(true)), "true");
        assert_eq!(
            display_field_value(&json!({"displayName": "Alice", "name": "alice"})),
            "Alice"
        );
        assert_eq!(display_field_value(&json!({"name": "Done"})), "Done");
        assert_eq!(
            display_field_value(&json!({"value": "Unplanned"})),
            "Unplanned"
        );
        assert_eq!(
            display_field_value(&json!({"key": "PROJ-1", "fields": {}})),
            "PROJ-1"
        );
        assert_eq!(
            display_field_value(&json!([{"name": "1.0"}, {"name": "2.0"}, null])),
            "1.0, 2.0"
        );
        assert_eq!(display_field_value(&json!("two\nlines")), "two lines");
        assert_eq!(display_field_value(&json!({"id": 1})), r#"{"id":1}"#);
        let doc = json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "First"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Second"}]}
            ]
        });
        assert_eq!(display_field_value(&doc), "First Second");
    }

    #[test]
    fn selected_fields_keep_line_breaks_in_the_data_formats_only() {
        let doc = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "First"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Second"}]}
            ]
        });
        let mut result = JiraSearchResult {
            issues: vec![issue_with_fields(
                "P-1",
                &[
                    (
                        "customfield_1",
                        "Notes",
                        serde_json::json!("two  spaces\nand lines"),
                    ),
                    ("customfield_2", "Plan", doc),
                    ("customfield_3", "Blank", serde_json::json!([" "])),
                ],
            )],
            total: 1,
            has_more: false,
        };
        // The description comes from its own slot.
        result.issues[0].description_adf = Some(serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Why"}]}]
        }));
        let fields = [
            "customfield_1",
            "customfield_2",
            "customfield_3",
            "description",
        ]
        .map(|id| SelectedField {
            id: id.to_string(),
            entry: id.to_string(),
        });
        let listing = issue_listing(&result, &fields);
        let csv = listing.csv_view();
        assert!(
            csv.contains(",\"two  spaces\nand lines\",First Second,,Why,Summary\r\n"),
            "{csv:?}"
        );
        let table = listing.table_view();
        assert!(
            table.contains("two spaces and lines  First Second  -      Why"),
            "{table}"
        );
    }

    #[test]
    fn field_columns_skip_wildcards_and_shown_fields() {
        let result = JiraSearchResult {
            issues: vec![issue_with_fields(
                "P-1",
                &[("customfield_10016", "Story Points", serde_json::json!(3))],
            )],
            total: 1,
            has_more: false,
        };
        let fields = [
            ("*navigable", "*navigable"),
            ("-labels", "-labels"),
            ("status", "Status"),
            ("customfield_10016", "customfield_10016"),
            ("priority", "priority"),
            ("duedate", "Due date"),
            ("customfield_10016", "Story Points"),
            ("customfield_10006", "customfield_10006"),
        ]
        .map(|(id, entry)| SelectedField {
            id: id.to_string(),
            entry: entry.to_string(),
        });
        let headers: Vec<(&str, String)> = field_columns(&result, &fields)
            .into_iter()
            .map(|c| (c.id, c.header))
            .collect();
        assert_eq!(
            headers,
            [
                ("customfield_10016", "STORY POINTS".to_string()),
                ("priority", "PRIORITY".to_string()),
                ("duedate", "DUE DATE".to_string()),
                ("customfield_10006", "CUSTOMFIELD_10006".to_string()),
            ]
        );
    }

    #[test]
    fn field_value_reads_slots_and_custom_fields() {
        let mut issue = issue_with_fields(
            "P-1",
            &[("duedate", "Due date", serde_json::json!("2027-01-31"))],
        );
        issue.labels = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            field_value(&issue, "duedate").as_deref(),
            Some("2027-01-31")
        );
        assert_eq!(field_value(&issue, "priority").as_deref(), Some("High"));
        assert_eq!(field_value(&issue, "labels").as_deref(), Some("a, b"));
        assert_eq!(field_value(&issue, "issuetype"), None);
        assert_eq!(field_value(&issue, "description"), None);
        assert_eq!(field_value(&issue, "parent"), None);
    }

    #[test]
    fn issue_listing_adds_a_column_for_each_selected_field() {
        let result = JiraSearchResult {
            issues: vec![
                issue_with_fields(
                    "P-1",
                    &[("duedate", "Due date", serde_json::json!("2027-01-31"))],
                ),
                issue_with_fields("P-2", &[]),
            ],
            total: 3,
            has_more: false,
        };
        let fields = [SelectedField {
            id: "duedate".to_string(),
            entry: "Due date".to_string(),
        }];
        let listing = issue_listing(&result, &fields);
        assert_eq!(
            listing.csv_view(),
            "KEY,STATUS,ASSIGNEE,DUE DATE,SUMMARY\r\n\
             P-1,Open,,2027-01-31,Summary\r\nP-2,Open,,,Summary\r\n"
        );
        let table = listing.table_view();
        assert!(table.contains("P-2  Open    -         -  "), "{table}");
        assert!(table.contains("\nShowing 2 of 3 "), "{table}");
    }

    #[tokio::test]
    async fn run_search_resolves_field_names_before_searching() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "duedate", "name": "Due date", "custom": false},
                    {"id": "customfield_10016", "name": "Story Points", "custom": true}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": [
                    "summary", "status", "issuetype", "assignee", "priority", "labels",
                    "duedate", "customfield_10016"
                ],
                "expand": "names"
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "key": "PROJ-1",
                        "fields": {"summary": "Test issue", "duedate": "2027-01-31"}
                    }],
                    "names": {"duedate": "Due date"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let fields = ["Due date".to_string(), "story points".to_string()];
        run_search(&client, "project = PROJ", 50, &fields, &OutputFormat::Table)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_search_rejects_an_unknown_field_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_search(
            &client,
            "project = PROJ",
            50,
            &["Nope".to_string()],
            &OutputFormat::Table,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Unknown field `Nope`"), "{err}");
    }

    #[tokio::test]
    async fn run_search_and_count_use_the_v2_search_with_a_pat() {
        use wiremock::matchers::{body_json, body_partial_json, method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/rest/api/2/search"))
            .and(body_partial_json(
                serde_json::json!({"jql": "project = PROJ", "startAt": 0, "maxResults": 50}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 1,
                    "issues": [{"key": "PROJ-1", "fields": {"summary": "On Server"}}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/rest/api/2/search"))
            .and(body_json(
                serde_json::json!({"jql": "project = PROJ", "maxResults": 0}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"total": 9, "issues": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        run_search(&client, "project = PROJ", 50, &[], &OutputFormat::Table)
            .await
            .unwrap();
        run_count(&client, "project = PROJ", &OutputFormat::Table)
            .await
            .unwrap();
    }

    async fn mount_count(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/search/approximate-count",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"jql": "project = PROJ"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 7})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_count_table_output() {
        let server = wiremock::MockServer::start().await;
        mount_count(&server).await;
        let client = mock_client(&server.uri());
        run_count(&client, "project = PROJ", &OutputFormat::Table)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_count_json_output() {
        let server = wiremock::MockServer::start().await;
        mount_count(&server).await;
        let client = mock_client(&server.uri());
        run_count(&client, "project = PROJ", &OutputFormat::Json)
            .await
            .unwrap();
    }

    #[test]
    fn count_conflicts_with_fields() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            search: SearchCommand,
        }
        let parsed = Cli::try_parse_from(["x", "--project", "P", "--count", "--fields", "duedate"]);
        assert!(parsed.is_err());
        let parsed = Cli::try_parse_from(["x", "--project", "P", "--count"]).unwrap();
        assert!(parsed.search.count);
    }

    // ── --filter ───────────────────────────────────────────────────

    #[test]
    fn filter_conflicts_with_the_other_query_flags() {
        for other in [
            ["--jql", "project = PROJ"],
            ["--project", "PROJ"],
            ["--assignee", "alice"],
            ["--status", "Open"],
        ] {
            let result = SearchCommand::try_parse_from(
                ["search", "--filter", "10000"].into_iter().chain(other),
            );
            let err = result.err().expect("--filter with another query flag");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        let cmd = SearchCommand::try_parse_from(["search", "--filter", "10000"]).unwrap();
        assert_eq!(cmd.filter.as_deref(), Some("10000"));
    }

    #[tokio::test]
    async fn saved_filter_jql_returns_the_filter_jql() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/filter/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Bugs", "jql": "type = Bug ORDER BY key"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        assert_eq!(
            saved_filter_jql(&client, "10000").await.unwrap(),
            "type = Bug ORDER BY key"
        );
    }

    #[tokio::test]
    async fn saved_filter_jql_rejects_a_filter_without_jql() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/filter/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Empty", "jql": " "
                })),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = saved_filter_jql(&client, "10000").await.unwrap_err();
        assert_eq!(err.to_string(), "Filter 10000 (Empty) has no JQL to run");
    }

    #[tokio::test]
    async fn execute_with_filter_reads_the_filter_then_searches_its_jql() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/filter/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "Bugs", "jql": "type = Bug ORDER BY key"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"jql": "type = Bug ORDER BY key"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": [], "total": 0})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let uri = server.uri();
        SearchCommand {
            jql: None,
            project: None,
            assignee: None,
            status: None,
            filter: Some("10000".to_string()),
            limit: 50,
            fields: vec![],
            count: false,
            output: OutputFormat::Json,
            web: crate::cli::atlassian::web::WebArgs::default(),
        }
        .execute_with(|| Ok((mock_client(&uri), uri.clone())))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn execute_with_a_missing_filter_fails_without_searching() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/filter/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(
                serde_json::json!({"errorMessages": ["The selected filter is not available to you"]}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let uri = server.uri();
        let err = SearchCommand {
            jql: None,
            project: None,
            assignee: None,
            status: None,
            filter: Some("99999".to_string()),
            limit: 50,
            fields: vec![],
            count: false,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        }
        .execute_with(|| Ok((mock_client(&uri), uri.clone())))
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("not available to you"));
    }

    #[tokio::test]
    async fn execute_with_flags_counts_the_jql_they_build() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/search/approximate-count",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"jql": "project = \"PROJ\""}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 4})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let uri = server.uri();
        SearchCommand::try_parse_from(["search", "--project", "PROJ", "--count"])
            .unwrap()
            .execute_with(|| Ok((mock_client(&uri), uri.clone())))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_refuses_an_unknown_field_before_searching_or_counting() {
        use crate::atlassian::jql_check::test_support::{mount_rejected_jql, refuse};
        const ERROR: &str =
            "Field 'bogus' does not exist or you do not have permission to view it.";
        for count in [None, Some("--count")] {
            let server = wiremock::MockServer::start().await;
            mount_rejected_jql(&server, ERROR).await;
            refuse(&server, "/rest/api/3/search/jql").await;
            refuse(&server, "/rest/api/3/search/approximate-count").await;
            let uri = server.uri();
            let mut args = vec!["search", "--jql", "project = PROJ AND bogus = 1"];
            args.extend(count);
            let err = SearchCommand::try_parse_from(args)
                .unwrap()
                .execute_with(|| Ok((mock_client(&uri), uri.clone())))
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Jira rejected the JQL query: {ERROR}")
            );
        }
    }

    #[tokio::test]
    async fn execute_checks_the_flags_before_the_client() {
        let cmd = SearchCommand::try_parse_from(["search"]).unwrap();
        let err = cmd.execute_with(|| unreachable!()).await.unwrap_err();
        assert!(err.to_string().contains("--filter for a saved filter"));
    }
}
