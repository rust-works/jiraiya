//! CLI command for the view counts of Confluence pages and blog posts.

use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;
use jiff::civil::Date;

use crate::atlassian::confluence_api::{parse_views_date, ConfluenceApi, ContentViewsReport};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Shows how often Confluence pages and blog posts were viewed.
#[derive(Parser)]
pub struct ViewsCommand {
    /// Page or blog post IDs. Each also takes its URL.
    #[arg(required = true, value_name = "ID", value_parser = pasted_url::content_id)]
    pub ids: Vec<String>,

    /// Count views from the start of this date (`YYYY-MM-DD`, UTC) instead of
    /// every view Confluence holds.
    #[arg(long, value_name = "DATE", value_parser = parse_views_date)]
    pub from: Option<Date>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ViewsCommand {
    /// Executes the command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_views(&api, &self, &mut io::stdout()).await
    }
}

/// Reads the counts and writes them.
async fn run_views(
    api: &ConfluenceApi,
    cmd: &ViewsCommand,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let report = api.content_views(&cmd.ids, cmd.from).await?;
    write_listing(&report, &cmd.output, out, || views_listing(&report))
}

/// View counts as a listing.
fn views_listing(report: &ContentViewsReport) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("VIEWS").right(),
        Column::new("VIEWERS").right(),
    ];
    let rows = report.results.iter().map(|counts| {
        vec![
            Cell::new(&counts.id),
            Cell::new(counts.views.to_string()),
            Cell::new(counts.viewers.to_string()),
        ]
    });
    Listing::new(Table::new(columns).rows(rows))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn command(args: &[&str]) -> ViewsCommand {
        ViewsCommand::try_parse_from(std::iter::once("views").chain(args.iter().copied())).unwrap()
    }

    async fn mount_count(server: &MockServer, id: &str, segment: &str, count: u64) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/wiki/rest/api/analytics/content/{id}/{segment}"
            )))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 1, "count": count})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    async fn run(server: &MockServer, args: &[&str]) -> Result<String> {
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_views(&ConfluenceApi::new(client), &command(args), &mut out).await?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn views_lists_each_id_in_the_order_asked() {
        let server = MockServer::start().await;
        mount_count(&server, "20", "views", 12).await;
        mount_count(&server, "20", "viewers", 3).await;
        mount_count(&server, "10", "views", 7).await;
        mount_count(&server, "10", "viewers", 7).await;
        let out = run(&server, &["20", "10"]).await.unwrap();
        assert_eq!(
            out,
            "ID  VIEWS  VIEWERS\n\
             --  -----  -------\n\
             20     12        3\n\
             10      7        7\n"
        );
    }

    #[tokio::test]
    async fn views_from_a_date_sends_midnight_utc_and_reports_the_date() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("fromDate", "2026-01-31T00:00:00Z"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 1, "count": 2})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let out = run(&server, &["10", "--from", "2026-01-31", "-o", "json"])
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "from": "2026-01-31",
                "results": [{"id": "10", "views": 2, "viewers": 2}]
            })
        );
    }

    #[tokio::test]
    async fn views_write_one_json_line_per_id() {
        let server = MockServer::start().await;
        mount_count(&server, "10", "views", 0).await;
        let out = run(&server, &["10", "-o", "jsonl"]).await.unwrap();
        assert_eq!(out, "{\"id\":\"10\",\"views\":0,\"viewers\":0}\n");
    }

    #[test]
    fn views_takes_urls_and_refuses_a_bad_date_or_no_id() {
        let cmd = command(&["https://example.atlassian.net/wiki/spaces/ENG/pages/123/Title"]);
        assert_eq!(cmd.ids, ["123"]);
        for args in [
            vec!["views"],
            vec!["views", "1", "--from", "2026-02-30"],
            vec!["views", "1", "--from", "20260201"],
            vec!["views", "1", "--from", "yesterday"],
        ] {
            assert!(ViewsCommand::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[tokio::test]
    async fn execute_reads_the_counts_with_the_environment_s_credentials() {
        let server = MockServer::start().await;
        mount_count(&server, "10", "views", 0).await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        command(&["10"]).execute().await.unwrap();
    }
}
