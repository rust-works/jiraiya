//! General access and specific access of content, through the v2 content
//! permission operations (rust-works/jiraiya#769).
//!
//! `/wiki/api/v2/{collection}/{id}/restriction-state` is the general access of
//! pages, blog posts, folders, whiteboards and databases, and `.../permissions`
//! the users and groups listed on one. Confluence keeps the two apart: listing
//! someone does not change general access, and entries stay while general
//! access leaves them without effect.
//!
//! Every write there takes `allow-self-lockout`, which is never sent, so
//! Confluence refuses a change that would remove the caller's own edit access.
//! The operations that replace or empty a whole list are not called.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{
    is_not_found, is_scope_mismatch, looks_like_group_id, sentence_list, ConfluenceApi, Gap,
    RestrictionSubject, MAX_PAGE_LIMIT,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ConfluenceAccess, ConfluenceAccessEntry, ConfluenceContentType, ConfluenceGroup, GeneralAccess,
};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::oauth::scopes as oauth_scopes;
use crate::atlassian::request_url::{path_segment, query_value};

/// The content types these operations serve, each with its v2 collection, in
/// the order an ID is looked for.
const ACCESS_COLLECTIONS: [(&str, &str); 5] = [
    ("page", "pages"),
    ("blogpost", "blogposts"),
    ("folder", "folders"),
    ("whiteboard", "whiteboards"),
    ("database", "databases"),
];

/// What a feature needing Cloud is called when refused.
const FEATURE: &str = "Reading and changing Confluence content access";

/// The operation that lets a user view only.
const VIEW_OPERATION: &str = "read";

/// A response of `GET` or `PUT .../restriction-state`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawState {
    state: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
}

/// An entry of `GET .../permissions`. Every field is required, so a response
/// that leaves one out is not taken for a shorter list.
#[derive(Deserialize)]
struct RawEntry {
    operation: String,
    principal: RawPrincipal,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPrincipal {
    principal_type: String,
    principal_id: String,
}

impl From<RawEntry> for ConfluenceAccessEntry {
    fn from(entry: RawEntry) -> Self {
        Self {
            operation: entry.operation,
            principal_type: entry.principal.principal_type,
            principal_id: entry.principal.principal_id,
        }
    }
}

/// The type and ID by which the permission operations name a subject.
fn principal(subject: &RestrictionSubject) -> (&'static str, &str) {
    match subject {
        RestrictionSubject::User(account_id) => ("user", account_id),
        RestrictionSubject::Group(group) => ("group", &group.id),
    }
}

/// A content item found through its v2 collection, with the general access it
/// had when read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessTarget {
    /// Content ID.
    pub id: String,
    /// `page`, `blogpost`, `folder`, `whiteboard` or `database`.
    pub content_type: &'static str,
    /// The v2 collection serving it.
    collection: &'static str,
    /// `open`, `edit-restricted` or `view-restricted`.
    pub general_access: String,
    /// When the restriction was set, if there is one.
    pub set_at: Option<String>,
    /// Account ID of who set it, if there is one.
    pub set_by: Option<String>,
}

impl AccessTarget {
    /// What messages call it, such as `blog post 123`.
    pub fn label(&self) -> String {
        let noun = if self.content_type == ConfluenceContentType::BlogPost.as_str() {
            ConfluenceContentType::BlogPost.noun()
        } else {
            self.content_type
        };
        format!("{noun} {}", self.id)
    }
}

/// A user or group, and how a content item lists them, as read before a grant
/// or revocation.
#[derive(Debug, Clone)]
pub struct SubjectAccess {
    /// The content item.
    pub target: AccessTarget,
    /// The user or group.
    pub subject: RestrictionSubject,
    /// The operations it is listed with: none when it is not listed.
    pub operations: Vec<String>,
}

/// Why an `operation` entry has no effect under `general_access`, if it has
/// none.
pub fn inactive_entry_note(general_access: &str, operation: &str) -> Option<&'static str> {
    if general_access == GeneralAccess::Open.as_str() {
        Some("General access is open, so this entry restricts nothing until that changes.")
    } else if general_access == GeneralAccess::EditRestricted.as_str()
        && operation == VIEW_OPERATION
    {
        Some("General access is edit-restricted, where a read entry has no effect.")
    } else {
        None
    }
}

/// Whether `error` is Confluence refusing a write that would remove the
/// caller's own edit access. Its message names the parameter that would
/// override the refusal.
fn is_self_lockout(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400, body })
            if body.contains("allow-self-lockout")
    )
}

/// `error`, or, for a refusal to lock the caller out, what to say in its
/// place: Confluence's own message advises an override jiraiya does not have.
fn explain_self_lockout(
    error: anyhow::Error,
    target: &AccessTarget,
    advice: &str,
) -> anyhow::Error {
    if !is_self_lockout(&error) {
        return error;
    }
    anyhow::anyhow!(
        "Confluence refused: the change would remove your own edit access to {}, which jiraiya \
         does not override. Nothing was changed. {advice}",
        target.label()
    )
}

impl ConfluenceApi {
    /// Finds which kind of content `content_id` is, and reads its general
    /// access: `GET /wiki/api/v2/{collection}/{id}/restriction-state`, of
    /// pages, blog posts, folders, whiteboards and databases in turn until one
    /// has it.
    ///
    /// # Errors
    ///
    /// When none has it, which is also how content the caller may not view is
    /// answered; [`AtlassianError::OAuthScopeMismatch`], naming every missing
    /// scope, when an OAuth login lacks those of collections that may have it;
    /// and when a read fails otherwise.
    pub async fn find_access_target(&self, content_id: &str) -> Result<AccessTarget> {
        self.require_cloud(FEATURE, Gap::CloudOnly)?;
        path_segment("content ID", content_id)?;
        let mut not_found = None;
        let mut refused = Vec::new();
        for (content_type, collection) in ACCESS_COLLECTIONS {
            let url = self.restriction_state_url(collection, content_id)?;
            let read = async {
                let response = self.client.get_json(&url).await?;
                AtlassianClient::parse_json::<RawState>(
                    AtlassianClient::ensure_success(response).await?,
                    "Failed to parse the Confluence restriction state",
                )
                .await
            };
            match read.await {
                Ok(read) => {
                    return Ok(AccessTarget {
                        id: content_id.to_string(),
                        content_type,
                        collection,
                        general_access: GeneralAccess::reported(read.state),
                        set_at: read.created_at,
                        set_by: read.created_by,
                    })
                }
                Err(error) if is_not_found(&error) => {
                    // The first error is the one about a page.
                    not_found.get_or_insert(error);
                }
                // The login reads a page's, so this refusal is of one other
                // type alone.
                Err(error) if not_found.is_some() && is_scope_mismatch(&error) => {
                    refused.push((content_type, collection, error));
                }
                Err(error) => {
                    return Err(error.context(format!(
                        "Failed to read the general access of content {content_id}"
                    )))
                }
            }
        }
        if !refused.is_empty() {
            return Err(self.unread_types(content_id, refused));
        }
        let missing = format!(
            "No page, blog post, folder, whiteboard or database {content_id} was found that you \
             may view"
        );
        // Only a "not found" of the page's read leads here.
        let cause = not_found.unwrap_or_else(|| anyhow::anyhow!("no content type was read"));
        Err(cause.context(missing))
    }

    /// What to say when no type that could be read has `content_id`, and an
    /// OAuth login was `refused` the reads of the others, each a content type,
    /// its collection and the refusal: every scope missing for them.
    fn unread_types(
        &self,
        content_id: &str,
        mut refused: Vec<(&str, &str, anyhow::Error)>,
    ) -> anyhow::Error {
        let mut types = Vec::new();
        let mut scopes = Vec::new();
        for (content_type, collection, _) in &refused {
            let path = format!("/wiki/api/v2/{collection}/{{id}}/restriction-state");
            let needed = oauth_scopes::scopes_of("GET", &path);
            let missing = oauth_scopes::missing(needed, self.client.oauth_granted());
            if !missing.is_empty() {
                types.push(format!("a {content_type}"));
                scopes.extend(missing.iter().map(|scope| format!("`{scope}`")));
            }
        }
        if scopes.is_empty() {
            // The login has the scopes: the refusal says what is left to try.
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

    /// Reads the general access of a content item and the users and groups
    /// listed on it. Neither includes what it inherits from its ancestors.
    ///
    /// [`Self::find_access_target`], then
    /// `GET /wiki/api/v2/{collection}/{id}/permissions`, following each next
    /// page.
    pub async fn get_content_access(&self, content_id: &str) -> Result<ConfluenceAccess> {
        let target = self.find_access_target(content_id).await?;
        let url = format!("{}?limit={MAX_PAGE_LIMIT}", self.permissions_url(&target)?);
        let specific_access = self.access_entries(url).await?;
        Ok(ConfluenceAccess {
            id: target.id,
            content_type: target.content_type.to_string(),
            general_access: target.general_access,
            set_at: target.set_at,
            set_by: target.set_by,
            specific_access,
        })
    }

    /// Reads what a grant or revocation needs first: the user or group that
    /// `account_id` or `group` names ([`Self::resolve_subject`]), the content
    /// ([`Self::find_access_target`]) and how it lists them
    /// ([`Self::find_access_entries`]). `operation` is a grant's, `read` or
    /// `update`, and `None` for a revocation. The arguments are checked before
    /// any request is sent.
    ///
    /// A revocation also takes the ID of a group the content lists that the
    /// group lookup does not find, so that its entry can still be removed.
    pub async fn read_subject_access(
        &self,
        content_id: &str,
        operation: Option<&str>,
        account_id: Option<&str>,
        group: Option<&str>,
    ) -> Result<SubjectAccess> {
        self.require_cloud(FEATURE, Gap::CloudOnly)?;
        path_segment("content ID", content_id)?;
        if let Some(operation) = operation {
            check_access_operation(operation)?;
        }
        let subject = match self.resolve_subject(account_id, group).await {
            Ok(subject) => subject,
            Err(error) => {
                let revoked_id = group
                    .map(str::trim)
                    .filter(|_| operation.is_none() && account_id.is_none())
                    .filter(|id| looks_like_group_id(id));
                let Some(id) = revoked_id else {
                    return Err(error);
                };
                return self.listed_group(content_id, id).await?.ok_or(error);
            }
        };
        let target = self.find_access_target(content_id).await?;
        let operations = self.find_access_entries(&target, &subject).await?;
        Ok(SubjectAccess {
            target,
            subject,
            operations,
        })
    }

    /// How `content_id` lists the group with ID `group_id`, which has no name
    /// to go by, or `None` when it does not list it.
    async fn listed_group(
        &self,
        content_id: &str,
        group_id: &str,
    ) -> Result<Option<SubjectAccess>> {
        let target = self.find_access_target(content_id).await?;
        let subject = RestrictionSubject::Group(ConfluenceGroup {
            id: group_id.to_string(),
            name: group_id.to_string(),
        });
        let operations = self.find_access_entries(&target, &subject).await?;
        Ok((!operations.is_empty()).then_some(SubjectAccess {
            target,
            subject,
            operations,
        }))
    }

    /// The operations `subject` is listed with on `target`: none when it is
    /// not listed.
    ///
    /// `GET .../permissions?principal-type=…&principal-id=…`.
    pub async fn find_access_entries(
        &self,
        target: &AccessTarget,
        subject: &RestrictionSubject,
    ) -> Result<Vec<String>> {
        let (principal_type, principal_id) = principal(subject);
        let url = format!(
            "{}?principal-type={principal_type}&principal-id={}&limit={MAX_PAGE_LIMIT}",
            self.permissions_url(target)?,
            query_value(principal_id)
        );
        Ok(self
            .access_entries(url)
            .await?
            .into_iter()
            // Another's entry is never taken for the subject's.
            .filter(|entry| {
                entry.principal_type == principal_type && entry.principal_id == principal_id
            })
            .map(|entry| entry.operation)
            .collect())
    }

    /// Sets the general access of `target`:
    /// `PUT .../restriction-state`. The users and groups listed on it stay.
    ///
    /// # Errors
    ///
    /// When Confluence refuses, as it does a change that would remove the
    /// caller's own edit access, or answers with another setting.
    pub async fn set_general_access(
        &self,
        target: &AccessTarget,
        wanted: GeneralAccess,
    ) -> Result<()> {
        self.require_cloud(FEATURE, Gap::CloudOnly)?;
        let url = self.restriction_state_url(target.collection, &target.id)?;
        let body = serde_json::json!({ "state": wanted.api_value() });
        let response = self.client.put_json(&url, &body).await?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .map_err(|error| {
                explain_self_lockout(
                    error,
                    target,
                    "To restrict it, first list yourself, or a group you are in, with update: \
                     `jiraiya confluence access grant` (MCP `confluence_access_grant`).",
                )
            })?;
        let answer: RawState = AtlassianClient::parse_json(
            response,
            "Failed to parse the Confluence restriction state",
        )
        .await?;
        let answered = GeneralAccess::reported(answer.state);
        if answered != wanted.as_str() {
            anyhow::bail!(
                "Confluence answered that the general access of {} is {answered}, not {}",
                target.label(),
                wanted.as_str()
            );
        }
        Ok(())
    }

    /// Lists `subject` on `target` with `operation` (`read` or `update`),
    /// in place of the one it was listed with, if any:
    /// `POST .../permissions`. General access is not changed.
    pub async fn grant_access(
        &self,
        target: &AccessTarget,
        subject: &RestrictionSubject,
        operation: &str,
    ) -> Result<()> {
        self.require_cloud(FEATURE, Gap::CloudOnly)?;
        check_access_operation(operation)?;
        let (principal_type, principal_id) = principal(subject);
        let body = serde_json::json!({
            "permissions": [{
                "operation": operation,
                "principals": [{
                    "principalType": principal_type,
                    "principalId": principal_id,
                }],
            }],
        });
        let response = self
            .client
            .post_json(&self.permissions_url(target)?, &body)
            .await?;
        AtlassianClient::ensure_success(response)
            .await
            .map_err(|error| {
                explain_self_lockout(error, target, "Another editor of it can make the change.")
            })?;
        Ok(())
    }

    /// Takes `subject` off the list of `target`:
    /// `DELETE .../permissions?principal-type=…&principal-id=…`.
    pub async fn revoke_access(
        &self,
        target: &AccessTarget,
        subject: &RestrictionSubject,
    ) -> Result<()> {
        self.require_cloud(FEATURE, Gap::CloudOnly)?;
        let url = self.revoke_access_url(target, subject)?;
        let response = self.client.delete(&url).await?;
        AtlassianClient::ensure_success(response)
            .await
            .map_err(|error| {
                explain_self_lockout(error, target, "Another editor of it can make the change.")
            })?;
        Ok(())
    }

    /// The URL [`Self::revoke_access`] deletes. It always names one
    /// principal: without one, Confluence empties the whole list.
    pub(crate) fn revoke_access_url(
        &self,
        target: &AccessTarget,
        subject: &RestrictionSubject,
    ) -> Result<String> {
        let (principal_type, principal_id) = principal(subject);
        if principal_id.is_empty() {
            anyhow::bail!("The {principal_type} to take off the list has no ID");
        }
        Ok(format!(
            "{}?principal-type={principal_type}&principal-id={}",
            self.permissions_url(target)?,
            query_value(principal_id)
        ))
    }

    /// The URL of the general access of `target`.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) fn general_access_url(&self, target: &AccessTarget) -> Result<String> {
        self.restriction_state_url(target.collection, &target.id)
    }

    fn restriction_state_url(&self, collection: &str, content_id: &str) -> Result<String> {
        Ok(format!(
            "{}/restriction-state",
            self.container_url(collection, content_id)?
        ))
    }

    fn permissions_url(&self, target: &AccessTarget) -> Result<String> {
        Ok(format!(
            "{}/permissions",
            self.container_url(target.collection, &target.id)?
        ))
    }

    /// Every entry of the permissions listing at `url`.
    async fn access_entries(&self, url: String) -> Result<Vec<ConfluenceAccessEntry>> {
        let entries: Vec<RawEntry> = self
            .drain_listing(url, "specific access entries")
            .await
            .context("The specific access could not be read")?;
        Ok(entries.into_iter().map(Into::into).collect())
    }
}

/// Fails unless `operation` is `read` or `update`.
fn check_access_operation(operation: &str) -> Result<()> {
    if !matches!(operation, "read" | "update") {
        anyhow::bail!("Invalid operation {operation:?}: must be \"read\" or \"update\"");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::oauth_site::{gateway_path, OAuthSite};

    const ACCOUNT: &str = "000000000000000000000abc";

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    fn state_path(collection: &str) -> String {
        format!("/wiki/api/v2/{collection}/123/restriction-state")
    }

    fn permissions_path(collection: &str) -> String {
        format!("/wiki/api/v2/{collection}/123/permissions")
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, response: ResponseTemplate) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn ok(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    async fn mount_state(server: &MockServer, collection: &str, state: &str) {
        mount(
            server,
            "GET",
            &state_path(collection),
            ok(json!({"state": state})),
        )
        .await;
    }

    fn entry(operation: &str, principal_type: &str, id: &str) -> Value {
        json!({
            "operation": operation,
            "principal": {"principalType": principal_type, "principalId": id},
            "createdAt": "2026-01-01T00:00:00Z",
            "createdBy": "someone",
        })
    }

    /// Confluence's refusal of a write that would lock the caller out, as its
    /// OpenAPI document gives it.
    fn self_lockout() -> ResponseTemplate {
        ResponseTemplate::new(400).set_body_json(json!({"errors": [{
            "status": 400,
            "code": "BAD_REQUEST",
            "title": "This change would remove your own edit access to this content. Set \
                      'allow-self-lockout=true' to override.",
        }]}))
    }

    /// Each request as `METHOD path?query`.
    async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    fn user() -> RestrictionSubject {
        RestrictionSubject::User(ACCOUNT.to_string())
    }

    fn group() -> RestrictionSubject {
        RestrictionSubject::Group(ConfluenceGroup {
            id: "g-1".to_string(),
            name: "devs".to_string(),
        })
    }

    /// The target of a page whose general access Confluence reports as `state`.
    async fn page(server: &MockServer, state: &str) -> AccessTarget {
        mount_state(server, "pages", state).await;
        let target = api(server).find_access_target("123").await.unwrap();
        server.reset().await;
        target
    }

    #[tokio::test]
    async fn the_types_are_asked_in_turn_until_one_has_the_id() {
        for (found, content_type, label) in [
            ("pages", "page", "page 123"),
            ("blogposts", "blogpost", "blog post 123"),
            ("folders", "folder", "folder 123"),
            ("whiteboards", "whiteboard", "whiteboard 123"),
            ("databases", "database", "database 123"),
        ] {
            let server = MockServer::start().await;
            mount_state(&server, found, "OPEN").await;

            let target = api(&server).find_access_target("123").await.unwrap();

            assert_eq!(target.content_type, content_type);
            assert_eq!(target.label(), label);
            assert_eq!(target.general_access, "open");
            let order = ["pages", "blogposts", "folders", "whiteboards", "databases"];
            let asked = order.iter().position(|c| *c == found).unwrap() + 1;
            let expected: Vec<String> = order[..asked]
                .iter()
                .map(|c| format!("GET {}", state_path(c)))
                .collect();
            assert_eq!(sent(&server).await, expected);
        }
    }

    #[tokio::test]
    async fn an_id_no_type_has_is_reported_with_the_page_answer() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            &state_path("pages"),
            ResponseTemplate::new(404).set_body_string("no page here"),
        )
        .await;

        let error = api(&server).find_access_target("123").await.unwrap_err();

        let text = format!("{error:#}");
        for part in [
            "No page, blog post, folder, whiteboard or database 123 was found that you may view",
            "no page here",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(sent(&server).await.len(), 5);
    }

    #[tokio::test]
    async fn another_failure_stops_the_search() {
        for response in [
            ResponseTemplate::new(500).set_body_string("down"),
            ok(json!({"unexpected": true})),
        ] {
            let server = MockServer::start().await;
            mount(&server, "GET", &state_path("pages"), response).await;

            let error = api(&server).find_access_target("123").await.unwrap_err();

            let text = format!("{error:#}");
            assert!(
                text.contains("Failed to read the general access of content 123"),
                "{text}"
            );
            assert_eq!(sent(&server).await.len(), 1);
        }
    }

    #[tokio::test]
    async fn an_id_that_cannot_be_a_path_segment_sends_nothing() {
        let server = MockServer::start().await;
        for id in ["", ".."] {
            assert!(api(&server).find_access_target(id).await.is_err());
            assert!(api(&server)
                .read_subject_access(id, None, Some(ACCOUNT), None)
                .await
                .is_err());
        }
        assert!(sent(&server).await.is_empty());
    }

    /// An OAuth site that refuses the restriction state reads of `refused` for
    /// their scope, and answers 404 to the others.
    async fn oauth_site(refused: &[&str]) -> (OAuthSite, ConfluenceApi) {
        let (site, client) = OAuthSite::start(3600).await;
        refuse_reads(&site, refused).await;
        (site, ConfluenceApi::new(client))
    }

    async fn refuse_reads(site: &OAuthSite, refused: &[&str]) {
        for collection in ["pages", "blogposts", "folders", "whiteboards", "databases"] {
            let response = if refused.contains(&collection) {
                ResponseTemplate::new(401).set_body_json(json!({
                    "code": 401,
                    "message": "Unauthorized; scope does not match",
                }))
            } else {
                ResponseTemplate::new(404)
            };
            Mock::given(method("GET"))
                .and(path(gateway_path("confluence", &state_path(collection))))
                .respond_with(response)
                .mount(&site.server)
                .await;
        }
    }

    #[tokio::test]
    async fn every_scope_missing_for_a_type_that_could_not_be_read_is_named() {
        let (_site, api) = oauth_site(&["whiteboards", "databases"]).await;

        let error = api.find_access_target("123").await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        for part in [
            "whether it is a whiteboard or a database could not be told",
            "`read:whiteboard:confluence` and `read:database:confluence`",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[tokio::test]
    async fn a_read_refused_despite_its_scope_does_not_ask_for_it() {
        let (site, client) = OAuthSite::start_granted(3600, &["read:whiteboard:confluence"]).await;
        refuse_reads(&site, &["whiteboards"]).await;

        let error = ConfluenceApi::new(client)
            .find_access_target("123")
            .await
            .unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        for part in [
            "Whether 123 is a whiteboard could not be told",
            "adding scopes is unlikely to help",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[tokio::test]
    async fn a_login_refused_the_page_read_is_told_so_at_once() {
        let (site, api) = oauth_site(&["pages"]).await;

        let error = api.find_access_target("123").await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        assert!(format!("{error:#}").contains("read:page:confluence"));
        assert_eq!(site.server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn access_is_the_state_and_every_page_of_entries() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            &state_path("pages"),
            ok(json!({
                "state": "VIEW_RESTRICTED",
                "createdAt": "2026-01-02T03:04:05Z",
                "createdBy": "maker",
                "createdByAaid": "maker",
            })),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(permissions_path("pages")))
            .and(query_param_is_missing("cursor"))
            .and(query_param("limit", "250"))
            .respond_with(ok(json!({
                "results": [entry("update", "user", ACCOUNT)],
                "_links": {"next": "/wiki/api/v2/pages/123/permissions?limit=250&cursor=n"},
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(permissions_path("pages")))
            .and(query_param("cursor", "n"))
            .respond_with(ok(
                json!({"results": [entry("read", "group", "g-1")], "_links": {}}),
            ))
            .mount(&server)
            .await;

        let access = api(&server).get_content_access("123").await.unwrap();

        assert_eq!(
            serde_json::to_value(&access).unwrap(),
            json!({
                "id": "123",
                "type": "page",
                "general_access": "view-restricted",
                "set_at": "2026-01-02T03:04:05Z",
                "set_by": "maker",
                "specific_access": [
                    {"operation": "update", "principal_type": "user", "principal_id": ACCOUNT},
                    {"operation": "read", "principal_type": "group", "principal_id": "g-1"},
                ],
            })
        );
    }

    #[tokio::test]
    async fn open_content_has_no_maker_and_an_unknown_state_is_given_as_it_is() {
        for (state, reported) in [("OPEN", "open"), ("SOMETHING_NEW", "SOMETHING_NEW")] {
            let server = MockServer::start().await;
            mount_state(&server, "folders", state).await;
            mount(
                &server,
                "GET",
                &permissions_path("folders"),
                ok(json!({"results": []})),
            )
            .await;

            let access = api(&server).get_content_access("123").await.unwrap();

            assert_eq!(
                serde_json::to_value(&access).unwrap(),
                json!({
                    "id": "123",
                    "type": "folder",
                    "general_access": reported,
                    "specific_access": [],
                })
            );
        }
    }

    #[tokio::test]
    async fn a_response_without_a_list_or_an_id_is_not_an_empty_list() {
        for body in [
            json!({"_links": {}}),
            json!({"results": [{"operation": "read", "principal": {"principalType": "user"}}]}),
        ] {
            let server = MockServer::start().await;
            mount_state(&server, "pages", "OPEN").await;
            mount(&server, "GET", &permissions_path("pages"), ok(body)).await;

            let error = api(&server).get_content_access("123").await.unwrap_err();

            let text = format!("{error:#}");
            assert!(
                text.contains("The specific access could not be read"),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_subjects_own_entries_are_taken_for_it() {
        let server = MockServer::start().await;
        let target = page(&server, "OPEN").await;
        mount(
            &server,
            "GET",
            &permissions_path("pages"),
            // As if the filter were not heeded.
            ok(json!({"results": [
                entry("read", "user", "111111111111111111111111"),
                entry("update", "user", ACCOUNT),
                entry("read", "group", ACCOUNT),
            ]})),
        )
        .await;

        let operations = api(&server)
            .find_access_entries(&target, &user())
            .await
            .unwrap();

        assert_eq!(operations, ["update"]);
        assert_eq!(
            sent(&server).await,
            [format!(
                "GET {}?principal-type=user&principal-id={ACCOUNT}&limit=250",
                permissions_path("pages")
            )]
        );
    }

    #[tokio::test]
    async fn general_access_is_put_without_the_lockout_override() {
        for wanted in GeneralAccess::ALL {
            let server = MockServer::start().await;
            let target = page(&server, "OPEN").await;
            Mock::given(method("PUT"))
                .and(path(state_path("pages")))
                .and(body_json(json!({"state": wanted.api_value()})))
                .respond_with(ok(json!({"state": wanted.api_value()})))
                .expect(1)
                .mount(&server)
                .await;

            api(&server)
                .set_general_access(&target, wanted)
                .await
                .unwrap();

            assert_eq!(
                sent(&server).await,
                [format!("PUT {}", state_path("pages"))]
            );
        }
    }

    #[tokio::test]
    async fn an_answer_with_another_general_access_is_an_error() {
        let server = MockServer::start().await;
        let target = page(&server, "OPEN").await;
        mount(
            &server,
            "PUT",
            &state_path("pages"),
            ok(json!({"state": "OPEN"})),
        )
        .await;

        let error = api(&server)
            .set_general_access(&target, GeneralAccess::EditRestricted)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Confluence answered that the general access of page 123 is open, not edit-restricted"
        );
    }

    #[tokio::test]
    async fn a_refusal_to_lock_the_caller_out_offers_no_override() {
        let server = MockServer::start().await;
        let target = page(&server, "OPEN").await;
        for (verb, at) in [
            ("PUT", state_path("pages")),
            ("POST", permissions_path("pages")),
            ("DELETE", permissions_path("pages")),
        ] {
            mount(&server, verb, &at, self_lockout()).await;
        }
        let api = api(&server);

        let errors = [
            api.set_general_access(&target, GeneralAccess::ViewRestricted)
                .await
                .unwrap_err(),
            api.grant_access(&target, &user(), "read")
                .await
                .unwrap_err(),
            api.revoke_access(&target, &user()).await.unwrap_err(),
        ];

        for error in &errors {
            let text = format!("{error:#}");
            for part in [
                "would remove your own edit access to page 123",
                "Nothing was changed.",
            ] {
                assert!(text.contains(part), "{part}: {text}");
            }
            assert!(!text.contains("allow-self-lockout"), "{text}");
        }
        assert!(errors[0].to_string().contains("confluence access grant"));
        assert!(errors[1].to_string().contains("Another editor"));
    }

    #[tokio::test]
    async fn another_refusal_of_a_write_is_confluences_own() {
        let server = MockServer::start().await;
        let target = page(&server, "OPEN").await;
        for (verb, at) in [
            ("PUT", state_path("pages")),
            ("POST", permissions_path("pages")),
            ("DELETE", permissions_path("pages")),
        ] {
            mount(
                &server,
                verb,
                &at,
                ResponseTemplate::new(400).set_body_string("no such group"),
            )
            .await;
        }
        let api = api(&server);

        for error in [
            api.set_general_access(&target, GeneralAccess::Open)
                .await
                .unwrap_err(),
            api.grant_access(&target, &group(), "read")
                .await
                .unwrap_err(),
            api.revoke_access(&target, &group()).await.unwrap_err(),
        ] {
            assert!(format!("{error:#}").contains("no such group"), "{error:#}");
        }
    }

    #[tokio::test]
    async fn a_grant_posts_the_one_principal() {
        for (subject, principal_type, principal_id) in
            [(user(), "user", ACCOUNT), (group(), "group", "g-1")]
        {
            let server = MockServer::start().await;
            let target = page(&server, "OPEN").await;
            Mock::given(method("POST"))
                .and(path(permissions_path("pages")))
                .and(body_json(json!({"permissions": [{
                    "operation": "update",
                    "principals": [
                        {"principalType": principal_type, "principalId": principal_id}
                    ],
                }]})))
                .respond_with(ok(json!({"results": [], "_links": {}})))
                .expect(1)
                .mount(&server)
                .await;

            api(&server)
                .grant_access(&target, &subject, "update")
                .await
                .unwrap();

            assert_eq!(
                sent(&server).await,
                [format!("POST {}", permissions_path("pages"))]
            );
        }
    }

    #[tokio::test]
    async fn a_revocation_always_names_one_principal() {
        let server = MockServer::start().await;
        let target = page(&server, "OPEN").await;
        mount(
            &server,
            "DELETE",
            &permissions_path("pages"),
            ResponseTemplate::new(204),
        )
        .await;
        let api = api(&server);

        api.revoke_access(&target, &user()).await.unwrap();
        api.revoke_access(&target, &group()).await.unwrap();
        // Without a principal Confluence would delete every entry.
        let nobody = RestrictionSubject::User(String::new());
        assert!(api.revoke_access(&target, &nobody).await.is_err());

        assert_eq!(
            sent(&server).await,
            [
                format!(
                    "DELETE {}?principal-type=user&principal-id={ACCOUNT}",
                    permissions_path("pages")
                ),
                format!(
                    "DELETE {}?principal-type=group&principal-id=g-1",
                    permissions_path("pages")
                ),
            ]
        );
    }

    #[tokio::test]
    async fn bad_arguments_are_refused_before_any_request() {
        let server = MockServer::start().await;
        let api = api(&server);
        for (operation, account_id, group, expected) in [
            (Some("delete"), Some(ACCOUNT), None, "Invalid operation"),
            (None, Some(ACCOUNT), Some("devs"), "not both"),
            (None, None, None, "Specify a user"),
            (None, None, Some("  "), "Invalid group"),
            (
                None,
                Some("nobody@example.com"),
                None,
                "is not an account ID",
            ),
        ] {
            let error = api
                .read_subject_access("123", operation, account_id, group)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        assert!(sent(&server).await.is_empty());

        let target = page(&server, "OPEN").await;
        assert!(api.grant_access(&target, &user(), "delete").await.is_err());
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_listed_group_the_lookup_does_not_find_can_still_be_revoked() {
        const GONE: &str = "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a";
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/wiki/rest/api/group/by-id",
            ResponseTemplate::new(404),
        )
        .await;
        mount(
            &server,
            "GET",
            "/wiki/rest/api/group/picker",
            ok(json!({"results": []})),
        )
        .await;
        mount_state(&server, "pages", "OPEN").await;
        mount(
            &server,
            "GET",
            &permissions_path("pages"),
            ok(json!({"results": [entry("read", "group", GONE)]})),
        )
        .await;
        let api = api(&server);

        let read = api
            .read_subject_access("123", None, None, Some(GONE))
            .await
            .unwrap();

        assert_eq!(read.operations, ["read"]);
        assert_eq!(read.subject.label(), format!("group {GONE} ({GONE})"));
        // A grant, and an ID the content does not list, still fail.
        for (operation, id) in [
            (Some("read"), GONE),
            (None, "00000000-0000-0000-0000-000000000000"),
            (None, "devs"),
        ] {
            let error = api
                .read_subject_access("123", operation, None, Some(id))
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("No Confluence group has the"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn an_entry_without_effect_is_said_to_be() {
        assert!(inactive_entry_note("open", "update")
            .unwrap()
            .contains("open"));
        assert!(inactive_entry_note("open", "read").is_some());
        assert!(inactive_entry_note("edit-restricted", "read")
            .unwrap()
            .contains("read entry"));
        assert_eq!(inactive_entry_note("edit-restricted", "update"), None);
        assert_eq!(inactive_entry_note("view-restricted", "read"), None);
        assert_eq!(inactive_entry_note("view-restricted", "update"), None);
    }

    #[test]
    fn general_access_parses_the_names_it_reports() {
        for access in GeneralAccess::ALL {
            assert_eq!(access.as_str().parse::<GeneralAccess>().unwrap(), access);
            assert_eq!(
                GeneralAccess::reported(access.api_value().to_string()),
                access.as_str()
            );
            assert!(!access.effect().is_empty());
        }
        let error = "private".parse::<GeneralAccess>().unwrap_err();
        assert!(error.to_string().contains("view-restricted"), "{error}");
    }
}
