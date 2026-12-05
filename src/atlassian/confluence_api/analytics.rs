//! View counts of Confluence pages and blog posts, and the finder of stale
//! ones built on them (rust-works/jiraiya#462).
//!
//! `GET /wiki/rest/api/analytics/content/{id}/views` and `.../viewers` answer
//! how many times a page or blog post was viewed, and by how many people. Both
//! answer `{"id": ..., "count": ...}`, so no person is named. Atlassian
//! publishes them for Confluence Cloud only, and its Free plan has no page
//! analytics.
//!
//! [`ConfluenceApi::find_stale`] lists content that nobody has changed in a
//! number of days: CQL picks it (`lastmodified < now("-180d")`), the oldest
//! change first, and the views of each hit are then read, one request a hit.
//!
//! Observed on a Cloud site:
//!
//! - `fromDate` takes a date or a timestamp. A date that does not exist, such
//!   as 30 February, is accepted, and `20261201` is answered with HTTP 500, so
//!   jiraiya takes a [`Date`] and sends midnight UTC at its start.
//! - A draft and an ID that is no content's are answered with HTTP 404 and
//!   `No content found with id`. A page just moved to the trash was still
//!   answered with counts.
//! - Reading a page through the REST API added no view.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use clap::ValueEnum;
use futures::stream::{self, StreamExt, TryStreamExt};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use super::{ConfluenceApi, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{ConfluenceSearchResult, SearchExcerpt};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::query_literal::cql_literal;
use crate::atlassian::request_url::{path_segment, query_value};

/// How many pages have their counts read at once.
const CONCURRENT_READS: usize = 4;

/// The days without a change after which content counts as stale, unless said
/// otherwise.
pub const DEFAULT_STALE_DAYS: u32 = 180;

/// The most stale content a finder lists, unless said otherwise.
pub const DEFAULT_STALE_LIMIT: u32 = 25;

/// The most stale content whose views a finder reads, unless said otherwise.
pub const DEFAULT_SCAN_LIMIT: u32 = 500;

/// The hits asked of the search beyond those to list, when every hit is
/// listed, so that one without counts has another to take its place.
const SPARE_HITS: u32 = 25;

/// What Confluence says of an ID it has no counts for.
const NO_CONTENT: &str = "No content found with id";

/// Reads the date views are counted from: `YYYY-MM-DD`, a date that exists.
///
/// # Errors
///
/// Anything else.
pub fn parse_views_date(input: &str) -> Result<Date, String> {
    let text = input.trim();
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped
        .then(|| text.parse::<Date>().ok())
        .flatten()
        .ok_or_else(|| format!("invalid date {input:?}: expected YYYY-MM-DD, such as 2026-01-31"))
}

/// The kinds of content a stale finder looks through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum StaleType {
    /// Pages.
    Page,
    /// Blog posts.
    #[value(name = "blogpost")]
    BlogPost,
}

impl StaleType {
    /// The name CQL gives the type.
    fn cql_name(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::BlogPost => "blogpost",
        }
    }
}

/// The view counts of one page or blog post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentViewCounts {
    /// Content ID.
    pub id: String,
    /// How many times it was viewed.
    pub views: u64,
    /// How many distinct people viewed it.
    pub viewers: u64,
}

/// The view counts of the content asked about, in the order asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentViewsReport {
    /// The date views are counted from (midnight UTC); absent for every view
    /// Confluence holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// One entry per ID.
    pub results: Vec<ContentViewCounts>,
}

/// What a stale finder looks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleQuery {
    /// Content not changed in this many days is stale.
    pub days: u32,
    /// Only content of the space with this key.
    pub space: Option<String>,
    /// Only content below the page or folder with this ID.
    pub under: Option<String>,
    /// The kinds of content; none means pages.
    pub types: Vec<StaleType>,
    /// Only content viewed at most this many times.
    pub max_views: Option<u64>,
    /// Count views from this date on.
    pub views_from: Option<Date>,
    /// The most content to list, `0` for no bound.
    pub limit: u32,
    /// The most stale content whose views are read, `0` for no bound.
    pub scan_limit: u32,
}

impl Default for StaleQuery {
    fn default() -> Self {
        Self {
            days: DEFAULT_STALE_DAYS,
            space: None,
            under: None,
            types: Vec::new(),
            max_views: None,
            views_from: None,
            limit: DEFAULT_STALE_LIMIT,
            scan_limit: DEFAULT_SCAN_LIMIT,
        }
    }
}

impl StaleQuery {
    /// The CQL that picks the stale content, oldest change first. A blank
    /// `space` or `under` counts as absent.
    pub fn cql(&self) -> String {
        let types: BTreeSet<StaleType> = self.types.iter().copied().collect();
        let names: Vec<String> = types
            .iter()
            .map(|kind| cql_literal(kind.cql_name()))
            .collect();
        let type_clause = match names.as_slice() {
            [] => format!("type = {}", cql_literal(StaleType::Page.cql_name())),
            [one] => format!("type = {one}"),
            many => format!("type IN ({})", many.join(", ")),
        };
        let mut clauses = vec![
            type_clause,
            format!("lastmodified < now(\"-{}d\")", self.days),
        ];
        let present = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(cql_literal)
        };
        if let Some(space) = present(&self.space) {
            clauses.push(format!("space = {space}"));
        }
        if let Some(under) = present(&self.under) {
            clauses.push(format!("ancestor = {under}"));
        }
        format!("{} ORDER BY lastmodified asc", clauses.join(" AND "))
    }

    /// How many stale hits to ask the search for: no more than are scanned,
    /// and, when no view filter can drop one, no more than are listed and
    /// [`SPARE_HITS`]. `0` is no bound.
    fn candidates(&self) -> u32 {
        let listed = if self.max_views.is_none() && self.limit > 0 {
            self.limit.saturating_add(SPARE_HITS)
        } else {
            0
        };
        [listed, self.scan_limit]
            .into_iter()
            .filter(|bound| *bound > 0)
            .min()
            .unwrap_or(0)
    }
}

/// One stale page or blog post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StaleContent {
    /// Content ID.
    pub id: String,
    /// Title.
    pub title: String,
    /// `page` or `blogpost`.
    #[serde(rename = "type")]
    pub content_type: String,
    /// Space key, or empty when Confluence names none.
    pub space_key: String,
    /// Absolute link in the Confluence web UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// When it last changed (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// How many times it was viewed.
    pub views: u64,
    /// How many distinct people viewed it.
    pub viewers: u64,
}

/// What a stale finder found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StaleReport {
    /// The CQL that picked the stale content.
    pub cql: String,
    /// The date views are counted from (midnight UTC); absent for every view
    /// Confluence holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub views_from: Option<String>,
    /// The stale content that passes the view filter, oldest change first.
    pub results: Vec<StaleContent>,
    /// The number of results.
    pub total: u32,
    /// How many stale hits had their views asked for.
    pub examined: u32,
    /// Confluence's count of all the stale content, before the view filter.
    /// Absent when Confluence does not report it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_total: Option<u32>,
    /// Whether stale content was left unexamined, so more may match.
    pub has_more: bool,
    /// IDs the search returned that have no view counts, such as content
    /// gone since Confluence indexed it. They are not among the results.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

/// One of the two counts Confluence keeps of a page or blog post.
#[derive(Debug, Clone, Copy)]
enum Count {
    /// Every view.
    Views,
    /// The distinct people who viewed it.
    Viewers,
}

impl Count {
    /// The last segment of the endpoint, which is also the plural noun.
    fn segment(self) -> &'static str {
        match self {
            Self::Views => "views",
            Self::Viewers => "viewers",
        }
    }
}

/// The response of both analytics endpoints.
#[derive(Deserialize)]
struct CountResponse {
    /// Required, so a body that is not a count fails to parse rather than
    /// reading as no views.
    count: u64,
}

/// What one stale hit turned out to be.
enum Examined {
    /// It passes the view filter.
    Listed(StaleContent),
    /// It was viewed too often.
    Viewed,
    /// Confluence has no counts for it.
    Gone(String),
}

/// A date as `fromDate` is sent it: midnight UTC at its start.
fn from_date_value(date: Date) -> String {
    format!("{date}T00:00:00Z")
}

impl ConfluenceApi {
    /// Reads one count of the content `id`, from `from` on when given. `None`
    /// when Confluence has no content with that ID to count.
    async fn content_count(
        &self,
        id: &str,
        count: Count,
        from: Option<Date>,
    ) -> Result<Option<u64>> {
        let segment = count.segment();
        let mut url = self.client.confluence_rest_url(&format!(
            "analytics/content/{}/{segment}",
            path_segment("content ID", id)?
        ));
        if let Some(from) = from {
            url.push_str("?fromDate=");
            url.push_str(&query_value(&from_date_value(from)));
        }
        let failed = || format!("Failed to read the {segment} of {id}");
        let response = self.client.get_json(&url).await.with_context(failed)?;
        let response = match AtlassianClient::ensure_success(response).await {
            Ok(response) => response,
            Err(error) => {
                return match error.downcast_ref::<AtlassianError>() {
                    Some(AtlassianError::ApiRequestFailed { status: 404, body })
                        if body.contains(NO_CONTENT) =>
                    {
                        Ok(None)
                    }
                    Some(AtlassianError::ApiRequestFailed {
                        status: 403 | 404, ..
                    }) => Err(error.context(format!(
                        "{}. Page analytics needs a paid Confluence plan (the Free plan has \
                         none) and permission to view the content",
                        failed()
                    ))),
                    _ => Err(error.context(failed())),
                };
            }
        };
        let body: CountResponse = AtlassianClient::parse_json(
            response,
            "Failed to parse the Confluence analytics response",
        )
        .await?;
        Ok(Some(body.count))
    }

    /// The viewers of content that has `views` views. Content never viewed has
    /// no viewer, so nothing is asked about it.
    async fn viewers_of(&self, id: &str, views: u64, from: Option<Date>) -> Result<Option<u64>> {
        if views == 0 {
            return Ok(Some(0));
        }
        self.content_count(id, Count::Viewers, from).await
    }

    /// Reads the view counts of one page or blog post.
    async fn view_counts(&self, id: String, from: Option<Date>) -> Result<ContentViewCounts> {
        let counts = match self.content_count(&id, Count::Views, from).await? {
            Some(views) => self
                .viewers_of(&id, views, from)
                .await?
                .map(|viewers| (views, viewers)),
            None => None,
        };
        let Some((views, viewers)) = counts else {
            anyhow::bail!(
                "Confluence has no view counts for {id}: no page or blog post has that ID, you \
                 cannot view it, or it is a draft"
            );
        };
        Ok(ContentViewCounts { id, views, viewers })
    }

    /// Reads the view and viewer counts of each page or blog post of `ids`,
    /// counting from the start of `from` (UTC) when given. Any ID without
    /// counts fails the whole read.
    ///
    /// `GET /wiki/rest/api/analytics/content/{id}/views` and `.../viewers`.
    pub async fn content_views(
        &self,
        ids: &[String],
        from: Option<Date>,
    ) -> Result<ContentViewsReport> {
        self.require_cloud("Reading Confluence view counts", Gap::CloudOnly)?;
        // Refuses an ID that cannot be sent before any is.
        for id in ids {
            path_segment("content ID", id)?;
        }
        let results = stream::iter(ids.to_vec())
            .map(|id| self.view_counts(id, from))
            .buffered(CONCURRENT_READS)
            .try_collect()
            .await?;
        Ok(ContentViewsReport {
            from: from.map(|date| date.to_string()),
            results,
        })
    }

    /// Reads the counts of one stale hit and applies the view filter.
    async fn examine(&self, hit: ConfluenceSearchResult, query: &StaleQuery) -> Result<Examined> {
        let from = query.views_from;
        let Some(views) = self.content_count(&hit.id, Count::Views, from).await? else {
            return Ok(Examined::Gone(hit.id));
        };
        if query.max_views.is_some_and(|max| views > max) {
            return Ok(Examined::Viewed);
        }
        let Some(viewers) = self.viewers_of(&hit.id, views, from).await? else {
            return Ok(Examined::Gone(hit.id));
        };
        Ok(Examined::Listed(StaleContent {
            id: hit.id,
            title: hit.title,
            content_type: hit.content_type,
            space_key: hit.space_key,
            url: hit.url,
            last_modified: hit.last_modified,
            views,
            viewers,
        }))
    }

    /// Lists the pages (or blog posts) `query` finds stale, oldest change
    /// first, each with its view counts.
    ///
    /// `GET /wiki/rest/api/search` picks them, then the analytics endpoints
    /// are read for each, until `query.limit` are listed or the hits asked of
    /// the search (at most `query.scan_limit`) are used up.
    pub async fn find_stale(&self, query: &StaleQuery) -> Result<StaleReport> {
        self.require_cloud("Finding stale Confluence content", Gap::CloudOnly)?;
        let cql = query.cql();
        let found = self
            .client
            .search_confluence(&cql, query.candidates(), SearchExcerpt::None)
            .await
            .context("Failed to search for stale content")?;

        let hits = found.results.len();
        let mut reads = stream::iter(found.results)
            .map(|hit| self.examine(hit, query))
            .buffered(CONCURRENT_READS);
        let (mut results, mut skipped, mut examined) = (Vec::new(), Vec::new(), 0_usize);
        while let Some(outcome) = reads.try_next().await? {
            examined += 1;
            match outcome {
                Examined::Listed(content) => results.push(content),
                Examined::Viewed => {}
                Examined::Gone(id) => skipped.push(id),
            }
            if query.limit > 0 && results.len() >= query.limit as usize {
                break;
            }
        }

        Ok(StaleReport {
            cql,
            views_from: query.views_from.map(|date| date.to_string()),
            total: results.len() as u32,
            results,
            examined: examined as u32,
            stale_total: found.total_size,
            has_more: found.has_more || examined < hits,
            skipped,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn api() -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    fn endpoint(id: &str, segment: &str) -> String {
        format!("/wiki/rest/api/analytics/content/{id}/{segment}")
    }

    async fn mount(server: &MockServer, id: &str, segment: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(endpoint(id, segment)))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn count(count: u64) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"id": 1, "count": count}))
    }

    fn gone(id: &str) -> ResponseTemplate {
        ResponseTemplate::new(404)
            .set_body_json(json!({"message": format!("No content found with id : {id}")}))
    }

    /// Mounts `views` views of `id`, and as many viewers as half of them.
    async fn viewed(server: &MockServer, id: &str, views: u64) {
        mount(server, id, "views", count(views)).await;
        mount(server, id, "viewers", count(views.div_ceil(2))).await;
    }

    async fn search(server: &MockServer, ids: &[&str], extra: Value) {
        let results: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({
                    "content": {"id": id, "type": "page", "title": format!("T{id}")},
                    "url": format!("/spaces/ENG/pages/{id}"),
                    "lastModified": "2025-01-02T03:04:05.000Z"
                })
            })
            .collect();
        let mut body = json!({"results": results});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// The analytics paths requested, in order of path.
    async fn analytics_requests(server: &MockServer) -> Vec<String> {
        let mut paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter_map(|r| {
                r.url
                    .path()
                    .strip_prefix("/wiki/rest/api/analytics/content/")
                    .map(str::to_string)
            })
            .collect();
        paths.sort();
        paths
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    fn listed(report: &StaleReport) -> Vec<&str> {
        report.results.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn a_views_date_is_a_date_that_exists_written_in_full() {
        assert_eq!(
            parse_views_date(" 2026-01-31 ").unwrap(),
            Date::constant(2026, 1, 31)
        );
        for bad in [
            "",
            "2026-02-30",
            "2026-13-01",
            "2026-1-31",
            "20260131",
            "2026/01/31",
            "2026-01-31T00:00:00Z",
            "+02026-01-3",
            "yesterday!",
        ] {
            let err = parse_views_date(bad).unwrap_err();
            assert!(err.contains("YYYY-MM-DD"), "{bad}: {err}");
        }
    }

    #[test]
    fn the_cql_names_the_types_the_age_and_the_place() {
        let mut query = StaleQuery::default();
        assert_eq!(
            query.cql(),
            "type = \"page\" AND lastmodified < now(\"-180d\") ORDER BY lastmodified asc"
        );
        query.days = 0;
        query.types = vec![StaleType::BlogPost, StaleType::BlogPost];
        query.space = Some("  ".to_string());
        query.under = Some(String::new());
        assert_eq!(
            query.cql(),
            "type = \"blogpost\" AND lastmodified < now(\"-0d\") ORDER BY lastmodified asc"
        );
        query.types.push(StaleType::Page);
        query.space = Some("E\" OR type = \"page".to_string());
        query.under = Some(" 42 ".to_string());
        assert_eq!(
            query.cql(),
            "type IN (\"page\", \"blogpost\") AND lastmodified < now(\"-0d\") AND \
             space = \"E\\\" OR type = \\\"page\" AND ancestor = \"42\" \
             ORDER BY lastmodified asc"
        );
    }

    #[test]
    fn the_search_asks_for_no_more_hits_than_can_be_used() {
        for (max_views, limit, scan_limit, expected) in [
            (None, 25, 500, 50),
            (None, 0, 500, 500),
            (None, 25, 10, 10),
            (None, 25, 0, 50),
            (None, u32::MAX, 0, u32::MAX),
            (None, 0, 0, 0),
            // A filter may drop any hit, so only the scan bounds the search.
            (Some(0), 25, 500, 500),
            (Some(0), 25, 0, 0),
        ] {
            let query = StaleQuery {
                max_views,
                limit,
                scan_limit,
                ..StaleQuery::default()
            };
            assert_eq!(query.candidates(), expected, "{query:?}");
        }
    }

    #[tokio::test]
    async fn views_are_read_for_each_id_without_a_date_unless_given_one() {
        let (server, api) = api().await;
        Mock::given(method("GET"))
            .and(path(endpoint("1", "views")))
            .and(query_param_is_missing("fromDate"))
            .respond_with(count(3))
            .expect(1)
            .mount(&server)
            .await;
        mount(&server, "1", "viewers", count(2)).await;
        let report = api.content_views(&ids(&["1"]), None).await.unwrap();
        assert_eq!(report.from, None);
        assert_eq!(
            report.results,
            [ContentViewCounts {
                id: "1".to_string(),
                views: 3,
                viewers: 2
            }]
        );
    }

    #[tokio::test]
    async fn a_date_is_sent_to_both_endpoints() {
        let (server, api) = api().await;
        Mock::given(method("GET"))
            .and(query_param("fromDate", "2026-01-31T00:00:00Z"))
            .respond_with(count(4))
            .expect(2)
            .mount(&server)
            .await;
        let report = api
            .content_views(&ids(&["1"]), Some(Date::constant(2026, 1, 31)))
            .await
            .unwrap();
        assert_eq!(report.from.as_deref(), Some("2026-01-31"));
        assert_eq!(report.results[0].viewers, 4);
    }

    #[tokio::test]
    async fn content_never_viewed_is_not_asked_for_viewers() {
        let (server, api) = api().await;
        mount(&server, "1", "views", count(0)).await;
        let report = api.content_views(&ids(&["1"]), None).await.unwrap();
        assert_eq!(report.results[0].viewers, 0);
        assert_eq!(analytics_requests(&server).await, ["1/views"]);
    }

    #[tokio::test]
    async fn an_id_without_counts_fails_the_read() {
        let (server, api) = api().await;
        mount(&server, "1", "views", gone("1")).await;
        mount(&server, "2", "views", count(1)).await;
        mount(&server, "2", "viewers", gone("2")).await;
        for id in ["1", "2"] {
            let err = api.content_views(&ids(&[id]), None).await.unwrap_err();
            let message = err.to_string();
            assert!(
                message.starts_with(&format!("Confluence has no view counts for {id}:")),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn a_refusal_says_that_analytics_needs_a_paid_plan() {
        let (server, api) = api().await;
        mount(&server, "1", "views", ResponseTemplate::new(403)).await;
        mount(&server, "2", "views", ResponseTemplate::new(404)).await;
        mount(
            &server,
            "3",
            "views",
            ResponseTemplate::new(400).set_body_string("bad"),
        )
        .await;
        mount(
            &server,
            "4",
            "views",
            ResponseTemplate::new(200).set_body_json(json!({"id": 4})),
        )
        .await;
        for (id, plan) in [("1", true), ("2", true), ("3", false)] {
            let err = api.content_views(&ids(&[id]), None).await.unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.contains(&format!("Failed to read the views of {id}")),
                "{message}"
            );
            assert_eq!(
                message.contains("paid Confluence plan"),
                plan,
                "{id}: {message}"
            );
        }
        // A body without a count is not read as no views.
        let err = api.content_views(&ids(&["4"]), None).await.unwrap_err();
        assert!(format!("{err:#}").contains("Failed to parse"), "{err:#}");
    }

    #[tokio::test]
    async fn an_id_that_cannot_be_sent_stops_every_read() {
        let (server, api) = api().await;
        api.content_views(&ids(&["1", "../2"]), None)
            .await
            .unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn stale_content_is_listed_oldest_first_with_its_counts() {
        let (server, api) = api().await;
        search(&server, &["1", "2"], json!({"totalSize": 2})).await;
        viewed(&server, "1", 5).await;
        viewed(&server, "2", 0).await;
        let report = api.find_stale(&StaleQuery::default()).await.unwrap();
        assert_eq!(listed(&report), ["1", "2"]);
        let first = &report.results[0];
        assert_eq!((first.views, first.viewers), (5, 3));
        assert_eq!(first.title, "T1");
        assert_eq!(first.content_type, "page");
        assert!(first
            .url
            .as_deref()
            .unwrap()
            .ends_with("/spaces/ENG/pages/1"));
        assert_eq!(
            first.last_modified.as_deref(),
            Some("2025-01-02T03:04:05.000Z")
        );
        assert_eq!(
            (report.total, report.examined, report.stale_total),
            (2, 2, Some(2))
        );
        assert!(!report.has_more);
        assert!(report.skipped.is_empty());
        assert_eq!(report.cql, StaleQuery::default().cql());
    }

    #[tokio::test]
    async fn the_view_filter_keeps_the_rarely_viewed_and_asks_only_their_viewers() {
        let (server, api) = api().await;
        search(&server, &["1", "2", "3"], json!({})).await;
        viewed(&server, "1", 9).await;
        viewed(&server, "2", 2).await;
        viewed(&server, "3", 0).await;
        let query = StaleQuery {
            max_views: Some(2),
            ..StaleQuery::default()
        };
        let report = api.find_stale(&query).await.unwrap();
        assert_eq!(listed(&report), ["2", "3"]);
        assert_eq!((report.examined, report.has_more), (3, false));
        assert_eq!(
            analytics_requests(&server).await,
            ["1/views", "2/viewers", "2/views", "3/views"]
        );
    }

    #[tokio::test]
    async fn listing_stops_at_the_limit_and_says_more_may_match() {
        let (server, api) = api().await;
        search(&server, &["1", "2", "3"], json!({"totalSize": 3})).await;
        for id in ["1", "2", "3"] {
            viewed(&server, id, 0).await;
        }
        let query = StaleQuery {
            max_views: Some(0),
            limit: 2,
            ..StaleQuery::default()
        };
        let report = api.find_stale(&query).await.unwrap();
        assert_eq!(listed(&report), ["1", "2"]);
        assert_eq!((report.examined, report.has_more), (2, true));
        // The last hit filling the limit leaves none unexamined.
        let query = StaleQuery { limit: 3, ..query };
        let report = api.find_stale(&query).await.unwrap();
        assert_eq!((report.examined, report.has_more), (3, false));
    }

    #[tokio::test]
    async fn the_scan_limit_bounds_the_search_and_leaves_more() {
        let (server, api) = api().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .and(query_param("limit", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"content": {"id": "1", "type": "page", "title": "T"}}],
                "totalSize": 40,
                "_links": {"next": "/rest/api/search?cursor=x"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        viewed(&server, "1", 7).await;
        let query = StaleQuery {
            max_views: Some(0),
            scan_limit: 1,
            ..StaleQuery::default()
        };
        let report = api.find_stale(&query).await.unwrap();
        assert!(report.results.is_empty());
        assert_eq!(
            (report.examined, report.stale_total, report.has_more),
            (1, Some(40), true)
        );
    }

    #[tokio::test]
    async fn content_without_counts_is_left_out_and_named() {
        let (server, api) = api().await;
        search(&server, &["1", "2", "3"], json!({})).await;
        mount(&server, "1", "views", gone("1")).await;
        mount(&server, "2", "views", count(1)).await;
        mount(&server, "2", "viewers", gone("2")).await;
        viewed(&server, "3", 0).await;
        let report = api.find_stale(&StaleQuery::default()).await.unwrap();
        assert_eq!(listed(&report), ["3"]);
        assert_eq!(report.skipped, ["1", "2"]);
        assert_eq!(report.examined, 3);
    }

    #[tokio::test]
    async fn a_hit_without_counts_is_replaced_up_to_the_limit() {
        let (server, api) = api().await;
        search(&server, &["1", "2", "3"], json!({})).await;
        mount(&server, "1", "views", gone("1")).await;
        viewed(&server, "2", 0).await;
        viewed(&server, "3", 0).await;
        let query = StaleQuery {
            limit: 1,
            ..StaleQuery::default()
        };
        let report = api.find_stale(&query).await.unwrap();
        assert_eq!(listed(&report), ["2"]);
        assert_eq!(report.skipped, ["1"]);
        assert_eq!((report.examined, report.has_more), (2, true));
    }

    #[tokio::test]
    async fn a_failed_search_or_count_read_fails_the_finder() {
        let (server, api) = api().await;
        let err = api.find_stale(&StaleQuery::default()).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to search for stale content"),
            "{err:#}"
        );
        search(&server, &["1"], json!({})).await;
        mount(&server, "1", "views", ResponseTemplate::new(403)).await;
        let err = api.find_stale(&StaleQuery::default()).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("paid Confluence plan"),
            "{err:#}"
        );
        server.reset().await;
        search(&server, &["1"], json!({})).await;
        mount(&server, "1", "views", count(1)).await;
        mount(&server, "1", "viewers", ResponseTemplate::new(403)).await;
        let err = api.find_stale(&StaleQuery::default()).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read the viewers of 1"),
            "{err:#}"
        );
    }
}
