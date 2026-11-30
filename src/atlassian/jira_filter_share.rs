//! Share permissions of saved JIRA filters
//! (`/rest/api/3/filter/{id}/permission`), and the caller's default share
//! scope for new filters (`/rest/api/3/filter/defaultShareScope`).
//!
//! Two behaviours of Jira Cloud shape this module:
//!
//! - Jira renumbers every share permission of a filter whenever one is added
//!   or removed, so an ID read before a change is stale after it.
//! - `DELETE /rest/api/3/filter/{id}/permission/{permissionId}` answers 204
//!   for an ID the filter does not have.
//!
//! Together they make a blind delete report success while changing nothing,
//! so [`AtlassianClient::find_filter_share_permission`] reads the current list
//! and callers remove only a permission it finds.

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::string_or_number;
use crate::atlassian::request_url::path_segment;

/// One share permission of a saved filter: who besides its owner can see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilterSharePermission {
    /// Share permission ID. Jira renumbers a filter's permissions whenever
    /// one is added or removed.
    pub id: String,
    /// The share type as Jira reports it: `project` (with `role_*` set for a
    /// project role), `group`, `user`, `authenticated`/`loggedin`, `global`,
    /// or `project-unknown` for a project the caller cannot see.
    #[serde(rename = "type")]
    pub share_type: String,
    /// Project ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Project key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    /// Project name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// Project role ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_id: Option<String>,
    /// Project role name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_name: Option<String>,
    /// Group name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// Group ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// User account ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_account_id: Option<String>,
    /// User display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_display_name: Option<String>,
}

impl FilterSharePermission {
    /// True when `other` shares with the same target, whatever its ID.
    #[must_use]
    pub fn same_share(&self, other: &Self) -> bool {
        Self {
            id: String::new(),
            ..self.clone()
        } == Self {
            id: String::new(),
            ..other.clone()
        }
    }

    /// Who the permission shares the filter with, in words: `project PROJ`,
    /// `project PROJ, role Developers`, `group NAME`, `user NAME`, `all
    /// logged-in users`, `everyone (public)`, or `a project you cannot see`.
    #[must_use]
    pub fn describe(&self) -> String {
        let project = self
            .project_key
            .as_deref()
            .or(self.project_name.as_deref())
            .or(self.project_id.as_deref());
        let role = self.role_name.as_deref().or(self.role_id.as_deref());
        match self.share_type.as_str() {
            "project" | "projectRole" => match (project, role) {
                (Some(p), Some(r)) => format!("project {p}, role {r}"),
                (Some(p), None) => format!("project {p}"),
                (None, Some(r)) => format!("role {r}"),
                (None, None) => "a project".to_string(),
            },
            "group" => format!(
                "group {}",
                self.group_name
                    .as_deref()
                    .or(self.group_id.as_deref())
                    .unwrap_or("?")
            ),
            "user" => format!(
                "user {}",
                self.user_display_name
                    .as_deref()
                    .or(self.user_account_id.as_deref())
                    .unwrap_or("?")
            ),
            "authenticated" | "loggedin" => "all logged-in users".to_string(),
            "global" => "everyone (public)".to_string(),
            "project-unknown" => "a project you cannot see".to_string(),
            other => other.to_string(),
        }
    }
}

/// A filter's share permissions.
#[derive(Debug, Clone, Serialize)]
pub struct FilterShareList {
    /// The filter they belong to.
    pub filter_id: String,
    /// The share permissions; empty when only the owner can see the filter.
    pub permissions: Vec<FilterSharePermission>,
}

/// Who to share a filter with, as the caller names it. Projects and roles are
/// resolved to the IDs Jira needs by
/// [`AtlassianClient::add_filter_share_permission`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterShareSpec {
    /// A project (key or ID), or one role in it (name or ID).
    Project {
        /// Project key or ID.
        project: String,
        /// Project role name or ID; `None` shares with the whole project.
        role: Option<String>,
    },
    /// A group, by name.
    Group(String),
    /// A group, by ID.
    GroupId(String),
    /// A user, by account ID.
    User(String),
    /// Every logged-in user.
    Authenticated,
    /// Everyone, including anonymous users (Jira Cloud usually refuses it).
    Global,
}

/// The caller's default share scope for new filters and dashboards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ShareScope {
    /// Shared with everyone.
    Global,
    /// Shared with every logged-in user.
    Authenticated,
    /// Shared with nobody.
    Private,
}

impl ShareScope {
    /// The value `PUT /rest/api/3/filter/defaultShareScope` takes.
    #[must_use]
    pub const fn as_api(self) -> &'static str {
        match self {
            Self::Global => "GLOBAL",
            Self::Authenticated => "AUTHENTICATED",
            Self::Private => "PRIVATE",
        }
    }
}

/// The caller's default share scope, as Jira reports it (`GLOBAL`,
/// `AUTHENTICATED` or `PRIVATE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultShareScope {
    /// The scope.
    pub scope: String,
}

/// Wire shape of a share permission.
#[derive(Deserialize)]
pub(crate) struct SharePermissionEntry {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(rename = "type", default)]
    share_type: String,
    #[serde(default)]
    project: Option<ShareProjectEntry>,
    #[serde(default)]
    role: Option<ShareRoleEntry>,
    #[serde(default)]
    group: Option<ShareGroupEntry>,
    #[serde(default)]
    user: Option<ShareUserEntry>,
}

/// Wire shape of a project, in a share permission and from
/// `GET /rest/api/3/project/{projectIdOrKey}`.
#[derive(Deserialize)]
struct ShareProjectEntry {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// Role name to role URL (ending in the role ID); only the project
    /// endpoint fills it.
    #[serde(default)]
    roles: BTreeMap<String, String>,
}

/// Wire shape of a project role in a share permission.
#[derive(Deserialize)]
struct ShareRoleEntry {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// Wire shape of a group in a share permission.
#[derive(Deserialize)]
struct ShareGroupEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "groupId", default)]
    group_id: Option<String>,
}

/// Wire shape of a user in a share permission.
#[derive(Deserialize)]
struct ShareUserEntry {
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
}

impl From<SharePermissionEntry> for FilterSharePermission {
    fn from(entry: SharePermissionEntry) -> Self {
        let (project_id, project_key, project_name) = entry
            .project
            .map_or((None, None, None), |p| (p.id, p.key, p.name));
        let (role_id, role_name) = entry.role.map_or((None, None), |r| (r.id, r.name));
        let (group_name, group_id) = entry.group.map_or((None, None), |g| (g.name, g.group_id));
        let (user_account_id, user_display_name) = entry
            .user
            .map_or((None, None), |u| (u.account_id, u.display_name));
        Self {
            id: entry.id.unwrap_or_default(),
            share_type: entry.share_type,
            project_id,
            project_key,
            project_name,
            role_id,
            role_name,
            group_name,
            group_id,
            user_account_id,
            user_display_name,
        }
    }
}

/// The ID of `role` in `project`, whose `roles` map names to role URLs.
///
/// `role` is a role name, matched exactly first and then in any case (an
/// error when that matches more than one role), or else a numeric role ID,
/// which Jira checks when the share is added.
fn project_role_id(project: &ShareProjectEntry, project_label: &str, role: &str) -> Result<String> {
    let url = if let Some(url) = project.roles.get(role) {
        url
    } else {
        let matches: Vec<(&String, &String)> = project
            .roles
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(role))
            .collect();
        match matches.as_slice() {
            [(_, url)] => *url,
            [] if !role.is_empty() && role.bytes().all(|b| b.is_ascii_digit()) => {
                return Ok(role.to_string());
            }
            [] => {
                let names: Vec<&str> = project.roles.keys().map(String::as_str).collect();
                bail!(
                    "Project {project_label} has no role named {role:?}. Its roles: {}.",
                    if names.is_empty() {
                        "none visible".to_string()
                    } else {
                        names.join(", ")
                    }
                );
            }
            several => {
                let names: Vec<&str> = several.iter().map(|(name, _)| name.as_str()).collect();
                bail!(
                    "Role {role:?} matches several roles of project {project_label} when case \
                         is ignored: {}. Give the name in its exact case.",
                    names.join(", ")
                );
            }
        }
    };
    url.rsplit('/')
        .next()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Jira returned no ID for role {role:?} of project {project_label}"))
}

impl AtlassianClient {
    /// `{instance}/rest/api/3/filter/{id}/permission`.
    fn filter_permission_url(&self, filter_id: &str) -> Result<String> {
        Ok(format!(
            "{}/rest/api/3/filter/{}/permission",
            self.instance_url(),
            path_segment("filter ID", filter_id)?
        ))
    }

    /// Lists a filter's share permissions
    /// (`GET /rest/api/3/filter/{id}/permission`).
    pub async fn get_filter_share_permissions(&self, filter_id: &str) -> Result<FilterShareList> {
        let url = self.filter_permission_url(filter_id)?;
        let response = self.get_json(&url).await?;
        let entries: Vec<SharePermissionEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse filter share permissions response",
        )
        .await?;
        Ok(FilterShareList {
            filter_id: filter_id.to_string(),
            permissions: entries.into_iter().map(Into::into).collect(),
        })
    }

    /// Reads a project's ID and roles (`GET /rest/api/3/project/{key}`).
    async fn share_project(&self, project: &str) -> Result<ShareProjectEntry> {
        let url = format!(
            "{}/rest/api/3/project/{}",
            self.instance_url(),
            path_segment("project key", project)?
        );
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response)
                .await
                .with_context(|| format!("Failed to read project {project}"))?,
            "Failed to parse project response",
        )
        .await
    }

    /// The `POST /rest/api/3/filter/{id}/permission` body for `spec`,
    /// resolving a project key to its ID and a role name to its ID.
    async fn share_body(&self, spec: &FilterShareSpec) -> Result<serde_json::Value> {
        Ok(match spec {
            FilterShareSpec::Project { project, role } => {
                let entry = self.share_project(project).await?;
                let project_id = entry
                    .id
                    .clone()
                    .ok_or_else(|| anyhow!("Jira returned no ID for project {project}"))?;
                match role {
                    None => serde_json::json!({"type": "project", "projectId": project_id}),
                    Some(role) => serde_json::json!({
                        "type": "projectRole",
                        "projectId": project_id,
                        "projectRoleId": project_role_id(&entry, project, role)?,
                    }),
                }
            }
            FilterShareSpec::Group(name) => serde_json::json!({"type": "group", "groupname": name}),
            FilterShareSpec::GroupId(id) => serde_json::json!({"type": "group", "groupId": id}),
            FilterShareSpec::User(account_id) => {
                serde_json::json!({"type": "user", "accountId": account_id})
            }
            FilterShareSpec::Authenticated => serde_json::json!({"type": "authenticated"}),
            FilterShareSpec::Global => serde_json::json!({"type": "global"}),
        })
    }

    /// Shares a filter (`POST /rest/api/3/filter/{id}/permission`) and
    /// returns all of its share permissions, renumbered by Jira.
    pub async fn add_filter_share_permission(
        &self,
        filter_id: &str,
        spec: &FilterShareSpec,
    ) -> Result<FilterShareList> {
        let url = self.filter_permission_url(filter_id)?;
        let body = self.share_body(spec).await?;
        let response = self.post_json(&url, &body).await?;
        let entries: Vec<SharePermissionEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse filter share permissions response",
        )
        .await?;
        Ok(FilterShareList {
            filter_id: filter_id.to_string(),
            permissions: entries.into_iter().map(Into::into).collect(),
        })
    }

    /// Finds share permission `permission_id` among the filter's current
    /// ones, or fails naming the stale or mistyped ID.
    pub async fn find_filter_share_permission(
        &self,
        filter_id: &str,
        permission_id: &str,
    ) -> Result<FilterSharePermission> {
        path_segment("share permission ID", permission_id)?;
        self.get_filter_share_permissions(filter_id)
            .await?
            .permissions
            .into_iter()
            .find(|p| p.id == permission_id)
            .ok_or_else(|| {
                anyhow!(
                    "Filter {filter_id} has no share permission {permission_id}. Jira renumbers a \
                     filter's share permissions whenever they change; list them again for the \
                     current IDs."
                )
            })
    }

    /// Removes a share permission
    /// (`DELETE /rest/api/3/filter/{id}/permission/{permissionId}`). Jira
    /// answers 204 even for an ID the filter does not have; check it with
    /// [`Self::find_filter_share_permission`] first.
    pub async fn delete_filter_share_permission(
        &self,
        filter_id: &str,
        permission_id: &str,
    ) -> Result<()> {
        let url = format!(
            "{}/{}",
            self.filter_permission_url(filter_id)?,
            path_segment("share permission ID", permission_id)?
        );
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Reads the caller's default share scope for new filters
    /// (`GET /rest/api/3/filter/defaultShareScope`).
    pub async fn get_default_share_scope(&self) -> Result<DefaultShareScope> {
        let url = format!(
            "{}/rest/api/3/filter/defaultShareScope",
            self.instance_url()
        );
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse default share scope response",
        )
        .await
    }

    /// Sets the caller's default share scope for new filters and dashboards
    /// (`PUT /rest/api/3/filter/defaultShareScope`).
    pub async fn set_default_share_scope(&self, scope: ShareScope) -> Result<DefaultShareScope> {
        let url = format!(
            "{}/rest/api/3/filter/defaultShareScope",
            self.instance_url()
        );
        let response = self
            .put_json(&url, &serde_json::json!({"scope": scope.as_api()}))
            .await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse default share scope response",
        )
        .await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    /// A share with project `PROJ`, as Jira Cloud returns it.
    pub(crate) fn project_share_json(id: u64) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "type": "project",
            "project": {"id": "10001", "key": "PROJ", "name": "Project"}
        })
    }

    /// A share with role `Developers` of project `PROJ`, which Jira Cloud
    /// reports with type `project`.
    pub(crate) fn role_share_json(id: u64) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "type": "project",
            "project": {"id": "10001", "key": "PROJ", "name": "Project"},
            "role": {"id": 10100, "name": "Developers"}
        })
    }

    fn project_json() -> serde_json::Value {
        serde_json::json!({
            "id": "10001",
            "key": "PROJ",
            "name": "Project",
            "roles": {
                "Developers": "https://example.atlassian.net/rest/api/3/project/10001/role/10100",
                "Viewers": "https://example.atlassian.net/rest/api/3/project/10001/role/10101"
            }
        })
    }

    fn permission(share_type: &str) -> FilterSharePermission {
        FilterSharePermission {
            id: "1".to_string(),
            share_type: share_type.to_string(),
            project_id: None,
            project_key: None,
            project_name: None,
            role_id: None,
            role_name: None,
            group_name: None,
            group_id: None,
            user_account_id: None,
            user_display_name: None,
        }
    }

    #[test]
    fn describe_names_each_kind_of_share() {
        let mut project = permission("project");
        assert_eq!(project.describe(), "a project");
        project.project_id = Some("10001".to_string());
        assert_eq!(project.describe(), "project 10001");
        project.project_name = Some("Project".to_string());
        assert_eq!(project.describe(), "project Project");
        project.project_key = Some("PROJ".to_string());
        assert_eq!(project.describe(), "project PROJ");
        project.role_id = Some("10100".to_string());
        assert_eq!(project.describe(), "project PROJ, role 10100");
        project.role_name = Some("Developers".to_string());
        assert_eq!(project.describe(), "project PROJ, role Developers");
        project.share_type = "projectRole".to_string();
        assert_eq!(project.describe(), "project PROJ, role Developers");
        let mut role_only = permission("projectRole");
        role_only.role_name = Some("Developers".to_string());
        assert_eq!(role_only.describe(), "role Developers");

        let mut group = permission("group");
        assert_eq!(group.describe(), "group ?");
        group.group_id = Some("g-1".to_string());
        assert_eq!(group.describe(), "group g-1");
        group.group_name = Some("devs".to_string());
        assert_eq!(group.describe(), "group devs");

        let mut user = permission("user");
        assert_eq!(user.describe(), "user ?");
        user.user_account_id = Some("acc-1".to_string());
        assert_eq!(user.describe(), "user acc-1");
        user.user_display_name = Some("Alice".to_string());
        assert_eq!(user.describe(), "user Alice");

        assert_eq!(
            permission("authenticated").describe(),
            "all logged-in users"
        );
        assert_eq!(permission("loggedin").describe(), "all logged-in users");
        assert_eq!(permission("global").describe(), "everyone (public)");
        assert_eq!(
            permission("project-unknown").describe(),
            "a project you cannot see"
        );
        assert_eq!(permission("something-new").describe(), "something-new");
    }

    #[test]
    fn share_scope_api_values() {
        assert_eq!(ShareScope::Global.as_api(), "GLOBAL");
        assert_eq!(ShareScope::Authenticated.as_api(), "AUTHENTICATED");
        assert_eq!(ShareScope::Private.as_api(), "PRIVATE");
        let scope: ShareScope = serde_json::from_value(serde_json::json!("private")).unwrap();
        assert_eq!(scope, ShareScope::Private);
    }

    #[tokio::test]
    async fn get_filter_share_permissions_maps_every_kind() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                project_share_json(1),
                role_share_json(2),
                {"id": 3, "type": "group", "group": {"name": "devs", "groupId": "g-1"}},
                {"id": 4, "type": "user", "user": {"accountId": "acc-1", "displayName": "Alice"}},
                {"id": 5, "type": "loggedin"},
                {"type": "global"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let list = client(&server)
            .get_filter_share_permissions("10000")
            .await
            .unwrap();
        assert_eq!(list.filter_id, "10000");
        let described: Vec<String> = list
            .permissions
            .iter()
            .map(FilterSharePermission::describe)
            .collect();
        assert_eq!(
            described,
            [
                "project PROJ",
                "project PROJ, role Developers",
                "group devs",
                "user Alice",
                "all logged-in users",
                "everyone (public)"
            ]
        );
        let role = &list.permissions[1];
        assert_eq!(role.id, "2");
        assert_eq!(role.project_id.as_deref(), Some("10001"));
        assert_eq!(role.role_id.as_deref(), Some("10100"));
        assert_eq!(list.permissions[2].group_id.as_deref(), Some("g-1"));
        assert_eq!(
            list.permissions[3].user_account_id.as_deref(),
            Some("acc-1")
        );
        assert_eq!(list.permissions[5].id, "");
        let yaml = serde_norway::to_string(&list.permissions[0]).unwrap();
        assert_eq!(
            yaml,
            "id: '1'\ntype: project\nproject_id: '10001'\nproject_key: PROJ\nproject_name: Project\n"
        );
    }

    #[tokio::test]
    async fn get_filter_share_permissions_rejects_a_bad_filter_id() {
        let err = AtlassianClient::new("http://127.0.0.1:1", "u", "t")
            .unwrap()
            .get_filter_share_permissions("1/2")
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Invalid filter ID"), "{err}");
    }

    #[tokio::test]
    async fn get_filter_share_permissions_propagates_an_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(404).set_body_string("no filter"))
            .mount(&server)
            .await;
        let err = client(&server)
            .get_filter_share_permissions("10000")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    /// Mounts `GET /rest/api/3/project/PROJ`.
    async fn mount_project(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(project_json()))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mounts a `POST /rest/api/3/filter/10000/permission` expecting `body`.
    async fn mount_add(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .and(body_json(body))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!([project_share_json(7)])),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn add_project_share_resolves_the_key_to_an_id() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_add(
            &server,
            serde_json::json!({"type": "project", "projectId": "10001"}),
        )
        .await;
        let list = client(&server)
            .add_filter_share_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(list.permissions.len(), 1);
        assert_eq!(list.permissions[0].id, "7");
    }

    #[tokio::test]
    async fn add_role_share_resolves_the_role_name_in_any_case() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_add(
            &server,
            serde_json::json!({"type": "projectRole", "projectId": "10001", "projectRoleId": "10100"}),
        )
        .await;
        client(&server)
            .add_filter_share_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("developers".to_string()),
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_role_share_passes_a_role_id_through() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_add(
            &server,
            serde_json::json!({"type": "projectRole", "projectId": "10001", "projectRoleId": "999"}),
        )
        .await;
        client(&server)
            .add_filter_share_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("999".to_string()),
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_role_share_with_an_unknown_role_lists_the_roles_and_posts_nothing() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let err = client(&server)
            .add_filter_share_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Testers".to_string()),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Project PROJ has no role named \"Testers\". Its roles: Developers, Viewers."
        );
    }

    #[test]
    fn project_role_id_reports_missing_roles_and_ids() {
        let entry: ShareProjectEntry =
            serde_json::from_value(serde_json::json!({"id": 1, "key": "P"})).unwrap();
        assert_eq!(entry.id.as_deref(), Some("1"));
        let err = project_role_id(&entry, "P", "Devs").unwrap_err();
        assert!(
            err.to_string().ends_with("Its roles: none visible."),
            "{err}"
        );
        let entry: ShareProjectEntry = serde_json::from_value(
            serde_json::json!({"roles": {"Devs": "https://example.atlassian.net/role/"}}),
        )
        .unwrap();
        let err = project_role_id(&entry, "P", "Devs").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira returned no ID for role \"Devs\" of project P"
        );
        assert_eq!(project_role_id(&entry, "P", "42").unwrap(), "42");
    }

    #[test]
    fn project_role_id_prefers_the_exact_case_and_refuses_an_ambiguous_name() {
        let entry: ShareProjectEntry = serde_json::from_value(serde_json::json!({
            "roles": {
                "Admins": "https://example.atlassian.net/role/1",
                "admins": "https://example.atlassian.net/role/2",
                "7": "https://example.atlassian.net/role/3"
            }
        }))
        .unwrap();
        assert_eq!(project_role_id(&entry, "P", "Admins").unwrap(), "1");
        assert_eq!(project_role_id(&entry, "P", "admins").unwrap(), "2");
        let err = project_role_id(&entry, "P", "ADMINS").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Role \"ADMINS\" matches several roles of project P when case is ignored: Admins, \
             admins. Give the name in its exact case."
        );
        assert_eq!(project_role_id(&entry, "P", "7").unwrap(), "3");
        assert_eq!(project_role_id(&entry, "P", "8").unwrap(), "8");
    }

    #[test]
    fn same_share_ignores_only_the_id() {
        let mut a = permission("project");
        a.project_key = Some("PROJ".to_string());
        let mut b = a.clone();
        b.id = "2".to_string();
        assert!(a.same_share(&b));
        b.role_name = Some("Developers".to_string());
        assert!(!a.same_share(&b));
    }

    #[tokio::test]
    async fn add_project_share_without_a_project_id_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "PROJ"})),
            )
            .mount(&server)
            .await;
        let err = client(&server)
            .add_filter_share_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Jira returned no ID for project PROJ");
    }

    #[tokio::test]
    async fn add_project_share_names_a_missing_project() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/NOPE"))
            .respond_with(ResponseTemplate::new(404).set_body_string("No project could be found"))
            .mount(&server)
            .await;
        let err = client(&server)
            .add_filter_share_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "NOPE".to_string(),
                    role: None,
                },
            )
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.starts_with("Failed to read project NOPE"), "{msg}");
        assert!(msg.contains("404"), "{msg}");
    }

    #[tokio::test]
    async fn add_share_sends_each_other_target() {
        for (spec, body) in [
            (
                FilterShareSpec::Group("devs".to_string()),
                serde_json::json!({"type": "group", "groupname": "devs"}),
            ),
            (
                FilterShareSpec::GroupId("g-1".to_string()),
                serde_json::json!({"type": "group", "groupId": "g-1"}),
            ),
            (
                FilterShareSpec::User("acc-1".to_string()),
                serde_json::json!({"type": "user", "accountId": "acc-1"}),
            ),
            (
                FilterShareSpec::Authenticated,
                serde_json::json!({"type": "authenticated"}),
            ),
            (
                FilterShareSpec::Global,
                serde_json::json!({"type": "global"}),
            ),
        ] {
            let server = MockServer::start().await;
            mount_add(&server, body).await;
            client(&server)
                .add_filter_share_permission("10000", &spec)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn add_share_propagates_jiras_refusal() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"shares": "Sharing with groups is disabled."}
            })))
            .mount(&server)
            .await;
        let err = client(&server)
            .add_filter_share_permission("10000", &FilterShareSpec::Group("devs".to_string()))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("groups is disabled"), "{err:#}");
    }

    #[tokio::test]
    async fn find_filter_share_permission_finds_a_current_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                project_share_json(1),
                role_share_json(2)
            ])))
            .expect(2)
            .mount(&server)
            .await;
        let c = client(&server);
        let found = c.find_filter_share_permission("10000", "2").await.unwrap();
        assert_eq!(found.describe(), "project PROJ, role Developers");
        let err = c
            .find_filter_share_permission("10000", "99")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Filter 10000 has no share permission 99. Jira renumbers"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn find_filter_share_permission_rejects_a_bad_permission_id() {
        let err = AtlassianClient::new("http://127.0.0.1:1", "u", "t")
            .unwrap()
            .find_filter_share_permission("10000", "..")
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Invalid share permission ID"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn delete_filter_share_permission_sends_delete() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/2"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .delete_filter_share_permission("10000", "2")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_filter_share_permission_propagates_forbidden() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/2"))
            .respond_with(ResponseTemplate::new(403).set_body_string("not the owner"))
            .mount(&server)
            .await;
        let err = client(&server)
            .delete_filter_share_permission("10000", "2")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn get_default_share_scope_reads_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let scope = client(&server).get_default_share_scope().await.unwrap();
        assert_eq!(scope.scope, "PRIVATE");
    }

    #[tokio::test]
    async fn set_default_share_scope_puts_the_api_value() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .and(body_json(serde_json::json!({"scope": "AUTHENTICATED"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"scope": "AUTHENTICATED"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let scope = client(&server)
            .set_default_share_scope(ShareScope::Authenticated)
            .await
            .unwrap();
        assert_eq!(scope.scope, "AUTHENTICATED");
    }

    #[tokio::test]
    async fn set_default_share_scope_propagates_an_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad scope"))
            .mount(&server)
            .await;
        let err = client(&server)
            .set_default_share_scope(ShareScope::Global)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("400"), "{err:#}");
    }
}
