//! JIRA Cloud dashboards (`/rest/api/3/dashboard`): listing, searching and
//! reading a dashboard with its gadgets.
//!
//! Server and Data Center are not supported yet; every method refuses a
//! personal access token before sending anything.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_filter_share::{FilterSharePermission, SharePermissionEntry};
use crate::atlassian::request_url::{path_segment, query_value};

/// Dashboards requested per page of `GET /rest/api/3/dashboard` and
/// `GET /rest/api/3/dashboard/search`.
const DASHBOARD_PAGE_SIZE: u32 = 100;

/// The fields `GET /rest/api/3/dashboard/search` leaves out unless expanded.
const DASHBOARD_SEARCH_EXPAND: &str = "description,owner";

/// A JIRA dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct JiraDashboard {
    /// Dashboard ID.
    pub id: String,
    /// Dashboard name.
    pub name: String,
    /// Dashboard description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Owner display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Owner account ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_account_id: Option<String>,
    /// Whether the dashboard is one of the caller's favourites.
    pub favourite: bool,
    /// Number of users who have favourited the dashboard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub popularity: Option<u64>,
    /// The dashboard's page in the JIRA web UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_url: Option<String>,
    /// Who the dashboard is shared with (empty: only its owner), when the
    /// response carries it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_permissions: Option<Vec<FilterSharePermission>>,
    /// Who besides its owner can edit the dashboard, when the response carries
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_permissions: Option<Vec<FilterSharePermission>>,
    /// Gadgets placed on the dashboard, populated by `get_dashboard`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gadgets: Option<Vec<JiraDashboardGadget>>,
}

/// Dashboards returned by a listing or search.
#[derive(Debug, Clone, Serialize)]
pub struct JiraDashboardList {
    /// Dashboards returned.
    pub dashboards: Vec<JiraDashboard>,
    /// Number of dashboards returned.
    pub total: u32,
}

/// Grid coordinates of a gadget on a dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraDashboardGadgetPosition {
    /// Zero-based row index.
    pub row: u32,
    /// Zero-based column index.
    pub column: u32,
}

/// A gadget placed on a JIRA dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraDashboardGadget {
    /// Gadget instance ID.
    pub id: u64,
    /// Display title of the gadget.
    pub title: String,
    /// Gadget module key, when provided by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_key: Option<String>,
    /// Gadget URI, when provided by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// UI colour theme of the gadget container.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Position of the gadget on the dashboard grid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<JiraDashboardGadgetPosition>,
}

/// Gadgets returned for a single dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct JiraDashboardGadgetList {
    /// Dashboard ID the gadgets belong to.
    pub dashboard_id: String,
    /// Gadgets on the dashboard.
    pub gadgets: Vec<JiraDashboardGadget>,
    /// Number of gadgets returned.
    pub total: u32,
}

/// Which dashboards a listing returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardListScope {
    /// Dashboards the caller owns (`GET /rest/api/3/dashboard?filter=my`).
    Mine,
    /// The caller's favourite dashboards (`GET /rest/api/3/dashboard?filter=favourite`).
    Favourite,
    /// Every dashboard visible to the caller, optionally narrowed by part of
    /// the name and by the owner's account ID (`GET /rest/api/3/dashboard/search`).
    Search {
        /// Text the dashboard name contains.
        name: Option<String>,
        /// Owner account ID.
        owner_account_id: Option<String>,
    },
}

/// Wire shape of a dashboard in `/rest/api/3/dashboard` responses.
#[derive(Deserialize)]
struct DashboardEntry {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    owner: Option<DashboardOwner>,
    #[serde(rename = "isFavourite", default)]
    is_favourite: bool,
    #[serde(default)]
    popularity: Option<u64>,
    #[serde(default)]
    view: Option<String>,
    #[serde(rename = "sharePermissions", default)]
    share_permissions: Option<Vec<SharePermissionEntry>>,
    #[serde(rename = "editPermissions", default)]
    edit_permissions: Option<Vec<SharePermissionEntry>>,
}

/// Wire shape of a dashboard's owner.
#[derive(Deserialize)]
struct DashboardOwner {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
}

/// Wire shape of one page of `GET /rest/api/3/dashboard`.
#[derive(Deserialize)]
struct DashboardListPage {
    #[serde(default)]
    dashboards: Vec<DashboardEntry>,
    #[serde(default)]
    total: u32,
}

/// Wire shape of one page of `GET /rest/api/3/dashboard/search`.
#[derive(Deserialize)]
struct DashboardSearchPage {
    #[serde(default)]
    values: Vec<DashboardEntry>,
    #[serde(default)]
    total: Option<u32>,
    #[serde(rename = "isLast", default)]
    is_last: bool,
}

/// Wire shape of a gadget's position on a dashboard grid.
#[derive(Deserialize)]
struct DashboardGadgetPositionEntry {
    #[serde(default)]
    row: u32,
    #[serde(default)]
    column: u32,
}

/// Wire shape of a gadget in `GET /rest/api/3/dashboard/{dashboardId}/gadget`.
#[derive(Deserialize)]
struct DashboardGadgetEntry {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(rename = "moduleKey", default)]
    module_key: Option<String>,
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    position: Option<DashboardGadgetPositionEntry>,
}

/// Wire shape of `GET /rest/api/3/dashboard/{dashboardId}/gadget`.
#[derive(Deserialize)]
struct DashboardGadgetListResponse {
    #[serde(default)]
    gadgets: Vec<DashboardGadgetEntry>,
}

impl JiraDashboard {
    /// Converts a wire `DashboardEntry`, resolving a site-relative `view` path
    /// (as Jira Cloud returns for `/jira/dashboards/{id}`) against
    /// `instance_url`.
    fn from_entry(entry: DashboardEntry, instance_url: &str) -> Self {
        let (owner, owner_account_id) = entry
            .owner
            .map_or((None, None), |o| (o.display_name, o.account_id));
        let view_url = entry.view.map(|view| {
            if view.starts_with('/') {
                format!("{}{view}", instance_url.trim_end_matches('/'))
            } else {
                view
            }
        });
        Self {
            id: entry.id,
            name: entry.name,
            description: entry.description,
            owner,
            owner_account_id,
            favourite: entry.is_favourite,
            popularity: entry.popularity,
            view_url,
            share_permissions: entry
                .share_permissions
                .map(|p| p.into_iter().map(Into::into).collect()),
            edit_permissions: entry
                .edit_permissions
                .map(|p| p.into_iter().map(Into::into).collect()),
            gadgets: None,
        }
    }
}

impl From<DashboardGadgetEntry> for JiraDashboardGadget {
    fn from(entry: DashboardGadgetEntry) -> Self {
        Self {
            id: entry.id,
            title: entry.title,
            module_key: entry.module_key,
            uri: entry.uri,
            color: entry.color,
            position: entry.position.map(|p| JiraDashboardGadgetPosition {
                row: p.row,
                column: p.column,
            }),
        }
    }
}

impl AtlassianClient {
    /// `{instance}/rest/api/3/dashboard/{id}`, with the ID encoded as one path
    /// segment.
    fn dashboard_url(&self, dashboard_id: &str) -> Result<String> {
        Ok(format!(
            "{}/rest/api/3/dashboard/{}",
            self.instance_url(),
            path_segment("dashboard ID", dashboard_id)?
        ))
    }

    /// Lists dashboards in `scope`, at most `limit` of them (`0` for all).
    ///
    /// `Mine` and `Favourite` page through `GET /rest/api/3/dashboard?filter=...`;
    /// `Search` pages through `GET /rest/api/3/dashboard/search`.
    pub async fn get_dashboards(
        &self,
        scope: &DashboardListScope,
        limit: u32,
    ) -> Result<JiraDashboardList> {
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let entries = match scope {
            DashboardListScope::Mine => {
                self.list_filtered_dashboards("my", effective_limit).await?
            }
            DashboardListScope::Favourite => {
                self.list_filtered_dashboards("favourite", effective_limit)
                    .await?
            }
            DashboardListScope::Search {
                name,
                owner_account_id,
            } => {
                self.search_dashboards(
                    name.as_deref(),
                    owner_account_id.as_deref(),
                    effective_limit,
                )
                .await?
            }
        };
        let instance_url = self.instance_url();
        let dashboards: Vec<JiraDashboard> = entries
            .into_iter()
            .take(effective_limit as usize)
            .map(|entry| JiraDashboard::from_entry(entry, instance_url))
            .collect();
        let total = dashboards.len() as u32;
        Ok(JiraDashboardList { dashboards, total })
    }

    /// Pages through `GET /rest/api/3/dashboard?filter={filter}` until `limit`
    /// dashboards are collected or all matching dashboards have been read.
    async fn list_filtered_dashboards(
        &self,
        filter: &str,
        limit: u32,
    ) -> Result<Vec<DashboardEntry>> {
        self.require_jira_cloud("Listing Jira dashboards", ServerDcGap::CloudOnly)?;
        let mut dashboards = Vec::new();
        let mut start_at: u32 = 0;
        loop {
            let remaining = limit.saturating_sub(dashboards.len() as u32);
            if remaining == 0 {
                break;
            }
            let url = format!(
                "{}/rest/api/3/dashboard?filter={}&maxResults={}&startAt={}",
                self.instance_url(),
                filter,
                remaining.min(DASHBOARD_PAGE_SIZE),
                start_at
            );
            let response = self.get_json(&url).await?;
            let page: DashboardListPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse dashboard list response",
            )
            .await?;
            let page_count = page.dashboards.len() as u32;
            dashboards.extend(page.dashboards);
            start_at += page_count;
            if page_count == 0 || start_at >= page.total {
                break;
            }
        }
        Ok(dashboards)
    }

    /// Pages through `GET /rest/api/3/dashboard/search` until `limit`
    /// dashboards are collected or the last page is reached.
    async fn search_dashboards(
        &self,
        name: Option<&str>,
        owner_account_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<DashboardEntry>> {
        self.require_jira_cloud("Searching Jira dashboards", ServerDcGap::CloudOnly)?;
        let mut dashboards = Vec::new();
        let mut start_at: u32 = 0;
        loop {
            let remaining = limit.saturating_sub(dashboards.len() as u32);
            if remaining == 0 {
                break;
            }
            let mut url = format!(
                "{}/rest/api/3/dashboard/search?expand={}&maxResults={}&startAt={}",
                self.instance_url(),
                DASHBOARD_SEARCH_EXPAND,
                remaining.min(DASHBOARD_PAGE_SIZE),
                start_at
            );
            if let Some(name) = name {
                url.push_str("&dashboardName=");
                url.push_str(&query_value(name));
            }
            if let Some(account_id) = owner_account_id {
                url.push_str("&accountId=");
                url.push_str(&query_value(account_id));
            }
            let response = self.get_json(&url).await?;
            let page: DashboardSearchPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse dashboard search response",
            )
            .await?;
            let page_count = page.values.len() as u32;
            dashboards.extend(page.values);
            start_at += page_count;
            if page.is_last || page_count == 0 || page.total.is_some_and(|t| start_at >= t) {
                break;
            }
        }
        Ok(dashboards)
    }

    /// Fetches one dashboard (`GET /rest/api/3/dashboard/{id}`) together with
    /// its gadgets (`GET /rest/api/3/dashboard/{dashboardId}/gadget`).
    pub async fn get_dashboard(&self, dashboard_id: &str) -> Result<JiraDashboard> {
        self.require_jira_cloud("Reading a Jira dashboard", ServerDcGap::CloudOnly)?;
        let url = self.dashboard_url(dashboard_id)?;
        let response = self.get_json(&url).await?;
        let entry: DashboardEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse dashboard response",
        )
        .await?;
        let mut dashboard = JiraDashboard::from_entry(entry, self.instance_url());
        let gadgets = self.get_dashboard_gadgets(&dashboard.id).await?;
        dashboard.gadgets = Some(gadgets.gadgets);
        Ok(dashboard)
    }

    /// Fetches the gadgets on one dashboard
    /// (`GET /rest/api/3/dashboard/{dashboardId}/gadget`).
    pub async fn get_dashboard_gadgets(
        &self,
        dashboard_id: &str,
    ) -> Result<JiraDashboardGadgetList> {
        self.require_jira_cloud("Listing Jira dashboard gadgets", ServerDcGap::CloudOnly)?;
        let url = format!("{}/gadget", self.dashboard_url(dashboard_id)?);
        let response = self.get_json(&url).await?;
        let body: DashboardGadgetListResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse dashboard gadgets response",
        )
        .await?;
        let gadgets: Vec<JiraDashboardGadget> = body.gadgets.into_iter().map(Into::into).collect();
        let total = gadgets.len() as u32;
        Ok(JiraDashboardGadgetList {
            dashboard_id: dashboard_id.to_string(),
            gadgets,
            total,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn pat_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    fn dashboard_json(id: &str, name: &str) -> serde_json::Value {
        json!({
            "id": id,
            "name": name,
            "description": format!("Description for {name}"),
            "owner": {
                "displayName": "Alice Example",
                "accountId": "5b10ac8d82e05b22cc7d4ef5"
            },
            "isFavourite": true,
            "popularity": 3,
            "view": format!("https://example.atlassian.net/jira/dashboards/{id}"),
            "sharePermissions": [
                {"id": 1, "type": "global"}
            ],
            "editPermissions": [
                {
                    "id": 2,
                    "type": "project",
                    "project": {"id": "10000", "key": "PROJ", "name": "Example"}
                }
            ]
        })
    }

    #[tokio::test]
    async fn get_dashboards_mine_pages_until_total() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard"))
            .and(query_param("filter", "my"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "dashboards": [dashboard_json("10001", "First")]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard"))
            .and(query_param("filter", "my"))
            .and(query_param("startAt", "1"))
            .and(query_param("maxResults", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 1,
                "maxResults": 1,
                "total": 2,
                "dashboards": [dashboard_json("10002", "Second")]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let list = mock_client(&server)
            .get_dashboards(&DashboardListScope::Mine, 0)
            .await
            .unwrap();
        assert_eq!(list.total, 2);
        assert_eq!(list.dashboards[0].id, "10001");
        assert_eq!(list.dashboards[1].id, "10002");
        assert!(list.dashboards[0].favourite);
        assert_eq!(list.dashboards[0].owner.as_deref(), Some("Alice Example"));
        assert_eq!(
            list.dashboards[0].owner_account_id.as_deref(),
            Some("5b10ac8d82e05b22cc7d4ef5")
        );
    }

    #[tokio::test]
    async fn get_dashboards_favourite_respects_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard"))
            .and(query_param("filter", "favourite"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 5,
                "dashboards": [
                    dashboard_json("10001", "Fav One"),
                    dashboard_json("10002", "Fav Two")
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let list = mock_client(&server)
            .get_dashboards(&DashboardListScope::Favourite, 1)
            .await
            .unwrap();
        assert_eq!(list.total, 1);
        assert_eq!(list.dashboards[0].name, "Fav One");
    }

    #[tokio::test]
    async fn get_dashboards_mine_stops_on_empty_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard"))
            .and(query_param("filter", "my"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 3,
                "dashboards": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let list = mock_client(&server)
            .get_dashboards(&DashboardListScope::Mine, 50)
            .await
            .unwrap();
        assert_eq!(list.total, 0);
        assert!(list.dashboards.is_empty());
    }

    #[tokio::test]
    async fn get_dashboards_search_passes_filters_and_pages() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/search"))
            .and(query_param("expand", DASHBOARD_SEARCH_EXPAND))
            .and(query_param("dashboardName", "Sprint & Ops"))
            .and(query_param("accountId", "acc-1"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 3,
                "isLast": false,
                "values": [dashboard_json("10010", "Sprint & Ops A")]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/search"))
            .and(query_param("expand", DASHBOARD_SEARCH_EXPAND))
            .and(query_param("dashboardName", "Sprint & Ops"))
            .and(query_param("accountId", "acc-1"))
            .and(query_param("startAt", "1"))
            .and(query_param("maxResults", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 1,
                "maxResults": 1,
                "total": 3,
                "isLast": false,
                "values": [dashboard_json("10011", "Sprint & Ops B")]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let scope = DashboardListScope::Search {
            name: Some("Sprint & Ops".to_string()),
            owner_account_id: Some("acc-1".to_string()),
        };
        let list = mock_client(&server)
            .get_dashboards(&scope, 2)
            .await
            .unwrap();
        assert_eq!(list.total, 2);
        assert_eq!(list.dashboards[0].id, "10010");
        assert_eq!(list.dashboards[1].id, "10011");
    }

    #[tokio::test]
    async fn get_dashboards_search_stops_on_is_last() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/search"))
            .and(query_param("expand", DASHBOARD_SEARCH_EXPAND))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 50,
                "isLast": true,
                "values": [
                    {
                        "id": "10000",
                        "name": "System Dashboard"
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let scope = DashboardListScope::Search {
            name: None,
            owner_account_id: None,
        };
        let list = mock_client(&server)
            .get_dashboards(&scope, 50)
            .await
            .unwrap();
        assert_eq!(list.total, 1);
        assert_eq!(list.dashboards[0].id, "10000");
        assert_eq!(list.dashboards[0].name, "System Dashboard");
        assert!(list.dashboards[0].owner.is_none());
        assert!(!list.dashboards[0].favourite);
    }

    #[tokio::test]
    async fn get_dashboard_fetches_metadata_and_gadgets() {
        let server = MockServer::start().await;
        let mut body = dashboard_json("10000", "Team Board");
        body["view"] = json!("/jira/dashboards/10000");
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000/gadget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "gadgets": [
                    {
                        "id": 20001,
                        "title": "Assigned to Me",
                        "moduleKey": "com.atlassian.jira.gadgets:assigned-to-me-gadget",
                        "uri": "https://example.atlassian.net/rest/gadgets/1.0/g/assigned.xml",
                        "color": "blue",
                        "position": {"row": 0, "column": 1}
                    },
                    {
                        "id": 20002,
                        "title": "Activity Stream"
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dashboard = mock_client(&server).get_dashboard("10000").await.unwrap();
        assert_eq!(dashboard.id, "10000");
        assert_eq!(dashboard.name, "Team Board");
        assert_eq!(dashboard.popularity, Some(3));
        assert_eq!(
            dashboard.view_url.as_deref(),
            Some(format!("{}/jira/dashboards/10000", server.uri()).as_str())
        );
        assert_eq!(dashboard.share_permissions.as_ref().unwrap().len(), 1);
        assert_eq!(dashboard.edit_permissions.as_ref().unwrap().len(), 1);
        let gadgets = dashboard.gadgets.unwrap();
        assert_eq!(gadgets.len(), 2);
        assert_eq!(gadgets[0].id, 20001);
        assert_eq!(gadgets[0].title, "Assigned to Me");
        assert_eq!(
            gadgets[0].module_key.as_deref(),
            Some("com.atlassian.jira.gadgets:assigned-to-me-gadget")
        );
        assert_eq!(gadgets[0].color.as_deref(), Some("blue"));
        assert_eq!(
            gadgets[0].position,
            Some(JiraDashboardGadgetPosition { row: 0, column: 1 })
        );
        assert_eq!(gadgets[1].id, 20002);
        assert!(gadgets[1].position.is_none());
    }

    #[tokio::test]
    async fn get_dashboard_404_skips_gadget_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/99999"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not found"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/99999/gadget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"gadgets": []})))
            .expect(0)
            .mount(&server)
            .await;

        let err = mock_client(&server)
            .get_dashboard("99999")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("404"));
    }

    #[tokio::test]
    async fn get_dashboard_gadgets_rejects_empty_id_and_handles_errors() {
        let server = MockServer::start().await;
        let err = mock_client(&server)
            .get_dashboard_gadgets("")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("dashboard ID"));

        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000/gadget"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;
        let err = mock_client(&server)
            .get_dashboard_gadgets("10000")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("500"));
    }

    #[tokio::test]
    async fn server_dc_pat_is_refused_without_sending() {
        let server = MockServer::start().await;
        let client = pat_client(&server);

        for scope in [
            DashboardListScope::Mine,
            DashboardListScope::Favourite,
            DashboardListScope::Search {
                name: None,
                owner_account_id: None,
            },
        ] {
            let err = client.get_dashboards(&scope, 50).await.unwrap_err();
            assert!(
                format!("{err:#}").contains("Jira Server/Data Center"),
                "{err:#}"
            );
        }

        let err = client.get_dashboard("10000").await.unwrap_err();
        assert!(format!("{err:#}").contains("Jira Server/Data Center"));

        let err = client.get_dashboard_gadgets("10000").await.unwrap_err();
        assert!(format!("{err:#}").contains("Jira Server/Data Center"));
    }
}
