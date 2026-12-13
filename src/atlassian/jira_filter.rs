//! Saved JIRA filters (`/rest/api/3/filter`): listing, reading, creating,
//! updating, deleting and favouriting them.
//!
//! A new filter gets the account's default share scope unless it is created
//! with share permissions. A filter's shares and edit permissions can be set
//! here as whole lists, or changed one at a time in
//! [`super::jira_filter_share`].

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_filter_share::{
    FilterSharePermission, FilterShareSpec, SharePermissionEntry, ShareResolver,
};
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::unconfirmed_create::Create;

/// Filters requested per page of `GET /rest/api/3/filter/search`.
const FILTER_PAGE_SIZE: u32 = 100;

/// The fields `GET /rest/api/3/filter/search` leaves out unless expanded. The
/// other filter endpoints return them by default.
const FILTER_SEARCH_EXPAND: &str = "description,owner,jql,viewUrl,favourite";

/// A saved JIRA filter.
#[derive(Debug, Clone, Serialize)]
pub struct JiraFilter {
    /// Filter ID.
    pub id: String,
    /// Filter name (unique per owner).
    pub name: String,
    /// Filter description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The filter's JQL query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jql: Option<String>,
    /// Owner display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Owner account ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_account_id: Option<String>,
    /// Whether the filter is one of the caller's favourites.
    pub favourite: bool,
    /// The filter's page in the JIRA web UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_url: Option<String>,
    /// Who the filter is shared with (empty: only its owner), when the
    /// response carries it; `GET /rest/api/3/filter/search` leaves it out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_permissions: Option<Vec<FilterSharePermission>>,
    /// Who besides its owner can edit the filter, when the response carries
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_permissions: Option<Vec<FilterSharePermission>>,
}

/// Filters returned by a listing.
#[derive(Debug, Clone, Serialize)]
pub struct JiraFilterList {
    /// Filters returned.
    pub filters: Vec<JiraFilter>,
    /// Number of filters returned.
    pub total: u32,
}

/// Which filters a listing returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterListScope {
    /// Filters the caller owns (`GET /rest/api/3/filter/my`).
    Mine,
    /// The caller's favourite filters (`GET /rest/api/3/filter/favourite`).
    Favourite,
    /// Every filter visible to the caller, optionally narrowed by part of the
    /// name and by the owner's account ID (`GET /rest/api/3/filter/search`).
    Search {
        /// Text the filter name contains.
        name: Option<String>,
        /// Owner account ID.
        owner_account_id: Option<String>,
    },
}

/// The changes `update_filter` makes; `None` keeps the current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterUpdate {
    /// New name.
    pub name: Option<String>,
    /// New JQL.
    pub jql: Option<String>,
    /// New description (empty clears it).
    pub description: Option<String>,
    /// Who the filter is shared with, replacing every current share (empty:
    /// only its owner and editors).
    pub share_permissions: Option<Vec<FilterShareSpec>>,
    /// Who besides its owner can edit the filter, replacing every current
    /// edit permission (empty: only its owner).
    pub edit_permissions: Option<Vec<FilterShareSpec>>,
}

impl FilterUpdate {
    /// True when no field would change.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.jql.is_none()
            && self.description.is_none()
            && self.share_permissions.is_none()
            && self.edit_permissions.is_none()
    }
}

/// A filter to create.
#[derive(Debug, Clone, Copy)]
pub struct NewFilter<'a> {
    /// Filter name.
    pub name: &'a str,
    /// The filter's JQL query.
    pub jql: &'a str,
    /// Filter description.
    pub description: Option<&'a str>,
    /// Whether to add it to the caller's favourites.
    pub favourite: bool,
    /// Who to share it with (empty: the account's default share scope).
    pub shares: &'a [FilterShareSpec],
    /// Who besides its owner can edit it.
    pub editors: &'a [FilterShareSpec],
}

/// Wire shape of a filter in every `/rest/api/3/filter` response.
#[derive(Deserialize)]
struct FilterEntry {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    jql: Option<String>,
    #[serde(default)]
    owner: Option<FilterOwner>,
    #[serde(default)]
    favourite: bool,
    #[serde(rename = "viewUrl", default)]
    view_url: Option<String>,
    #[serde(rename = "sharePermissions", default)]
    share_permissions: Option<Vec<SharePermissionEntry>>,
    #[serde(rename = "editPermissions", default)]
    edit_permissions: Option<Vec<SharePermissionEntry>>,
}

/// Wire shape of a filter's owner.
#[derive(Deserialize)]
struct FilterOwner {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
}

/// Wire shape of one page of `GET /rest/api/3/filter/search`.
#[derive(Deserialize)]
struct FilterSearchPage {
    #[serde(default)]
    values: Vec<FilterEntry>,
    #[serde(rename = "isLast", default)]
    is_last: bool,
}

impl From<FilterEntry> for JiraFilter {
    fn from(entry: FilterEntry) -> Self {
        let (owner, owner_account_id) = entry
            .owner
            .map_or((None, None), |o| (o.display_name, o.account_id));
        Self {
            id: entry.id,
            name: entry.name,
            description: entry.description,
            jql: entry.jql,
            owner,
            owner_account_id,
            favourite: entry.favourite,
            view_url: entry.view_url,
            share_permissions: entry
                .share_permissions
                .map(|p| p.into_iter().map(Into::into).collect()),
            edit_permissions: entry
                .edit_permissions
                .map(|p| p.into_iter().map(Into::into).collect()),
        }
    }
}

impl AtlassianClient {
    /// `{instance}/rest/api/3/filter/{id}`, with the ID encoded as one path
    /// segment.
    pub(crate) fn filter_url(&self, filter_id: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!("filter/{}", path_segment("filter ID", filter_id)?)))
    }

    /// Lists saved filters in `scope`, at most `limit` of them (`0` for all).
    ///
    /// `Search` pages through `GET /rest/api/3/filter/search`; `Mine` and
    /// `Favourite` are single unpaged responses, cut to `limit`.
    pub async fn get_filters(&self, scope: &FilterListScope, limit: u32) -> Result<JiraFilterList> {
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let entries = match scope {
            FilterListScope::Mine => {
                self.require_jira_cloud("Listing your Jira filters", ServerDcGap::CloudOnly)?;
                self.get_filter_array("my", "Failed to parse my filters response")
                    .await?
            }
            FilterListScope::Favourite => {
                self.get_filter_array("favourite", "Failed to parse favourite filters response")
                    .await?
            }
            FilterListScope::Search {
                name,
                owner_account_id,
            } => {
                self.search_filters(
                    name.as_deref(),
                    owner_account_id.as_deref(),
                    effective_limit,
                )
                .await?
            }
        };
        let filters: Vec<JiraFilter> = entries
            .into_iter()
            .take(effective_limit as usize)
            .map(JiraFilter::from)
            .collect();
        let total = filters.len() as u32;
        Ok(JiraFilterList { filters, total })
    }

    /// Fetches `GET /rest/api/3/filter/{list}`, a bare array of filters.
    async fn get_filter_array(
        &self,
        list: &str,
        context: &'static str,
    ) -> Result<Vec<FilterEntry>> {
        let url = self.jira_api_url(&format!("filter/{list}"));
        let response = self.get_json(&url).await?;
        Self::parse_json(Self::ensure_success(response).await?, context).await
    }

    /// Pages through `GET /rest/api/3/filter/search` until `limit` filters
    /// are collected or the last page is reached.
    async fn search_filters(
        &self,
        name: Option<&str>,
        owner_account_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<FilterEntry>> {
        self.require_jira_cloud("Searching Jira filters", ServerDcGap::CloudOnly)?;
        if let Some(account_id) = owner_account_id {
            self.require_account_id("The filter owner", account_id)?;
        }
        let mut filters = Vec::new();
        let mut start_at: u32 = 0;
        loop {
            let remaining = limit.saturating_sub(filters.len() as u32);
            if remaining == 0 {
                break;
            }
            let mut url = format!(
                "{}/rest/api/3/filter/search?expand={}&maxResults={}&startAt={}",
                self.instance_url(),
                FILTER_SEARCH_EXPAND,
                remaining.min(FILTER_PAGE_SIZE),
                start_at
            );
            if let Some(name) = name {
                url.push_str("&filterName=");
                url.push_str(&query_value(name));
            }
            if let Some(account_id) = owner_account_id {
                url.push_str("&accountId=");
                url.push_str(&query_value(account_id));
            }
            let response = self.get_json(&url).await?;
            let page: FilterSearchPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse filter search response",
            )
            .await?;
            let page_count = page.values.len() as u32;
            filters.extend(page.values);
            if page.is_last || page_count == 0 {
                break;
            }
            start_at += page_count;
        }
        Ok(filters)
    }

    /// Fetches one filter, with its JQL (`GET /rest/api/3/filter/{id}`).
    pub async fn get_filter(&self, filter_id: &str) -> Result<JiraFilter> {
        let url = self.filter_url(filter_id)?;
        let response = self.get_json(&url).await?;
        let entry: FilterEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse filter response",
        )
        .await?;
        Ok(entry.into())
    }

    /// The body of `POST /rest/api/3/filter` for `new`, with the IDs of its
    /// share targets read through `resolver`.
    pub(crate) async fn filter_create_body(
        &self,
        resolver: &mut ShareResolver<'_>,
        new: &NewFilter<'_>,
    ) -> Result<serde_json::Value> {
        let mut body = serde_json::json!({ "name": new.name, "jql": new.jql });
        if let Some(d) = new.description {
            body["description"] = serde_json::Value::String(d.to_string());
        }
        if new.favourite {
            body["favourite"] = serde_json::Value::Bool(true);
        }
        if !new.editors.is_empty() {
            body["editPermissions"] =
                serde_json::Value::Array(resolver.edit_inputs(new.editors).await?);
        }
        if !new.shares.is_empty() {
            body["sharePermissions"] =
                serde_json::Value::Array(resolver.share_inputs(new.shares).await?);
        }
        Ok(body)
    }

    /// Creates a filter (`POST /rest/api/3/filter`), shared with `shares`
    /// and editable by `editors`. Without `shares` it gets the account's
    /// default share scope.
    pub async fn create_filter(
        &self,
        name: &str,
        jql: &str,
        description: Option<&str>,
        favourite: bool,
        shares: &[FilterShareSpec],
        editors: &[FilterShareSpec],
    ) -> Result<JiraFilter> {
        let url = self.jira_api_url("filter");
        let new = NewFilter {
            name,
            jql,
            description,
            favourite,
            shares,
            editors,
        };
        let body = self
            .filter_create_body(&mut ShareResolver::new(self), &new)
            .await?;
        // Server and Data Center create filters, and jiraiya lists none of
        // your own there.
        let check = if self.auth_mode() == AuthMode::Bearer {
            "your filters in Jira, as jiraiya cannot list them on Server/Data Center"
        } else {
            "with `jira filter list --mine --limit 0` (MCP: `jira_filter_list` with \
             `mine: true` and `limit: 0`)"
        };
        let create = Create::new(format!("The filter {name:?} may have been created"), check);
        let response = self.post_create(&url, &body, &create).await?;
        let entry: FilterEntry = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse filter create response",
            &create,
        )
        .await?;
        Ok(entry.into())
    }

    /// Updates a filter (`PUT /rest/api/3/filter/{id}`), sending only the
    /// fields `update` sets; Jira keeps the others. A share or edit list
    /// replaces the filter's current one. Only the owner can update a filter.
    pub async fn update_filter(
        &self,
        filter_id: &str,
        update: &FilterUpdate,
    ) -> Result<JiraFilter> {
        self.filter_url(filter_id)?;
        let mut body = serde_json::Map::new();
        for (key, value) in [
            ("name", &update.name),
            ("jql", &update.jql),
            ("description", &update.description),
        ] {
            if let Some(v) = value {
                body.insert(key.to_string(), serde_json::Value::String(v.clone()));
            }
        }
        let mut resolver = ShareResolver::new(self);
        if let Some(editors) = &update.edit_permissions {
            body.insert(
                "editPermissions".to_string(),
                serde_json::Value::Array(resolver.edit_inputs(editors).await?),
            );
        }
        if let Some(shares) = &update.share_permissions {
            body.insert(
                "sharePermissions".to_string(),
                serde_json::Value::Array(resolver.share_inputs(shares).await?),
            );
        }
        self.put_filter(
            filter_id,
            &serde_json::Value::Object(body),
            "Failed to parse filter update response",
        )
        .await
    }

    /// Sends `body` with `PUT /rest/api/3/filter/{id}` and returns the
    /// filter as Jira now has it.
    pub(crate) async fn put_filter(
        &self,
        filter_id: &str,
        body: &serde_json::Value,
        context: &'static str,
    ) -> Result<JiraFilter> {
        let url = self.filter_url(filter_id)?;
        let response = self.put_json(&url, body).await?;
        let entry: FilterEntry =
            Self::parse_json(Self::ensure_success(response).await?, context).await?;
        Ok(entry.into())
    }

    /// Deletes a filter (`DELETE /rest/api/3/filter/{id}`). Only the owner or
    /// a Jira administrator can.
    pub async fn delete_filter(&self, filter_id: &str) -> Result<()> {
        let url = self.filter_url(filter_id)?;
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Adds the filter to the caller's favourites (`PUT
    /// /rest/api/3/filter/{id}/favourite`) or removes it (`DELETE`), and
    /// returns the filter.
    ///
    /// Server and Data Center do not set `favourite` through the filter
    /// itself: their reference points to `PUT` and `DELETE
    /// /rest/api/1.0/filters/{id}/favourite`, whose answer it does not
    /// document. That answer is not read; the filter is read again with
    /// [`Self::get_filter`]. The call carries `X-Atlassian-Token: no-check`,
    /// as the internal (1.0) resources may check for XSRF.
    pub async fn set_filter_favourite(
        &self,
        filter_id: &str,
        favourite: bool,
    ) -> Result<JiraFilter> {
        if self.auth_mode() == AuthMode::Bearer {
            let url = format!(
                "{}/rest/api/1.0/filters/{}/favourite",
                self.instance_url(),
                path_segment("filter ID", filter_id)?
            );
            let response = self.put_or_delete_no_check(favourite, &url).await?;
            Self::ensure_success(response).await?;
            return self.get_filter(filter_id).await;
        }
        let url = format!("{}/favourite", self.filter_url(filter_id)?);
        let response = if favourite {
            self.put_json(&url, &serde_json::json!({})).await?
        } else {
            self.delete(&url).await?
        };
        let entry: FilterEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse filter favourite response",
        )
        .await?;
        Ok(entry.into())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn filter_json(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "self": format!("https://example.atlassian.net/rest/api/3/filter/{id}"),
            "id": id,
            "name": name,
            "description": "Open bugs",
            "jql": "project = PROJ AND type = Bug",
            "owner": {"accountId": "acc-1", "displayName": "Alice"},
            "favourite": true,
            "viewUrl": format!("https://example.atlassian.net/issues/?filter={id}")
        })
    }

    #[tokio::test]
    async fn get_filter_maps_every_field() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let filter = client(&server).get_filter("10000").await.unwrap();
        assert_eq!(filter.id, "10000");
        assert_eq!(filter.name, "Bugs");
        assert_eq!(filter.description.as_deref(), Some("Open bugs"));
        assert_eq!(filter.jql.as_deref(), Some("project = PROJ AND type = Bug"));
        assert_eq!(filter.owner.as_deref(), Some("Alice"));
        assert_eq!(filter.owner_account_id.as_deref(), Some("acc-1"));
        assert!(filter.favourite);
        assert_eq!(
            filter.view_url.as_deref(),
            Some("https://example.atlassian.net/issues/?filter=10000")
        );
    }

    #[tokio::test]
    async fn get_filter_with_only_id_and_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/7"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "7", "name": "x"})),
            )
            .mount(&server)
            .await;
        let filter = client(&server).get_filter("7").await.unwrap();
        assert!(!filter.favourite);
        assert!(filter.owner.is_none() && filter.owner_account_id.is_none());
        let yaml = serde_norway::to_string(&filter).unwrap();
        assert_eq!(yaml, "id: '7'\nname: x\nfavourite: false\n");
    }

    #[tokio::test]
    async fn get_filter_maps_share_and_edit_permissions() {
        use crate::atlassian::jira_filter_share::tests::{project_share_json, role_share_json};
        let server = MockServer::start().await;
        let mut body = filter_json("10000", "Bugs");
        body["sharePermissions"] = serde_json::json!([role_share_json(2)]);
        body["editPermissions"] = serde_json::json!([project_share_json(3)]);
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let filter = client(&server).get_filter("10000").await.unwrap();
        let shares = filter.share_permissions.unwrap();
        assert_eq!(shares.len(), 1);
        assert_eq!(shares[0].describe(), "project PROJ, role Developers");
        let edits = filter.edit_permissions.unwrap();
        assert_eq!(edits[0].describe(), "project PROJ");
    }

    #[tokio::test]
    async fn get_filter_reports_a_missing_filter() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/99999"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["The selected filter is not available to you, perhaps it has been deleted or had its permissions changed."]
            })))
            .mount(&server)
            .await;
        let err = client(&server).get_filter("99999").await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("404"), "{msg}");
        assert!(msg.contains("not available to you"), "{msg}");
    }

    #[tokio::test]
    async fn get_filter_rejects_an_id_that_is_not_one_segment() {
        let err = AtlassianClient::new("http://127.0.0.1:1", "u", "t")
            .unwrap()
            .get_filter("1/../2")
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Invalid filter ID"), "{err}");
    }

    #[tokio::test]
    async fn get_filters_mine_reads_my_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                filter_json("1", "A"),
                filter_json("2", "B"),
                filter_json("3", "C")
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(&FilterListScope::Mine, 2)
            .await
            .unwrap();
        assert_eq!(list.total, 2);
        let ids: Vec<&str> = list.filters.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
    }

    #[tokio::test]
    async fn get_filters_favourite_reads_favourites_unlimited() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                filter_json("1", "A"),
                filter_json("2", "B")
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(&FilterListScope::Favourite, 0)
            .await
            .unwrap();
        assert_eq!(list.total, 2);
    }

    #[tokio::test]
    async fn get_filters_search_sends_name_owner_and_expand() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param("expand", FILTER_SEARCH_EXPAND))
            .and(query_param("filterName", "my bugs & more"))
            .and(query_param("accountId", "0000000000000000000acc01"))
            .and(query_param("maxResults", "50"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("1", "my bugs & more")],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(
                &FilterListScope::Search {
                    name: Some("my bugs & more".to_string()),
                    owner_account_id: Some("0000000000000000000acc01".to_string()),
                },
                50,
            )
            .await
            .unwrap();
        assert_eq!(list.total, 1);
        assert_eq!(list.filters[0].name, "my bugs & more");
    }

    #[tokio::test]
    async fn get_filters_search_without_narrowing_sends_no_name_or_owner() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param_is_missing("filterName"))
            .and(query_param_is_missing("accountId"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(
                &FilterListScope::Search {
                    name: None,
                    owner_account_id: None,
                },
                0,
            )
            .await
            .unwrap();
        assert_eq!(list.total, 0);
    }

    #[tokio::test]
    async fn get_filters_search_pages_until_the_last_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("1", "A"), filter_json("2", "B")],
                "isLast": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param("startAt", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("3", "C")],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(
                &FilterListScope::Search {
                    name: None,
                    owner_account_id: None,
                },
                0,
            )
            .await
            .unwrap();
        assert_eq!(list.total, 3);
    }

    #[tokio::test]
    async fn get_filters_search_stops_at_the_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param("maxResults", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("1", "A"), filter_json("2", "B")],
                "isLast": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(
                &FilterListScope::Search {
                    name: None,
                    owner_account_id: None,
                },
                2,
            )
            .await
            .unwrap();
        assert_eq!(list.total, 2);
    }

    #[tokio::test]
    async fn get_filters_search_stops_on_an_empty_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [],
                "isLast": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filters(
                &FilterListScope::Search {
                    name: None,
                    owner_account_id: None,
                },
                0,
            )
            .await
            .unwrap();
        assert_eq!(list.total, 0);
    }

    #[tokio::test]
    async fn get_filters_propagates_an_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = client(&server)
            .get_filters(&FilterListScope::Mine, 0)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("500"));
    }

    #[tokio::test]
    async fn create_filter_sends_name_jql_description_and_favourite() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(serde_json::json!({
                "name": "Bugs",
                "jql": "type = Bug",
                "description": "Open bugs",
                "favourite": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let filter = client(&server)
            .create_filter("Bugs", "type = Bug", Some("Open bugs"), true, &[], &[])
            .await
            .unwrap();
        assert_eq!(filter.id, "10000");
    }

    #[tokio::test]
    async fn create_filter_sends_only_name_and_jql_by_default() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(
                serde_json::json!({"name": "Bugs", "jql": "type = Bug"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .create_filter("Bugs", "type = Bug", None, false, &[], &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_filter_propagates_a_duplicate_name_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"filterName": "Filter with same name already exists."}
            })))
            .mount(&server)
            .await;
        let err = client(&server)
            .create_filter("Bugs", "type = Bug", None, false, &[], &[])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("same name"));
    }

    #[tokio::test]
    async fn update_filter_sends_only_the_given_fields() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({"jql": "type = Story"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let update = FilterUpdate {
            jql: Some("type = Story".to_string()),
            ..FilterUpdate::default()
        };
        let filter = client(&server)
            .update_filter("10000", &update)
            .await
            .unwrap();
        assert_eq!(filter.id, "10000");
    }

    #[tokio::test]
    async fn update_filter_sends_every_field() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({
                "name": "Renamed",
                "jql": "type = Story",
                "description": ""
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Renamed")))
            .expect(1)
            .mount(&server)
            .await;
        let update = FilterUpdate {
            name: Some("Renamed".to_string()),
            jql: Some("type = Story".to_string()),
            description: Some(String::new()),
            ..FilterUpdate::default()
        };
        assert!(!update.is_empty());
        client(&server)
            .update_filter("10000", &update)
            .await
            .unwrap();
    }

    #[test]
    fn filter_update_default_is_empty() {
        assert!(FilterUpdate::default().is_empty());
        for update in [
            FilterUpdate {
                share_permissions: Some(vec![]),
                ..FilterUpdate::default()
            },
            FilterUpdate {
                edit_permissions: Some(vec![]),
                ..FilterUpdate::default()
            },
        ] {
            assert!(!update.is_empty(), "{update:?}");
        }
    }

    /// Mounts `GET /rest/api/3/project/PROJ`, expected once.
    async fn mount_project(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10001",
                "key": "PROJ",
                "roles": {
                    "Developers": "https://example.atlassian.net/rest/api/3/project/10001/role/10100"
                }
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn create_filter_sends_shares_and_editors() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(serde_json::json!({
                "name": "Bugs",
                "jql": "type = Bug",
                "sharePermissions": [
                    {"type": "project", "project": {"id": "10001"}},
                    {"type": "authenticated"}
                ],
                "editPermissions": [
                    {"type": "projectRole", "project": {"id": "10001"}, "role": {"id": "10100"}},
                    {"type": "user", "user": {"accountId": "0000000000000000000acc02"}}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .create_filter(
                "Bugs",
                "type = Bug",
                None,
                false,
                &[
                    FilterShareSpec::Project {
                        project: "PROJ".to_string(),
                        role: None,
                    },
                    FilterShareSpec::Authenticated,
                ],
                &[
                    FilterShareSpec::Project {
                        project: "PROJ".to_string(),
                        role: Some("Developers".to_string()),
                    },
                    FilterShareSpec::User("0000000000000000000acc02".to_string()),
                ],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_filter_refuses_everyone_as_an_editor_before_any_request() {
        let err = AtlassianClient::new("http://127.0.0.1:1", "u", "t")
            .unwrap()
            .create_filter(
                "Bugs",
                "type = Bug",
                None,
                false,
                &[],
                &[FilterShareSpec::Global],
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Edit permissions go to"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn update_filter_replaces_shares_and_editors() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({
                "sharePermissions": [{"type": "group", "group": {"groupId": "g-1"}}],
                "editPermissions": []
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let update = FilterUpdate {
            share_permissions: Some(vec![FilterShareSpec::GroupId("g-1".to_string())]),
            edit_permissions: Some(vec![]),
            ..FilterUpdate::default()
        };
        client(&server)
            .update_filter("10000", &update)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_filter_checks_the_filter_id_before_resolving_projects() {
        let update = FilterUpdate {
            share_permissions: Some(vec![FilterShareSpec::Project {
                project: "PROJ".to_string(),
                role: None,
            }]),
            ..FilterUpdate::default()
        };
        let err = AtlassianClient::new("http://127.0.0.1:1", "u", "t")
            .unwrap()
            .update_filter("1/2", &update)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Invalid filter ID"), "{err}");
    }

    #[tokio::test]
    async fn delete_filter_sends_delete() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client(&server).delete_filter("10000").await.unwrap();
    }

    #[tokio::test]
    async fn delete_filter_propagates_forbidden() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(403).set_body_string("not the owner"))
            .mount(&server)
            .await;
        let err = client(&server).delete_filter("10000").await.unwrap_err();
        assert!(format!("{err:#}").contains("403"));
    }

    #[tokio::test]
    async fn set_filter_favourite_puts_to_add() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let filter = client(&server)
            .set_filter_favourite("10000", true)
            .await
            .unwrap();
        assert!(filter.favourite);
    }

    #[tokio::test]
    async fn set_filter_favourite_deletes_to_remove() {
        let server = MockServer::start().await;
        let mut body = filter_json("10000", "Bugs");
        body["favourite"] = serde_json::Value::Bool(false);
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let filter = client(&server)
            .set_filter_favourite("10000", false)
            .await
            .unwrap();
        assert!(!filter.favourite);
    }

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// A filter as `GET /rest/api/2/filter/{id}` returns it on Server and
    /// Data Center: an owner with a user name and no account ID.
    fn server_filter_json(id: &str, favourite: bool) -> serde_json::Value {
        serde_json::json!({
            "self": format!("https://jira.example.com/rest/api/2/filter/{id}"),
            "id": id,
            "name": "All Open Bugs",
            "description": "Lists all open bugs",
            "owner": {"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred F. User"},
            "jql": "type = Bug and resolution is empty",
            "viewUrl": format!("https://jira.example.com/issues/?filter={id}"),
            "favourite": favourite,
            "sharePermissions": [],
            "editable": true
        })
    }

    /// Server/Data Center favourite a filter through the 1.0 endpoint, whose
    /// answer is not read, then read the filter back from v2.
    async fn server_favourite(verb: &str, favourite: bool) {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .and(path("/rest/api/1.0/filters/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not a filter"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/filter/10000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(server_filter_json("10000", favourite)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let filter = pat(&server)
            .set_filter_favourite("10000", favourite)
            .await
            .unwrap();
        assert_eq!(filter.id, "10000");
        assert_eq!(filter.name, "All Open Bugs");
        assert_eq!(filter.favourite, favourite);
        assert_eq!(filter.owner.as_deref(), Some("Fred F. User"));
        assert_eq!(filter.owner_account_id, None);

        let requests = server.received_requests().await.unwrap();
        let sent: Vec<String> = requests
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        assert_eq!(
            sent,
            [
                format!("{verb} /rest/api/1.0/filters/10000/favourite"),
                "GET /rest/api/2/filter/10000".to_string()
            ]
        );
        let header = |name: &str| {
            requests[0]
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        };
        assert_eq!(header("authorization").as_deref(), Some("Bearer pat"));
        assert_eq!(header("x-atlassian-token").as_deref(), Some("no-check"));
        if verb == "PUT" {
            assert_eq!(header("content-type").as_deref(), Some("application/json"));
            assert_eq!(requests[0].body, b"{}");
        } else {
            assert!(requests[0].body.is_empty());
        }
    }

    #[tokio::test]
    async fn server_dc_favourites_through_the_1_0_endpoint() {
        server_favourite("PUT", true).await;
    }

    #[tokio::test]
    async fn server_dc_unfavourites_through_the_1_0_endpoint() {
        server_favourite("DELETE", false).await;
    }

    #[tokio::test]
    async fn server_dc_favourite_failure_reads_nothing_back() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/1.0/filters/10000/favourite"))
            .respond_with(ResponseTemplate::new(404).set_body_string("No filter 10000"))
            .expect(1)
            .mount(&server)
            .await;

        let err = pat(&server)
            .set_filter_favourite("10000", true)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn server_dc_favourite_reports_an_unreachable_site() {
        let client = AtlassianClient::with_auth(
            "http://127.0.0.1:1",
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        for favourite in [true, false] {
            let err = client
                .set_filter_favourite("10000", favourite)
                .await
                .unwrap_err();
            let verb = if favourite { "PUT" } else { "DELETE" };
            assert!(format!("{err:#}").contains(verb), "{err:#}");
        }
    }

    #[tokio::test]
    async fn server_dc_favourite_rejects_a_filter_id_with_a_slash() {
        let server = MockServer::start().await;
        let err = pat(&server)
            .set_filter_favourite("1/2", true)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("filter ID"), "{err:#}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
