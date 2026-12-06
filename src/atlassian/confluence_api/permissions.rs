//! Permitted operations for the authenticated user on Confluence Cloud content
//! and spaces (`GET /wiki/api/v2/{collection}/{id}/operations` and
//! `GET /wiki/api/v2/spaces/{id}/operations`).
//!
//! Confluence Server and Data Center are not supported yet and are refused
//! under a personal access token before any request is sent.

use std::collections::HashSet;

use anyhow::{bail, Result};
use serde::Serialize;

use super::{is_not_found, is_scope_mismatch, sentence_list, ConfluenceApi, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ConfluenceSpaceOperation, ConfluenceSpaceOperationsResponse,
};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::oauth::scopes as oauth_scopes;
use crate::atlassian::request_url::path_segment;

/// Feature label used when refusing Confluence Server/Data Center PAT clients.
const FEATURE: &str = "Checking Confluence permissions";

/// The content types whose v2 `/operations` endpoints are probed for a content
/// ID, in the order an ID is looked for.
const OPERATION_COLLECTIONS: [(&str, &str); 6] = [
    ("page", "pages"),
    ("blogpost", "blogposts"),
    ("folder", "folders"),
    ("whiteboard", "whiteboards"),
    ("database", "databases"),
    ("embed", "embeds"),
];

/// Target of a Confluence permission check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfluencePermissionTarget {
    /// A content item: page, blog post, folder, whiteboard, database, or Smart
    /// Link (embed), by ID.
    Content(String),
    /// A Confluence space, by key or numeric ID.
    Space(String),
}

impl ConfluencePermissionTarget {
    /// Builds a target from optional `content_id` and `space` inputs.
    ///
    /// Blank optional values are treated as absent so MCP clients sending
    /// empty optional strings work cleanly; exactly one non-blank target must
    /// be given.
    pub fn from_options(content_id: Option<&str>, space: Option<&str>) -> Result<Self> {
        let content = content_id.map(str::trim).filter(|s| !s.is_empty());
        let space = space.map(str::trim).filter(|s| !s.is_empty());
        match (content, space) {
            (Some(_), Some(_)) => bail!("Pass either a content ID or a space, not both."),
            (Some(id), None) => Ok(Self::Content(id.to_string())),
            (None, Some(space)) => Ok(Self::Space(space.to_string())),
            (None, None) => bail!("Pass either a content ID or a space."),
        }
    }
}

/// One parsed operation query (`<operation>` or `<operation>:<target_type>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConfluenceOperationQuery {
    /// Operation name, normalized to lowercase (e.g. `update`, `create`).
    pub operation: String,
    /// Optional target type, normalized to lowercase (e.g. `page`, `space`).
    pub target_type: Option<String>,
}

impl ConfluenceOperationQuery {
    /// Parses `<operation>` or `<operation>:<target_type>`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("Operation name must not be empty.");
        }
        if trimmed.chars().any(|c| c.is_whitespace() || c == ',') {
            bail!(
                "Invalid Confluence operation {raw:?}: pass each operation separately without \
                 spaces or commas."
            );
        }
        if let Some((op, target)) = trimmed.split_once(':') {
            if op.is_empty() || target.is_empty() || target.contains(':') {
                bail!(
                    "Invalid Confluence operation {raw:?}: expected `<operation>` or \
                     `<operation>:<target_type>`."
                );
            }
            return Ok(Self {
                operation: op.to_ascii_lowercase(),
                target_type: Some(target.to_ascii_lowercase()),
            });
        }
        Ok(Self {
            operation: trimmed.to_ascii_lowercase(),
            target_type: None,
        })
    }

    /// Formats the query back as `<operation>` or `<operation>:<target_type>`.
    #[must_use]
    pub fn display(&self) -> String {
        match &self.target_type {
            Some(target) => format!("{}:{target}", self.operation),
            None => self.operation.clone(),
        }
    }

    /// Whether any permitted operation in `operations` satisfies this query.
    #[must_use]
    pub fn is_allowed_in(&self, operations: &[ConfluenceSpaceOperation]) -> bool {
        operations.iter().any(|entry| {
            entry.operation.eq_ignore_ascii_case(&self.operation)
                && self
                    .target_type
                    .as_deref()
                    .is_none_or(|target| entry.target_type.eq_ignore_ascii_case(target))
        })
    }
}

/// Result of checking one requested operation against Confluence's permitted
/// operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceOperationCheck {
    /// Operation name checked (lowercase).
    pub operation: String,
    /// Target type checked, when the caller specified `<operation>:<target_type>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_type: Option<String>,
    /// Whether the authenticated user is permitted to perform this operation.
    pub allowed: bool,
}

/// Result of checking the authenticated user's permitted Confluence operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluencePermissionsCheck {
    /// Content or container kind (`page`, `blogpost`, `folder`, `whiteboard`,
    /// `database`, `embed`, or `space`).
    pub target_type: String,
    /// Content ID or numeric space ID.
    pub id: String,
    /// Space key when the target was resolved as a space by key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// `Some(true)` when every requested operation is permitted, `Some(false)`
    /// when any requested operation is not permitted, and `None` when no
    /// specific operations were requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_allowed: Option<bool>,
    /// Evaluation of each requested operation, omitted when none were given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<ConfluenceOperationCheck>,
    /// Every operation Confluence reports the authenticated user may perform
    /// on the target.
    pub operations: Vec<ConfluenceSpaceOperation>,
}

/// Parses and deduplicates requested operation queries in caller order.
fn parse_operation_queries(requested: &[String]) -> Result<Vec<ConfluenceOperationQuery>> {
    let mut seen = HashSet::new();
    let mut queries = Vec::with_capacity(requested.len());
    for raw in requested {
        let query = ConfluenceOperationQuery::parse(raw)?;
        if seen.insert(query.clone()) {
            queries.push(query);
        }
    }
    Ok(queries)
}

/// Evaluates `queries` against `operations`, returning `(all_allowed, checks)`.
fn evaluate_checks(
    queries: &[ConfluenceOperationQuery],
    operations: &[ConfluenceSpaceOperation],
) -> (Option<bool>, Vec<ConfluenceOperationCheck>) {
    if queries.is_empty() {
        return (None, Vec::new());
    }
    let checks: Vec<ConfluenceOperationCheck> = queries
        .iter()
        .map(|query| ConfluenceOperationCheck {
            operation: query.operation.clone(),
            target_type: query.target_type.clone(),
            allowed: query.is_allowed_in(operations),
        })
        .collect();
    let all_allowed = checks.iter().all(|c| c.allowed);
    (Some(all_allowed), checks)
}

impl ConfluenceApi {
    /// Checks the authenticated user's permitted operations on a Confluence
    /// Cloud content item or space.
    ///
    /// For content IDs, probes `GET /wiki/api/v2/{collection}/{id}/operations`
    /// across pages, blog posts, folders, whiteboards, databases, and embeds in
    /// order. For spaces, resolves the space (numeric ID first, falling back to
    /// key lookup) and calls `GET /wiki/api/v2/spaces/{id}/operations`.
    ///
    /// When `requested_operations` is non-empty, evaluates each entry
    /// (`<operation>` or `<operation>:<target_type>`) against the permitted
    /// operations and populates [`ConfluencePermissionsCheck::checks`] and
    /// [`ConfluencePermissionsCheck::all_allowed`].
    pub async fn get_permissions(
        &self,
        target: &ConfluencePermissionTarget,
        requested_operations: &[String],
    ) -> Result<ConfluencePermissionsCheck> {
        self.require_cloud(FEATURE, Gap::CloudOnly)?;
        let queries = parse_operation_queries(requested_operations)?;

        let (target_type, id, space_key, operations) = match target {
            ConfluencePermissionTarget::Content(raw_id) => {
                let id = raw_id.trim();
                if id.is_empty() {
                    bail!("Content ID must not be empty.");
                }
                let (content_type, operations) = self.read_content_operations(id).await?;
                (content_type.to_string(), id.to_string(), None, operations)
            }
            ConfluencePermissionTarget::Space(raw_space) => {
                let space = raw_space.trim();
                if space.is_empty() {
                    bail!("Space key or ID must not be empty.");
                }
                let (id, space_key, operations) = self.read_space_operations(space).await?;
                ("space".to_string(), id, space_key, operations)
            }
        };

        let (all_allowed, checks) = evaluate_checks(&queries, &operations);
        Ok(ConfluencePermissionsCheck {
            target_type,
            id,
            space_key,
            all_allowed,
            checks,
            operations,
        })
    }

    /// Probes the v2 `/operations` endpoints for `content_id` across every
    /// supported content collection until one returns 200.
    async fn read_content_operations(
        &self,
        content_id: &str,
    ) -> Result<(&'static str, Vec<ConfluenceSpaceOperation>)> {
        let segment = path_segment("content ID", content_id)?;
        let mut not_found = None;
        let mut refused = Vec::new();
        for (content_type, collection) in OPERATION_COLLECTIONS {
            let url = format!(
                "{}/wiki/api/v2/{collection}/{segment}/operations",
                self.client.instance_url()
            );
            let read = async {
                let response = self.client.get_json(&url).await?;
                AtlassianClient::parse_json::<ConfluenceSpaceOperationsResponse>(
                    AtlassianClient::ensure_success(response).await?,
                    "Failed to parse Confluence permitted operations response",
                )
                .await
            };
            match read.await {
                Ok(resp) => return Ok((content_type, resp.operations)),
                Err(error) if is_not_found(&error) => {
                    not_found.get_or_insert(error);
                }
                Err(error) if not_found.is_some() && is_scope_mismatch(&error) => {
                    refused.push((content_type, collection, error));
                }
                Err(error) => {
                    return Err(error.context(format!(
                        "Failed to read permitted operations of Confluence content {content_id}"
                    )));
                }
            }
        }
        if !refused.is_empty() {
            return Err(self.unread_operation_types(content_id, refused));
        }
        let missing = format!(
            "No page, blog post, folder, whiteboard, database or Smart Link {content_id} was \
             found that you may view"
        );
        let cause = not_found.unwrap_or_else(|| anyhow::anyhow!("no content type was read"));
        Err(cause.context(missing))
    }

    /// Resolves `space` (numeric ID first, falling back to space key) and reads
    /// `GET /wiki/api/v2/spaces/{id}/operations`.
    async fn read_space_operations(
        &self,
        space: &str,
    ) -> Result<(String, Option<String>, Vec<ConfluenceSpaceOperation>)> {
        let numeric = space.bytes().all(|b| b.is_ascii_digit());
        if numeric {
            let space_url = format!(
                "{}/wiki/api/v2/spaces/{}",
                self.client.instance_url(),
                path_segment("space ID", space)?
            );
            match self.get_space_operations(&space_url).await {
                Ok(operations) => return Ok((space.to_string(), None, operations)),
                Err(error) if is_not_found(&error) => {}
                Err(error) => return Err(error),
            }
        }
        let resolved = self.resolve_space(space).await?;
        let space_url = format!(
            "{}/wiki/api/v2/spaces/{}",
            self.client.instance_url(),
            path_segment("space ID", &resolved.id)?
        );
        let operations = self.get_space_operations(&space_url).await?;
        Ok((resolved.id, Some(resolved.key), operations))
    }

    /// Formats an OAuth scope-mismatch error when no readable collection held
    /// `content_id` and later collections were refused for missing opt-in
    /// scopes.
    fn unread_operation_types(
        &self,
        content_id: &str,
        mut refused: Vec<(&str, &str, anyhow::Error)>,
    ) -> anyhow::Error {
        let mut types = Vec::new();
        let mut scopes = Vec::new();
        for (content_type, collection, _) in &refused {
            let path = format!("/wiki/api/v2/{collection}/{{id}}/operations");
            let needed = oauth_scopes::scopes_of("GET", &path);
            let missing = oauth_scopes::missing(needed, self.client.oauth_granted());
            if !missing.is_empty() {
                let label = if *content_type == "embed" {
                    "a Smart Link".to_string()
                } else {
                    format!("a {content_type}")
                };
                types.push(label);
                scopes.extend(missing.iter().map(|scope| format!("`{scope}`")));
            }
        }
        if scopes.is_empty() {
            let (content_type, _, refusal) = refused.swap_remove(0);
            return refusal.context(format!(
                "Whether {content_id} is a {content_type} could not be told"
            ));
        }
        AtlassianError::OAuthScopeMismatch(format!(
            "No content {content_id} was found among the types read, and whether it is {} could \
             not be told: Atlassian refused this OAuth login those reads, which need {}. Add the \
             scopes to the app under Permissions in the Atlassian developer console, then run \
             `jiraiya login --scope` naming them with every other scope wanted (see \
             docs/oauth.md)",
            sentence_list(&types, "or"),
            sentence_list(&scopes, "and"),
        ))
        .into()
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
    use crate::test_support::oauth_site::{gateway_path, OAuthSite};

    fn cloud_api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    fn pat_api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::with_auth(
                &server.uri(),
                &AtlassianAuth::Bearer {
                    token: "pat-token".into(),
                },
            )
            .unwrap(),
        )
    }

    #[test]
    fn target_from_options_requires_exactly_one_non_blank_target() {
        assert_eq!(
            ConfluencePermissionTarget::from_options(Some(" 12345 "), Some("  ")).unwrap(),
            ConfluencePermissionTarget::Content("12345".to_string())
        );
        assert_eq!(
            ConfluencePermissionTarget::from_options(Some(""), Some(" ENG ")).unwrap(),
            ConfluencePermissionTarget::Space("ENG".to_string())
        );
        assert!(ConfluencePermissionTarget::from_options(None, None).is_err());
        assert!(ConfluencePermissionTarget::from_options(Some("123"), Some("ENG")).is_err());
    }

    #[test]
    fn operation_query_parses_bare_and_qualified_forms_and_rejects_bad_syntax() {
        let bare = ConfluenceOperationQuery::parse(" Update ").unwrap();
        assert_eq!(bare.operation, "update");
        assert!(bare.target_type.is_none());
        assert_eq!(bare.display(), "update");

        let qualified = ConfluenceOperationQuery::parse("CREATE:Page").unwrap();
        assert_eq!(qualified.operation, "create");
        assert_eq!(qualified.target_type.as_deref(), Some("page"));
        assert_eq!(qualified.display(), "create:page");

        for bad in [
            "",
            "   ",
            "update,delete",
            "create page",
            ":page",
            "create:",
            "a:b:c",
        ] {
            assert!(ConfluenceOperationQuery::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn page_operations_and_operation_checks() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/operations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "operations": [
                    {"operation": "read", "targetType": "page"},
                    {"operation": "update", "targetType": "page"},
                    {"operation": "create", "targetType": "comment"}
                ]
            })))
            .mount(&server)
            .await;

        let check = cloud_api(&server)
            .get_permissions(
                &ConfluencePermissionTarget::Content("12345".to_string()),
                &[
                    "update".to_string(),
                    "create:comment".to_string(),
                    "delete".to_string(),
                    "UPDATE".to_string(),
                ],
            )
            .await
            .unwrap();

        assert_eq!(check.target_type, "page");
        assert_eq!(check.id, "12345");
        assert!(check.space_key.is_none());
        assert_eq!(check.all_allowed, Some(false));
        assert_eq!(check.checks.len(), 3);
        assert!(check.checks[0].allowed);
        assert!(check.checks[1].allowed);
        assert!(!check.checks[2].allowed);
        assert_eq!(check.operations.len(), 3);
    }

    #[tokio::test]
    async fn probes_collections_for_blogpost_folder_whiteboard_database_and_embed() {
        for (expected_type, expected_collection, id) in [
            ("blogpost", "blogposts", "2001"),
            ("folder", "folders", "2002"),
            ("whiteboard", "whiteboards", "2003"),
            ("database", "databases", "2004"),
            ("embed", "embeds", "2005"),
        ] {
            let server = MockServer::start().await;
            for (_, collection) in OPERATION_COLLECTIONS {
                let p = format!("/wiki/api/v2/{collection}/{id}/operations");
                if collection == expected_collection {
                    Mock::given(method("GET"))
                        .and(path(p))
                        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                            "operations": [
                                {"operation": "read", "targetType": expected_type}
                            ]
                        })))
                        .mount(&server)
                        .await;
                    break;
                }
                Mock::given(method("GET"))
                    .and(path(p))
                    .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                        "errors": [{"status": 404, "title": "Not Found"}]
                    })))
                    .mount(&server)
                    .await;
            }

            let check = cloud_api(&server)
                .get_permissions(
                    &ConfluencePermissionTarget::Content(id.to_string()),
                    &["read".to_string()],
                )
                .await
                .unwrap();
            assert_eq!(check.target_type, expected_type);
            assert_eq!(check.all_allowed, Some(true));
        }
    }

    #[tokio::test]
    async fn content_not_found_across_all_collections_reports_clear_error() {
        let server = MockServer::start().await;
        for (_, collection) in OPERATION_COLLECTIONS {
            Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/{collection}/9999/operations")))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
        }
        let err = cloud_api(&server)
            .get_permissions(
                &ConfluencePermissionTarget::Content("9999".to_string()),
                &[],
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("No page, blog post, folder, whiteboard, database or Smart Link 9999"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn oauth_scope_mismatch_on_opt_in_types_lists_every_missing_scope() {
        let (site, client) = OAuthSite::start(3600).await;
        for collection in ["pages", "blogposts", "folders"] {
            Mock::given(method("GET"))
                .and(path(gateway_path(
                    "confluence",
                    &format!("/wiki/api/v2/{collection}/555/operations"),
                )))
                .respond_with(ResponseTemplate::new(404))
                .mount(&site.server)
                .await;
        }
        for collection in ["whiteboards", "databases", "embeds"] {
            Mock::given(method("GET"))
                .and(path(gateway_path(
                    "confluence",
                    &format!("/wiki/api/v2/{collection}/555/operations"),
                )))
                .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                    "code": 401,
                    "message": "Unauthorized; scope does not match"
                })))
                .mount(&site.server)
                .await;
        }

        let api = ConfluenceApi::new(client);
        let err = api
            .get_permissions(&ConfluencePermissionTarget::Content("555".to_string()), &[])
            .await
            .unwrap_err();
        let msg = err.to_string();
        for part in [
            "a whiteboard",
            "a database",
            "a Smart Link",
            "`read:whiteboard:confluence`",
            "`read:database:confluence`",
            "`read:embed:confluence`",
        ] {
            assert!(msg.contains(part), "missing {part} in: {msg}");
        }
    }

    #[tokio::test]
    async fn oauth_scope_mismatch_when_token_already_has_scope_falls_back_to_refusal() {
        let (site, client) = OAuthSite::start_granted(3600, &["read:whiteboard:confluence"]).await;
        for collection in ["pages", "blogposts", "folders"] {
            Mock::given(method("GET"))
                .and(path(gateway_path(
                    "confluence",
                    &format!("/wiki/api/v2/{collection}/556/operations"),
                )))
                .respond_with(ResponseTemplate::new(404))
                .mount(&site.server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(gateway_path(
                "confluence",
                "/wiki/api/v2/whiteboards/556/operations",
            )))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "code": 401,
                "message": "Unauthorized; scope does not match"
            })))
            .mount(&site.server)
            .await;
        for collection in ["databases", "embeds"] {
            Mock::given(method("GET"))
                .and(path(gateway_path(
                    "confluence",
                    &format!("/wiki/api/v2/{collection}/556/operations"),
                )))
                .respond_with(ResponseTemplate::new(404))
                .mount(&site.server)
                .await;
        }

        let api = ConfluenceApi::new(client);
        let err = api
            .get_permissions(&ConfluencePermissionTarget::Content("556".to_string()), &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Whether 556 is a whiteboard could not be told"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn propagates_unexpected_server_error_during_content_probe() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/777/operations"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = cloud_api(&server)
            .get_permissions(&ConfluencePermissionTarget::Content("777".to_string()), &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to read permitted operations of Confluence content 777"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn space_permissions_by_key_and_by_numeric_id_and_all_digit_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"id": "101", "key": "ENG", "name": "Engineering", "type": "global", "status": "current"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/101/operations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "operations": [
                    {"operation": "read", "targetType": "space"},
                    {"operation": "create", "targetType": "page"}
                ]
            })))
            .mount(&server)
            .await;

        let by_key = cloud_api(&server)
            .get_permissions(
                &ConfluencePermissionTarget::Space("ENG".to_string()),
                &["create:page".to_string()],
            )
            .await
            .unwrap();
        assert_eq!(by_key.target_type, "space");
        assert_eq!(by_key.id, "101");
        assert_eq!(by_key.space_key.as_deref(), Some("ENG"));
        assert_eq!(by_key.all_allowed, Some(true));

        // Direct numeric space ID hits `/spaces/101/operations` in one call.
        let by_id = cloud_api(&server)
            .get_permissions(&ConfluencePermissionTarget::Space("101".to_string()), &[])
            .await
            .unwrap();
        assert_eq!(by_id.id, "101");
        assert!(by_id.space_key.is_none());
        assert!(by_id.all_allowed.is_none());

        // All-digit space key that is not an ID falls back to key lookup.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/4040/operations"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "4040"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"id": "101", "key": "4040", "name": "Numeric", "type": "global", "status": "current"}
                ]
            })))
            .mount(&server)
            .await;

        let by_digit_key = cloud_api(&server)
            .get_permissions(&ConfluencePermissionTarget::Space("4040".to_string()), &[])
            .await
            .unwrap();
        assert_eq!(by_digit_key.id, "101");
        assert_eq!(by_digit_key.space_key.as_deref(), Some("4040"));
    }

    #[tokio::test]
    async fn propagates_non_404_error_on_numeric_space_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/5000/operations"))
            .respond_with(ResponseTemplate::new(500).set_body_string("oops"))
            .mount(&server)
            .await;

        let err = cloud_api(&server)
            .get_permissions(&ConfluencePermissionTarget::Space("5000".to_string()), &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to read Confluence space operations"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn refuses_server_dc_pat_and_blank_inputs_before_sending_anything() {
        let server = MockServer::start().await;
        let err = pat_api(&server)
            .get_permissions(&ConfluencePermissionTarget::Content("123".to_string()), &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "Checking Confluence permissions is not supported on Confluence Server/Data Center"
            ),
            "{err}"
        );

        let api = cloud_api(&server);
        assert!(api
            .get_permissions(&ConfluencePermissionTarget::Content("  ".to_string()), &[])
            .await
            .is_err());
        assert!(api
            .get_permissions(&ConfluencePermissionTarget::Space(String::new()), &[])
            .await
            .is_err());
        assert!(api
            .get_permissions(
                &ConfluencePermissionTarget::Content("123".to_string()),
                &["bad:op:extra".to_string()]
            )
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
