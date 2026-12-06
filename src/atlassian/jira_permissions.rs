//! JIRA Cloud permission checks (`GET /rest/api/3/mypermissions`).
//!
//! Checks whether the authenticated user holds specific permissions globally,
//! on a project, or on an issue. Server and Data Center are not supported yet
//! and are refused under a personal access token before any request is sent.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::query_value;

/// Feature label used when refusing Jira Server/Data Center PAT clients.
const FEATURE: &str = "Checking Jira permissions";

/// Standard non-deprecated Jira Cloud permissions checked when scoped to a
/// project or issue and the caller does not specify permission keys.
pub const DEFAULT_PROJECT_PERMISSIONS: &[&str] = &[
    "BROWSE_PROJECTS",
    "CREATE_ISSUES",
    "EDIT_ISSUES",
    "DELETE_ISSUES",
    "ASSIGN_ISSUES",
    "ASSIGNABLE_USER",
    "TRANSITION_ISSUES",
    "RESOLVE_ISSUES",
    "CLOSE_ISSUES",
    "MOVE_ISSUES",
    "LINK_ISSUES",
    "SCHEDULE_ISSUES",
    "ADD_COMMENTS",
    "EDIT_OWN_COMMENTS",
    "EDIT_ALL_COMMENTS",
    "DELETE_OWN_COMMENTS",
    "DELETE_ALL_COMMENTS",
    "CREATE_ATTACHMENTS",
    "DELETE_OWN_ATTACHMENTS",
    "DELETE_ALL_ATTACHMENTS",
    "WORK_ON_ISSUES",
    "MANAGE_WATCHERS",
    "VIEW_VOTERS_AND_WATCHERS",
    "ADMINISTER_PROJECTS",
];

/// Standard Jira Cloud permissions checked when neither a project nor an issue
/// is specified and the caller does not specify permission keys.
pub const DEFAULT_GLOBAL_PERMISSIONS: &[&str] = &[
    "ADMINISTER",
    "BROWSE_PROJECTS",
    "CREATE_ISSUES",
    "CREATE_SHARED_OBJECTS",
    "BULK_CHANGE",
    "USER_PICKER",
    "MANAGE_GROUP_FILTER_SUBSCRIPTIONS",
];

/// Context for a Jira permission check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JiraPermissionTarget {
    /// No project or issue context: checks global permissions and whether a
    /// project permission is held in any project.
    Global,
    /// Scoped to a single project, by key (e.g. `PROJ`) or numeric ID.
    Project(String),
    /// Scoped to a single issue, by key (e.g. `PROJ-123`) or numeric ID.
    Issue(String),
}

impl JiraPermissionTarget {
    /// Builds a target from optional `project` and `issue` values, rejecting
    /// combinations of both and explicitly blank values.
    pub fn from_options(project: Option<&str>, issue: Option<&str>) -> Result<Self> {
        match (project, issue) {
            (Some(_), Some(_)) => {
                bail!("Pass either a project or an issue, not both.");
            }
            (Some(project), None) => {
                let trimmed = project.trim();
                if trimmed.is_empty() {
                    bail!("Project key or ID must not be empty.");
                }
                Ok(Self::Project(trimmed.to_string()))
            }
            (None, Some(issue)) => {
                let trimmed = issue.trim();
                if trimmed.is_empty() {
                    bail!("Issue key or ID must not be empty.");
                }
                Ok(Self::Issue(trimmed.to_string()))
            }
            (None, None) => Ok(Self::Global),
        }
    }

    /// Returns the query parameter name and value for this target, if any.
    fn query_param(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Global => None,
            Self::Project(value) => {
                let name = if is_numeric_id(value) {
                    "projectId"
                } else {
                    "projectKey"
                };
                Some((name, value.as_str()))
            }
            Self::Issue(value) => {
                let name = if is_numeric_id(value) {
                    "issueId"
                } else {
                    "issueKey"
                };
                Some((name, value.as_str()))
            }
        }
    }
}

/// Whether `value` is a non-empty string of ASCII digits (a numeric Jira ID).
fn is_numeric_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// A single permission evaluated for the authenticated Jira user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraPermission {
    /// Permission key (e.g. `EDIT_ISSUES`).
    pub key: String,
    /// Human-readable display name (e.g. `Edit Issues`).
    pub name: String,
    /// Permission scope type reported by Jira (`PROJECT` or `GLOBAL`).
    #[serde(rename = "type")]
    pub permission_type: String,
    /// Description of what the permission grants, when returned by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the authenticated user holds this permission in the requested
    /// context.
    pub have_permission: bool,
    /// `true` when Jira marks this permission key as deprecated.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deprecated_key: bool,
}

/// Result of checking the authenticated user's Jira permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraPermissionsCheck {
    /// Project key or ID when the check was scoped to a project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Issue key or ID when the check was scoped to an issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    /// `true` when every checked permission is granted.
    pub all_allowed: bool,
    /// Per-permission results in the order requested.
    pub permissions: Vec<JiraPermission>,
}

/// Wire shape of `GET /rest/api/3/mypermissions`.
#[derive(Deserialize)]
struct MyPermissionsResponse {
    #[serde(default)]
    permissions: HashMap<String, RawPermission>,
}

/// Wire shape of one entry inside `MyPermissionsResponse::permissions`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPermission {
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    permission_type: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    have_permission: bool,
    #[serde(default)]
    deprecated_key: bool,
}

/// Normalizes and validates caller-provided permission keys, or falls back to
/// the curated default set for `target` when `permissions` is empty.
fn resolve_permission_keys(
    target: &JiraPermissionTarget,
    permissions: &[String],
) -> Result<Vec<String>> {
    if permissions.is_empty() {
        let defaults = match target {
            JiraPermissionTarget::Global => DEFAULT_GLOBAL_PERMISSIONS,
            JiraPermissionTarget::Project(_) | JiraPermissionTarget::Issue(_) => {
                DEFAULT_PROJECT_PERMISSIONS
            }
        };
        return Ok(defaults.iter().map(|s| (*s).to_string()).collect());
    }

    let mut seen = HashSet::new();
    let mut keys = Vec::with_capacity(permissions.len());
    for raw in permissions {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("Permission key must not be empty.");
        }
        if trimmed.chars().any(|c| c.is_whitespace() || c == ',') {
            bail!(
                "Invalid Jira permission key {raw:?}: pass each key separately without spaces or \
                 commas."
            );
        }
        let upper = trimmed.to_ascii_uppercase();
        if seen.insert(upper.clone()) {
            keys.push(upper);
        }
    }
    Ok(keys)
}

impl AtlassianClient {
    /// Checks the authenticated user's Jira permissions via
    /// `GET /rest/api/3/mypermissions`.
    ///
    /// When `permissions` is empty, checks [`DEFAULT_PROJECT_PERMISSIONS`] for
    /// project and issue targets or [`DEFAULT_GLOBAL_PERMISSIONS`] for global
    /// checks.
    ///
    /// # Errors
    ///
    /// Fails before sending any request when signed in with a Server/Data
    /// Center personal access token, when `target` is blank, or when any
    /// permission key is blank or contains whitespace/commas. Propagates HTTP
    /// and Jira API errors (such as HTTP 400 for an unknown permission key or
    /// HTTP 404 for an invisible project/issue).
    pub async fn get_my_permissions(
        &self,
        target: &JiraPermissionTarget,
        permissions: &[String],
    ) -> Result<JiraPermissionsCheck> {
        self.require_jira_cloud(FEATURE, ServerDcGap::CloudOnly)?;

        let normalized_target = match target {
            JiraPermissionTarget::Global => JiraPermissionTarget::Global,
            JiraPermissionTarget::Project(p) => {
                JiraPermissionTarget::from_options(Some(p.as_str()), None)?
            }
            JiraPermissionTarget::Issue(i) => {
                JiraPermissionTarget::from_options(None, Some(i.as_str()))?
            }
        };
        let keys = resolve_permission_keys(&normalized_target, permissions)?;

        let mut url = format!(
            "{}/rest/api/3/mypermissions?permissions={}",
            self.instance_url(),
            query_value(&keys.join(","))
        );
        if let Some((param, value)) = normalized_target.query_param() {
            url.push('&');
            url.push_str(param);
            url.push('=');
            url.push_str(&query_value(value));
        }

        let response = self
            .get_json(&url)
            .await
            .context("Failed to fetch Jira permissions")?;
        let raw: MyPermissionsResponse = Self::parse_json(
            Self::ensure_success(response)
                .await
                .context("Failed to check Jira permissions")?,
            "Failed to parse Jira permissions response",
        )
        .await?;

        let mut remaining = raw.permissions;
        let mut results = Vec::with_capacity(keys.len());
        for key in &keys {
            if let Some(entry) = remaining.remove(key) {
                results.push(into_permission(key.clone(), entry));
            }
        }
        let mut extra: Vec<(String, RawPermission)> = remaining.into_iter().collect();
        extra.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, entry) in extra {
            results.push(into_permission(key, entry));
        }

        let all_allowed = !results.is_empty() && results.iter().all(|p| p.have_permission);
        let (project, issue) = match normalized_target {
            JiraPermissionTarget::Global => (None, None),
            JiraPermissionTarget::Project(p) => (Some(p), None),
            JiraPermissionTarget::Issue(i) => (None, Some(i)),
        };

        Ok(JiraPermissionsCheck {
            project,
            issue,
            all_allowed,
            permissions: results,
        })
    }
}

/// Converts a wire permission entry into a public [`JiraPermission`].
fn into_permission(fallback_key: String, raw: RawPermission) -> JiraPermission {
    let key = if raw.key.is_empty() {
        fallback_key
    } else {
        raw.key
    };
    JiraPermission {
        key,
        name: raw.name,
        permission_type: raw.permission_type,
        description: raw.description.filter(|d| !d.trim().is_empty()),
        have_permission: raw.have_permission,
        deprecated_key: raw.deprecated_key,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;

    fn cloud_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn pat_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat-token".into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn target_from_options_validates_combinations_and_blanks() {
        assert_eq!(
            JiraPermissionTarget::from_options(None, None).unwrap(),
            JiraPermissionTarget::Global
        );
        assert_eq!(
            JiraPermissionTarget::from_options(Some(" PROJ "), None).unwrap(),
            JiraPermissionTarget::Project("PROJ".to_string())
        );
        assert_eq!(
            JiraPermissionTarget::from_options(None, Some(" PROJ-1 ")).unwrap(),
            JiraPermissionTarget::Issue("PROJ-1".to_string())
        );
        assert!(
            JiraPermissionTarget::from_options(Some("PROJ"), Some("PROJ-1"))
                .unwrap_err()
                .to_string()
                .contains("not both")
        );
        assert!(JiraPermissionTarget::from_options(Some("   "), None)
            .unwrap_err()
            .to_string()
            .contains("Project"));
        assert!(JiraPermissionTarget::from_options(None, Some(""))
            .unwrap_err()
            .to_string()
            .contains("Issue"));
    }

    #[tokio::test]
    async fn project_key_and_explicit_permissions_preserve_order_and_deduplicate() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", "EDIT_ISSUES,DELETE_ISSUES"))
            .and(query_param("projectKey", "PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "permissions": {
                    "DELETE_ISSUES": {
                        "id": "16",
                        "key": "DELETE_ISSUES",
                        "name": "Delete Issues",
                        "type": "PROJECT",
                        "description": "Ability to delete issues.",
                        "havePermission": false
                    },
                    "EDIT_ISSUES": {
                        "id": "12",
                        "key": "EDIT_ISSUES",
                        "name": "Edit Issues",
                        "type": "PROJECT",
                        "description": "Ability to edit issues.",
                        "havePermission": true
                    }
                }
            })))
            .mount(&server)
            .await;

        let check = cloud_client(&server)
            .get_my_permissions(
                &JiraPermissionTarget::Project("PROJ".to_string()),
                &[
                    "edit_issues".to_string(),
                    "DELETE_ISSUES".to_string(),
                    "EDIT_ISSUES".to_string(),
                ],
            )
            .await
            .unwrap();

        assert_eq!(check.project.as_deref(), Some("PROJ"));
        assert!(check.issue.is_none());
        assert!(!check.all_allowed);
        assert_eq!(check.permissions.len(), 2);
        assert_eq!(check.permissions[0].key, "EDIT_ISSUES");
        assert!(check.permissions[0].have_permission);
        assert_eq!(check.permissions[1].key, "DELETE_ISSUES");
        assert!(!check.permissions[1].have_permission);
    }

    #[tokio::test]
    async fn numeric_project_and_issue_targets_use_id_query_params() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", "BROWSE_PROJECTS"))
            .and(query_param("projectId", "10042"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "permissions": {
                    "BROWSE_PROJECTS": {
                        "key": "BROWSE_PROJECTS",
                        "name": "Browse Projects",
                        "type": "PROJECT",
                        "havePermission": true
                    }
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", "EDIT_ISSUES"))
            .and(query_param("issueId", "20099"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "permissions": {
                    "EDIT_ISSUES": {
                        "key": "EDIT_ISSUES",
                        "name": "Edit Issues",
                        "type": "PROJECT",
                        "havePermission": true
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let project_check = client
            .get_my_permissions(
                &JiraPermissionTarget::Project("10042".to_string()),
                &["BROWSE_PROJECTS".to_string()],
            )
            .await
            .unwrap();
        assert!(project_check.all_allowed);
        assert_eq!(project_check.project.as_deref(), Some("10042"));

        let issue_check = client
            .get_my_permissions(
                &JiraPermissionTarget::Issue("20099".to_string()),
                &["EDIT_ISSUES".to_string()],
            )
            .await
            .unwrap();
        assert!(issue_check.all_allowed);
        assert_eq!(issue_check.issue.as_deref(), Some("20099"));
    }

    #[tokio::test]
    async fn issue_key_and_default_project_permissions_and_extra_keys() {
        let server = MockServer::start().await;
        let expected_keys = DEFAULT_PROJECT_PERMISSIONS.join(",");
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", expected_keys))
            .and(query_param("issueKey", "PROJ-9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "permissions": {
                    "BROWSE_PROJECTS": {
                        "key": "",
                        "name": "Browse Projects",
                        "type": "PROJECT",
                        "description": "   ",
                        "havePermission": true,
                        "deprecatedKey": true
                    },
                    "EXTRA_KEY": {
                        "key": "EXTRA_KEY",
                        "name": "Extra",
                        "type": "PROJECT",
                        "havePermission": true
                    }
                }
            })))
            .mount(&server)
            .await;

        let check = cloud_client(&server)
            .get_my_permissions(&JiraPermissionTarget::Issue("PROJ-9".to_string()), &[])
            .await
            .unwrap();
        assert_eq!(check.issue.as_deref(), Some("PROJ-9"));
        assert!(check.all_allowed);
        assert_eq!(check.permissions.len(), 2);
        assert_eq!(check.permissions[0].key, "BROWSE_PROJECTS");
        assert!(check.permissions[0].description.is_none());
        assert!(check.permissions[0].deprecated_key);
        assert_eq!(check.permissions[1].key, "EXTRA_KEY");
    }

    #[tokio::test]
    async fn global_default_permissions_sends_no_project_or_issue_param() {
        let server = MockServer::start().await;
        let expected_keys = DEFAULT_GLOBAL_PERMISSIONS.join(",");
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .and(query_param("permissions", expected_keys))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "permissions": {
                    "ADMINISTER": {
                        "key": "ADMINISTER",
                        "name": "Administer Jira",
                        "type": "GLOBAL",
                        "havePermission": false
                    }
                }
            })))
            .mount(&server)
            .await;

        let check = cloud_client(&server)
            .get_my_permissions(&JiraPermissionTarget::Global, &[])
            .await
            .unwrap();
        assert!(check.project.is_none());
        assert!(check.issue.is_none());
        assert!(!check.all_allowed);
        assert_eq!(check.permissions.len(), 1);
    }

    #[tokio::test]
    async fn rejects_invalid_permission_keys_and_blank_targets_before_http() {
        let server = MockServer::start().await;
        let client = cloud_client(&server);

        assert!(client
            .get_my_permissions(&JiraPermissionTarget::Global, &[String::new()])
            .await
            .unwrap_err()
            .to_string()
            .contains("must not be empty"));
        assert!(client
            .get_my_permissions(
                &JiraPermissionTarget::Global,
                &["EDIT_ISSUES,DELETE_ISSUES".to_string()]
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("without spaces or commas"));
        assert!(client
            .get_my_permissions(
                &JiraPermissionTarget::Project("   ".to_string()),
                &["BROWSE_PROJECTS".to_string()]
            )
            .await
            .is_err());
        assert!(client
            .get_my_permissions(
                &JiraPermissionTarget::Issue(String::new()),
                &["BROWSE_PROJECTS".to_string()]
            )
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn propagates_api_error_for_unknown_permission_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/mypermissions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "errorMessages": ["The permission 'NO_SUCH_PERM' does not exist."]
            })))
            .mount(&server)
            .await;

        let err = cloud_client(&server)
            .get_my_permissions(&JiraPermissionTarget::Global, &["NO_SUCH_PERM".to_string()])
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("NO_SUCH_PERM"), "{text}");
    }

    #[tokio::test]
    async fn refuses_server_dc_pat_client_before_sending_anything() {
        let server = MockServer::start().await;
        let err = pat_client(&server)
            .get_my_permissions(&JiraPermissionTarget::Global, &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Checking Jira permissions is not supported on Jira Server/Data Center"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
