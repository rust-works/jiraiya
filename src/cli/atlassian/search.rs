//! CLI command for searching Jira and Confluence in one call.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::SearchExcerpt;
use crate::atlassian::search::{
    search_all, CombinedSearchOptions, CombinedSearchResults, SearchSort, SearchSource,
};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::InstanceArg;

/// Searches Jira issues and Confluence content in one call.
#[derive(Parser)]
pub struct SearchCommand {
    /// Full-text search query (matched against Jira `text ~` and Confluence
    /// `siteSearch ~`).
    pub query: String,

    /// Products to search, comma-separated (`jira`, `confluence`). Default:
    /// both.
    #[arg(
        long = "source",
        value_enum,
        value_delimiter = ',',
        value_name = "SOURCE"
    )]
    pub sources: Vec<SearchSource>,

    /// Filter Jira results by project key. Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Filter Confluence results by space key. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Maximum number of merged results, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// How to order merged results: interleaved by relevance, or newest first
    /// by date.
    #[arg(long, value_enum, default_value_t = SearchSort::Relevance)]
    pub sort: SearchSort,

    /// Excerpt shown with each hit: text around the match, start of the text,
    /// or none.
    #[arg(long, value_enum, default_value_t = SearchExcerpt::Highlight)]
    pub excerpt: SearchExcerpt,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,

    /// `--instance`, per-invocation site override.
    #[command(flatten)]
    pub instance: InstanceArg,
}

impl SearchCommand {
    /// Executes the combined search and prints merged results.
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
        let options = CombinedSearchOptions {
            query: &self.query,
            sources: &self.sources,
            project: self.project.as_deref(),
            space: self.space.as_deref(),
            limit: self.limit,
            sort: self.sort,
            excerpt: self.excerpt,
        };
        options.validate()?;
        let (client, _instance_url) = client()?;
        run_combined_search(&client, &options, &self.output).await
    }
}

/// Runs the combined search against `client` and prints the results in
/// `output` format.
async fn run_combined_search(
    client: &AtlassianClient,
    options: &CombinedSearchOptions<'_>,
    output: &OutputFormat,
) -> Result<()> {
    let result = search_all(client, options).await?;
    print_listing(&result, output, || combined_search_listing(&result))
}

/// Longest excerpt shown per hit in `-o table`, in characters.
const TABLE_EXCERPT_CHARS: usize = 200;

/// Formats an excerpt onto a single line, truncated to [`TABLE_EXCERPT_CHARS`].
fn table_excerpt(excerpt: &str) -> String {
    let line = excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > TABLE_EXCERPT_CHARS {
        let cut: String = line.chars().take(TABLE_EXCERPT_CHARS).collect();
        format!("{}…", cut.trim_end())
    } else {
        line
    }
}

/// Combined search results as a [`Listing`]. `table` shows the URL and
/// shortened excerpt on indented lines under each hit; `csv` and `plain` carry
/// them whole in `URL` and `EXCERPT` columns.
fn combined_search_listing(result: &CombinedSearchResults) -> Listing {
    let mut table = Table::new([
        Column::new("SOURCE"),
        Column::new("TYPE"),
        Column::new("ID"),
        Column::new("CONTAINER"),
        Column::new("UPDATED").min_width(10),
        Column::new("TITLE"),
        Column::new("URL").data_only(),
        Column::new("EXCERPT").data_only(),
    ]);

    for hit in &result.results {
        let updated_cell = match hit.updated.as_deref() {
            Some(ts) if !ts.is_empty() => Cell::new(ts).shown_as(ts.get(..10).unwrap_or(ts)),
            _ => Cell::optional(None::<&str>),
        };
        let row = vec![
            Cell::new(hit.source.as_str()),
            Cell::new(&hit.content_type),
            Cell::new(&hit.id),
            Cell::optional(hit.container.as_deref()),
            updated_cell,
            Cell::new(&hit.title),
            Cell::new(hit.url.clone().unwrap_or_default()),
            Cell::new(hit.excerpt.clone().unwrap_or_default()),
        ];

        let mut detail = String::new();
        if let Some(url) = hit.url.as_deref() {
            detail.push_str(&format!("    {url}\n"));
        }
        if let Some(excerpt) = hit.excerpt.as_deref() {
            detail.push_str(&format!("    {}\n", table_excerpt(excerpt)));
        }
        table.push_with_detail(row, detail);
    }

    let more = result.has_more.then(|| {
        format!(
            "Showing the first {} results; more match. Raise --limit, or pass 0 for all, to see \
             more.",
            result.results.len()
        )
    });
    Listing::new(table)
        .empty_text("No results found.")
        .maybe_note(more)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::search::{CombinedSearchHit, CombinedSearchSources, SourceSearchSummary};
    use crate::cli::atlassian::format::Columnar;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sample_hit(
        source: SearchSource,
        content_type: &str,
        id: &str,
        title: &str,
    ) -> CombinedSearchHit {
        CombinedSearchHit {
            source,
            content_type: content_type.to_string(),
            id: id.to_string(),
            title: title.to_string(),
            url: None,
            excerpt: None,
            updated: None,
            container: None,
            issue_type: (source == SearchSource::Jira).then(|| "Task".to_string()),
            status: (source == SearchSource::Jira).then(|| "Open".to_string()),
        }
    }

    #[test]
    fn parses_cli_flags_and_pasted_urls() {
        let cmd = SearchCommand::try_parse_from([
            "search",
            "auth flow",
            "--source",
            "jira,confluence",
            "--project",
            "https://example.atlassian.net/projects/PROJ/summary",
            "--space",
            "https://example.atlassian.net/wiki/spaces/ENG/overview",
            "--limit",
            "10",
            "--sort",
            "date",
            "--excerpt",
            "indexed",
            "-o",
            "json",
            "--instance",
            "https://example.atlassian.net",
        ])
        .unwrap();
        assert_eq!(cmd.query, "auth flow");
        assert_eq!(cmd.sources, [SearchSource::Jira, SearchSource::Confluence]);
        assert_eq!(cmd.project.as_deref(), Some("PROJ"));
        assert_eq!(cmd.space.as_deref(), Some("ENG"));
        assert_eq!(cmd.limit, 10);
        assert_eq!(cmd.sort, SearchSort::Date);
        assert_eq!(cmd.excerpt, SearchExcerpt::Indexed);
        assert!(matches!(cmd.output, OutputFormat::Json));
        assert_eq!(
            cmd.instance.instance.as_deref(),
            Some("https://example.atlassian.net")
        );
    }

    #[test]
    fn table_excerpt_truncates_long_text_onto_one_line() {
        assert_eq!(table_excerpt("a\n  b\tc "), "a b c");
        let long = "word ".repeat(100);
        let cut = table_excerpt(&long);
        assert!(cut.ends_with('…'), "{cut}");
        assert_eq!(cut.chars().count(), TABLE_EXCERPT_CHARS);
    }

    #[test]
    fn listing_handles_empty_results() {
        let result = CombinedSearchResults {
            results: vec![],
            returned: 0,
            has_more: false,
            sources: CombinedSearchSources::default(),
        };
        let listing = combined_search_listing(&result);
        assert_eq!(listing.table_view(), "No results found.\n");
        assert_eq!(
            listing.csv_view(),
            "SOURCE,TYPE,ID,CONTAINER,UPDATED,TITLE,URL,EXCERPT\r\n"
        );
        assert_eq!(listing.plain_view(), "");
    }

    #[test]
    fn listing_renders_table_csv_plain_and_truncation_note() {
        let long = format!("Match\ncontext {}", "x".repeat(TABLE_EXCERPT_CHARS));
        let mut jira_hit = sample_hit(SearchSource::Jira, "issue", "PROJ-1", "Fix login");
        jira_hit.container = Some("PROJ".to_string());
        jira_hit.updated = Some("2026-11-30T03:07:42.000+0000".to_string());
        jira_hit.url = Some("https://example.atlassian.net/browse/PROJ-1".to_string());
        jira_hit.excerpt = Some(long);
        let conf_hit = sample_hit(SearchSource::Confluence, "page", "42", "Orphan page");
        let result = CombinedSearchResults {
            results: vec![jira_hit, conf_hit],
            returned: 2,
            has_more: true,
            sources: CombinedSearchSources {
                jira: Some(SourceSearchSummary {
                    returned: 1,
                    total: Some(10),
                    has_more: true,
                    error: None,
                }),
                confluence: Some(SourceSearchSummary {
                    returned: 1,
                    total: Some(1),
                    has_more: false,
                    error: None,
                }),
            },
        };
        let listing = combined_search_listing(&result);
        let table = listing.table_view();
        assert!(
            table.contains("jira        issue  PROJ-1  PROJ       2026-11-30  Fix login\n"),
            "{table}"
        );
        assert!(
            table.contains("    https://example.atlassian.net/browse/PROJ-1\n"),
            "{table}"
        );
        assert!(table.contains("    Match context "), "{table}");
        assert!(table.contains("…\nconfluence"), "{table}");
        assert!(
            table.contains("Showing the first 2 results; more match."),
            "{table}"
        );
        assert!(!table.contains("EXCERPT"), "{table}");

        let csv = listing.csv_view();
        assert!(
            csv.starts_with("SOURCE,TYPE,ID,CONTAINER,UPDATED,TITLE,URL,EXCERPT\r\n"),
            "{csv}"
        );
        assert!(
            csv.contains("PROJ-1,PROJ,2026-11-30T03:07:42.000+0000,Fix login,https://example.atlassian.net/browse/PROJ-1,"),
            "{csv}"
        );

        let (plain, note) = listing.rendered(Columnar::Plain);
        assert_eq!(plain.lines().count(), 2);
        assert!(note.contains("Showing the first 2 results"), "{note}");
    }

    #[tokio::test]
    async fn execute_with_validates_before_creating_client() {
        let cmd = SearchCommand::try_parse_from(["search", "   "]).unwrap();
        let err = cmd
            .execute_with(|| panic!("client factory must not be called for blank query"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[tokio::test]
    async fn execute_with_runs_against_mock_server_in_table_and_jsonl() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "queries": [{"query": "ok"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"key": "P-1", "fields": {"summary": "Deploy"}}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"content": {"id": "9", "type": "page", "title": "Deploy Guide", "space": {"key": "OPS"}}}]
            })))
            .mount(&server)
            .await;

        for format in ["table", "json", "jsonl"] {
            let uri = server.uri();
            let cmd = SearchCommand::try_parse_from(["search", "deploy", "-o", format]).unwrap();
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
    async fn execute_loads_credentials_and_runs_search() {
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

        SearchCommand::try_parse_from(["search", "hello", "--source", "confluence"])
            .unwrap()
            .execute()
            .await
            .unwrap();
    }
}
