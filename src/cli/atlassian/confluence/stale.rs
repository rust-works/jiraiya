//! CLI command for finding stale Confluence pages and blog posts.

use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;
use jiff::civil::Date;

use crate::atlassian::confluence_api::{
    parse_views_date, ConfluenceApi, StaleQuery, StaleReport, StaleType, DEFAULT_SCAN_LIMIT,
    DEFAULT_STALE_DAYS, DEFAULT_STALE_LIMIT,
};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Finds Confluence pages nobody has changed in a long time, with their views.
#[derive(Parser)]
pub struct StaleCommand {
    /// Pages not changed in this many days are stale.
    #[arg(long, default_value_t = DEFAULT_STALE_DAYS)]
    pub days: u32,

    /// Only the space with this key. Also takes a URL in the space.
    #[arg(long, value_parser = space_key)]
    pub space: Option<String>,

    /// Only what is below this page or folder ID, at any depth. Also takes its
    /// URL.
    #[arg(long, value_name = "ID", value_parser = page_id)]
    pub under: Option<String>,

    /// Content types to look through, comma-separated. Default: `page`.
    #[arg(long = "type", value_enum, value_delimiter = ',', value_name = "TYPE")]
    pub types: Vec<StaleType>,

    /// Only pages viewed at most this many times.
    #[arg(long, value_name = "N")]
    pub max_views: Option<u64>,

    /// Count views from the start of this date (`YYYY-MM-DD`, UTC) instead of
    /// every view Confluence holds.
    #[arg(long, value_name = "DATE", value_parser = parse_views_date)]
    pub views_from: Option<Date>,

    /// Maximum number of pages to list, 0 for no bound.
    #[arg(long, default_value_t = DEFAULT_STALE_LIMIT)]
    pub limit: u32,

    /// Maximum number of stale pages whose views are read, oldest first, 0 for
    /// no bound. Each costs one request, and each page listed with views one
    /// more.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_SCAN_LIMIT)]
    pub scan_limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// Refuses a blank value, which would otherwise widen the search to the whole
/// site, as an unset shell variable does.
fn given(input: &str) -> Result<&str, String> {
    if input.trim().is_empty() {
        return Err("it must not be blank".to_string());
    }
    Ok(input)
}

/// A space key or a URL in the space, not blank.
fn space_key(input: &str) -> Result<String, String> {
    pasted_url::space_key(given(input)?)
}

/// A page or folder ID or its URL, not blank.
fn page_id(input: &str) -> Result<String, String> {
    pasted_url::page_id(given(input)?)
}

impl StaleCommand {
    /// Executes the command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_stale(&api, &self, &mut io::stdout()).await
    }

    /// The flags as a [`StaleQuery`].
    fn query(&self) -> StaleQuery {
        StaleQuery {
            days: self.days,
            space: self.space.clone(),
            under: self.under.clone(),
            types: self.types.clone(),
            max_views: self.max_views,
            views_from: self.views_from,
            limit: self.limit,
            scan_limit: self.scan_limit,
        }
    }
}

/// Finds the stale content and writes it.
async fn run_stale(
    api: &ConfluenceApi,
    cmd: &StaleCommand,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let query = cmd.query();
    let report = api.find_stale(&query).await?;
    write_listing(&report, &cmd.output, out, || stale_listing(&report, &query))
}

/// The flags to raise to read past where the finder stopped: the bound it
/// reached, or either when that cannot be told.
fn bounds_to_raise(report: &StaleReport, query: &StaleQuery) -> &'static str {
    let reached = |bound: u32, count: u32| bound > 0 && count >= bound;
    match (
        reached(query.limit, report.total),
        reached(query.scan_limit, report.examined),
    ) {
        (true, false) => "--limit",
        (false, true) => "--scan-limit",
        (true, true) => "--limit and --scan-limit",
        (false, false) => "--limit or --scan-limit",
    }
}

/// The footnotes of a report: what was left unexamined, and what was skipped.
fn stale_notes(report: &StaleReport, query: &StaleQuery) -> Vec<String> {
    let mut notes = Vec::new();
    if report.has_more {
        let of = report
            .stale_total
            .map_or_else(String::new, |total| format!(" of {total}"));
        notes.push(format!(
            "Read the views of {}{of} stale results, oldest first; more may match. Raise \
             {}, or pass 0 for no bound, to see more.",
            report.examined,
            bounds_to_raise(report, query)
        ));
    }
    if !report.skipped.is_empty() {
        notes.push(format!(
            "Left out, as Confluence has no view counts for them (gone since it indexed \
             them, perhaps): {}",
            report.skipped.join(", ")
        ));
    }
    notes
}

/// Stale content as a listing.
fn stale_listing(report: &StaleReport, query: &StaleQuery) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("TYPE"),
        Column::new("SPACE"),
        Column::new("MODIFIED").min_width(10),
        Column::new("VIEWS").right(),
        Column::new("VIEWERS").right(),
        Column::new("TITLE"),
    ];
    let rows = report.results.iter().map(|content| {
        // `table` shows the date part of an ISO 8601 timestamp.
        let modified = content.last_modified.as_deref().unwrap_or_default();
        vec![
            Cell::new(&content.id),
            Cell::new(&content.content_type),
            Cell::new(&content.space_key),
            Cell::new(modified).shown_as(modified.get(..10).unwrap_or(modified)),
            Cell::new(content.views.to_string()),
            Cell::new(content.viewers.to_string()),
            Cell::new(&content.title),
        ]
    });
    let notes = stale_notes(report, query);
    let nothing = if report.examined == 0 {
        "No stale pages found.".to_string()
    } else {
        format!(
            "Nothing to list among the {} stale results looked at.",
            report.examined
        )
    };
    // `table` prints no footnote under an empty table, so the line in its
    // place says them.
    let empty = std::iter::once(nothing)
        .chain(notes.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
    notes.into_iter().fold(
        Listing::new(Table::new(columns).rows(rows)).empty_text(empty),
        Listing::note,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn command(args: &[&str]) -> StaleCommand {
        StaleCommand::try_parse_from(std::iter::once("stale").chain(args.iter().copied())).unwrap()
    }

    async fn mount_search(server: &MockServer, ids: &[&str]) {
        let results: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({
                    "content": {"id": id, "type": "page", "title": format!("T{id}"),
                                "space": {"key": "ENG"}},
                    "lastModified": "2025-01-02T03:04:05.000Z"
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"results": results, "totalSize": ids.len()})),
            )
            .mount(server)
            .await;
    }

    async fn mount_count(server: &MockServer, id: &str, segment: &str, count: u64) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/wiki/rest/api/analytics/content/{id}/{segment}"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": count})))
            .mount(server)
            .await;
    }

    async fn run(server: &MockServer, args: &[&str]) -> String {
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_stale(&ConfluenceApi::new(client), &command(args), &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn stale_lists_pages_with_their_views() {
        let server = MockServer::start().await;
        mount_search(&server, &["1", "2"]).await;
        mount_count(&server, "1", "views", 0).await;
        mount_count(&server, "2", "views", 40).await;
        mount_count(&server, "2", "viewers", 5).await;
        let out = run(&server, &[]).await;
        assert_eq!(
            out,
            "ID  TYPE  SPACE  MODIFIED    VIEWS  VIEWERS  TITLE\n\
             --  ----  -----  ----------  -----  -------  -----\n\
             1   page  ENG    2025-01-02      0        0  T1\n\
             2   page  ENG    2025-01-02     40        5  T2\n"
        );
    }

    #[tokio::test]
    async fn stale_says_how_much_was_left_unexamined() {
        let server = MockServer::start().await;
        mount_search(&server, &["1", "2"]).await;
        mount_count(&server, "1", "views", 0).await;
        mount_count(&server, "2", "views", 0).await;
        let out = run(&server, &["--limit", "1", "--max-views", "0"]).await;
        assert!(
            out.ends_with(
                "\nRead the views of 1 of 2 stale results, oldest first; more may match. Raise \
                 --limit, or pass 0 for no bound, to see more.\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn the_note_names_the_bound_that_was_reached() {
        let report = |total, examined| StaleReport {
            cql: String::new(),
            views_from: None,
            results: Vec::new(),
            total,
            examined,
            stale_total: None,
            has_more: true,
            skipped: Vec::new(),
        };
        let query = StaleQuery {
            limit: 5,
            scan_limit: 10,
            ..StaleQuery::default()
        };
        for (total, examined, flags) in [
            (5, 7, "--limit"),
            (2, 10, "--scan-limit"),
            (5, 10, "--limit and --scan-limit"),
            (2, 7, "--limit or --scan-limit"),
        ] {
            assert_eq!(bounds_to_raise(&report(total, examined), &query), flags);
        }
        assert_eq!(
            stale_notes(&report(5, 7), &query),
            [
                "Read the views of 7 stale results, oldest first; more may match. Raise --limit, \
              or pass 0 for no bound, to see more."
            ]
        );
    }

    #[tokio::test]
    async fn a_filter_that_drops_every_page_does_not_say_none_is_stale() {
        let server = MockServer::start().await;
        mount_search(&server, &["1"]).await;
        mount_count(&server, "1", "views", 3).await;
        let out = run(&server, &["--max-views", "0"]).await;
        assert_eq!(
            out,
            "Nothing to list among the 1 stale results looked at.\n"
        );
    }

    #[tokio::test]
    async fn an_empty_table_still_carries_the_notes() {
        let server = MockServer::start().await;
        mount_search(&server, &["1"]).await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/analytics/content/1/views"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_string(r#"{"message":"No content found with id : 1"}"#),
            )
            .mount(&server)
            .await;
        let out = run(&server, &[]).await;
        assert_eq!(
            out,
            "Nothing to list among the 1 stale results looked at.\n\
             Left out, as Confluence has no view counts for them (gone since it indexed \
             them, perhaps): 1\n"
        );
    }

    #[tokio::test]
    async fn stale_writes_one_json_line_per_page() {
        let server = MockServer::start().await;
        mount_search(&server, &["1"]).await;
        mount_count(&server, "1", "views", 0).await;
        let out = run(&server, &["-o", "jsonl"]).await;
        let line: serde_json::Value = serde_json::from_str(out.trim_end()).unwrap();
        assert_eq!(line["id"], "1");
        assert_eq!(line["views"], 0);
    }

    #[tokio::test]
    async fn stale_flags_shape_the_search_and_the_count_reads() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .and(query_param(
                "cql",
                "type IN (\"page\", \"blogpost\") AND lastmodified < now(\"-30d\") AND \
                 space = \"ENG\" AND ancestor = \"99\" ORDER BY lastmodified asc",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;
        let out = run(
            &server,
            &[
                "--days",
                "30",
                "--space",
                "ENG",
                "--under",
                "99",
                "--type",
                "blogpost,page",
                "--views-from",
                "2026-01-01",
            ],
        )
        .await;
        assert_eq!(out, "No stale pages found.\n");
    }

    #[test]
    fn stale_defaults_and_refusals() {
        let query = command(&[]).query();
        assert_eq!(query, StaleQuery::default());
        for args in [
            vec!["stale", "--type", "folder"],
            vec!["stale", "--days", "-1"],
            vec!["stale", "--views-from", "2026-13-01"],
            vec!["stale", "--space", ""],
            vec!["stale", "--under", "  "],
        ] {
            assert!(StaleCommand::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[tokio::test]
    async fn execute_searches_with_the_environment_s_credentials() {
        let server = MockServer::start().await;
        mount_search(&server, &[]).await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        command(&[]).execute().await.unwrap();
    }
}
