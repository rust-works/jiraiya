//! Reading the view and edit restrictions of a page or other content, and the
//! view restrictions it inherits from its ancestors
//! (rust-works/jiraiya#519).
//!
//! `GET /wiki/rest/api/content/{id}/restriction` pages the users and groups of
//! each operation with `start` and `limit`, so a full list is followed until
//! one comes back short. Confluence inherits view restrictions down the page
//! tree and edit restrictions not at all, so only an ancestor's `read` entry
//! is reported as inherited.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{ConfluenceApi, Gap, TREE_COLLECTIONS, TREE_READS};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ConfluenceContentType, ConfluenceGroup, ConfluenceInheritedRestriction,
    ConfluenceOperationRestriction, ConfluenceRestrictionUser, ConfluenceRestrictions,
    RestrictionReadOptions,
};

/// The users, and the groups, asked for in one request. Confluence may answer
/// fewer, and says how many it answers.
const RESTRICTION_PAGE_LIMIT: u32 = 100;

/// The operation whose restrictions are inherited.
const VIEW_OPERATION: &str = "read";

/// A response of `GET /wiki/rest/api/content/{id}/restriction`. Every list is
/// required, so a response that leaves one out is not taken for content that
/// is not restricted.
#[derive(Deserialize)]
struct RestrictionPage {
    results: Vec<RawRestriction>,
}

#[derive(Deserialize)]
struct RawRestriction {
    operation: String,
    restrictions: RawSubjects,
    /// The restricted content, which `expand=content` asks for.
    #[serde(default)]
    content: Option<RawContent>,
}

#[derive(Deserialize)]
struct RawSubjects {
    user: RawList<RawUser>,
    group: RawList<ConfluenceGroup>,
}

#[derive(Deserialize)]
struct RawList<T> {
    results: Vec<T>,
    /// The most Confluence puts in the list, which can be under what was
    /// asked for.
    #[serde(default)]
    limit: Option<u32>,
}

impl<T> RawList<T> {
    /// Where the next page starts, counted from this one's, when this list is
    /// full and so may go on.
    fn step_if_full(&self) -> Option<u32> {
        let limit = self.limit.unwrap_or(RESTRICTION_PAGE_LIMIT);
        (limit > 0 && self.results.len() >= limit as usize).then_some(limit)
    }
}

/// The fields of a user that are kept, in a restriction or a watch. Confluence
/// sends more, such as the time zone and profile picture.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawUser {
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    account_type: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    public_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

impl RawUser {
    /// The user, with blank fields left out and the email address only when
    /// `include_email` asks for it.
    pub(super) fn into_user(self, include_email: bool) -> ConfluenceRestrictionUser {
        let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
        ConfluenceRestrictionUser {
            account_id: filled(self.account_id),
            display_name: filled(self.display_name).or_else(|| filled(self.public_name)),
            account_type: filled(self.account_type),
            email: filled(self.email).filter(|_| include_email),
        }
    }
}

#[derive(Deserialize)]
struct RawContent {
    #[serde(rename = "type", default)]
    content_type: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// One content's restrictions, from every page of them.
#[derive(Default)]
struct ReadRestrictions {
    content_type: Option<String>,
    title: Option<String>,
    restrictions: Vec<ConfluenceOperationRestriction>,
}

impl ReadRestrictions {
    /// Adds what `page` holds. Returns whether it named a user or group not
    /// seen before, and, when one of its lists is full, how far on the next
    /// page starts.
    fn add(&mut self, page: RestrictionPage, include_email: bool) -> (bool, Option<u32>) {
        let mut added = false;
        let mut step: Option<u32> = None;
        for entry in page.results {
            if let Some(content) = entry.content {
                self.content_type = self.content_type.take().or(content.content_type);
                self.title = self.title.take().or(content.title);
            }
            let known = self
                .restrictions
                .iter()
                .position(|known| known.operation == entry.operation);
            let index = known.unwrap_or_else(|| {
                self.restrictions.push(ConfluenceOperationRestriction {
                    operation: entry.operation,
                    users: Vec::new(),
                    groups: Vec::new(),
                });
                self.restrictions.len() - 1
            });
            let into = &mut self.restrictions[index];
            let RawSubjects { user, group } = entry.restrictions;
            // The shortest full list sets the step, so that none is skipped.
            for full in [user.step_if_full(), group.step_if_full()]
                .into_iter()
                .flatten()
            {
                step = Some(step.map_or(full, |step| step.min(full)));
            }
            for user in user.results {
                let user = user.into_user(include_email);
                if !into.users.contains(&user) {
                    into.users.push(user);
                    added = true;
                }
            }
            for group in group.results {
                if !into.groups.contains(&group) {
                    into.groups.push(group);
                    added = true;
                }
            }
        }
        (added, step)
    }
}

impl ConfluenceRestrictions {
    /// Whether the content is of a type that inherits view restrictions: one
    /// of the page tree, as content of an unsaid type may be. A blog post or
    /// a comment is in no tree.
    pub fn is_in_page_tree(&self) -> bool {
        self.content_type
            .as_deref()
            .is_none_or(|content_type| tree_collection(content_type).is_some())
    }
}

/// What messages call content of the type Confluence names `content_type`:
/// `content` when it names none.
pub(crate) fn content_noun(content_type: Option<&str>) -> &str {
    match content_type {
        Some(content_type) if content_type == ConfluenceContentType::BlogPost.as_str() => {
            ConfluenceContentType::BlogPost.noun()
        }
        Some(content_type) => content_type,
        None => "content",
    }
}

/// A response of `GET /wiki/rest/api/content/{id}/restriction?expand=content`,
/// read for what is restricted alone.
#[derive(Deserialize)]
struct RestrictedContentPage {
    results: Vec<RestrictedContentEntry>,
}

#[derive(Deserialize)]
struct RestrictedContentEntry {
    #[serde(default)]
    content: Option<RawContent>,
}

/// The v2 collection serving `content_type`, for content of the page tree.
fn tree_collection(content_type: &str) -> Option<&'static str> {
    TREE_COLLECTIONS
        .iter()
        .find(|(known, _)| *known == content_type)
        .map(|(_, collection)| *collection)
}

impl ConfluenceApi {
    /// Reads the view and edit restrictions of a page or other content, with
    /// every user and group they name, and, when `options` asks, the view
    /// restrictions it inherits from its ancestors.
    ///
    /// `GET /wiki/rest/api/content/{id}/restriction`, once more for each
    /// further page of users and groups. Inherited restrictions take a read of
    /// the ancestors (`GET /wiki/api/v2/{collection}/{id}/ancestors`) and one
    /// of each ancestor's restrictions.
    ///
    /// # Errors
    ///
    /// When any of those reads fails, so that an ancestor that could not be
    /// read is not taken for one that restricts nothing. Inherited
    /// restrictions are refused for content that is neither in the page tree
    /// nor a blog post.
    pub async fn get_content_restrictions(
        &self,
        content_id: &str,
        options: RestrictionReadOptions,
    ) -> Result<ConfluenceRestrictions> {
        self.require_cloud("Reading Confluence page restrictions", Gap::CloudOnly)?;
        let mut read = self
            .read_restrictions(content_id, options.include_email)
            .await?;
        let inherited = if options.inherited {
            let content_type = match read.content_type.take() {
                Some(content_type) => content_type,
                None => self
                    .content_type_and_status(content_id, TREE_READS)
                    .await?
                    .0
                    .with_context(|| {
                        format!(
                            "Confluence did not say what type content {content_id} is, so its \
                             ancestors could not be read"
                        )
                    })?,
            };
            let inherited = self
                .inherited_restrictions(content_id, &content_type, options.include_email)
                .await?;
            read.content_type = Some(content_type);
            Some(inherited)
        } else {
            None
        };
        Ok(ConfluenceRestrictions {
            id: content_id.to_string(),
            content_type: read.content_type,
            title: read.title,
            restrictions: read.restrictions,
            inherited,
        })
    }

    /// The type of content `content_id`, as the read of its restrictions
    /// gives it, or `None` when that does not say. The read answers for every
    /// type of content that has restrictions, and 404 for content that is not
    /// there or is in the trash.
    pub(super) async fn restricted_content_type(&self, content_id: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/restriction?expand=content",
            self.content_url(content_id)?
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence content restrictions")?;
        let page: RestrictedContentPage = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence content restrictions",
        )
        .await?;
        Ok(page
            .results
            .into_iter()
            .find_map(|entry| entry.content?.content_type))
    }

    /// The restrictions of one content, following each full list of users or
    /// groups to its end.
    async fn read_restrictions(
        &self,
        content_id: &str,
        include_email: bool,
    ) -> Result<ReadRestrictions> {
        let first = format!(
            "{}/restriction?expand=restrictions.user,restrictions.group,content\
             &limit={RESTRICTION_PAGE_LIMIT}",
            self.content_url(content_id)?
        );
        let mut url = first.clone();
        let mut start = 0_u32;
        let mut read = ReadRestrictions::default();
        loop {
            let response = self
                .client
                .get_json(&url)
                .await
                .context("Failed to fetch Confluence content restrictions")?;
            let page: RestrictionPage = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse Confluence content restrictions",
            )
            .await?;
            let (added, step) = read.add(page, include_email);
            let Some(step) = step else {
                return Ok(read);
            };
            // A full page that repeats what was read says `start` was not
            // heeded, and there is no telling what lies beyond it.
            if !added {
                anyhow::bail!(
                    "Incomplete listing of the restrictions on content {content_id}: Confluence \
                     repeated a page of users and groups"
                );
            }
            start = start.saturating_add(step);
            url = format!("{first}&start={start}");
        }
    }

    /// The view restrictions of the ancestors of `content_id`, which is
    /// `content_type` content, from the top of the space down. An ancestor
    /// without one is left out.
    async fn inherited_restrictions(
        &self,
        content_id: &str,
        content_type: &str,
        include_email: bool,
    ) -> Result<Vec<ConfluenceInheritedRestriction>> {
        // A blog post is in no tree.
        if content_type == ConfluenceContentType::BlogPost.as_str() {
            return Ok(Vec::new());
        }
        let Some(collection) = tree_collection(content_type) else {
            anyhow::bail!(
                "Content {content_id} is of type {content_type}: inherited restrictions are read \
                 only for a page, folder or other content of the page tree, or a blog post"
            );
        };
        let walk = self.walk_ancestors(collection, content_id).await?;
        // An ancestor above where the list stops could restrict viewing.
        if !walk.reaches_top {
            anyhow::bail!(
                "Incomplete listing of the ancestors of {content_id}: those above the highest \
                 of the {} read could not be listed, so what {content_id} inherits is not known",
                walk.ancestors.len()
            );
        }
        let mut inherited = Vec::new();
        for ancestor in walk.ancestors {
            let read = self
                .read_restrictions(&ancestor.id, include_email)
                .await
                .with_context(|| {
                    format!(
                        "Could not read the restrictions of {} {}, an ancestor of {content_id}, \
                         so what {content_id} inherits is not known",
                        ancestor.content_type, ancestor.id
                    )
                })?;
            let view = read.restrictions.into_iter().find(|restriction| {
                restriction.operation == VIEW_OPERATION
                    && !(restriction.users.is_empty() && restriction.groups.is_empty())
            });
            if let Some(view) = view {
                inherited.push(ConfluenceInheritedRestriction {
                    id: ancestor.id,
                    content_type: ancestor.content_type,
                    title: read.title,
                    users: view.users,
                    groups: view.groups,
                });
            }
        }
        Ok(inherited)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    fn user(account_id: &str) -> Value {
        json!({
            "type": "known",
            "accountId": account_id,
            "accountType": "atlassian",
            "displayName": format!("Name of {account_id}"),
            "email": format!("{account_id}@example.com"),
            "timeZone": "Etc/UTC"
        })
    }

    fn group(id: &str) -> Value {
        json!({"type": "group", "id": id, "name": format!("group-{id}")})
    }

    /// One operation's entry, its lists limited to `limit`.
    fn entry(operation: &str, users: &[Value], groups: &[Value], limit: u32) -> Value {
        json!({
            "operation": operation,
            "restrictions": {
                "user": {"results": users, "limit": limit, "start": 0, "size": users.len()},
                "group": {"results": groups, "limit": limit, "start": 0, "size": groups.len()}
            }
        })
    }

    /// The response for content of `content_type` titled `title`, with these
    /// view and edit users.
    fn restrictions(content_type: &str, title: &str, view: &[Value], edit: &[Value]) -> Value {
        let content = json!({"type": content_type, "title": title});
        let mut read = entry("read", view, &[], 100);
        read["content"] = content.clone();
        let mut update = entry("update", edit, &[], 100);
        update["content"] = content;
        json!({"results": [read, update]})
    }

    async fn mount_restrictions(server: &MockServer, id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/rest/api/content/{id}/restriction")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn mount_ancestors(server: &MockServer, collection: &str, id: &str, results: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/{collection}/{id}/ancestors")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": results})))
            .mount(server)
            .await;
    }

    async fn paths(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_string())
            .collect()
    }

    fn inherited_options() -> RestrictionReadOptions {
        RestrictionReadOptions {
            inherited: true,
            ..RestrictionReadOptions::default()
        }
    }

    #[tokio::test]
    async fn own_restrictions_take_one_read_and_keep_no_email() {
        let server = MockServer::start().await;
        let mut body = restrictions("page", "Roadmap", &[user("a")], &[]);
        body["results"][1]["restrictions"]["group"]["results"] = json!([group("g1")]);
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/3/restriction"))
            .and(query_param(
                "expand",
                "restrictions.user,restrictions.group,content",
            ))
            .and(query_param("limit", "100"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;

        let read = api(&server)
            .get_content_restrictions("3", RestrictionReadOptions::default())
            .await
            .unwrap();

        assert_eq!(
            serde_json::to_value(&read).unwrap(),
            json!({
                "id": "3",
                "type": "page",
                "title": "Roadmap",
                "restrictions": [
                    {
                        "operation": "read",
                        "users": [{
                            "account_id": "a",
                            "display_name": "Name of a",
                            "account_type": "atlassian"
                        }],
                        "groups": []
                    },
                    {
                        "operation": "update",
                        "users": [],
                        "groups": [{"id": "g1", "name": "group-g1"}]
                    }
                ]
            })
        );
        assert_eq!(paths(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn email_is_kept_when_asked_for() {
        let server = MockServer::start().await;
        let hidden = json!({"accountId": "b", "publicName": "Bee", "displayName": "", "email": ""});
        mount_restrictions(
            &server,
            "3",
            restrictions("page", "Roadmap", &[user("a"), hidden], &[]),
        )
        .await;

        let read = api(&server)
            .get_content_restrictions(
                "3",
                RestrictionReadOptions {
                    include_email: true,
                    ..RestrictionReadOptions::default()
                },
            )
            .await
            .unwrap();

        let users = &read.restrictions[0].users;
        assert_eq!(users[0].email.as_deref(), Some("a@example.com"));
        assert_eq!(users[1].email, None);
        // The public name stands in for a display name that is not given.
        assert_eq!(users[1].display_name.as_deref(), Some("Bee"));
    }

    /// Mounts the page of restrictions that starts at `start`.
    async fn mount_page(server: &MockServer, start: Option<&str>, entries: Value) {
        let mock = Mock::given(method("GET")).and(path("/wiki/rest/api/content/3/restriction"));
        let mock = match start {
            Some(start) => mock.and(query_param("start", start)),
            None => mock.and(query_param_is_missing("start")),
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": entries})))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn full_lists_are_followed_to_their_end() {
        let server = MockServer::start().await;
        // The site answers two to a page, whatever is asked for.
        mount_page(
            &server,
            None,
            json!([
                entry("read", &[user("a"), user("b")], &[group("g1")], 2),
                entry("update", &[], &[group("g1"), group("g2")], 2),
            ]),
        )
        .await;
        mount_page(
            &server,
            Some("2"),
            json!([
                entry("read", &[user("c"), user("d")], &[], 2),
                entry("update", &[], &[group("g3")], 2),
            ]),
        )
        .await;
        // Exactly two pages of users: the third page is empty.
        mount_page(
            &server,
            Some("4"),
            json!([entry("read", &[], &[], 2), entry("update", &[], &[], 2)]),
        )
        .await;

        let read = api(&server)
            .get_content_restrictions("3", RestrictionReadOptions::default())
            .await
            .unwrap();

        let ids: Vec<_> = read.restrictions[0]
            .users
            .iter()
            .filter_map(|user| user.account_id.as_deref())
            .collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
        assert_eq!(read.restrictions[0].groups.len(), 1);
        let groups: Vec<_> = read.restrictions[1]
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect();
        assert_eq!(groups, ["g1", "g2", "g3"]);
        assert_eq!(read.restrictions.len(), 2);
    }

    #[tokio::test]
    async fn a_repeated_full_page_is_an_incomplete_listing() {
        let server = MockServer::start().await;
        mount_restrictions(
            &server,
            "3",
            json!({"results": [entry("read", &[user("a")], &[group("g1")], 1)]}),
        )
        .await;

        let err = api(&server)
            .get_content_restrictions("3", RestrictionReadOptions::default())
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Incomplete listing of the restrictions on content 3: Confluence repeated a page of \
             users and groups"
        );
        assert_eq!(paths(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_response_without_a_list_is_not_taken_for_unrestricted() {
        for body in [
            json!({}),
            json!({"results": [{"operation": "read"}]}),
            json!({"results": [{"operation": "read", "restrictions": {"user": {"results": []}}}]}),
        ] {
            let server = MockServer::start().await;
            mount_restrictions(&server, "3", body.clone()).await;
            let err = api(&server)
                .get_content_restrictions("3", RestrictionReadOptions::default())
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Failed to parse Confluence content restrictions",
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn inherited_view_restrictions_are_listed_from_the_top() {
        let server = MockServer::start().await;
        mount_restrictions(
            &server,
            "4",
            restrictions("page", "Leaf", &[], &[user("me")]),
        )
        .await;
        mount_ancestors(
            &server,
            "pages",
            "4",
            json!([
                {"id": "1", "type": "page"},
                {"id": "2", "type": "folder"},
                {"id": "3", "type": "page"}
            ]),
        )
        .await;
        // The home page restricts only editing, which is not inherited.
        mount_restrictions(
            &server,
            "1",
            restrictions("page", "Home", &[], &[user("a")]),
        )
        .await;
        mount_restrictions(
            &server,
            "2",
            restrictions("folder", "Plans", &[user("b")], &[user("c")]),
        )
        .await;
        let mut mid = restrictions("page", "Mid", &[], &[]);
        mid["results"][0]["restrictions"]["group"]["results"] = json!([group("g1")]);
        mount_restrictions(&server, "3", mid).await;

        let read = api(&server)
            .get_content_restrictions("4", inherited_options())
            .await
            .unwrap();

        assert_eq!(
            serde_json::to_value(read.inherited.unwrap()).unwrap(),
            json!([
                {
                    "id": "2",
                    "type": "folder",
                    "title": "Plans",
                    "users": [{
                        "account_id": "b",
                        "display_name": "Name of b",
                        "account_type": "atlassian"
                    }],
                    "groups": []
                },
                {
                    "id": "3",
                    "type": "page",
                    "title": "Mid",
                    "users": [],
                    "groups": [{"id": "g1", "name": "group-g1"}]
                }
            ])
        );
        assert_eq!(
            paths(&server).await,
            [
                "/wiki/rest/api/content/4/restriction",
                "/wiki/api/v2/pages/4/ancestors",
                "/wiki/rest/api/content/1/restriction",
                "/wiki/rest/api/content/2/restriction",
                "/wiki/rest/api/content/3/restriction",
            ]
        );
    }

    #[tokio::test]
    async fn a_folders_ancestors_are_read_through_folders() {
        let server = MockServer::start().await;
        mount_restrictions(&server, "2", restrictions("folder", "Plans", &[], &[])).await;
        mount_ancestors(&server, "folders", "2", json!([])).await;

        let read = api(&server)
            .get_content_restrictions("2", inherited_options())
            .await
            .unwrap();

        assert_eq!(read.inherited, Some(Vec::new()));
    }

    #[tokio::test]
    async fn a_blog_post_inherits_nothing_and_reads_no_ancestors() {
        let server = MockServer::start().await;
        mount_restrictions(&server, "9", restrictions("blogpost", "News", &[], &[])).await;

        let read = api(&server)
            .get_content_restrictions("9", inherited_options())
            .await
            .unwrap();

        assert_eq!(read.inherited, Some(Vec::new()));
        assert_eq!(paths(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn inherited_restrictions_of_other_content_are_refused() {
        let server = MockServer::start().await;
        mount_restrictions(&server, "7", restrictions("comment", "Re: Plans", &[], &[])).await;

        let err = api(&server)
            .get_content_restrictions("7", inherited_options())
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Content 7 is of type comment: inherited restrictions are read only for a page, \
             folder or other content of the page tree, or a blog post"
        );
    }

    #[tokio::test]
    async fn an_ancestor_that_cannot_be_read_fails_the_read() {
        let server = MockServer::start().await;
        mount_restrictions(&server, "4", restrictions("page", "Leaf", &[], &[])).await;
        mount_ancestors(
            &server,
            "pages",
            "4",
            json!([{"id": "1", "type": "folder"}]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/1/restriction"))
            .respond_with(ResponseTemplate::new(403).set_body_string("no"))
            .mount(&server)
            .await;

        let err = api(&server)
            .get_content_restrictions("4", inherited_options())
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Could not read the restrictions of folder 1, an ancestor of 4, so what 4 inherits \
             is not known"
        );
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn a_type_not_said_is_read_before_the_ancestors() {
        let server = MockServer::start().await;
        mount_restrictions(
            &server,
            "4",
            json!({"results": [entry("read", &[], &[], 100)]}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/4"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "4", "status": "current", "spaceId": "5", "title": "Leaf"
            })))
            .mount(&server)
            .await;
        mount_ancestors(&server, "pages", "4", json!([])).await;

        let read = api(&server)
            .get_content_restrictions("4", inherited_options())
            .await
            .unwrap();

        assert_eq!(read.content_type.as_deref(), Some("page"));
        assert_eq!(read.inherited, Some(Vec::new()));
    }

    #[tokio::test]
    async fn ancestors_that_cannot_be_listed_to_the_top_fail_the_read() {
        // A full batch topped by a type that is not known to list ancestors,
        // and one topped by the content asked from.
        for (top_id, top_type) in [("1000", "hologram"), ("4", "page")] {
            let server = MockServer::start().await;
            mount_restrictions(&server, "4", restrictions("page", "Leaf", &[], &[])).await;
            let mut batch: Vec<Value> = (0..250)
                .map(|n| json!({"id": (2000 + n).to_string(), "type": "page"}))
                .collect();
            batch[0] = json!({"id": top_id, "type": top_type});
            mount_ancestors(&server, "pages", "4", Value::Array(batch)).await;

            let err = api(&server)
                .get_content_restrictions("4", inherited_options())
                .await
                .unwrap_err();

            assert_eq!(
                err.to_string(),
                "Incomplete listing of the ancestors of 4: those above the highest of the 250 \
                 read could not be listed, so what 4 inherits is not known"
            );
            assert_eq!(paths(&server).await.len(), 2, "{top_type}");
        }
    }

    #[tokio::test]
    async fn a_type_nobody_says_fails_the_inherited_read() {
        let server = MockServer::start().await;
        mount_restrictions(&server, "4", json!({"results": []})).await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/4"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let err = api(&server)
            .get_content_restrictions("4", inherited_options())
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Confluence did not say what type content 4 is, so its ancestors could not be read"
        );
    }
}
