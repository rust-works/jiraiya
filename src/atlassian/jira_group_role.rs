//! JIRA Cloud groups and project roles (read-only):
//! - `GET /rest/api/3/groups/picker` (search / list groups)
//! - `GET /rest/api/3/group/member` (paginated group members)
//! - `GET /rest/api/3/project/{projectIdOrKey}/role` (project role listing)
//! - `GET /rest/api/3/project/{projectIdOrKey}/role/{id}` (project role details & actors)
//! - `GET /rest/api/3/role` (global project roles)
//!
//! Server and Data Center are not supported; every method refuses a personal
//! access token before sending anything.

use std::collections::HashMap;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::{path_segment, query_value};

/// Upper bound requested from `GET /rest/api/3/groups/picker` when `limit == 0`
/// (unlimited), as the picker endpoint does not support `startAt` pagination.
const GROUP_PICKER_MAX_RESULTS: u32 = 1000;

/// Members requested per page of `GET /rest/api/3/group/member`.
const GROUP_MEMBER_PAGE_SIZE: u32 = 50;

/// A JIRA group returned by the group picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraGroup {
    /// Group name.
    pub name: String,
    /// Immutable group ID, when returned by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

/// Results of searching or listing JIRA groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraGroupSearchResults {
    /// Matching groups returned.
    pub groups: Vec<JiraGroup>,
    /// Number of groups returned.
    pub total: u32,
    /// Whether Jira reported more matching groups than were returned.
    pub has_more: bool,
}

/// Selects a JIRA group by name or by immutable group ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupSelector {
    /// Group name (`groupname` query parameter).
    Name(String),
    /// Immutable group ID (`groupId` query parameter).
    Id(String),
}

/// A member of a JIRA group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraGroupMember {
    /// Atlassian account ID.
    pub account_id: String,
    /// Display name, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Email address, when visible to the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_address: Option<String>,
    /// Whether the user account is active.
    pub active: bool,
    /// Account type (e.g. `atlassian`, `app`), when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
}

/// Members of a JIRA group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraGroupMemberList {
    /// Group name queried, when selected by name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// Group ID queried, when selected by ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Members returned.
    pub members: Vec<JiraGroupMember>,
    /// Number of members returned.
    pub total: u32,
    /// Whether more members exist beyond the returned slice.
    pub has_more: bool,
}

/// A project role entry from `GET /rest/api/3/project/{projectIdOrKey}/role`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraProjectRoleSummary {
    /// Numeric role ID parsed from the role's self URL.
    pub id: u64,
    /// Role display name (e.g. `Administrators`, `Developers`).
    pub name: String,
    /// REST API URL of the project role.
    pub self_url: String,
}

/// Roles available in a JIRA project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraProjectRoleList {
    /// Project key or ID queried.
    pub project: String,
    /// Roles in the project, sorted by name.
    pub roles: Vec<JiraProjectRoleSummary>,
    /// Number of roles returned.
    pub total: u32,
}

/// An actor (user or group) assigned to a project role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraRoleActor {
    /// Actor entry ID, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// Display name of the user or group.
    pub display_name: String,
    /// Actor type (e.g. `atlassian-user-role-actor`, `atlassian-group-role-actor`).
    pub actor_type: String,
    /// User account ID when the actor is a user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Group name when the actor is a group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// Group ID when the actor is a group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

/// Full details of a JIRA project role (for one project or globally).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraProjectRole {
    /// Numeric role ID.
    pub id: u64,
    /// Role name.
    pub name: String,
    /// Role description, when non-empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Role scope type (e.g. `PROJECT`), when project-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_type: Option<String>,
    /// Project key or ID of the scope, when project-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_project: Option<String>,
    /// Actors assigned to this role.
    pub actors: Vec<JiraRoleActor>,
}

/// Global project roles from `GET /rest/api/3/role`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraGlobalRoleList {
    /// Global project roles, sorted by name.
    pub roles: Vec<JiraProjectRole>,
    /// Number of roles returned.
    pub total: u32,
}

/// Wire shape of `GET /rest/api/3/groups/picker`.
#[derive(Deserialize)]
struct GroupPickerResponse {
    #[serde(default)]
    groups: Vec<GroupPickerEntry>,
    #[serde(default)]
    total: u32,
}

/// Wire shape of one group in `GET /rest/api/3/groups/picker`.
#[derive(Deserialize)]
struct GroupPickerEntry {
    name: String,
    #[serde(rename = "groupId", default)]
    group_id: Option<String>,
}

/// Wire shape of one page of `GET /rest/api/3/group/member`.
#[derive(Deserialize)]
struct GroupMemberPage {
    #[serde(default)]
    values: Vec<GroupMemberEntry>,
    #[serde(default)]
    total: u32,
    #[serde(rename = "isLast", default)]
    is_last: bool,
}

/// Wire shape of one user in `GET /rest/api/3/group/member`.
#[derive(Deserialize)]
struct GroupMemberEntry {
    #[serde(rename = "accountId", default)]
    account_id: String,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "emailAddress", default)]
    email_address: Option<String>,
    #[serde(default)]
    active: bool,
    #[serde(rename = "accountType", default)]
    account_type: Option<String>,
}

/// Wire shape of a project role from `GET /rest/api/3/project/{key}/role/{id}`
/// or `GET /rest/api/3/role`.
#[derive(Deserialize)]
struct ProjectRoleWire {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scope: Option<RoleScopeWire>,
    #[serde(default)]
    actors: Vec<RoleActorWire>,
}

/// Wire shape of a role's `scope` field.
#[derive(Deserialize)]
struct RoleScopeWire {
    #[serde(rename = "type", default)]
    scope_type: Option<String>,
    #[serde(default)]
    project: Option<RoleScopeProjectWire>,
}

/// Wire shape of `scope.project`.
#[derive(Deserialize)]
struct RoleScopeProjectWire {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

/// Wire shape of an actor in a project role.
#[derive(Deserialize)]
struct RoleActorWire {
    #[serde(default)]
    id: Option<u64>,
    #[serde(rename = "displayName", default)]
    display_name: String,
    #[serde(rename = "type", default)]
    actor_type: String,
    #[serde(rename = "actorUser", default)]
    actor_user: Option<ActorUserWire>,
    #[serde(rename = "actorGroup", default)]
    actor_group: Option<ActorGroupWire>,
}

/// Wire shape of `actorUser`.
#[derive(Deserialize)]
struct ActorUserWire {
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
}

/// Wire shape of `actorGroup`.
#[derive(Deserialize)]
struct ActorGroupWire {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "groupId", default)]
    group_id: Option<String>,
}

impl From<GroupMemberEntry> for JiraGroupMember {
    fn from(entry: GroupMemberEntry) -> Self {
        Self {
            account_id: entry.account_id,
            display_name: entry.display_name,
            email_address: entry.email_address,
            active: entry.active,
            account_type: entry.account_type,
        }
    }
}

impl From<RoleActorWire> for JiraRoleActor {
    fn from(wire: RoleActorWire) -> Self {
        let account_id = wire.actor_user.and_then(|u| u.account_id);
        let (group_name, group_id) = wire
            .actor_group
            .map_or((None, None), |g| (g.name, g.group_id));
        Self {
            id: wire.id,
            display_name: wire.display_name,
            actor_type: wire.actor_type,
            account_id,
            group_name,
            group_id,
        }
    }
}

impl From<ProjectRoleWire> for JiraProjectRole {
    fn from(wire: ProjectRoleWire) -> Self {
        let description = wire
            .description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        let (scope_type, scope_project) = wire.scope.map_or((None, None), |s| {
            let proj = s.project.and_then(|p| p.key.or(p.id));
            (s.scope_type, proj)
        });
        Self {
            id: wire.id,
            name: wire.name,
            description,
            scope_type,
            scope_project,
            actors: wire.actors.into_iter().map(Into::into).collect(),
        }
    }
}

/// Extracts the numeric role ID from the tail of a Jira project role URL such as
/// `https://site.atlassian.net/rest/api/3/project/10000/role/10002`.
fn parse_role_id_from_url(url: &str) -> Result<u64> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let last_segment = without_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    last_segment
        .parse::<u64>()
        .map_err(|_| anyhow!("Could not parse numeric role ID from URL: {url}"))
}

impl AtlassianClient {
    /// Searches or lists JIRA Cloud groups via `GET /rest/api/3/groups/picker`.
    ///
    /// Pass `query = None` (or blank) to list groups without a substring filter.
    /// `limit = 0` requests up to 1000 groups (the picker endpoint does not
    /// support offset pagination).
    pub async fn search_jira_groups(
        &self,
        query: Option<&str>,
        limit: u32,
    ) -> Result<JiraGroupSearchResults> {
        self.require_jira_cloud("Searching Jira groups", ServerDcGap::CloudOnly)?;
        let requested = if limit == 0 {
            GROUP_PICKER_MAX_RESULTS
        } else {
            limit
        };
        let mut params = vec![format!("maxResults={requested}")];
        if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
            params.push(format!("query={}", query_value(q)));
            params.push("caseInsensitive=true".to_string());
        }
        let url = format!(
            "{}/rest/api/3/groups/picker?{}",
            self.instance_url(),
            params.join("&")
        );
        let response = self.get_json(&url).await?;
        let parsed: GroupPickerResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse group picker response",
        )
        .await?;
        let groups: Vec<JiraGroup> = parsed
            .groups
            .into_iter()
            .take(requested as usize)
            .map(|g| JiraGroup {
                name: g.name,
                group_id: g.group_id,
            })
            .collect();
        let returned = groups.len() as u32;
        let has_more = parsed.total > returned;
        Ok(JiraGroupSearchResults {
            groups,
            total: returned,
            has_more,
        })
    }

    /// Lists members of a JIRA Cloud group via `GET /rest/api/3/group/member`.
    ///
    /// Paginates until `limit` members are collected (`0` for unlimited) or the
    /// last page is reached.
    pub async fn get_jira_group_members(
        &self,
        selector: &GroupSelector,
        include_inactive: bool,
        limit: u32,
    ) -> Result<JiraGroupMemberList> {
        self.require_jira_cloud("Listing Jira group members", ServerDcGap::CloudOnly)?;
        let (selector_param, group_name, group_id) = match selector {
            GroupSelector::Name(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    bail!("Group name must not be empty.");
                }
                (
                    format!("groupname={}", query_value(trimmed)),
                    Some(trimmed.to_string()),
                    None,
                )
            }
            GroupSelector::Id(id) => {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    bail!("Group ID must not be empty.");
                }
                (
                    format!("groupId={}", query_value(trimmed)),
                    None,
                    Some(trimmed.to_string()),
                )
            }
        };

        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut members = Vec::new();
        let mut start_at: u32 = 0;
        let mut has_more = false;

        loop {
            let remaining = effective_limit.saturating_sub(members.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(GROUP_MEMBER_PAGE_SIZE);
            let mut url = format!(
                "{}/rest/api/3/group/member?{selector_param}&startAt={start_at}&maxResults={page_size}",
                self.instance_url()
            );
            if include_inactive {
                url.push_str("&includeInactiveUsers=true");
            }
            let response = self.get_json(&url).await?;
            let page: GroupMemberPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse group members response",
            )
            .await?;
            let page_count = page.values.len() as u32;
            members.extend(page.values.into_iter().map(JiraGroupMember::from));
            start_at += page_count;

            let more_in_jira = !page.is_last && (page.total == 0 || start_at < page.total);
            if page_count == 0 || !more_in_jira {
                has_more = false;
                break;
            }
            if members.len() >= effective_limit as usize {
                has_more = true;
                break;
            }
        }

        if members.len() > effective_limit as usize {
            has_more = true;
            members.truncate(effective_limit as usize);
        }
        let total = members.len() as u32;
        Ok(JiraGroupMemberList {
            group_name,
            group_id,
            members,
            total,
            has_more,
        })
    }

    /// Lists the project roles available in `project` via
    /// `GET /rest/api/3/project/{projectIdOrKey}/role`.
    pub async fn list_project_roles(&self, project: &str) -> Result<JiraProjectRoleList> {
        self.require_jira_cloud("Listing Jira project roles", ServerDcGap::CloudOnly)?;
        let project = project.trim();
        let encoded_project = path_segment("project", project)?;
        let url = format!(
            "{}/rest/api/3/project/{encoded_project}/role",
            self.instance_url()
        );
        let response = self.get_json(&url).await?;
        let map: HashMap<String, String> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse project roles response",
        )
        .await?;
        let mut roles = Vec::with_capacity(map.len());
        for (name, self_url) in map {
            let id = parse_role_id_from_url(&self_url)?;
            roles.push(JiraProjectRoleSummary { id, name, self_url });
        }
        roles.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        let total = roles.len() as u32;
        Ok(JiraProjectRoleList {
            project: project.to_string(),
            roles,
            total,
        })
    }

    /// Reads one project role and its actors by numeric ID via
    /// `GET /rest/api/3/project/{projectIdOrKey}/role/{id}`.
    pub async fn get_project_role(
        &self,
        project: &str,
        role_id: u64,
        exclude_inactive: bool,
    ) -> Result<JiraProjectRole> {
        self.require_jira_cloud("Reading a Jira project role", ServerDcGap::CloudOnly)?;
        let project = project.trim();
        let encoded_project = path_segment("project", project)?;
        let mut url = format!(
            "{}/rest/api/3/project/{encoded_project}/role/{role_id}",
            self.instance_url()
        );
        if exclude_inactive {
            url.push_str("?excludeInactiveUsers=true");
        }
        let response = self.get_json(&url).await?;
        let role: ProjectRoleWire = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse project role response",
        )
        .await?;
        Ok(role.into())
    }

    /// Reads one project role by numeric ID or case-insensitive role name.
    ///
    /// When `role` parses as an integer, calls [`Self::get_project_role`]
    /// directly; otherwise lists the project's roles first to resolve the name
    /// to its ID.
    pub async fn resolve_project_role(
        &self,
        project: &str,
        role: &str,
        exclude_inactive: bool,
    ) -> Result<JiraProjectRole> {
        self.require_jira_cloud("Reading a Jira project role", ServerDcGap::CloudOnly)?;
        let trimmed = role.trim();
        if trimmed.is_empty() {
            bail!("Role ID or name must not be empty.");
        }
        if let Ok(role_id) = trimmed.parse::<u64>() {
            return self
                .get_project_role(project, role_id, exclude_inactive)
                .await;
        }
        let list = self.list_project_roles(project).await?;
        if let Some(found) = list
            .roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(trimmed))
        {
            return self
                .get_project_role(project, found.id, exclude_inactive)
                .await;
        }
        let available: Vec<&str> = list.roles.iter().map(|r| r.name.as_str()).collect();
        if available.is_empty() {
            bail!("Role {trimmed:?} was not found in project {project} (no roles returned).");
        }
        bail!(
            "Role {trimmed:?} was not found in project {project}. Available roles: {}",
            available.join(", ")
        )
    }

    /// Lists all global project roles via `GET /rest/api/3/role`.
    ///
    /// Requires the *Administer Jira* global permission.
    pub async fn list_global_roles(&self) -> Result<JiraGlobalRoleList> {
        self.require_jira_cloud("Listing global Jira project roles", ServerDcGap::CloudOnly)?;
        let url = format!("{}/rest/api/3/role", self.instance_url());
        let response = self.get_json(&url).await?;
        let wire_roles: Vec<ProjectRoleWire> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse global roles response",
        )
        .await?;
        let mut roles: Vec<JiraProjectRole> = wire_roles.into_iter().map(Into::into).collect();
        roles.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        let total = roles.len() as u32;
        Ok(JiraGlobalRoleList { roles, total })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn cloud_client(uri: &str) -> AtlassianClient {
        AtlassianClient::new(uri, "u@example.com", "tok").unwrap()
    }

    fn pat_client(uri: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            uri,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn search_jira_groups_sends_query_and_detects_has_more() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/groups/picker"))
            .and(query_param("query", "dev"))
            .and(query_param("maxResults", "2"))
            .and(query_param("caseInsensitive", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "header": "Showing 2 of 5 matching groups",
                "total": 5,
                "groups": [
                    { "name": "developers", "groupId": "grp-1" },
                    { "name": "devops", "groupId": "grp-2" }
                ]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .search_jira_groups(Some(" dev "), 2)
            .await
            .unwrap();
        assert_eq!(res.total, 2);
        assert!(res.has_more);
        assert_eq!(res.groups[0].name, "developers");
        assert_eq!(res.groups[0].group_id.as_deref(), Some("grp-1"));
    }

    #[tokio::test]
    async fn search_jira_groups_omits_blank_query_and_uses_max_for_zero_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/groups/picker"))
            .and(query_param("maxResults", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "groups": [{ "name": "jira-users" }]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .search_jira_groups(Some("   "), 0)
            .await
            .unwrap();
        assert_eq!(res.total, 1);
        assert!(!res.has_more);
        assert_eq!(res.groups[0].group_id, None);
        let reqs = server.received_requests().await.unwrap();
        let query_str = reqs[0].url.query().unwrap_or("");
        assert!(!query_str.contains("caseInsensitive"));
        assert!(!query_str.contains("query="));
    }

    #[tokio::test]
    async fn get_jira_group_members_paginates_by_name_and_respects_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .and(query_param("groupname", "developers"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": false,
                "values": [{
                    "accountId": "acc-1",
                    "displayName": "Alice",
                    "emailAddress": "alice@example.com",
                    "active": true,
                    "accountType": "atlassian"
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .and(query_param("groupname", "developers"))
            .and(query_param("startAt", "1"))
            .and(query_param("maxResults", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 1,
                "maxResults": 1,
                "total": 2,
                "isLast": true,
                "values": [{
                    "accountId": "acc-2",
                    "displayName": "Bob",
                    "active": false
                }]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .get_jira_group_members(&GroupSelector::Name("developers".to_string()), false, 0)
            .await
            .unwrap();
        assert_eq!(res.group_name.as_deref(), Some("developers"));
        assert_eq!(res.group_id, None);
        assert_eq!(res.total, 2);
        assert!(!res.has_more);
        assert_eq!(res.members[0].account_id, "acc-1");
        assert_eq!(res.members[1].account_id, "acc-2");
        assert!(!res.members[1].active);
    }

    #[tokio::test]
    async fn get_jira_group_members_by_id_sets_include_inactive_and_has_more() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .and(query_param("groupId", "grp-uuid"))
            .and(query_param("includeInactiveUsers", "true"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 3,
                "isLast": false,
                "values": [{
                    "accountId": "acc-1",
                    "displayName": "Alice",
                    "active": true
                }]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .get_jira_group_members(&GroupSelector::Id("grp-uuid".to_string()), true, 1)
            .await
            .unwrap();
        assert_eq!(res.group_id.as_deref(), Some("grp-uuid"));
        assert_eq!(res.total, 1);
        assert!(res.has_more);
    }

    #[tokio::test]
    async fn get_jira_group_members_marks_has_more_when_last_page_exceeds_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": true,
                "values": [
                    { "accountId": "acc-1", "active": true },
                    { "accountId": "acc-2", "active": true }
                ]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .get_jira_group_members(&GroupSelector::Name("devs".to_string()), false, 1)
            .await
            .unwrap();
        assert_eq!(res.total, 1);
        assert!(res.has_more);
    }

    #[tokio::test]
    async fn get_jira_group_members_rejects_blank_selector() {
        let client = cloud_client("https://example.atlassian.net");
        let err = client
            .get_jira_group_members(&GroupSelector::Name("  ".to_string()), false, 10)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Group name must not be empty"));

        let err = client
            .get_jira_group_members(&GroupSelector::Id(String::new()), false, 10)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Group ID must not be empty"));
    }

    #[tokio::test]
    async fn list_project_roles_parses_ids_and_sorts_by_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Developers": "https://example.atlassian.net/rest/api/3/project/10000/role/10002",
                "Administrators": "https://example.atlassian.net/rest/api/3/project/10000/role/10001"
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_project_roles(" PROJ ")
            .await
            .unwrap();
        assert_eq!(res.project, "PROJ");
        assert_eq!(res.total, 2);
        assert_eq!(res.roles[0].name, "Administrators");
        assert_eq!(res.roles[0].id, 10001);
        assert_eq!(res.roles[1].name, "Developers");
        assert_eq!(res.roles[1].id, 10002);
    }

    #[tokio::test]
    async fn list_project_roles_rejects_unparseable_role_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Broken": "https://example.atlassian.net/rest/api/3/project/10000/role/not-a-num"
            })))
            .mount(&server)
            .await;

        let err = cloud_client(&server.uri())
            .list_project_roles("PROJ")
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Could not parse numeric role ID from URL"));
    }

    #[tokio::test]
    async fn resolve_project_role_by_id_and_by_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Developers": "https://example.atlassian.net/rest/api/3/project/10000/role/10002"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/role/10002"))
            .and(query_param("excludeInactiveUsers", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 10002,
                "name": "Developers",
                "description": "Project developers",
                "scope": {
                    "type": "PROJECT",
                    "project": { "id": "10000", "key": "PROJ" }
                },
                "actors": [
                    {
                        "id": 200,
                        "displayName": "jira-developers",
                        "type": "atlassian-group-role-actor",
                        "actorGroup": { "name": "jira-developers", "groupId": "grp-1" }
                    },
                    {
                        "id": 201,
                        "displayName": "Alice",
                        "type": "atlassian-user-role-actor",
                        "actorUser": { "accountId": "acc-1" }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());

        // By name (case-insensitive)
        let role = client
            .resolve_project_role("PROJ", "developers", true)
            .await
            .unwrap();
        assert_eq!(role.id, 10002);
        assert_eq!(role.name, "Developers");
        assert_eq!(role.description.as_deref(), Some("Project developers"));
        assert_eq!(role.scope_type.as_deref(), Some("PROJECT"));
        assert_eq!(role.scope_project.as_deref(), Some("PROJ"));
        assert_eq!(role.actors.len(), 2);
        assert_eq!(
            role.actors[0].group_name.as_deref(),
            Some("jira-developers")
        );
        assert_eq!(role.actors[0].group_id.as_deref(), Some("grp-1"));
        assert_eq!(role.actors[1].account_id.as_deref(), Some("acc-1"));

        // By numeric ID directly (also trims surrounding whitespace on project)
        let role2 = client
            .resolve_project_role(" PROJ ", "10002", true)
            .await
            .unwrap();
        assert_eq!(role2.id, 10002);

        // Unknown role name lists available roles
        let err = client
            .resolve_project_role("PROJ", "Unknown", false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Available roles: Developers"));

        // Blank role rejected
        let err = client
            .resolve_project_role("PROJ", "  ", false)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Role ID or name must not be empty"));

        // Empty roles list reports no roles returned
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/EMPTY/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let err = client
            .resolve_project_role("EMPTY", "Developers", false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no roles returned"));
    }

    #[tokio::test]
    async fn list_global_roles_sorts_and_trims_empty_description() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 10002, "name": "Developers", "description": "  " },
                { "id": 10001, "name": "Administrators", "description": "Site admins" }
            ])))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_global_roles()
            .await
            .unwrap();
        assert_eq!(res.total, 2);
        assert_eq!(res.roles[0].name, "Administrators");
        assert_eq!(res.roles[0].description.as_deref(), Some("Site admins"));
        assert_eq!(res.roles[1].name, "Developers");
        assert_eq!(res.roles[1].description, None);
    }

    #[tokio::test]
    async fn server_dc_pat_is_refused_before_sending() {
        let client = pat_client("https://jira.example.com");
        for err in [
            client.search_jira_groups(None, 10).await.unwrap_err(),
            client
                .get_jira_group_members(&GroupSelector::Name("g".to_string()), false, 10)
                .await
                .unwrap_err(),
            client.list_project_roles("PROJ").await.unwrap_err(),
            client.get_project_role("PROJ", 1, false).await.unwrap_err(),
            client
                .resolve_project_role("PROJ", "Developers", false)
                .await
                .unwrap_err(),
            client.list_global_roles().await.unwrap_err(),
        ] {
            assert!(
                err.to_string()
                    .contains("not supported on Jira Server/Data Center"),
                "unexpected error: {err}"
            );
        }
    }
}
