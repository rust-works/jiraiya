//! Listing who watches a page, a blog post or a space
//! (rust-works/jiraiya#768).
//!
//! Confluence Cloud serves it only through REST API v1:
//! `GET /wiki/rest/api/content/{id}/notification/child-created` for the
//! watches of a page, `.../notification/created` for the space watches of the
//! space the page is in, and `GET /wiki/rest/api/space/{spaceKey}/watch` for
//! a space named by key. It lists no watchers of a label. Each is paged with
//! `start` and `limit`.

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::restrictions::RawUser;
use super::{ConfluenceApi, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ConfluenceSearchLinks, ConfluenceWatcher, ConfluenceWatcherList, WatchTarget, WatchedThrough,
    WatcherListOptions,
};
use crate::atlassian::request_url::path_segment;

/// The watches asked for in one request. Confluence may answer fewer, and says
/// how many it answers.
const WATCH_PAGE_LIMIT: u32 = 200;

/// A response of one of the watch listings. The list is required, so a
/// response that leaves it out is not taken for something nobody watches.
#[derive(Deserialize)]
struct WatchPage {
    results: Vec<RawWatch>,
    /// The most Confluence puts in a response, which can be under what was
    /// asked for.
    #[serde(default)]
    limit: Option<u32>,
    #[serde(rename = "_links", default)]
    links: Option<ConfluenceSearchLinks>,
}

#[derive(Deserialize)]
struct RawWatch {
    watcher: RawUser,
}

impl ConfluenceApi {
    /// Lists who watches a page or blog post, or a space. With
    /// [`WatcherListOptions::include_space`], a page's listing goes on with the
    /// watchers of its space. Email addresses are left out unless
    /// [`WatcherListOptions::include_email`] asks for them.
    ///
    /// # Errors
    ///
    /// Under a personal access token, for a label, for `include_space` on a
    /// space, and when a listing cannot be read to its end. Nothing partial is
    /// returned.
    pub async fn list_watchers(
        &self,
        target: WatchTarget<'_>,
        options: WatcherListOptions,
    ) -> Result<ConfluenceWatcherList> {
        self.require_cloud("Listing Confluence watchers", Gap::ResponseShape)?;
        // Every URL is built, and so every ID checked, before any is read.
        let listings = match target {
            WatchTarget::Content(id) => {
                let content = self.content_url(id)?;
                let mut listings = vec![(
                    format!("{content}/notification/child-created"),
                    WatchedThrough::Page,
                )];
                if options.include_space {
                    listings.push((
                        format!("{content}/notification/created"),
                        WatchedThrough::Space,
                    ));
                }
                listings
            }
            WatchTarget::Space(key) => {
                if options.include_space {
                    anyhow::bail!(
                        "The watchers of a page's space can be added to a page's listing only: \
                         a space's listing is of them already"
                    );
                }
                let key = path_segment("space key", key)?;
                vec![(
                    self.client
                        .confluence_rest_url(&format!("space/{key}/watch")),
                    WatchedThrough::Space,
                )]
            }
            WatchTarget::Label(_) => anyhow::bail!(
                "Confluence does not list the watchers of a label; `watcher status` says \
                 whether one user watches it"
            ),
        };
        let mut watchers = Vec::new();
        for (url, watches) in listings {
            let of = match watches {
                WatchedThrough::Page => target.to_string(),
                WatchedThrough::Space => match target {
                    WatchTarget::Content(_) => format!("the space of {target}"),
                    _ => target.to_string(),
                },
            };
            self.read_watches(&url, watches, options.include_email, &mut watchers)
                .await
                .with_context(|| format!("Failed to list the watchers of {of}"))?;
        }
        let total = u32::try_from(watchers.len()).unwrap_or(u32::MAX);
        Ok(ConfluenceWatcherList { total, watchers })
    }

    /// Adds to `watchers` every watch of the listing at `url`, following each
    /// next-page link, and asking on from a full response that gives none.
    async fn read_watches(
        &self,
        url: &str,
        watches: WatchedThrough,
        include_email: bool,
        watchers: &mut Vec<ConfluenceWatcher>,
    ) -> Result<()> {
        let first = format!("{url}?limit={WATCH_PAGE_LIMIT}");
        let mut url = first.clone();
        let mut visited = HashSet::from([url.clone()]);
        // Where this listing's entries begin among `watchers`.
        let own = watchers.len();
        let mut start = 0_usize;
        loop {
            let response = self.client.get_json(&url).await?;
            let page: WatchPage = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse the Confluence watchers response",
            )
            .await?;
            let limit = page.limit.unwrap_or(WATCH_PAGE_LIMIT) as usize;
            let full = limit > 0 && page.results.len() >= limit;
            start = start.saturating_add(page.results.len());
            let mut added = false;
            for watch in page.results {
                let user = watch.watcher.into_user(include_email);
                let watcher = ConfluenceWatcher {
                    account_id: user.account_id,
                    display_name: user.display_name,
                    account_type: user.account_type,
                    email: user.email,
                    watches,
                };
                // A user a later response repeats is listed once.
                if !watchers[own..].contains(&watcher) {
                    watchers.push(watcher);
                    added = true;
                }
            }
            url = match page.links.and_then(|links| links.next) {
                Some(next) => self.client.confluence_rest_next_url(&next),
                None if full => {
                    // A full response that repeats what was read says `start`
                    // was not heeded, and there is no telling what lies beyond.
                    if !added {
                        anyhow::bail!("Incomplete listing: Confluence repeated a page of watchers");
                    }
                    format!("{first}&start={start}")
                }
                None => return Ok(()),
            };
            if !visited.insert(url.clone()) {
                anyhow::bail!("Incomplete listing: Confluence repeated a next-page link");
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const PAGE_PATH: &str = "/wiki/rest/api/content/12345/notification/child-created";
    const PAGE_SPACE_PATH: &str = "/wiki/rest/api/content/12345/notification/created";
    const SPACE_PATH: &str = "/wiki/rest/api/space/ENG/watch";
    const PAGE: WatchTarget<'static> = WatchTarget::Content("12345");

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    fn watch(account_id: &str) -> Value {
        json!({
            "type": "watch",
            "contentId": 12345,
            "watcher": {
                "type": "known",
                "accountId": account_id,
                "accountType": "atlassian",
                "displayName": format!("Name of {account_id}"),
                "email": format!("{account_id}@example.com"),
                "timeZone": "Etc/UTC"
            }
        })
    }

    /// A response holding a watch by each of `ids`, under a limit of `limit`.
    fn watches(ids: &[&str], limit: u32, next: Option<&str>) -> Value {
        let results: Vec<Value> = ids.iter().map(|id| watch(id)).collect();
        let links = next.map_or_else(|| json!({}), |next| json!({"next": next}));
        json!({"results": results, "start": 0, "limit": limit, "size": ids.len(), "_links": links})
    }

    async fn mount(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Mounts the response to the request for `start`, or to the first one.
    async fn mount_at(server: &MockServer, start: Option<&str>, body: Value) {
        let mock = Mock::given(method("GET")).and(path(PAGE_PATH));
        let mock = match start {
            Some(start) => mock.and(query_param("start", start)),
            None => mock.and(query_param_is_missing("start")),
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    fn ids(list: &ConfluenceWatcherList) -> Vec<&str> {
        list.watchers
            .iter()
            .filter_map(|watcher| watcher.account_id.as_deref())
            .collect()
    }

    async fn requested(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_page_listing_reads_its_own_watches_and_keeps_no_email() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(PAGE_PATH))
            .and(query_param("limit", "200"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(watches(&["a"], 200, None)))
            .expect(1)
            .mount(&server)
            .await;

        let list = api(&server)
            .list_watchers(PAGE, WatcherListOptions::default())
            .await
            .unwrap();

        assert_eq!(
            serde_json::to_value(&list).unwrap(),
            json!({
                "watchers": [{
                    "account_id": "a",
                    "display_name": "Name of a",
                    "account_type": "atlassian",
                    "watches": "page"
                }],
                "total": 1
            })
        );
        assert_eq!(requested(&server).await, [PAGE_PATH]);
    }

    #[tokio::test]
    async fn include_space_lists_the_space_after_the_page_each_once_per_kind() {
        let server = MockServer::start().await;
        mount(&server, PAGE_PATH, watches(&["a"], 200, None)).await;
        mount(&server, PAGE_SPACE_PATH, watches(&["a", "b"], 200, None)).await;
        let options = WatcherListOptions {
            include_space: true,
            include_email: true,
        };

        let list = api(&server).list_watchers(PAGE, options).await.unwrap();

        let rows: Vec<_> = list
            .watchers
            .iter()
            .map(|w| {
                (
                    w.account_id.as_deref().unwrap(),
                    w.watches.as_str(),
                    w.email.as_deref().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("a", "page", "a@example.com"),
                ("a", "space", "a@example.com"),
                ("b", "space", "b@example.com"),
            ]
        );
        assert_eq!(list.total, 3);
        assert_eq!(requested(&server).await, [PAGE_PATH, PAGE_SPACE_PATH]);
    }

    #[tokio::test]
    async fn a_space_is_listed_by_its_key() {
        let server = MockServer::start().await;
        mount(
            &server,
            SPACE_PATH,
            json!({"results": [{
                "type": "space",
                "spaceKey": "ENG",
                "watcher": {"publicName": "Public", "displayName": "", "email": ""}
            }]}),
        )
        .await;
        let options = WatcherListOptions {
            include_email: true,
            ..WatcherListOptions::default()
        };

        let list = api(&server)
            .list_watchers(WatchTarget::Space("ENG"), options)
            .await
            .unwrap();

        assert_eq!(
            serde_json::to_value(&list).unwrap(),
            json!({"total": 1, "watchers": [{"display_name": "Public", "watches": "space"}]})
        );
    }

    /// A response as long as the limit Confluence applied is asked past, from
    /// where it ended.
    #[tokio::test]
    async fn a_full_response_is_followed_by_offset() {
        let server = MockServer::start().await;
        mount_at(&server, None, watches(&["a", "b"], 2, None)).await;
        mount_at(&server, Some("2"), watches(&["b", "c"], 2, None)).await;
        mount_at(&server, Some("4"), watches(&[], 2, None)).await;

        let list = api(&server)
            .list_watchers(PAGE, WatcherListOptions::default())
            .await
            .unwrap();

        // `b`, which two responses hold, is listed once.
        assert_eq!(ids(&list), ["a", "b", "c"]);
        assert_eq!(list.total, 3);
    }

    /// A watcher with no account ID is a new one all the same, so a full
    /// response of them does not read as one repeated.
    #[tokio::test]
    async fn watchers_without_an_account_id_are_told_apart() {
        let server = MockServer::start().await;
        let named =
            |name: &str| json!({"results": [{"watcher": {"displayName": name}}], "limit": 1});
        mount_at(&server, None, named("Ada")).await;
        mount_at(&server, Some("1"), named("Grace")).await;
        mount_at(&server, Some("2"), json!({"results": [], "limit": 1})).await;

        let list = api(&server)
            .list_watchers(PAGE, WatcherListOptions::default())
            .await
            .unwrap();

        let names: Vec<_> = list
            .watchers
            .iter()
            .filter_map(|watcher| watcher.display_name.as_deref())
            .collect();
        assert_eq!(names, ["Ada", "Grace"]);
    }

    #[tokio::test]
    async fn a_next_link_is_followed_even_from_a_short_response() {
        let server = MockServer::start().await;
        let next = "/rest/api/content/12345/notification/child-created?limit=200&start=7";
        mount_at(&server, None, watches(&["a"], 200, Some(next))).await;
        mount_at(&server, Some("7"), watches(&["b"], 200, None)).await;

        let list = api(&server)
            .list_watchers(PAGE, WatcherListOptions::default())
            .await
            .unwrap();

        assert_eq!(ids(&list), ["a", "b"]);
    }

    #[tokio::test]
    async fn a_listing_that_does_not_advance_fails() {
        let next = "/rest/api/content/12345/notification/child-created?limit=200";
        for (body, message) in [
            (watches(&["a"], 1, None), "repeated a page of watchers"),
            (
                watches(&["a"], 200, Some(next)),
                "repeated a next-page link",
            ),
        ] {
            let server = MockServer::start().await;
            mount(&server, PAGE_PATH, body).await;
            let err = api(&server)
                .list_watchers(PAGE, WatcherListOptions::default())
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains("page 12345"), "{err}");
            assert!(err.contains(message), "{err}");
        }
    }

    /// Nothing partial is returned, and the error names the listing that
    /// failed.
    #[tokio::test]
    async fn a_failed_space_listing_fails_the_whole_read() {
        let server = MockServer::start().await;
        mount(&server, PAGE_PATH, watches(&["a"], 200, None)).await;
        Mock::given(method("GET"))
            .and(path(PAGE_SPACE_PATH))
            .respond_with(ResponseTemplate::new(403).set_body_string("not permitted"))
            .mount(&server)
            .await;
        let options = WatcherListOptions {
            include_space: true,
            ..WatcherListOptions::default()
        };

        let err = api(&server).list_watchers(PAGE, options).await.unwrap_err();

        let err = format!("{err:#}");
        assert!(
            err.starts_with("Failed to list the watchers of the space of page 12345"),
            "{err}"
        );
        assert!(err.contains("not permitted"), "{err}");
    }

    /// A response with no list is not taken for something nobody watches.
    #[tokio::test]
    async fn a_response_without_results_fails() {
        let server = MockServer::start().await;
        mount(&server, SPACE_PATH, json!({})).await;

        let err = api(&server)
            .list_watchers(WatchTarget::Space("ENG"), WatcherListOptions::default())
            .await
            .unwrap_err();

        let err = format!("{err:#}");
        assert!(err.contains("watchers of space ENG"), "{err}");
        assert!(
            err.contains("Failed to parse the Confluence watchers response"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn what_cannot_be_listed_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let include_space = WatcherListOptions {
            include_space: true,
            ..WatcherListOptions::default()
        };
        for (target, options, message) in [
            (
                WatchTarget::Label("release"),
                WatcherListOptions::default(),
                "does not list the watchers of a label",
            ),
            (
                WatchTarget::Space("ENG"),
                include_space,
                "to a page's listing only",
            ),
            (
                WatchTarget::Content("1/2"),
                include_space,
                "Invalid content ID",
            ),
            (
                WatchTarget::Space("A/B"),
                WatcherListOptions::default(),
                "Invalid space key",
            ),
        ] {
            let err = api(&server)
                .list_watchers(target, options)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(message), "{err:#}");
        }
        assert!(requested(&server).await.is_empty());
    }
}
