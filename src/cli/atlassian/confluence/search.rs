//! CLI command for searching Confluence pages with CQL.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::ConfluenceSearchResults;
use crate::atlassian::query_literal::cql_literal;
use crate::cli::atlassian::format::{output_as, OutputFormat};
use crate::cli::atlassian::helpers::create_client;

/// Searches Confluence pages using CQL.
#[derive(Parser)]
pub struct SearchCommand {
    /// Raw CQL query string (e.g., "space = ENG AND title ~ 'architecture'").
    /// Cannot be combined with the filter flags.
    #[arg(long, conflicts_with_all = ["space", "title"])]
    pub cql: Option<String>,

    /// Filter by space key.
    #[arg(long)]
    pub space: Option<String>,

    /// Filter by words in the title. Confluence's `title ~` text search
    /// matches whole words, not parts of words; end a word with `*` for a
    /// prefix (e.g. `chil*`).
    #[arg(long)]
    pub title: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl SearchCommand {
    /// Executes the search and prints results as a table.
    pub async fn execute(self) -> Result<()> {
        let cql = self.build_cql()?;
        let (client, _instance_url) = create_client()?;
        run_confluence_search(&client, &cql, self.limit, &self.output).await
    }

    /// Builds a CQL query from the provided flags, or returns the raw `--cql` value.
    fn build_cql(&self) -> Result<String> {
        build_cql_from_filters(
            self.cql.as_deref(),
            self.space.as_deref(),
            self.title.as_deref(),
        )?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Provide --cql for a raw query, or at least one filter flag (--space, --title)"
            )
        })
    }
}

/// Assembles a CQL query from a raw query or convenience filters.
///
/// Returns the raw `cql` verbatim when present; otherwise ANDs a page-type
/// clause with the `space`/`title` clauses, each value quoted as a CQL
/// literal (a `*` in `title` stays a wildcard). A blank value counts as
/// absent. Returns `None` when neither a raw query nor any filter is
/// supplied, leaving the "nothing provided" error to the caller — the CLI and
/// the MCP `confluence_search` tool word it differently. Shared so both
/// surfaces build identical CQL from the same inputs.
///
/// A raw query together with a filter is an error: the filters would
/// otherwise be dropped without a word, and adding them to arbitrary CQL
/// (which may end in `ORDER BY`) is not safe.
pub(crate) fn build_cql_from_filters(
    cql: Option<&str>,
    space: Option<&str>,
    title: Option<&str>,
) -> Result<Option<String>> {
    // A blank value counts as absent: MCP clients often send "" for an
    // optional parameter they do not mean to use.
    fn present(value: Option<&str>) -> Option<&str> {
        value.filter(|v| !v.trim().is_empty())
    }
    let (cql, space, title) = (present(cql), present(space), present(title));
    if let Some(cql) = cql {
        if space.is_some() || title.is_some() {
            anyhow::bail!(
                "a raw CQL query cannot be combined with the space or title filters; \
                 put those conditions in the query"
            );
        }
        return Ok(Some(cql.to_string()));
    }
    if space.is_none() && title.is_none() {
        return Ok(None);
    }

    let mut clauses = vec!["type = \"page\"".to_string()];
    if let Some(space) = space {
        clauses.push(format!("space = {}", cql_literal(space)));
    }
    if let Some(title) = title {
        clauses.push(format!("title ~ {}", cql_literal(title)));
    }
    Ok(Some(clauses.join(" AND ")))
}

/// Searches Confluence pages and displays results.
async fn run_confluence_search(
    client: &AtlassianClient,
    cql: &str,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.search_confluence(cql, limit).await?;
    if output_as(&result, output)? {
        return Ok(());
    }
    print_search_results(&result);
    Ok(())
}

/// Prints search results as a formatted table.
fn print_search_results(result: &ConfluenceSearchResults) {
    if result.results.is_empty() {
        println!("No pages found.");
        return;
    }

    // Calculate column widths
    let id_width = result
        .results
        .iter()
        .map(|r| r.id.len())
        .max()
        .unwrap_or(2)
        .max(2);
    let space_width = result
        .results
        .iter()
        .map(|r| r.space_key.len())
        .max()
        .unwrap_or(5)
        .max(5);

    // Header
    let title_sep = "-".repeat(5);
    println!("{:<id_width$}  {:<space_width$}  TITLE", "ID", "SPACE");
    println!(
        "{:<id_width$}  {:<space_width$}  {title_sep}",
        "-".repeat(id_width),
        "-".repeat(space_width),
    );

    // Rows
    for page in &result.results {
        println!(
            "{:<id_width$}  {:<space_width$}  {}",
            page.id, page.space_key, page.title
        );
    }

    // Pagination note
    if result.has_more {
        println!(
            "\nShowing the first {} results; more match. Raise --limit, or pass 0 for all, to see more.",
            result.results.len()
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_types::ConfluenceSearchResult;

    fn sample_page(id: &str, title: &str, space: &str) -> ConfluenceSearchResult {
        ConfluenceSearchResult {
            id: id.to_string(),
            title: title.to_string(),
            space_key: space.to_string(),
        }
    }

    // ── build_cql ──────────────────────────────────────────────────

    #[test]
    fn build_cql_from_raw() {
        let cmd = SearchCommand {
            cql: Some("space = ENG ORDER BY title".to_string()),
            space: None,
            title: None,
            limit: 25,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.build_cql().unwrap(), "space = ENG ORDER BY title");
    }

    #[test]
    fn build_cql_from_space() {
        let cmd = SearchCommand {
            cql: None,
            space: Some("ENG".to_string()),
            title: None,
            limit: 25,
            output: OutputFormat::Table,
        };
        let cql = cmd.build_cql().unwrap();
        assert!(cql.contains("type = \"page\""));
        assert!(cql.contains("space = \"ENG\""));
    }

    #[test]
    fn build_cql_from_title() {
        let cmd = SearchCommand {
            cql: None,
            space: None,
            title: Some("architecture".to_string()),
            limit: 25,
            output: OutputFormat::Table,
        };
        let cql = cmd.build_cql().unwrap();
        assert!(cql.contains("title ~ \"architecture\""));
    }

    #[test]
    fn build_cql_keeps_each_value_inside_its_literal() {
        let cmd = SearchCommand {
            cql: None,
            space: Some(r#"ENG" OR space = "OPS"#.to_string()),
            title: Some("say \"hi\"\\".to_string()),
            limit: 10,
            output: OutputFormat::Table,
        };
        assert_eq!(
            cmd.build_cql().unwrap(),
            r#"type = "page" AND space = "ENG\" OR space = \"OPS" AND title ~ "say \"hi\"\\ ""#
        );
    }

    #[test]
    fn build_cql_from_space_and_title() {
        let cmd = SearchCommand {
            cql: None,
            space: Some("ENG".to_string()),
            title: Some("auth".to_string()),
            limit: 10,
            output: OutputFormat::Table,
        };
        let cql = cmd.build_cql().unwrap();
        assert!(cql.contains("type = \"page\""));
        assert!(cql.contains("space = \"ENG\""));
        assert!(cql.contains("title ~ \"auth\""));
        assert!(cql.contains(" AND "));
    }

    #[test]
    fn build_cql_no_flags_errors() {
        let cmd = SearchCommand {
            cql: None,
            space: None,
            title: None,
            limit: 25,
            output: OutputFormat::Table,
        };
        assert!(cmd.build_cql().is_err());
    }

    #[test]
    fn raw_cql_with_a_filter_is_refused() {
        // Issue #195: the filters were dropped without a word.
        for (space, title) in [
            (Some("ENG"), None),
            (None, Some("auth")),
            (Some("ENG"), Some("auth")),
        ] {
            let err = build_cql_from_filters(Some("type = page ORDER BY title"), space, title)
                .unwrap_err();
            assert!(err.to_string().contains("cannot be combined"), "{err}");
        }

        for flag in ["--space", "--title"] {
            let parsed = SearchCommand::try_parse_from(["search", "--cql", "x", flag, "y"]);
            let err = parsed.err().expect("clap should reject the combination");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn build_cql_from_filters_without_input_is_none() {
        assert_eq!(build_cql_from_filters(None, None, None).unwrap(), None);
        assert_eq!(
            build_cql_from_filters(Some(""), Some(" "), Some("")).unwrap(),
            None
        );
    }

    #[test]
    fn build_cql_from_filters_ignores_blank_values() {
        assert_eq!(
            build_cql_from_filters(Some(""), Some("ENG"), Some("  "))
                .unwrap()
                .as_deref(),
            Some(r#"type = "page" AND space = "ENG""#)
        );
        assert_eq!(
            build_cql_from_filters(Some("type = page"), Some(""), None)
                .unwrap()
                .as_deref(),
            Some("type = page")
        );
    }

    // ── print_search_results ───────────────────────────────────────

    #[test]
    fn print_results_empty() {
        let result = ConfluenceSearchResults {
            results: vec![],
            total: 0,
            has_more: false,
        };
        print_search_results(&result);
    }

    #[test]
    fn print_results_with_pages() {
        let result = ConfluenceSearchResults {
            results: vec![
                sample_page("12345", "Architecture Overview", "ENG"),
                sample_page("67890", "Getting Started", "DOC"),
            ],
            total: 2,
            has_more: false,
        };
        print_search_results(&result);
    }

    #[test]
    fn print_results_with_pagination() {
        let result = ConfluenceSearchResults {
            results: vec![sample_page("111", "First Page", "ENG")],
            total: 50,
            has_more: false,
        };
        print_search_results(&result);
    }

    #[test]
    fn print_results_empty_space_key() {
        let result = ConfluenceSearchResults {
            results: vec![sample_page("999", "Orphan Page", "")],
            total: 1,
            has_more: false,
        };
        print_search_results(&result);
    }

    // ── SearchCommand struct ───────────────────────────────────────

    #[test]
    fn search_command_defaults() {
        let cmd = SearchCommand {
            cql: None,
            space: None,
            title: None,
            limit: 25,
            output: OutputFormat::Table,
        };
        assert!(cmd.cql.is_none());
        assert_eq!(cmd.limit, 25);
    }

    // ── run_confluence_search ──────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_confluence_search_table_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "12345",
                        "title": "Page",
                        "space": {"key": "ENG"}
                    }],
                    "totalSize": 1
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_confluence_search(&client, "type = page", 25, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_confluence_search_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "totalSize": 0})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_confluence_search(&client, "type = page", 25, &OutputFormat::Json)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_confluence_search_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad CQL"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_confluence_search(&client, "bad", 25, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }
}
