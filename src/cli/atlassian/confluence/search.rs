//! CLI command for searching Confluence with CQL.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{ConfluenceSearchResults, SearchExcerpt};
use crate::atlassian::query_literal::cql_literal;
use crate::cli::atlassian::format::{output_as, OutputFormat};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::web::{self, WebArgs};

/// Searches Confluence using CQL.
#[derive(Parser)]
pub struct SearchCommand {
    /// Raw CQL query string (e.g., "space = ENG AND title ~ 'architecture'").
    /// Cannot be combined with the filter flags.
    #[arg(long, conflicts_with_all = ["space", "title", "text", "types"])]
    pub cql: Option<String>,

    /// Filter by space key. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Filter by words in the title. Confluence's `title ~` text search
    /// matches whole words, not parts of words; end a word with `*` for a
    /// prefix (e.g. `chil*`).
    #[arg(long)]
    pub title: Option<String>,

    /// Filter by words anywhere in the title, body or labels (Confluence's
    /// `text ~` full-text search).
    #[arg(long)]
    pub text: Option<String>,

    /// Content types to find, comma-separated (e.g. `page,blogpost`; also
    /// `attachment`, `comment`, `folder`, `space`). Default: `page`.
    #[arg(long = "type", value_delimiter = ',', value_name = "TYPE")]
    pub types: Vec<String>,

    /// Excerpt shown with each hit: the text around the match, the start of
    /// the indexed text, or none.
    #[arg(long, value_enum, default_value_t = SearchExcerpt::Highlight, conflicts_with_all = ["web", "print"])]
    pub excerpt: SearchExcerpt,

    /// Maximum number of results, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25, conflicts_with_all = ["web", "print"])]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table, conflicts_with_all = ["web", "print"])]
    pub output: OutputFormat,

    /// `--web` and `--print`: opens the search in Confluence instead.
    #[command(flatten)]
    pub web: WebArgs,
}

impl SearchCommand {
    /// Executes the search and prints results as a table.
    pub async fn execute(self) -> Result<()> {
        let cql = self.build_cql()?;
        let (client, instance_url) = create_client()?;
        if self.web.web {
            let url = web::cql_search_url(&instance_url, client.auth_mode(), &cql);
            return web::open_url(&url, self.web.print);
        }
        run_confluence_search(&client, &cql, self.limit, self.excerpt, &self.output).await
    }

    /// Builds a CQL query from the provided flags, or returns the raw `--cql` value.
    fn build_cql(&self) -> Result<String> {
        build_cql_from_filters(
            self.cql.as_deref(),
            SearchFilters {
                space: self.space.as_deref(),
                title: self.title.as_deref(),
                text: self.text.as_deref(),
                types: &self.types,
            },
        )?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Provide --cql for a raw query, or at least one filter flag \
                 (--space, --title, --text, --type)"
            )
        })
    }
}

/// The convenience filters of a Confluence search, ANDed together.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SearchFilters<'a> {
    /// Space key.
    pub(crate) space: Option<&'a str>,
    /// Words in the title (`title ~`).
    pub(crate) title: Option<&'a str>,
    /// Words anywhere in the content (`text ~`).
    pub(crate) text: Option<&'a str>,
    /// Content types; none means pages.
    pub(crate) types: &'a [String],
}

/// Assembles a CQL query from a raw query or convenience filters.
///
/// Returns the raw `cql` verbatim when present; otherwise ANDs a type clause
/// (pages unless `types` names others) with the `space`/`title`/`text`
/// clauses, each value quoted as a CQL literal (a `*` in `title` or `text`
/// stays a wildcard). A blank value counts as absent. Returns `None` when
/// neither a raw query nor any filter is supplied, leaving the "nothing
/// provided" error to the caller — the CLI and the MCP `confluence_search`
/// tool word it differently. Shared so both surfaces build identical CQL
/// from the same inputs.
///
/// A raw query together with a filter is an error: the filters would
/// otherwise be dropped without a word, and adding them to arbitrary CQL
/// (which may end in `ORDER BY`) is not safe.
pub(crate) fn build_cql_from_filters(
    cql: Option<&str>,
    filters: SearchFilters<'_>,
) -> Result<Option<String>> {
    // A blank value counts as absent: MCP clients often send "" for an
    // optional parameter they do not mean to use.
    fn present(value: Option<&str>) -> Option<&str> {
        value.filter(|v| !v.trim().is_empty())
    }
    let (cql, space, title, text) = (
        present(cql),
        present(filters.space),
        present(filters.title),
        present(filters.text),
    );
    // Split on commas here too, so the MCP tool's `["page,blogpost"]`
    // means what `--type page,blogpost` does.
    let types: Vec<&str> = filters
        .types
        .iter()
        .flat_map(|t| t.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    let any_filter = space.is_some() || title.is_some() || text.is_some() || !types.is_empty();
    if let Some(cql) = cql {
        if any_filter {
            anyhow::bail!(
                "a raw CQL query cannot be combined with the space, title, text or type \
                 filters; put those conditions in the query"
            );
        }
        return Ok(Some(cql.to_string()));
    }
    if !any_filter {
        return Ok(None);
    }

    let type_clause = match types.as_slice() {
        [] => "type = \"page\"".to_string(),
        [one] => format!("type = {}", cql_literal(one)),
        many => format!(
            "type IN ({})",
            many.iter()
                .map(|t| cql_literal(t))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let mut clauses = vec![type_clause];
    if let Some(space) = space {
        clauses.push(format!("space = {}", cql_literal(space)));
    }
    if let Some(title) = title {
        clauses.push(format!("title ~ {}", cql_literal(title)));
    }
    if let Some(text) = text {
        clauses.push(format!("text ~ {}", cql_literal(text)));
    }
    Ok(Some(clauses.join(" AND ")))
}

/// Searches Confluence and displays results.
async fn run_confluence_search(
    client: &AtlassianClient,
    cql: &str,
    limit: u32,
    excerpt: SearchExcerpt,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.search_confluence(cql, limit, excerpt).await?;
    if output_as(&result, output)? {
        return Ok(());
    }
    print_search_results(&result);
    Ok(())
}

/// Longest excerpt the table shows, in characters.
const TABLE_EXCERPT_CHARS: usize = 200;

/// An excerpt on one line, cut to [`TABLE_EXCERPT_CHARS`].
fn table_excerpt(excerpt: &str) -> String {
    let line = excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > TABLE_EXCERPT_CHARS {
        let cut: String = line.chars().take(TABLE_EXCERPT_CHARS).collect();
        format!("{}…", cut.trim_end())
    } else {
        line
    }
}

/// Prints search results as a formatted table, each excerpt on an indented
/// line under its hit.
fn print_search_results(result: &ConfluenceSearchResults) {
    if result.results.is_empty() {
        println!("No results found.");
        return;
    }

    let width =
        |field: fn(&crate::atlassian::confluence_types::ConfluenceSearchResult) -> usize,
         header: &str| {
            result
                .results
                .iter()
                .map(field)
                .max()
                .unwrap_or(0)
                .max(header.len())
        };
    let id_width = width(|r| r.id.chars().count(), "ID");
    let type_width = width(|r| r.content_type.chars().count(), "TYPE");
    let space_width = width(|r| r.space_key.chars().count(), "SPACE");
    let modified_width = "MODIFIED".len().max(10);

    // Header
    println!(
        "{:<id_width$}  {:<type_width$}  {:<space_width$}  {:<modified_width$}  TITLE",
        "ID", "TYPE", "SPACE", "MODIFIED"
    );
    println!(
        "{}  {}  {}  {}  {}",
        "-".repeat(id_width),
        "-".repeat(type_width),
        "-".repeat(space_width),
        "-".repeat(modified_width),
        "-".repeat(5),
    );

    // Rows
    for hit in &result.results {
        // The date part of an ISO 8601 timestamp.
        let modified = hit
            .last_modified
            .as_deref()
            .map_or("", |m| m.get(..10).unwrap_or(m));
        println!(
            "{:<id_width$}  {:<type_width$}  {:<space_width$}  {:<modified_width$}  {}",
            hit.id, hit.content_type, hit.space_key, modified, hit.title
        );
        if let Some(excerpt) = hit.excerpt.as_deref() {
            println!("    {}", table_excerpt(excerpt));
        }
    }

    // Pagination note
    if result.has_more {
        match result.total_size {
            Some(total_size) => println!(
                "\nShowing the first {} of {total_size} results. Raise --limit, or pass 0 for \
                 all, to see more.",
                result.results.len()
            ),
            None => println!(
                "\nShowing the first {} results; more match. Raise --limit, or pass 0 for all, \
                 to see more.",
                result.results.len()
            ),
        }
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
            content_type: "page".to_string(),
            ..ConfluenceSearchResult::default()
        }
    }

    // ── build_cql ──────────────────────────────────────────────────

    #[test]
    fn build_cql_from_raw() {
        let cmd = SearchCommand {
            cql: Some("space = ENG ORDER BY title".to_string()),
            space: None,
            title: None,
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 25,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
        };
        assert_eq!(cmd.build_cql().unwrap(), "space = ENG ORDER BY title");
    }

    #[test]
    fn build_cql_from_space() {
        let cmd = SearchCommand {
            cql: None,
            space: Some("ENG".to_string()),
            title: None,
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 25,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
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
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 25,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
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
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 10,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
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
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 10,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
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
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 25,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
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
            let filters = SearchFilters {
                space,
                title,
                ..SearchFilters::default()
            };
            let err =
                build_cql_from_filters(Some("type = page ORDER BY title"), filters).unwrap_err();
            assert!(err.to_string().contains("cannot be combined"), "{err}");
        }

        for flag in ["--space", "--title", "--text", "--type"] {
            let parsed = SearchCommand::try_parse_from(["search", "--cql", "x", flag, "y"]);
            let err = parsed.err().expect("clap should reject the combination");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn build_cql_from_filters_without_input_is_none() {
        assert_eq!(
            build_cql_from_filters(None, SearchFilters::default()).unwrap(),
            None
        );
        let blank_types = [String::new(), " ".to_string()];
        let blank = SearchFilters {
            space: Some(" "),
            title: Some(""),
            text: Some("  "),
            types: &blank_types,
        };
        assert_eq!(build_cql_from_filters(Some(""), blank).unwrap(), None);
    }

    #[test]
    fn build_cql_from_filters_ignores_blank_values() {
        assert_eq!(
            build_cql_from_filters(
                Some(""),
                SearchFilters {
                    space: Some("ENG"),
                    title: Some("  "),
                    ..SearchFilters::default()
                }
            )
            .unwrap()
            .as_deref(),
            Some(r#"type = "page" AND space = "ENG""#)
        );
        assert_eq!(
            build_cql_from_filters(
                Some("type = page"),
                SearchFilters {
                    space: Some(""),
                    ..SearchFilters::default()
                }
            )
            .unwrap()
            .as_deref(),
            Some("type = page")
        );
    }

    #[test]
    fn build_cql_from_text_and_types() {
        let types = ["page".to_string(), " blogpost ,".to_string(), String::new()];
        assert_eq!(
            build_cql_from_filters(
                None,
                SearchFilters {
                    space: Some("ENG"),
                    text: Some("roll \"out\""),
                    types: &types,
                    ..SearchFilters::default()
                }
            )
            .unwrap()
            .as_deref(),
            Some(r#"type IN ("page", "blogpost") AND space = "ENG" AND text ~ "roll \"out\"""#)
        );
        let one = [",comment".to_string()];
        assert_eq!(
            build_cql_from_filters(
                None,
                SearchFilters {
                    types: &one,
                    ..SearchFilters::default()
                }
            )
            .unwrap()
            .as_deref(),
            Some(r#"type = "comment""#)
        );
        // Text alone still finds pages.
        assert_eq!(
            build_cql_from_filters(
                None,
                SearchFilters {
                    text: Some("rollout"),
                    ..SearchFilters::default()
                }
            )
            .unwrap()
            .as_deref(),
            Some(r#"type = "page" AND text ~ "rollout""#)
        );
    }

    #[test]
    fn search_command_parses_text_type_and_excerpt() {
        let cmd = SearchCommand::try_parse_from([
            "search",
            "--text",
            "rollout",
            "--type",
            "page,blogpost",
            "--excerpt",
            "indexed",
        ])
        .unwrap();
        assert_eq!(cmd.types, ["page", "blogpost"]);
        assert_eq!(cmd.excerpt, SearchExcerpt::Indexed);
        assert_eq!(
            cmd.build_cql().unwrap(),
            r#"type IN ("page", "blogpost") AND text ~ "rollout""#
        );

        let cmd = SearchCommand::try_parse_from(["search", "--cql", "type = space"]).unwrap();
        assert_eq!(cmd.excerpt, SearchExcerpt::Highlight);
        assert!(cmd.types.is_empty());

        let err = SearchCommand::try_parse_from(["search", "--text", "x", "--excerpt", "full"])
            .err()
            .expect("clap should reject an unknown excerpt");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn table_excerpt_is_one_line_and_cut() {
        assert_eq!(table_excerpt("a\n  b\tc "), "a b c");
        let long = "word ".repeat(100);
        let cut = table_excerpt(&long);
        assert!(cut.ends_with('…'), "{cut}");
        assert_eq!(cut.chars().count(), TABLE_EXCERPT_CHARS);
    }

    // ── print_search_results ───────────────────────────────────────

    #[test]
    fn print_results_empty() {
        let result = ConfluenceSearchResults {
            results: vec![],
            total: 0,
            has_more: false,
            total_size: None,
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
            total_size: None,
        };
        print_search_results(&result);
    }

    #[test]
    fn print_results_with_pagination() {
        let result = ConfluenceSearchResults {
            results: vec![sample_page("111", "First Page", "ENG")],
            total: 1,
            has_more: true,
            total_size: Some(50),
        };
        print_search_results(&result);
    }

    #[test]
    fn print_results_with_excerpt_date_and_more_without_a_total() {
        let mut hit = sample_page("1", "Plan", "ENG");
        hit.excerpt = Some("Text\naround the match".to_string());
        hit.last_modified = Some("2026-11-30T03:07:42.000Z".to_string());
        let mut short_date = sample_page("2", "Other", "ENG");
        short_date.last_modified = Some("today".to_string());
        let result = ConfluenceSearchResults {
            results: vec![hit, short_date],
            total: 2,
            has_more: true,
            total_size: None,
        };
        print_search_results(&result);
    }

    #[test]
    fn print_results_empty_space_key() {
        let result = ConfluenceSearchResults {
            results: vec![sample_page("999", "Orphan Page", "")],
            total: 1,
            has_more: false,
            total_size: None,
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
            text: None,
            types: vec![],
            excerpt: SearchExcerpt::Highlight,
            limit: 25,
            output: OutputFormat::Table,
            web: crate::cli::atlassian::web::WebArgs::default(),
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
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "content": {"id": "12345", "type": "page", "title": "Page", "space": {"key": "ENG"}},
                        "excerpt": "Some text",
                        "lastModified": "2026-11-30T03:07:42.000Z"
                    }],
                    "totalSize": 1
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_confluence_search(
            &client,
            "type = page",
            25,
            SearchExcerpt::Highlight,
            &OutputFormat::Table
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_confluence_search_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "totalSize": 0})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_confluence_search(
            &client,
            "type = page",
            25,
            SearchExcerpt::Highlight,
            &OutputFormat::Json
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_confluence_search_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad CQL"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_confluence_search(
            &client,
            "bad",
            25,
            SearchExcerpt::Highlight,
            &OutputFormat::Table,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    /// Without `--web`, `execute` runs the search.
    #[tokio::test(flavor = "current_thread")]
    async fn execute_without_web_searches() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .and(wiremock::matchers::query_param("cql", "type = page"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        SearchCommand::try_parse_from(["search", "--cql", "type = page"])
            .unwrap()
            .execute()
            .await
            .unwrap();
    }
}
