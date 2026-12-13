//! Share permissions of saved JIRA filters
//! (`/rest/api/3/filter/{id}/permission`), their edit permissions, and the
//! caller's default share scope for new filters
//! (`/rest/api/3/filter/defaultShareScope`).
//!
//! Some behaviours of Jira Cloud shape this module:
//!
//! - Jira renumbers every share permission of a filter whenever one is added
//!   or removed, so an ID read before a change is stale after it.
//! - `DELETE /rest/api/3/filter/{id}/permission/{permissionId}` answers 204
//!   for an ID the filter does not have.
//! - Edit permissions are not listed by `GET .../permission`, and that
//!   `DELETE` cannot remove one. They live in the filter's `editPermissions`,
//!   which `PUT /rest/api/3/filter/{id}` replaces as a whole.
//!
//! Jira answers an added share with success even when it adds none, as when
//! an edit permission already lets the target see the filter, so
//! [`AtlassianClient::add_filter_share_permission`] looks for the target in
//! the list it gets back, and says in [`FilterShareList::note`] when it is
//! not there.
//!
//! Together the first two make a blind delete report success while changing
//! nothing, so [`AtlassianClient::find_filter_share_permission`] reads the
//! current list and callers remove only a permission it finds. Edit
//! permissions are changed by reading the filter's list and writing it back
//! with one added or removed.
//!
//! Server and Data Center (`/rest/api/2/filter/{id}/permission`, a personal
//! access token) differ:
//!
//! - A share permission carries both `view` and `edit`, so a filter's edit
//!   permissions are its share permissions with `edit` set. One is added by
//!   posting a share with `edit: true`, and removed by deleting that share,
//!   which takes away the view it gave too. There is no `editPermissions`
//!   list, and `PUT /rest/api/2/filter/{id}` changes only the name, JQL and
//!   description, so shares and editors cannot be set as whole lists.
//! - A user share names the user by key (`userKey`), so the user name given
//!   is looked up first. Groups have no IDs, only names.

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::client::{AtlassianClient, PlannedRequest};
use crate::atlassian::jira_deployment::{JiraUserId, ServerDcGap};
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
    /// User account ID (Jira Cloud).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_account_id: Option<String>,
    /// User name (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    /// User key (Server and Data Center).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_key: Option<String>,
    /// User display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_display_name: Option<String>,
    /// Whether the share lets its target see the filter (Server and Data
    /// Center; Cloud reports no such flag).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<bool>,
    /// Whether the share lets its target edit the filter (Server and Data
    /// Center, where edit permissions are shares with this set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit: Option<bool>,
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
                    .or(self.user_name.as_deref())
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
    /// Why nothing was added, when an add left the filter as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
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

/// The `SPEC` forms [`FilterShareSpec`] parses from.
pub const SHARE_SPEC_FORMS: &str =
    "project:KEY, project:KEY:ROLE, group:NAME, group-id:ID, user:ACCOUNT_ID, authenticated or \
     global";

impl std::str::FromStr for FilterShareSpec {
    type Err = String;

    /// Parses `project:KEY` (a key or ID), `project:KEY:ROLE` (a role name or
    /// ID), `group:NAME`, `group-id:ID`, `user:ACCOUNT_ID`, `authenticated` or
    /// `global`. Only the first colon (the second for a role) separates, so a
    /// group name or account ID may hold more.
    fn from_str(spec: &str) -> std::result::Result<Self, Self::Err> {
        let bad = || format!("Invalid share target {spec:?}: use {SHARE_SPEC_FORMS}.");
        let spec = spec.trim();
        match spec {
            "authenticated" => return Ok(Self::Authenticated),
            "global" => return Ok(Self::Global),
            _ => {}
        }
        let (kind, value) = spec.split_once(':').ok_or_else(bad)?;
        let value = value.trim();
        if value.is_empty() {
            return Err(bad());
        }
        match kind.trim() {
            "project" => match value.split_once(':').map(|(p, r)| (p.trim(), r.trim())) {
                None => Ok(Self::Project {
                    project: value.to_string(),
                    role: None,
                }),
                Some((project, role)) if !project.is_empty() && !role.is_empty() => {
                    Ok(Self::Project {
                        project: project.to_string(),
                        role: Some(role.to_string()),
                    })
                }
                Some(_) => Err(bad()),
            },
            "group" => Ok(Self::Group(value.to_string())),
            "group-id" => Ok(Self::GroupId(value.to_string())),
            "user" => Ok(Self::User(value.to_string())),
            _ => Err(bad()),
        }
    }
}

impl FilterShareSpec {
    /// The target in words, as the caller named it.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Project {
                project,
                role: Some(role),
            } => format!("project {project}, role {role}"),
            Self::Project { project, .. } => format!("project {project}"),
            Self::Group(group) | Self::GroupId(group) => format!("group {group}"),
            Self::User(user) => format!("user {user}"),
            Self::Authenticated => "all logged-in users".to_string(),
            Self::Global => "everyone (public)".to_string(),
        }
    }

    /// Refuses a target that should not get edit rights: every logged-in
    /// user or everyone. Edit rights go to a project, a project role, a group
    /// or a user, as in the Jira UI.
    pub fn ensure_editor(&self) -> Result<()> {
        match self {
            Self::Authenticated | Self::Global => bail!(
                "Edit permissions go to a project, project role, group or user, not to every \
                 logged-in user or everyone."
            ),
            _ => Ok(()),
        }
    }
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
    #[serde(default)]
    view: Option<bool>,
    #[serde(default)]
    edit: Option<bool>,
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

/// Wire shape of a user in a share permission: an account ID on Jira Cloud,
/// a user name and key on Server and Data Center.
#[derive(Deserialize)]
struct ShareUserEntry {
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    key: Option<String>,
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
        let (user_account_id, user_name, user_key, user_display_name) =
            entry.user.map_or((None, None, None, None), |u| {
                (u.account_id, u.name, u.key, u.display_name)
            });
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
            user_name,
            user_key,
            user_display_name,
            view: entry.view,
            edit: entry.edit,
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

/// A share target with the IDs Jira needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedShare {
    /// A project, by ID.
    Project(String),
    /// A role of a project, both by ID.
    Role { project_id: String, role_id: String },
    /// A group, by name.
    Group(String),
    /// A group, by ID.
    GroupId(String),
    /// A user, by account ID (Jira Cloud).
    User(String),
    /// A user, by key (Server and Data Center).
    UserKey(String),
    /// Every logged-in user.
    Authenticated,
    /// Everyone.
    Global,
}

impl ResolvedShare {
    /// The `POST /rest/api/3/filter/{id}/permission` body.
    fn permission_body(&self) -> Value {
        match self {
            Self::Project(id) => serde_json::json!({"type": "project", "projectId": id}),
            Self::Role {
                project_id,
                role_id,
            } => serde_json::json!({
                "type": "projectRole",
                "projectId": project_id,
                "projectRoleId": role_id,
            }),
            Self::Group(name) => serde_json::json!({"type": "group", "groupname": name}),
            Self::GroupId(id) => serde_json::json!({"type": "group", "groupId": id}),
            Self::User(account_id) => serde_json::json!({"type": "user", "accountId": account_id}),
            Self::UserKey(key) => serde_json::json!({"type": "user", "userKey": key}),
            Self::Authenticated => serde_json::json!({"type": "authenticated"}),
            Self::Global => serde_json::json!({"type": "global"}),
        }
    }

    /// The `POST /rest/api/2/filter/{id}/permission` body on Server and Data
    /// Center: the Cloud body with `view` and `edit`, which their reference
    /// requires.
    fn server_permission_body(&self, edit: bool) -> Value {
        let mut body = self.permission_body();
        body["view"] = Value::Bool(true);
        body["edit"] = Value::Bool(edit);
        body
    }

    /// The nested form a `sharePermissions` or `editPermissions` entry takes
    /// in `POST /rest/api/3/filter` and `PUT /rest/api/3/filter/{id}`.
    fn filter_input(&self) -> Value {
        match self {
            Self::Project(id) => serde_json::json!({"type": "project", "project": {"id": id}}),
            Self::Role {
                project_id,
                role_id,
            } => serde_json::json!({
                "type": "projectRole",
                "project": {"id": project_id},
                "role": {"id": role_id},
            }),
            Self::Group(name) => serde_json::json!({"type": "group", "group": {"name": name}}),
            Self::GroupId(id) => serde_json::json!({"type": "group", "group": {"groupId": id}}),
            Self::User(account_id) => {
                serde_json::json!({"type": "user", "user": {"accountId": account_id}})
            }
            Self::UserKey(key) => serde_json::json!({"type": "user", "user": {"key": key}}),
            Self::Authenticated => serde_json::json!({"type": "authenticated"}),
            Self::Global => serde_json::json!({"type": "global"}),
        }
    }
}

impl FilterSharePermission {
    /// Whether the permission is for `target`.
    fn is_for(&self, target: &ResolvedShare) -> bool {
        let is = |kind: &str, mine: &Option<String>, theirs: &str| {
            self.share_type == kind && mine.as_deref() == Some(theirs)
        };
        match target {
            // Jira matches group names in any case.
            ResolvedShare::Group(name) => {
                self.share_type == "group"
                    && self
                        .group_name
                        .as_ref()
                        .is_some_and(|mine| mine.to_lowercase() == name.to_lowercase())
            }
            ResolvedShare::GroupId(id) => is("group", &self.group_id, id),
            ResolvedShare::UserKey(key) => is("user", &self.user_key, key),
            other => self.resolved().is_ok_and(|mine| mine == *other),
        }
    }

    /// The permission as it was read, in the form `PUT
    /// /rest/api/3/filter/{id}` takes back, or an error when it lacks the IDs
    /// to write it (such as a share with a project the caller cannot see).
    fn resolved(&self) -> Result<ResolvedShare> {
        let resolved = match self.share_type.as_str() {
            "project" | "projectRole" => match (&self.project_id, &self.role_id) {
                (Some(project_id), Some(role_id)) => Some(ResolvedShare::Role {
                    project_id: project_id.clone(),
                    role_id: role_id.clone(),
                }),
                // A role named without its ID must not widen to the project.
                (Some(project_id), None)
                    if self.share_type == "project" && self.role_name.is_none() =>
                {
                    Some(ResolvedShare::Project(project_id.clone()))
                }
                _ => None,
            },
            "group" => self
                .group_id
                .clone()
                .map(ResolvedShare::GroupId)
                .or_else(|| self.group_name.clone().map(ResolvedShare::Group)),
            "user" => self.user_account_id.clone().map(ResolvedShare::User),
            "authenticated" | "loggedin" => Some(ResolvedShare::Authenticated),
            "global" => Some(ResolvedShare::Global),
            _ => None,
        };
        resolved.ok_or_else(|| {
            anyhow!(
                "permission {} ({}) cannot be written back: Jira did not return the IDs it needs",
                self.id,
                self.describe()
            )
        })
    }
}

/// Resolves share targets to the IDs Jira needs, reading each project (for
/// its ID and roles) once.
pub(crate) struct ShareResolver<'a> {
    client: &'a AtlassianClient,
    projects: BTreeMap<String, ShareProjectEntry>,
}

impl<'a> ShareResolver<'a> {
    /// A resolver that reads projects through `client`.
    pub(crate) fn new(client: &'a AtlassianClient) -> Self {
        Self {
            client,
            projects: BTreeMap::new(),
        }
    }

    /// Resolves `spec`, reading its project the first time it is named. On
    /// Server and Data Center a user (named by user name) is looked up for
    /// their key, and a group ID is refused.
    pub(crate) async fn resolve(&mut self, spec: &FilterShareSpec) -> Result<ResolvedShare> {
        Ok(match spec {
            FilterShareSpec::Project { project, role } => {
                self.read_project(project).await?;
                let entry = &self.projects[project];
                let project_id = entry
                    .id
                    .clone()
                    .ok_or_else(|| anyhow!("Jira returned no ID for project {project}"))?;
                match role {
                    None => ResolvedShare::Project(project_id),
                    Some(role) => ResolvedShare::Role {
                        project_id,
                        role_id: project_role_id(entry, project, role)?,
                    },
                }
            }
            FilterShareSpec::Group(name) => ResolvedShare::Group(name.clone()),
            FilterShareSpec::GroupId(id) => {
                self.client.require_jira_cloud(
                    "Sharing a Jira filter with a group ID",
                    ServerDcGap::GroupIds,
                )?;
                ResolvedShare::GroupId(id.clone())
            }
            FilterShareSpec::User(user) => match self.client.jira_user_id() {
                JiraUserId::AccountId => {
                    self.client
                        .require_account_id("The user to share with", user)?;
                    ResolvedShare::User(user.clone())
                }
                JiraUserId::UserName => {
                    ResolvedShare::UserKey(self.client.jira_user_key(user).await?)
                }
            },
            FilterShareSpec::Authenticated => ResolvedShare::Authenticated,
            FilterShareSpec::Global => ResolvedShare::Global,
        })
    }

    /// Reads `project`, for its ID and roles, unless it was read already.
    pub(crate) async fn read_project(&mut self, project: &str) -> Result<()> {
        if !self.projects.contains_key(project) {
            let entry = self.client.share_project(project).await?;
            self.projects.insert(project.to_string(), entry);
        }
        Ok(())
    }

    /// Whether the project `project`, which [`Self::read_project`] has read,
    /// has the role `role_id`: a role given by ID is not otherwise looked
    /// for. `None` when Jira listed none of the project's roles.
    pub(crate) fn has_role(&self, project: &str, role_id: &str) -> Option<bool> {
        let roles = &self.projects.get(project)?.roles;
        (!roles.is_empty()).then(|| {
            roles
                .values()
                .any(|url| url.rsplit('/').next() == Some(role_id))
        })
    }

    /// Refuses, on Server and Data Center, setting shares or editors as a
    /// whole list.
    pub(crate) fn require_share_lists(&self) -> Result<()> {
        self.client.require_jira_cloud(
            "Setting a Jira filter's shares or editors as a list",
            ServerDcGap::ShareLists,
        )
    }

    /// `specs` as `sharePermissions` entries. Server and Data Center set no
    /// whole list, so this is refused there before anything is sent.
    pub(crate) async fn share_inputs(&mut self, specs: &[FilterShareSpec]) -> Result<Vec<Value>> {
        self.require_share_lists()?;
        let mut inputs = Vec::with_capacity(specs.len());
        for spec in specs {
            inputs.push(self.resolve(spec).await?.filter_input());
        }
        Ok(inputs)
    }

    /// `specs` as `editPermissions` entries, refusing every logged-in user
    /// and everyone before reading anything.
    pub(crate) async fn edit_inputs(&mut self, specs: &[FilterShareSpec]) -> Result<Vec<Value>> {
        self.require_share_lists()?;
        specs.iter().try_for_each(FilterShareSpec::ensure_editor)?;
        self.share_inputs(specs).await
    }
}

/// What removing an edit permission sends.
enum EditRemoval {
    /// A `DELETE` of the share permission (Server and Data Center), which
    /// leaves `remaining`.
    Delete {
        remaining: Vec<FilterSharePermission>,
    },
    /// A write of the filter's remaining edit permissions (Cloud).
    WriteBack(Vec<Value>),
}

/// The body that writes `inputs` as a filter's edit permissions.
fn edit_permissions_body(inputs: &[Value]) -> Value {
    serde_json::json!({ "editPermissions": inputs })
}

/// `permissions` in the form `PUT /rest/api/3/filter/{id}` takes, or an error
/// naming the one that cannot be written back.
fn written_back(filter_id: &str, permissions: &[FilterSharePermission]) -> Result<Vec<Value>> {
    permissions
        .iter()
        .map(|p| p.resolved().map(|r| r.filter_input()))
        .collect::<Result<Vec<_>>>()
        .with_context(|| {
            format!(
                "Not changing filter {filter_id}'s edit permissions: one of them would be lost. \
                 Change them in Jira instead"
            )
        })
}

impl AtlassianClient {
    /// `{instance}/rest/api/3/filter/{id}/permission`, or `/rest/api/2/…` on
    /// Server and Data Center.
    fn filter_permission_url(&self, filter_id: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!(
            "filter/{}/permission",
            path_segment("filter ID", filter_id)?
        )))
    }

    /// The key of the Server or Data Center user named `name`
    /// (`GET /rest/api/2/user?username=`), which a user share needs.
    async fn jira_user_key(&self, name: &str) -> Result<String> {
        let url =
            reqwest::Url::parse_with_params(&self.jira_api_url("user"), &[("username", name)])
                .context("Failed to build JIRA user get URL")?;
        let response = self.get_json(url.as_str()).await?;
        if response.status().as_u16() == 404 {
            bail!(
                "Jira found no user with the user name `{name}` (or none you may see), so the \
                 filter was not shared. A user name is not a display name or an email address: \
                 `jira user search` (MCP: `jira_user_search`) finds one"
            );
        }
        let user: crate::atlassian::jira_types::JiraUserSearchEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA user get response",
        )
        .await?;
        user.key
            .filter(|key| !key.is_empty())
            .ok_or_else(|| anyhow!("Jira returned no key for user `{name}`"))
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
            note: None,
            permissions: entries.into_iter().map(Into::into).collect(),
        })
    }

    /// Reads a project's ID and roles (`GET /rest/api/3/project/{key}`, or
    /// `/rest/api/2/…` on Server and Data Center).
    async fn share_project(&self, project: &str) -> Result<ShareProjectEntry> {
        let url = self.jira_api_url(&format!(
            "project/{}",
            path_segment("project key", project)?
        ));
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response)
                .await
                .with_context(|| format!("Failed to read project {project}"))?,
            "Failed to parse project response",
        )
        .await
    }

    /// Shares a filter (`POST /rest/api/3/filter/{id}/permission`) and
    /// returns all of its share permissions, renumbered by Jira, with a
    /// [`FilterShareList::note`] when `spec` is not among them: Jira added
    /// nothing.
    pub async fn add_filter_share_permission(
        &self,
        filter_id: &str,
        spec: &FilterShareSpec,
    ) -> Result<FilterShareList> {
        let url = self.filter_permission_url(filter_id)?;
        let resolved = ShareResolver::new(self).resolve(spec).await?;
        let body = match self.jira_user_id() {
            JiraUserId::AccountId => resolved.permission_body(),
            JiraUserId::UserName => resolved.server_permission_body(false),
        };
        let response = self.post_json(&url, &body).await?;
        let entries: Vec<SharePermissionEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse filter share permissions response",
        )
        .await?;
        let permissions: Vec<FilterSharePermission> = entries.into_iter().map(Into::into).collect();
        let note = (!permissions.iter().any(|p| p.is_for(&resolved))).then(|| {
            format!(
                "Jira added no share with {}, as when an edit permission already lets that \
                 target see the filter.",
                spec.describe()
            )
        });
        Ok(FilterShareList {
            filter_id: filter_id.to_string(),
            note,
            permissions,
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
        let url = self.filter_share_delete_url(filter_id, permission_id)?;
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// The URL [`Self::delete_filter_share_permission`] sends its `DELETE`
    /// to.
    pub(crate) fn filter_share_delete_url(
        &self,
        filter_id: &str,
        permission_id: &str,
    ) -> Result<String> {
        Ok(format!(
            "{}/{}",
            self.filter_permission_url(filter_id)?,
            path_segment("share permission ID", permission_id)?
        ))
    }

    /// Lists who besides its owner can edit a filter: the `editPermissions`
    /// of `GET /rest/api/3/filter/{id}`, which `GET .../permission` leaves
    /// out. Fails when the response has no `editPermissions` at all, since
    /// writing back a list that was never read would drop every editor. On
    /// Server and Data Center they are the share permissions with `edit`
    /// set.
    pub async fn get_filter_edit_permissions(&self, filter_id: &str) -> Result<FilterShareList> {
        if self.jira_user_id() == JiraUserId::UserName {
            let mut list = self.get_filter_share_permissions(filter_id).await?;
            list.permissions.retain(|p| p.edit == Some(true));
            return Ok(list);
        }
        let filter = self.get_filter(filter_id).await?;
        let permissions = filter.edit_permissions.ok_or_else(|| {
            anyhow!(
                "Jira did not return filter {filter_id}'s edit permissions, so jiraiya cannot \
                 read or change them."
            )
        })?;
        Ok(FilterShareList {
            filter_id: filter_id.to_string(),
            note: None,
            permissions,
        })
    }

    /// Replaces a filter's edit permissions with `inputs`
    /// (`PUT /rest/api/3/filter/{id}`) and returns them as Jira now has them.
    async fn put_filter_edit_permissions(
        &self,
        filter_id: &str,
        inputs: Vec<Value>,
    ) -> Result<FilterShareList> {
        let filter = self
            .put_filter(
                filter_id,
                &edit_permissions_body(&inputs),
                "Failed to parse filter update response",
            )
            .await?;
        Ok(FilterShareList {
            filter_id: filter_id.to_string(),
            note: None,
            permissions: filter.edit_permissions.unwrap_or_default(),
        })
    }

    /// Lets `spec` edit a filter, keeping its other edit permissions, and
    /// returns them all. Jira has no endpoint for one edit permission, so
    /// this reads the filter's list and writes it back with `spec` added.
    /// When the list read already has `spec`, nothing is written, and
    /// [`FilterShareList::note`] says so. The read and the write are not
    /// atomic: an edit permission another client adds between them is lost.
    /// Every logged-in user and everyone are refused before any request.
    ///
    /// Server and Data Center post one share permission with `edit: true`
    /// (`POST /rest/api/2/filter/{id}/permission`) instead, and the edit
    /// permissions are read from the share permissions Jira answers with.
    pub async fn add_filter_edit_permission(
        &self,
        filter_id: &str,
        spec: &FilterShareSpec,
    ) -> Result<FilterShareList> {
        spec.ensure_editor()?;
        if self.jira_user_id() == JiraUserId::UserName {
            let url = self.filter_permission_url(filter_id)?;
            let body = ShareResolver::new(self)
                .resolve(spec)
                .await?
                .server_permission_body(true);
            let response = self.post_json(&url, &body).await?;
            let entries: Vec<SharePermissionEntry> = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse filter share permissions response",
            )
            .await?;
            return Ok(FilterShareList {
                filter_id: filter_id.to_string(),
                note: None,
                permissions: entries
                    .into_iter()
                    .map(FilterSharePermission::from)
                    .filter(|p| p.edit == Some(true))
                    .collect(),
            });
        }
        let current = self.get_filter_edit_permissions(filter_id).await?;
        let target = ShareResolver::new(self).resolve(spec).await?;
        if current.permissions.iter().any(|p| p.is_for(&target)) {
            let note = format!(
                "Nothing was sent: {} can already edit filter {filter_id}.",
                spec.describe()
            );
            return Ok(FilterShareList {
                note: Some(note),
                ..current
            });
        }
        let mut inputs = written_back(filter_id, &current.permissions)?;
        inputs.push(target.filter_input());
        self.put_filter_edit_permissions(filter_id, inputs).await
    }

    /// Finds edit permission `permission_id` among the filter's current ones,
    /// or fails naming the stale or mistyped ID.
    pub async fn find_filter_edit_permission(
        &self,
        filter_id: &str,
        permission_id: &str,
    ) -> Result<FilterSharePermission> {
        self.get_filter_edit_permissions(filter_id)
            .await?
            .permissions
            .into_iter()
            .find(|p| p.id == permission_id)
            .ok_or_else(|| {
                anyhow!(
                    "Filter {filter_id} has no edit permission {permission_id}. Jira renumbers a \
                     filter's permissions whenever they change; list them again for the current \
                     IDs."
                )
            })
    }

    /// Removes edit permission `expected` (found with
    /// [`Self::find_filter_edit_permission`]) and returns the ones left. It
    /// reads the filter's list again and writes it back without that
    /// permission, refusing when its ID now names another one.
    ///
    /// On Server and Data Center the edit permission is a share permission,
    /// so it is deleted (`DELETE /rest/api/2/filter/{id}/permission/{id}`),
    /// which also takes away the view it gave.
    pub async fn remove_filter_edit_permission(
        &self,
        filter_id: &str,
        expected: &FilterSharePermission,
    ) -> Result<FilterShareList> {
        match self.plan_edit_removal(filter_id, expected).await? {
            EditRemoval::Delete { remaining } => {
                self.delete_filter_share_permission(filter_id, &expected.id)
                    .await?;
                Ok(FilterShareList {
                    filter_id: filter_id.to_string(),
                    note: None,
                    permissions: remaining,
                })
            }
            EditRemoval::WriteBack(inputs) => {
                self.put_filter_edit_permissions(filter_id, inputs).await
            }
        }
    }

    /// Reads the filter's edit permissions and works out what removing
    /// `expected` sends, refusing as
    /// [`Self::remove_filter_edit_permission`] does.
    async fn plan_edit_removal(
        &self,
        filter_id: &str,
        expected: &FilterSharePermission,
    ) -> Result<EditRemoval> {
        let current = self.get_filter_edit_permissions(filter_id).await?;
        let found = current
            .permissions
            .iter()
            .find(|p| p.id == expected.id)
            .ok_or_else(|| {
                anyhow!(
                    "Filter {filter_id} no longer has edit permission {}. Nothing was removed; \
                     list them again for the current IDs.",
                    expected.id
                )
            })?;
        if !found.same_share(expected) {
            bail!(
                "Filter {filter_id}'s edit permissions changed: permission {} is now {}. Nothing \
                 was removed; list them again for the current IDs.",
                expected.id,
                found.describe()
            );
        }
        let remaining: Vec<FilterSharePermission> = current
            .permissions
            .into_iter()
            .filter(|p| p.id != expected.id)
            .collect();
        if self.jira_user_id() == JiraUserId::UserName {
            return Ok(EditRemoval::Delete { remaining });
        }
        Ok(EditRemoval::WriteBack(written_back(filter_id, &remaining)?))
    }

    /// The request [`Self::remove_filter_edit_permission`] would send to
    /// remove `expected`, made after the same read and checks.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) async fn filter_edit_removal_request(
        &self,
        filter_id: &str,
        expected: &FilterSharePermission,
    ) -> Result<PlannedRequest> {
        Ok(match self.plan_edit_removal(filter_id, expected).await? {
            EditRemoval::Delete { .. } => PlannedRequest {
                method: "DELETE",
                url: self.filter_share_delete_url(filter_id, &expected.id)?,
                body: None,
            },
            EditRemoval::WriteBack(inputs) => PlannedRequest {
                method: "PUT",
                url: self.filter_url(filter_id)?,
                body: Some(edit_permissions_body(&inputs)),
            },
        })
    }

    /// Reads the caller's default share scope for new filters
    /// (`GET /rest/api/3/filter/defaultShareScope`).
    pub async fn get_default_share_scope(&self) -> Result<DefaultShareScope> {
        let url = self.jira_api_url("filter/defaultShareScope");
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
        let url = self.jira_api_url("filter/defaultShareScope");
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
            user_name: None,
            user_key: None,
            user_display_name: None,
            view: None,
            edit: None,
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
        assert_eq!(list.note, None);
    }

    /// Jira answers 201 with the filter's shares even when it added none.
    #[tokio::test]
    async fn add_share_that_jira_does_not_list_says_nothing_was_added() {
        let server = MockServer::start().await;
        mount_add(
            &server,
            serde_json::json!({"type": "group", "groupname": "devs"}),
        )
        .await;
        let list = client(&server)
            .add_filter_share_permission("10000", &FilterShareSpec::Group("devs".to_string()))
            .await
            .unwrap();
        assert_eq!(
            list.note.as_deref(),
            Some(
                "Jira added no share with group devs, as when an edit permission already lets \
                 that target see the filter."
            )
        );
        assert_eq!(list.permissions.len(), 1);
    }

    #[test]
    fn each_target_is_described_as_it_was_named() {
        for (spec, described) in [
            ("project:PROJ", "project PROJ"),
            ("project:PROJ:Developers", "project PROJ, role Developers"),
            ("group:devs", "group devs"),
            ("group-id:g-1", "group g-1"),
            ("user:acc-1", "user acc-1"),
            ("authenticated", "all logged-in users"),
            ("global", "everyone (public)"),
        ] {
            assert_eq!(
                spec.parse::<FilterShareSpec>().unwrap().describe(),
                described
            );
        }
    }

    #[test]
    fn a_permission_is_for_the_target_it_names() {
        let group = FilterSharePermission {
            group_name: Some("Devs".to_string()),
            group_id: Some("g-1".to_string()),
            ..permission("group")
        };
        assert!(group.is_for(&ResolvedShare::Group("devs".to_string())));
        assert!(group.is_for(&ResolvedShare::GroupId("g-1".to_string())));
        assert!(!group.is_for(&ResolvedShare::Group("ops".to_string())));
        assert!(!group.is_for(&ResolvedShare::GroupId("g-2".to_string())));
        let project = FilterSharePermission {
            project_id: Some("10001".to_string()),
            ..permission("project")
        };
        let role = FilterSharePermission {
            role_id: Some("10100".to_string()),
            ..project.clone()
        };
        let whole = ResolvedShare::Project("10001".to_string());
        let developers = ResolvedShare::Role {
            project_id: "10001".to_string(),
            role_id: "10100".to_string(),
        };
        assert!(project.is_for(&whole) && !project.is_for(&developers));
        assert!(role.is_for(&developers) && !role.is_for(&whole));
        let user = FilterSharePermission {
            user_account_id: Some("acc-1".to_string()),
            user_key: Some("JIRAUSER1".to_string()),
            ..permission("user")
        };
        assert!(user.is_for(&ResolvedShare::User("acc-1".to_string())));
        assert!(user.is_for(&ResolvedShare::UserKey("JIRAUSER1".to_string())));
        assert!(!user.is_for(&ResolvedShare::User("acc-2".to_string())));
        assert!(permission("loggedin").is_for(&ResolvedShare::Authenticated));
        assert!(permission("global").is_for(&ResolvedShare::Global));
        assert!(!permission("project-unknown").is_for(&whole));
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
                FilterShareSpec::User("0000000000000000000acc01".to_string()),
                serde_json::json!({"type": "user", "accountId": "0000000000000000000acc01"}),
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

    #[test]
    fn share_spec_parses_each_form() {
        let project = |p: &str, r: Option<&str>| FilterShareSpec::Project {
            project: p.to_string(),
            role: r.map(str::to_string),
        };
        let cases = [
            ("project:PROJ", project("PROJ", None)),
            ("project:10001", project("10001", None)),
            (
                "project:PROJ:Developers",
                project("PROJ", Some("Developers")),
            ),
            ("project:PROJ:Role: two", project("PROJ", Some("Role: two"))),
            (
                " project : PROJ : Developers ",
                project("PROJ", Some("Developers")),
            ),
            ("group: devs", FilterShareSpec::Group("devs".to_string())),
            (
                "group:jira:devs",
                FilterShareSpec::Group("jira:devs".to_string()),
            ),
            ("group-id:g-1", FilterShareSpec::GroupId("g-1".to_string())),
            (
                "user:123456:abc",
                FilterShareSpec::User("123456:abc".to_string()),
            ),
            ("authenticated", FilterShareSpec::Authenticated),
            ("global", FilterShareSpec::Global),
        ];
        for (text, spec) in cases {
            assert_eq!(text.parse::<FilterShareSpec>().unwrap(), spec, "{text}");
        }
    }

    #[test]
    fn share_spec_refuses_malformed_forms() {
        for text in [
            "",
            "project",
            "project:",
            "project::Developers",
            "project:PROJ:",
            "group:",
            "group:  ",
            "project: :Developers",
            "team:x",
            "Authenticated",
        ] {
            let err = text.parse::<FilterShareSpec>().unwrap_err();
            assert_eq!(
                err,
                format!("Invalid share target {text:?}: use {SHARE_SPEC_FORMS}."),
                "{text}"
            );
        }
    }

    #[test]
    fn ensure_editor_refuses_everyone_and_every_logged_in_user() {
        for spec in [FilterShareSpec::Authenticated, FilterShareSpec::Global] {
            let err = spec.ensure_editor().unwrap_err();
            assert!(
                err.to_string().starts_with("Edit permissions go to"),
                "{err}"
            );
        }
        for spec in [
            FilterShareSpec::Group("devs".to_string()),
            FilterShareSpec::GroupId("g-1".to_string()),
            FilterShareSpec::User("acc-1".to_string()),
            FilterShareSpec::Project {
                project: "PROJ".to_string(),
                role: None,
            },
        ] {
            spec.ensure_editor().unwrap();
        }
    }

    #[test]
    fn resolved_writes_back_each_kind_of_permission() {
        let mut project = permission("project");
        project.project_id = Some("10001".to_string());
        let mut role = project.clone();
        role.role_id = Some("10100".to_string());
        let mut legacy_role = role.clone();
        legacy_role.share_type = "projectRole".to_string();
        let mut group_id = permission("group");
        group_id.group_id = Some("g-1".to_string());
        group_id.group_name = Some("devs".to_string());
        let mut group_name = permission("group");
        group_name.group_name = Some("devs".to_string());
        let mut user = permission("user");
        user.user_account_id = Some("acc-1".to_string());
        let cases = [
            (
                project,
                serde_json::json!({"type": "project", "project": {"id": "10001"}}),
            ),
            (
                role,
                serde_json::json!({
                    "type": "projectRole",
                    "project": {"id": "10001"},
                    "role": {"id": "10100"}
                }),
            ),
            (
                legacy_role,
                serde_json::json!({
                    "type": "projectRole",
                    "project": {"id": "10001"},
                    "role": {"id": "10100"}
                }),
            ),
            (
                group_id,
                serde_json::json!({"type": "group", "group": {"groupId": "g-1"}}),
            ),
            (
                group_name,
                serde_json::json!({"type": "group", "group": {"name": "devs"}}),
            ),
            (
                user,
                serde_json::json!({"type": "user", "user": {"accountId": "acc-1"}}),
            ),
            (
                permission("loggedin"),
                serde_json::json!({"type": "authenticated"}),
            ),
            (
                permission("authenticated"),
                serde_json::json!({"type": "authenticated"}),
            ),
            (permission("global"), serde_json::json!({"type": "global"})),
        ];
        for (permission, input) in cases {
            assert_eq!(
                permission.resolved().unwrap().filter_input(),
                input,
                "{permission:?}"
            );
        }
    }

    #[test]
    fn resolved_refuses_a_permission_without_its_ids() {
        let mut role_without_id = permission("project");
        role_without_id.project_id = Some("10001".to_string());
        role_without_id.role_name = Some("Developers".to_string());
        let mut legacy_role_without_id = permission("projectRole");
        legacy_role_without_id.project_id = Some("10001".to_string());
        for permission in [
            permission("project"),
            permission("group"),
            permission("user"),
            permission("project-unknown"),
            role_without_id,
            legacy_role_without_id,
        ] {
            let err = permission.resolved().unwrap_err();
            assert!(
                err.to_string().starts_with("permission 1 (")
                    && err
                        .to_string()
                        .ends_with("cannot be written back: Jira did not return the IDs it needs"),
                "{err}"
            );
        }
    }

    /// A filter response carrying `edit` as its edit permissions.
    fn filter_with_edits(edit: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": "10000",
            "name": "Bugs",
            "sharePermissions": [],
            "editPermissions": edit
        })
    }

    /// Mounts `GET /rest/api/3/filter/10000` answering with `edit` as its edit
    /// permissions, expected `times` times.
    async fn mount_filter(server: &MockServer, edit: serde_json::Value, times: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_with_edits(edit)))
            .expect(times)
            .mount(server)
            .await;
    }

    /// Mounts a `PUT /rest/api/3/filter/10000` expecting `edit` as the whole
    /// body's `editPermissions`, and answering with `answer` as them.
    async fn mount_put_edits(
        server: &MockServer,
        edit: serde_json::Value,
        answer: serde_json::Value,
        times: u64,
    ) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({ "editPermissions": edit })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_with_edits(answer)))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn get_filter_edit_permissions_reads_the_filter() {
        let server = MockServer::start().await;
        mount_filter(&server, serde_json::json!([role_share_json(9)]), 1).await;
        let list = client(&server)
            .get_filter_edit_permissions("10000")
            .await
            .unwrap();
        assert_eq!(list.filter_id, "10000");
        assert_eq!(list.permissions.len(), 1);
        assert_eq!(
            list.permissions[0].describe(),
            "project PROJ, role Developers"
        );
    }

    #[tokio::test]
    async fn get_filter_edit_permissions_without_the_field_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "Bugs"})),
            )
            .mount(&server)
            .await;
        let err = client(&server)
            .get_filter_edit_permissions("10000")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira did not return filter 10000's edit permissions, so jiraiya cannot read or \
             change them."
        );
    }

    #[tokio::test]
    async fn add_edit_permission_keeps_the_others_and_resolves_the_role() {
        let server = MockServer::start().await;
        mount_filter(
            &server,
            serde_json::json!([
                project_share_json(7),
                {"id": 8, "type": "group", "group": {"name": "devs", "groupId": "g-1"}},
                {"id": 9, "type": "user", "user": {"accountId": "acc-1", "displayName": "Alice"}}
            ]),
            1,
        )
        .await;
        mount_project(&server).await;
        mount_put_edits(
            &server,
            serde_json::json!([
                {"type": "project", "project": {"id": "10001"}},
                {"type": "group", "group": {"groupId": "g-1"}},
                {"type": "user", "user": {"accountId": "acc-1"}},
                {"type": "projectRole", "project": {"id": "10001"}, "role": {"id": "10101"}}
            ]),
            serde_json::json!([project_share_json(11), role_share_json(12)]),
            1,
        )
        .await;
        let list = client(&server)
            .add_filter_edit_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("viewers".to_string()),
                },
            )
            .await
            .unwrap();
        let ids: Vec<&str> = list.permissions.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["11", "12"]);
    }

    #[tokio::test]
    async fn add_edit_permission_already_there_writes_nothing() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_filter(&server, serde_json::json!([role_share_json(9)]), 1).await;
        let list = client(&server)
            .add_filter_edit_permission(
                "10000",
                &FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Developers".to_string()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            list.note.as_deref(),
            Some("Nothing was sent: project PROJ, role Developers can already edit filter 10000.")
        );
        assert_eq!(list.permissions[0].id, "9");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn add_edit_permission_to_a_filter_without_editors() {
        let server = MockServer::start().await;
        mount_filter(&server, serde_json::json!([]), 1).await;
        mount_put_edits(
            &server,
            serde_json::json!([{"type": "group", "group": {"name": "devs"}}]),
            serde_json::json!([]),
            1,
        )
        .await;
        client(&server)
            .add_filter_edit_permission("10000", &FilterShareSpec::Group("devs".to_string()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_edit_permission_refuses_everyone_before_any_request() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        for spec in [FilterShareSpec::Authenticated, FilterShareSpec::Global] {
            let err = client
                .add_filter_edit_permission("10000", &spec)
                .await
                .unwrap_err();
            assert!(
                err.to_string().starts_with("Edit permissions go to"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn add_edit_permission_refuses_to_drop_an_unwritable_one() {
        let server = MockServer::start().await;
        mount_filter(
            &server,
            serde_json::json!([{"id": 7, "type": "project-unknown"}]),
            1,
        )
        .await;
        mount_put_edits(&server, serde_json::json!([]), serde_json::json!([]), 0).await;
        let err = client(&server)
            .add_filter_edit_permission("10000", &FilterShareSpec::Group("devs".to_string()))
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "Not changing filter 10000's edit permissions: one of them would be lost. Change \
             them in Jira instead: permission 7 (a project you cannot see) cannot be written \
             back: Jira did not return the IDs it needs"
        );
    }

    #[tokio::test]
    async fn find_filter_edit_permission_finds_a_current_id() {
        let server = MockServer::start().await;
        mount_filter(&server, serde_json::json!([role_share_json(9)]), 2).await;
        let client = client(&server);
        let found = client
            .find_filter_edit_permission("10000", "9")
            .await
            .unwrap();
        assert_eq!(found.role_name.as_deref(), Some("Developers"));
        let err = client
            .find_filter_edit_permission("10000", "8")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Filter 10000 has no edit permission 8. Jira renumbers"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn remove_edit_permission_writes_back_the_others() {
        let server = MockServer::start().await;
        mount_filter(
            &server,
            serde_json::json!([project_share_json(7), role_share_json(9)]),
            1,
        )
        .await;
        mount_put_edits(
            &server,
            serde_json::json!([{"type": "project", "project": {"id": "10001"}}]),
            serde_json::json!([project_share_json(10)]),
            1,
        )
        .await;
        let expected: FilterSharePermission =
            serde_json::from_value::<SharePermissionEntry>(role_share_json(9))
                .unwrap()
                .into();
        let left = client(&server)
            .remove_filter_edit_permission("10000", &expected)
            .await
            .unwrap();
        assert_eq!(left.permissions.len(), 1);
        assert_eq!(left.permissions[0].id, "10");
    }

    #[tokio::test]
    async fn remove_the_last_edit_permission_sends_an_empty_list() {
        let server = MockServer::start().await;
        mount_filter(&server, serde_json::json!([role_share_json(9)]), 1).await;
        mount_put_edits(&server, serde_json::json!([]), serde_json::json!([]), 1).await;
        let expected: FilterSharePermission =
            serde_json::from_value::<SharePermissionEntry>(role_share_json(9))
                .unwrap()
                .into();
        let left = client(&server)
            .remove_filter_edit_permission("10000", &expected)
            .await
            .unwrap();
        assert!(left.permissions.is_empty());
    }

    #[tokio::test]
    async fn remove_edit_permission_refuses_a_changed_or_missing_id() {
        let server = MockServer::start().await;
        mount_filter(&server, serde_json::json!([project_share_json(9)]), 2).await;
        mount_put_edits(&server, serde_json::json!([]), serde_json::json!([]), 0).await;
        let client = client(&server);
        let mut expected: FilterSharePermission =
            serde_json::from_value::<SharePermissionEntry>(role_share_json(9))
                .unwrap()
                .into();
        let err = client
            .remove_filter_edit_permission("10000", &expected)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Filter 10000's edit permissions changed: permission 9 is now project PROJ. \
             Nothing was removed; list them again for the current IDs."
        );
        expected.id = "8".to_string();
        let err = client
            .remove_filter_edit_permission("10000", &expected)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Filter 10000 no longer has edit permission 8. Nothing was removed; list them \
             again for the current IDs."
        );
    }

    #[tokio::test]
    async fn resolver_reads_each_project_once_and_renders_every_target() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = client(&server);
        let mut resolver = ShareResolver::new(&client);
        let inputs = resolver
            .share_inputs(&[
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Developers".to_string()),
                },
                FilterShareSpec::Group("devs".to_string()),
                FilterShareSpec::GroupId("g-1".to_string()),
                FilterShareSpec::User("0000000000000000000acc01".to_string()),
                FilterShareSpec::Authenticated,
                FilterShareSpec::Global,
            ])
            .await
            .unwrap();
        assert_eq!(
            inputs,
            [
                serde_json::json!({"type": "project", "project": {"id": "10001"}}),
                serde_json::json!({
                    "type": "projectRole",
                    "project": {"id": "10001"},
                    "role": {"id": "10100"}
                }),
                serde_json::json!({"type": "group", "group": {"name": "devs"}}),
                serde_json::json!({"type": "group", "group": {"groupId": "g-1"}}),
                serde_json::json!({"type": "user", "user": {"accountId": "0000000000000000000acc01"}}),
                serde_json::json!({"type": "authenticated"}),
                serde_json::json!({"type": "global"}),
            ]
        );
        let err = resolver
            .edit_inputs(&[
                FilterShareSpec::Group("devs".to_string()),
                FilterShareSpec::Global,
            ])
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Edit permissions go to"),
            "{err}"
        );
    }

    // ── Server and Data Center (a personal access token) ─────────────

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// Share permissions as the 9.12 reference shows them: each with `view`
    /// and `edit`, a user with a name and key and no account ID.
    fn server_shares() -> serde_json::Value {
        serde_json::json!([
            {"id": 10000, "type": "group", "group": {"name": "jira-users"}, "view": true, "edit": false},
            {
                "id": 10010,
                "type": "user",
                "user": {"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred F. User"},
                "view": true,
                "edit": true
            },
            {"id": 10020, "type": "project", "project": {"id": "10001", "key": "PROJ"}, "view": true, "edit": true}
        ])
    }

    async fn mount_server_list(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/2/filter/300/permission"))
            .respond_with(ResponseTemplate::new(200).set_body_json(server_shares()))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn server_shares_carry_view_edit_and_the_user_name() {
        let server = MockServer::start().await;
        mount_server_list(&server).await;

        let list = pat(&server)
            .get_filter_share_permissions("300")
            .await
            .unwrap();
        assert_eq!(list.permissions.len(), 3, "{list:?}");
        let [group, user, project] = [0, 1, 2].map(|i| &list.permissions[i]);
        assert_eq!((group.view, group.edit), (Some(true), Some(false)));
        assert_eq!(user.user_name.as_deref(), Some("fred"));
        assert_eq!(user.user_key.as_deref(), Some("JIRAUSER10100"));
        assert_eq!(user.user_account_id, None);
        assert_eq!(user.describe(), "user Fred F. User");
        assert_eq!(project.describe(), "project PROJ");

        // Without a display name, the user name names the user.
        let nameless = FilterSharePermission {
            user_display_name: None,
            ..user.clone()
        };
        assert_eq!(nameless.describe(), "user fred");

        let json = serde_json::to_value(user).unwrap();
        assert_eq!(json["user_name"], "fred");
        assert_eq!(json["edit"], true);
        assert!(json.get("user_account_id").is_none(), "{json}");
    }

    /// The edit permissions are the shares with `edit` set.
    /// A user named by key writes back in the nested form, should a list
    /// ever carry one.
    #[test]
    fn a_user_key_has_a_nested_form() {
        assert_eq!(
            ResolvedShare::UserKey("JIRAUSER10100".to_string()).filter_input(),
            serde_json::json!({"type": "user", "user": {"key": "JIRAUSER10100"}})
        );
    }

    #[tokio::test]
    async fn server_edit_permissions_are_the_shares_that_let_edit() {
        let server = MockServer::start().await;
        mount_server_list(&server).await;

        let list = pat(&server)
            .get_filter_edit_permissions("300")
            .await
            .unwrap();
        let ids: Vec<&str> = list.permissions.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["10010", "10020"]);
    }

    async fn mount_server_user(server: &MockServer, name: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .and(wiremock::matchers::query_param("username", name))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn mount_server_add(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/rest/api/2/filter/300/permission"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(201).set_body_json(server_shares()))
            .expect(1)
            .mount(server)
            .await;
    }

    /// A user share names the user by key, so the user name is looked up.
    #[tokio::test]
    async fn server_share_with_a_user_looks_up_their_key() {
        let server = MockServer::start().await;
        mount_server_user(
            &server,
            "fred",
            serde_json::json!({"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred"}),
        )
        .await;
        mount_server_add(
            &server,
            serde_json::json!({"type": "user", "userKey": "JIRAUSER10100", "view": true, "edit": false}),
        )
        .await;

        let list = pat(&server)
            .add_filter_share_permission("300", &FilterShareSpec::User("fred".to_string()))
            .await
            .unwrap();
        assert_eq!(list.permissions.len(), 3);
    }

    #[tokio::test]
    async fn server_share_sends_each_other_target_with_view() {
        for (spec, body) in [
            (
                FilterShareSpec::Group("jira-users".to_string()),
                serde_json::json!({"type": "group", "groupname": "jira-users"}),
            ),
            (
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
                serde_json::json!({"type": "project", "projectId": "10001"}),
            ),
            (
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("developers".to_string()),
                },
                serde_json::json!({
                    "type": "projectRole", "projectId": "10001", "projectRoleId": "10100"
                }),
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
            Mock::given(method("GET"))
                .and(path("/rest/api/2/project/PROJ"))
                .respond_with(ResponseTemplate::new(200).set_body_json(project_json()))
                .mount(&server)
                .await;
            let mut body = body;
            body["view"] = serde_json::Value::Bool(true);
            body["edit"] = serde_json::Value::Bool(false);
            mount_server_add(&server, body).await;

            pat(&server)
                .add_filter_share_permission("300", &spec)
                .await
                .unwrap();
            let sent = server.received_requests().await.unwrap();
            assert!(
                sent.iter()
                    .all(|r| r.url.path().starts_with("/rest/api/2/")),
                "{spec:?}"
            );
        }
    }

    #[tokio::test]
    async fn server_share_with_an_unknown_or_keyless_user_posts_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .and(wiremock::matchers::query_param("username", "ghost"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        mount_server_user(&server, "nokey", serde_json::json!({"name": "nokey"})).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;

        let client = pat(&server);
        let err = client
            .add_filter_share_permission("300", &FilterShareSpec::User("ghost".to_string()))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Jira found no user with the user name `ghost`"),
            "{err}"
        );
        let err = client
            .add_filter_share_permission("300", &FilterShareSpec::User("nokey".to_string()))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Jira returned no key for user `nokey`");
    }

    /// An edit permission is a share posted with `edit: true`; the answer's
    /// shares that let edit are returned.
    #[tokio::test]
    async fn server_edit_permission_is_added_as_a_share_that_lets_edit() {
        let server = MockServer::start().await;
        mount_server_add(
            &server,
            serde_json::json!({"type": "group", "groupname": "jira-users", "view": true, "edit": true}),
        )
        .await;

        let list = pat(&server)
            .add_filter_edit_permission("300", &FilterShareSpec::Group("jira-users".to_string()))
            .await
            .unwrap();
        let ids: Vec<&str> = list.permissions.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["10010", "10020"]);
    }

    /// Removing an edit permission deletes its share, after checking the ID
    /// still names the same one; nothing is written back as a list.
    #[tokio::test]
    async fn server_edit_permission_is_removed_by_deleting_its_share() {
        let server = MockServer::start().await;
        mount_server_list(&server).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/2/filter/300/permission/10010"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = pat(&server);
        let expected = client
            .find_filter_edit_permission("300", "10010")
            .await
            .unwrap();
        let left = client
            .remove_filter_edit_permission("300", &expected)
            .await
            .unwrap();
        let ids: Vec<&str> = left.permissions.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["10020"]);

        // An ID that now names another share removes nothing.
        let stale = FilterSharePermission {
            user_name: Some("someone-else".to_string()),
            ..expected
        };
        let err = client
            .remove_filter_edit_permission("300", &stale)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("permission 10010 is now"), "{err}");
    }

    /// rust-works/jiraiya#541: the request a dry run shows for an edit
    /// permission is the one the removal sends here.
    #[tokio::test]
    async fn server_edit_permission_removal_is_planned_as_a_delete() {
        let server = MockServer::start().await;
        mount_server_list(&server).await;
        let client = pat(&server);
        let expected = client
            .find_filter_edit_permission("300", "10010")
            .await
            .unwrap();

        let request = client
            .filter_edit_removal_request("300", &expected)
            .await
            .unwrap();

        assert_eq!(request.method, "DELETE");
        assert!(
            request
                .url
                .ends_with("/rest/api/2/filter/300/permission/10010"),
            "{}",
            request.url
        );
        assert_eq!(request.body, None);
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }
}
