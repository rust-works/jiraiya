//! CLI command for listing the version history of a Confluence page or blog
//! post.
//!
//! Returns metadata only (no body) for each version, matching the
//! `get_page_history` semantics requested in issue #708.

use anyhow::{Context, Result};
use clap::Parser;
use serde::Serialize;

use crate::atlassian::confluence_api::{ConfluenceApi, BLOG_FLAG_CLI};
use crate::atlassian::confluence_types::{
    ConfluenceContentType, PageMetadata, PageVersion, SinceFilter,
};
use crate::cli::atlassian::format::{
    print_listing, Cell, Column, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Lists version history (metadata only) for a Confluence page or blog post.
///
/// On Confluence Cloud, authors are Atlassian account IDs: resolve them to
/// display names with `jiraiya confluence user get`. On Server/Data Center
/// they are user names.
#[derive(Parser)]
pub struct HistoryCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// Filter to versions at or after this point. Accepts a numeric version
    /// number (e.g. `5`) or an ISO 8601 date or timestamp (e.g.
    /// `2026-01-01T00:00:00Z`). Without an offset it is UTC; a date alone is its
    /// midnight.
    #[arg(long)]
    pub since: Option<String>,

    /// Maximum number of versions to return. `0` means unlimited.
    #[arg(long, default_value_t = 20)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// Page or blog post metadata header included in the structured output.
#[derive(Debug, Clone, Serialize)]
pub struct PageInfo {
    /// Page or blog post ID.
    pub id: String,
    /// `blogpost` for a blog post; omitted for a page.
    #[serde(skip_serializing_if = "ConfluenceContentType::is_page")]
    pub content_type: ConfluenceContentType,
    /// Title.
    pub title: String,
    /// Current (latest) version number, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<u32>,
}

impl PageInfo {
    /// The header of `content_type` content described by `m`.
    fn new(content_type: ConfluenceContentType, m: PageMetadata) -> Self {
        Self {
            id: m.id,
            content_type,
            title: m.title,
            current_version: m.current_version,
        }
    }
}

/// YAML/JSON output shape for `confluence history`.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryOutput {
    /// Page or blog post metadata (id, title, current version). Named `page`
    /// for either.
    pub page: PageInfo,
    /// Versions matching the request, newest-first.
    pub versions: Vec<PageVersion>,
    /// Whether `limit` cut the listing short. `false` when the listing was
    /// fully exhausted or stopped at the `since` cutoff.
    pub truncated: bool,
}

impl JsonlSerialize for HistoryOutput {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        crate::cli::atlassian::format::write_items_jsonl(self.versions.iter(), out)
    }
}

impl HistoryCommand {
    /// Executes the command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.run(&ConfluenceApi::new(client)).await
    }

    /// Runs the command against the given API. Separated from `execute` so it
    /// can be exercised in tests without loading credentials.
    async fn run(self, api: &ConfluenceApi) -> Result<()> {
        run_history(
            api,
            ConfluenceContentType::from_blog_flag(self.blog),
            &self.id,
            self.since.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Fetches and prints the version history for a page or blog post.
pub async fn run_history(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    since: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let history = api
        .hint_content_type(
            fetch_history(api, content_type, id, since, limit).await,
            content_type,
            id,
            BLOG_FLAG_CLI,
        )
        .await?;

    print_listing(&history, output, || history_listing(&history))
}

/// Builds the [`HistoryOutput`] for the given page or blog post, filter, and
/// limit. Used by both the CLI and the MCP tool so the schema stays in
/// lockstep.
pub async fn fetch_history(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    since: Option<&str>,
    limit: u32,
) -> Result<HistoryOutput> {
    let parsed_since = since
        .map(SinceFilter::parse)
        .transpose()
        .context("Invalid `since` value")?;

    let (metadata, versions, truncated) = api
        .get_history_of(content_type, id, parsed_since.as_ref(), limit)
        .await?;

    Ok(HistoryOutput {
        page: PageInfo::new(content_type, metadata),
        versions,
        truncated,
    })
}

/// The version history as a listing: `table` heads it with what it is the
/// history of.
fn history_listing(history: &HistoryOutput) -> Listing {
    let columns = [
        Column::new("VER").right(),
        Column::new("DATE"),
        Column::new("AUTHOR"),
        Column::new("MIN"),
        Column::new("MESSAGE"),
    ];
    let rows = history.versions.iter().map(|v| {
        vec![
            Cell::new(v.number.to_string()),
            Cell::new(&v.created_at),
            Cell::new(&v.author_id),
            Cell::new(if v.minor_edit { "yes" } else { "no" }),
            Cell::new(&v.message),
        ]
    });
    let table = Table::new(columns).rows(rows);

    const TRUNCATED: &str = "(truncated — increase --limit or pass --since to scope further)";
    let mut text = format!("{}\n", table_heading(&history.page));
    if history.versions.is_empty() {
        text.push_str("No versions found.\n");
    } else {
        text.push_str(&table.text());
        if history.truncated {
            text.push_str(&format!("{TRUNCATED}\n"));
        }
    }
    let note = history.truncated.then(|| TRUNCATED.to_string());
    Listing::new(table).text(text).maybe_note(note)
}

/// The line that heads the table: what the history is of.
fn table_heading(page: &PageInfo) -> String {
    let kind = match page.content_type {
        ConfluenceContentType::Page => "PAGE",
        ConfluenceContentType::BlogPost => "BLOG POST",
    };
    format!(
        "{kind}: {} ({}){}",
        terminal::line(&page.title),
        page.id,
        match page.current_version {
            Some(v) => format!(" — current version {v}"),
            None => String::new(),
        }
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::cli::atlassian::format::Columnar;

    async fn setup_api() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        (server, api)
    }

    async fn mount_metadata(server: &wiremock::MockServer, page_id: &str, version: u32) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{page_id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": page_id,
                    "title": format!("Page {page_id}"),
                    "status": "current",
                    "spaceId": "1",
                    "version": {"number": version}
                })),
            )
            .mount(server)
            .await;
    }

    async fn mount_versions(
        server: &wiremock::MockServer,
        page_id: &str,
        results: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{page_id}/versions"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": results
                })),
            )
            .mount(server)
            .await;
    }

    #[test]
    fn page_info_from_metadata_copies_fields() {
        let info = PageInfo::new(
            ConfluenceContentType::Page,
            PageMetadata {
                id: "1".to_string(),
                title: "T".to_string(),
                current_version: Some(5),
            },
        );
        assert_eq!(info.id, "1");
        assert_eq!(info.title, "T");
        assert_eq!(info.current_version, Some(5));
    }

    #[test]
    fn page_info_serialize_skips_missing_version() {
        let info = PageInfo {
            id: "1".to_string(),
            content_type: ConfluenceContentType::Page,
            title: "T".to_string(),
            current_version: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("current_version"));
    }

    #[test]
    fn history_command_defaults() {
        let cmd = HistoryCommand {
            id: "12345".to_string(),
            blog: false,
            since: None,
            limit: 20,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.id, "12345");
        assert_eq!(cmd.limit, 20);
        assert!(cmd.since.is_none());
    }

    #[tokio::test]
    async fn run_history_table() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 3).await;
        mount_versions(
            &server,
            "12",
            serde_json::json!([
                {"number": 3, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "third", "minorEdit": false},
                {"number": 2, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": true},
                {"number": 1, "createdAt": "2026-05-06T10:00:00Z", "authorId": "", "message": "first", "minorEdit": false},
            ]),
        )
        .await;
        run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            None,
            20,
            &OutputFormat::Table,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_history_json() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 1).await;
        mount_versions(
            &server,
            "12",
            serde_json::json!([
                {"number": 1, "createdAt": "2026-05-06T10:00:00Z", "authorId": "", "message": "first", "minorEdit": false},
            ]),
        )
        .await;
        run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            None,
            20,
            &OutputFormat::Json,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_history_yaml() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 1).await;
        mount_versions(&server, "12", serde_json::json!([])).await;
        run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            None,
            20,
            &OutputFormat::Yaml,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_history_jsonl() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 1).await;
        mount_versions(
            &server,
            "12",
            serde_json::json!([
                {"number": 1, "createdAt": "2026-05-06T10:00:00Z", "authorId": "", "message": "first", "minorEdit": false},
            ]),
        )
        .await;
        run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            None,
            20,
            &OutputFormat::Jsonl,
        )
        .await
        .unwrap();
    }

    #[test]
    fn history_listing_orders_its_columns_and_heads_the_table() {
        // Without a current version in the page metadata, the heading has no
        // "current version N" suffix.
        let history = HistoryOutput {
            page: PageInfo {
                id: "1".to_string(),
                content_type: ConfluenceContentType::Page,
                title: "T".to_string(),
                current_version: None,
            },
            versions: vec![PageVersion {
                number: 1,
                created_at: "2026-05-06T10:00:00Z".to_string(),
                author_id: "a".to_string(),
                message: "first, \"draft\"".to_string(),
                minor_edit: false,
            }],
            truncated: true,
        };
        let listing = history_listing(&history);
        assert_eq!(
            listing.table_view(),
            "PAGE: T (1)\n\
             VER  DATE                  AUTHOR  MIN  MESSAGE\n\
             ---  --------------------  ------  ---  -------\n  \
             1  2026-05-06T10:00:00Z  a       no   first, \"draft\"\n\
             (truncated — increase --limit or pass --since to scope further)\n"
        );
        let (csv, notes) = listing.rendered(Columnar::Csv);
        assert_eq!(
            csv,
            "VER,DATE,AUTHOR,MIN,MESSAGE\r\n\
             1,2026-05-06T10:00:00Z,a,no,\"first, \"\"draft\"\"\"\r\n"
        );
        assert_eq!(
            notes,
            "(truncated — increase --limit or pass --since to scope further)\n"
        );
    }

    #[tokio::test]
    async fn run_history_empty_table() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 1).await;
        mount_versions(&server, "12", serde_json::json!([])).await;
        run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            None,
            20,
            &OutputFormat::Table,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_history_truncates_with_marker() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 5).await;
        mount_versions(
            &server,
            "12",
            serde_json::json!([
                {"number": 5, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "5", "minorEdit": false},
                {"number": 4, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "4", "minorEdit": false},
                {"number": 3, "createdAt": "2026-05-06T10:00:00Z", "authorId": "c", "message": "3", "minorEdit": false},
            ]),
        )
        .await;
        let history = fetch_history(&api, ConfluenceContentType::Page, "12", None, 2)
            .await
            .unwrap();
        assert!(history.truncated);
        assert_eq!(history.versions.len(), 2);
        // Render — exercises the table truncation branch.
        run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            None,
            2,
            &OutputFormat::Table,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_history_invalid_since_rejected() {
        let (_server, api) = setup_api().await;
        let err = run_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            Some("nope"),
            20,
            &OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Invalid `since`"));
    }

    #[tokio::test]
    async fn fetch_history_applies_numeric_since() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 5).await;
        mount_versions(
            &server,
            "12",
            serde_json::json!([
                {"number": 5, "createdAt": "2026-05-09T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 4, "createdAt": "2026-05-08T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
                {"number": 3, "createdAt": "2026-05-07T10:00:00Z", "authorId": "c", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        let history = fetch_history(&api, ConfluenceContentType::Page, "12", Some("4"), 0)
            .await
            .unwrap();
        assert_eq!(
            history
                .versions
                .iter()
                .map(|v| v.number)
                .collect::<Vec<_>>(),
            vec![5, 4]
        );
        assert!(!history.truncated);
    }

    #[tokio::test]
    async fn fetch_history_applies_iso_since() {
        let (server, api) = setup_api().await;
        mount_metadata(&server, "12", 3).await;
        mount_versions(
            &server,
            "12",
            serde_json::json!([
                {"number": 3, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 2, "createdAt": "2026-04-01T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        let history = fetch_history(
            &api,
            ConfluenceContentType::Page,
            "12",
            Some("2026-05-01"),
            0,
        )
        .await
        .unwrap();
        assert_eq!(history.versions.len(), 1);
        assert_eq!(history.versions[0].number, 3);
    }

    #[tokio::test]
    async fn fetch_history_metadata_error_propagates() {
        let (server, api) = setup_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let err = fetch_history(&api, ConfluenceContentType::Page, "99", None, 20)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn fetch_history_of_a_blog_post_reads_the_blogposts_collection() {
        let (server, api) = setup_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "1", "version": {"number": 2}
                })),
            )
            .expect(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/versions",
            ))
            .and(wiremock::matchers::query_param("limit", "20"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a"},
                        {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "a"}
                    ]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;
        let history = fetch_history(&api, ConfluenceContentType::BlogPost, "777", None, 20)
            .await
            .unwrap();
        assert_eq!(history.page.content_type, ConfluenceContentType::BlogPost);
        assert_eq!(history.versions.len(), 2);
        let json = serde_json::to_value(&history).unwrap();
        assert_eq!(json["page"]["content_type"], "blogpost");
        assert_eq!(
            table_heading(&history.page),
            "BLOG POST: Release notes (777) — current version 2"
        );
        run_history(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            None,
            20,
            &OutputFormat::Table,
        )
        .await
        .unwrap();
    }

    #[test]
    fn a_pages_history_names_a_page_and_omits_the_content_type() {
        let page = PageInfo {
            id: "12".to_string(),
            content_type: ConfluenceContentType::Page,
            title: "T".to_string(),
            current_version: None,
        };
        assert_eq!(table_heading(&page), "PAGE: T (12)");
        let json = serde_json::to_value(&page).unwrap();
        assert!(json.get("content_type").is_none(), "{json}");
    }

    #[test]
    fn history_takes_blog() {
        let cmd = HistoryCommand::try_parse_from(["history", "777", "--blog"]).unwrap();
        assert!(cmd.blog);
    }

    #[test]
    fn history_output_jsonl_emits_versions() {
        let history = HistoryOutput {
            page: PageInfo {
                id: "1".to_string(),
                content_type: ConfluenceContentType::Page,
                title: "T".to_string(),
                current_version: Some(2),
            },
            versions: vec![
                PageVersion {
                    number: 2,
                    created_at: "2026-05-08T10:00:00Z".to_string(),
                    author_id: "a".to_string(),
                    message: "two".to_string(),
                    minor_edit: false,
                },
                PageVersion {
                    number: 1,
                    created_at: "2026-05-07T10:00:00Z".to_string(),
                    author_id: "b".to_string(),
                    message: String::new(),
                    minor_edit: true,
                },
            ],
            truncated: false,
        };
        let mut buf: Vec<u8> = Vec::new();
        history.write_jsonl(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"number\":2"));
        assert!(lines[1].contains("\"number\":1"));
    }

    #[tokio::test]
    async fn the_other_content_types_id_says_how_to_read_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let (server, api) = setup_api().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let err = run_history(&api, asked, "777", None, 0, &OutputFormat::Table)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                other_type_hint(
                    "777",
                    asked,
                    crate::atlassian::confluence_api::BLOG_FLAG_CLI
                )
            );
            assert_other_type_probed(&server, "777", asked).await;
        }
    }

    #[tokio::test]
    async fn history_of_a_folders_id_names_the_commands_for_it() {
        use crate::test_support::{assert_content_type_looked_up, mount_read_as_other_content};
        let server = wiremock::MockServer::start().await;
        mount_read_as_other_content(&server, "777", "folder").await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap(),
        );
        let err = run_history(
            &api,
            ConfluenceContentType::Page,
            "777",
            None,
            20,
            &OutputFormat::Table,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "777 is a folder, not a page: use `confluence folder get` or `confluence children` \
             for a folder"
        );
        assert_content_type_looked_up(&server, "777").await;
    }
}
