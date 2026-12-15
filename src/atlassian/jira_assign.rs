//! Assigning a Jira issue: `PUT /rest/api/3/issue/{key}/assignee` on Jira
//! Cloud, `PUT /rest/api/2/issue/{key}/assignee` on Server and Data Center.
//!
//! The assignee is named the way a person would: a display name or email,
//! an account ID (a user name on Server and Data Center), `me`, `none`
//! (unassign) or `default` (the project's default assignee). A name or email
//! is looked up among the users who can be assigned the issue, with the
//! app-account fallback, by the same resolver as frontmatter `assignee:`
//! (`resolve_assignee_user`); a name that several users share is refused with
//! each of them listed. On Cloud a value with the shape of an account ID
//! (`is_account_id`) is sent as written.
//!
//! On Cloud every form becomes an account ID in the request
//! (`{"accountId": …}`, `null` to unassign, `-1` for the default). Server and
//! Data Center have no account IDs and take the user name instead
//! (`{"name": …}`, `null` to unassign, `-1` for the default assignee); the
//! user name is the `name` of the user the lookup finds, or of the current
//! user for `me`. The Server/Data Center shapes follow Atlassian's REST
//! reference for 9.12 and have not been checked against an instance (#388).

use anyhow::{bail, Result};
use serde::Serialize;

use crate::atlassian::account_id::is_account_id;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::JiraUserId;
use crate::atlassian::jira_types::AssignableScope;
use crate::atlassian::jira_write::resolve_assignee_user;
use crate::atlassian::request_url::path_segment;

/// Who an assignment gives the issue to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AssigneeKind {
    /// A user, by account ID (user name on Server and Data Center).
    User,
    /// Nobody: the issue is unassigned.
    #[serde(rename = "none")]
    Nobody,
    /// The project's default assignee, which Jira picks.
    Default,
}

/// A resolved assignment of one issue, ready to send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraAssignment {
    /// The issue key, as given.
    pub key: String,
    /// Who the issue is given to.
    pub assignee: AssigneeKind,
    /// The user's account ID, for [`AssigneeKind::User`] on Jira Cloud.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// The user's user name, for [`AssigneeKind::User`] on Server and Data
    /// Center, which have no account IDs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    /// The user's display name, when it was looked up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// How the deployment names users, which picks the request body.
    #[serde(skip)]
    id_kind: JiraUserId,
}

impl JiraAssignment {
    /// The request body: the account ID (`{"accountId": …}`) on Jira Cloud,
    /// the user name (`{"name": …}`) on Server and Data Center; `null` to
    /// unassign, or `-1` for the project's default assignee.
    #[must_use]
    pub fn body(&self) -> serde_json::Value {
        let id = match self.assignee {
            AssigneeKind::User => {
                serde_json::json!(self.account_id.as_ref().or(self.user_name.as_ref()))
            }
            AssigneeKind::Nobody => serde_json::Value::Null,
            AssigneeKind::Default => serde_json::json!("-1"),
        };
        match self.id_kind {
            JiraUserId::AccountId => serde_json::json!({ "accountId": id }),
            JiraUserId::UserName => serde_json::json!({ "name": id }),
        }
    }

    /// The assignee in words, for messages: `Alice (account ID …)`,
    /// `account ID …` (`user name …` on Server and Data Center), `nobody` or
    /// `the project's default assignee`.
    #[must_use]
    pub fn describe(&self) -> String {
        let id = self
            .account_id
            .as_deref()
            .or(self.user_name.as_deref())
            .unwrap_or_default();
        let noun = self.id_kind.noun();
        match (self.assignee, self.display_name.as_deref()) {
            (AssigneeKind::User, Some(name)) => format!("{name} ({noun} {id})"),
            (AssigneeKind::User, None) => format!("{noun} {id}"),
            (AssigneeKind::Nobody, _) => "nobody".to_string(),
            (AssigneeKind::Default, _) => "the project's default assignee".to_string(),
        }
    }

    fn user(key: &str, id_kind: JiraUserId, id: String, display_name: Option<String>) -> Self {
        let (account_id, user_name) = match id_kind {
            JiraUserId::AccountId => (Some(id), None),
            JiraUserId::UserName => (None, Some(id)),
        };
        Self {
            key: key.to_string(),
            assignee: AssigneeKind::User,
            account_id,
            user_name,
            display_name,
            id_kind,
        }
    }

    fn other(key: &str, id_kind: JiraUserId, assignee: AssigneeKind) -> Self {
        Self {
            key: key.to_string(),
            assignee,
            account_id: None,
            user_name: None,
            display_name: None,
            id_kind,
        }
    }
}

/// What to do when a name or email matches no single user who can be
/// assigned the issue, by how the deployment names users.
const fn otherwise(kind: JiraUserId) -> &'static str {
    match kind {
        JiraUserId::AccountId => {
            "Give their account ID instead (`jira user search`, MCP `jira_user_search`, finds it)"
        }
        JiraUserId::UserName => {
            "Give their user name instead (`jira user search`, MCP `jira_user_search`, finds it)"
        }
    }
}

impl AtlassianClient {
    /// Resolves `who` (a display name, email, account ID, `me`, `none` or
    /// `default`; the keywords in any case) to the assignment of `key`. Only
    /// reads: `me` reads the current user, and a name or email is looked up
    /// among the users who can be assigned `key`. On Server and Data Center
    /// the user is named by user name, and a value is always looked up, since
    /// no shape tells a user name from a display name.
    ///
    /// # Errors
    ///
    /// When the key or `who` is empty, or a name or email matches no single
    /// user who can be assigned the issue.
    pub async fn resolve_assignment(&self, key: &str, who: &str) -> Result<JiraAssignment> {
        self.assign_issue_path(key)?;
        let who = who.trim();
        if who.is_empty() {
            bail!(
                "Name the assignee: a display name, email, account ID, `me`, `none` or `default`"
            );
        }
        let kind = self.jira_user_id();
        let keyword = who.to_ascii_lowercase();
        Ok(match keyword.as_str() {
            "none" => JiraAssignment::other(key, kind, AssigneeKind::Nobody),
            "default" => JiraAssignment::other(key, kind, AssigneeKind::Default),
            "me" => {
                let me = self.get_myself().await?;
                let id = me.id().trim().to_string();
                if id.is_empty() {
                    bail!("Jira did not return the current user's {}", kind.noun());
                }
                JiraAssignment::user(key, kind, id, Some(me.display_name))
            }
            _ if kind == JiraUserId::AccountId && is_account_id(who) => {
                JiraAssignment::user(key, kind, who.to_string(), None)
            }
            _ => {
                let scope = AssignableScope::Issue(key.to_string());
                let user = resolve_assignee_user(self, who, &scope, otherwise(kind)).await?;
                let id = user.id().trim().to_string();
                if id.is_empty() {
                    // Jira sent no user name for the match (a Server or Data
                    // Center user has one), and an empty one in the request
                    // could mean anything.
                    bail!(
                        "Jira returned {} without a {}, so it cannot be assigned {key} by \
                         name; `jira user get` (`jira_user_get`) shows what it knows of them",
                        user.display_name.as_deref().unwrap_or("a user"),
                        kind.noun()
                    );
                }
                JiraAssignment::user(key, kind, id, user.display_name)
            }
        })
    }

    /// The path, relative to the instance, that assigns `key`.
    ///
    /// # Errors
    ///
    /// When the key is empty.
    pub fn assign_issue_path(&self, key: &str) -> Result<String> {
        let key = path_segment("issue key", key)?;
        Ok(self.jira_api_path(&format!("issue/{key}/assignee")))
    }

    /// Sends `assignment`.
    ///
    /// # Errors
    ///
    /// When [`Self::assign_issue_path`] refuses it, or Jira does (an unknown
    /// issue, or a user who cannot be assigned it).
    pub async fn assign_issue(&self, assignment: &JiraAssignment) -> Result<()> {
        let url = format!(
            "{}{}",
            self.instance_url(),
            self.assign_issue_path(&assignment.key)?
        );
        let response = self.put_json(&url, &assignment.body()).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::jira_write::MATCH_RULE;

    const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";
    const OTHERWISE: &str = otherwise(JiraUserId::AccountId);

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    /// Mounts the assignable search of `PROJ-1` for `query`, answering
    /// `users`.
    async fn mount_assignable(server: &MockServer, query: &str, users: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", query))
            .respond_with(ResponseTemplate::new(200).set_body_json(users))
            .mount(server)
            .await;
    }

    /// Mounts the assignee `PUT` of `PROJ-1` with `body`, expected once.
    async fn mount_put(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/assignee"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn assign(server: &MockServer, who: &str) -> Result<JiraAssignment> {
        let client = cloud(server);
        let assignment = client.resolve_assignment("PROJ-1", who).await?;
        client.assign_issue(&assignment).await?;
        Ok(assignment)
    }

    #[tokio::test]
    async fn a_display_name_is_looked_up_among_the_assignable_users() {
        let server = MockServer::start().await;
        mount_assignable(
            &server,
            "alice example",
            serde_json::json!([
                {"accountId": ALICE, "displayName": "Alice Example", "active": true},
                {"accountId": "other", "displayName": "Alice Examples", "active": true}
            ]),
        )
        .await;
        mount_put(&server, serde_json::json!({"accountId": ALICE})).await;
        let assignment = assign(&server, "alice example").await.unwrap();
        assert_eq!(
            assignment.describe(),
            format!("Alice Example (account ID {ALICE})")
        );
    }

    #[tokio::test]
    async fn an_email_is_looked_up_among_the_assignable_users() {
        let server = MockServer::start().await;
        mount_assignable(
            &server,
            "alice@example.com",
            serde_json::json!([{"accountId": ALICE, "displayName": "Alice Example",
                                "emailAddress": "Alice@example.com", "active": true}]),
        )
        .await;
        mount_put(&server, serde_json::json!({"accountId": ALICE})).await;
        assign(&server, " alice@example.com ").await.unwrap();
    }

    #[tokio::test]
    async fn an_account_id_is_sent_as_written() {
        let server = MockServer::start().await;
        mount_put(&server, serde_json::json!({"accountId": ALICE})).await;
        let assignment = assign(&server, ALICE).await.unwrap();
        assert_eq!(assignment.describe(), format!("account ID {ALICE}"));
        // Only the PUT: nothing was looked up.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn me_is_the_current_user() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"accountId": ALICE, "displayName": "Me"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_put(&server, serde_json::json!({"accountId": ALICE})).await;
        let assignment = assign(&server, "ME").await.unwrap();
        assert_eq!(
            serde_norway::to_string(&assignment).unwrap(),
            format!("key: PROJ-1\nassignee: user\naccount_id: {ALICE}\ndisplay_name: Me\n")
        );
    }

    #[tokio::test]
    async fn none_unassigns() {
        let server = MockServer::start().await;
        mount_put(&server, serde_json::json!({"accountId": null})).await;
        let assignment = assign(&server, "none").await.unwrap();
        assert_eq!(assignment.describe(), "nobody");
        assert_eq!(
            serde_norway::to_string(&assignment).unwrap(),
            "key: PROJ-1\nassignee: none\n"
        );
    }

    #[tokio::test]
    async fn default_asks_for_the_projects_default_assignee() {
        let server = MockServer::start().await;
        mount_put(&server, serde_json::json!({"accountId": "-1"})).await;
        let assignment = assign(&server, "Default").await.unwrap();
        assert_eq!(assignment.describe(), "the project's default assignee");
        assert_eq!(assignment.assignee, AssigneeKind::Default);
    }

    #[tokio::test]
    async fn an_unknown_name_is_refused_before_anything_is_sent() {
        let server = MockServer::start().await;
        mount_assignable(&server, "Nobody Here", serde_json::json!([])).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let err = cloud(&server)
            .resolve_assignment("PROJ-1", "Nobody Here")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "assignee `Nobody Here` matches 0 active users who can be assigned PROJ-1, so \
                 it cannot be applied; `jira user assignable --issue PROJ-1` \
                 (`jira_user_assignable`) lists them. {OTHERWISE}: {MATCH_RULE}"
            )
        );
    }

    #[tokio::test]
    async fn an_ambiguous_name_lists_the_candidates() {
        let server = MockServer::start().await;
        mount_assignable(
            &server,
            "Sam",
            serde_json::json!([
                {"accountId": "sam-1", "displayName": "Sam", "active": true,
                 "emailAddress": "sam@example.com"},
                {"accountId": "sam-2", "displayName": "sam", "active": true},
                {"accountId": "sam-3", "displayName": "Sam", "active": false}
            ]),
        )
        .await;
        let err = cloud(&server)
            .resolve_assignment("PROJ-1", "Sam")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "assignee `Sam` matches 2 active users who can be assigned PROJ-1, so it cannot \
                 be applied. The matches: Sam <sam@example.com> (account ID sam-1); sam \
                 (account ID sam-2). {OTHERWISE}: {MATCH_RULE}"
            )
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn a_shared_email_lists_a_candidate_without_a_name_or_shown_email() {
        let server = MockServer::start().await;
        mount_assignable(
            &server,
            "sam@example.com",
            serde_json::json!([
                {"accountId": "sam-1", "displayName": "sam@example.com", "active": true,
                 "emailAddress": ""},
                {"accountId": "sam-2", "active": true, "emailAddress": "SAM@example.com"}
            ]),
        )
        .await;
        let err = cloud(&server)
            .resolve_assignment("PROJ-1", "sam@example.com")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "The matches: sam@example.com (account ID sam-1); (no name) <SAM@example.com> \
                 (account ID sam-2). Give"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_user_whose_email_jira_hides_is_not_matched_by_it() {
        // Jira finds the user by the email but does not return it, so there
        // is nothing to tell this match from a partial one.
        let server = MockServer::start().await;
        let found = serde_json::json!([
            {"accountId": ALICE, "displayName": "Alice Example", "active": true}
        ]);
        mount_assignable(&server, "alice@example.com", found.clone()).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(found))
            .mount(&server)
            .await;
        let err = cloud(&server)
            .resolve_assignment("PROJ-1", "alice@example.com")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("matches 0 active users"), "{err}");
        assert!(
            err.ends_with("only matches where Jira shows it to you"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_empty_assignee_or_key_is_refused() {
        let server = MockServer::start().await;
        let client = cloud(&server);
        let err = client.resolve_assignment("PROJ-1", " ").await.unwrap_err();
        assert!(err.to_string().starts_with("Name the assignee"), "{err}");
        assert!(client.resolve_assignment("", "me").await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // Server and Data Center. The mocks follow Atlassian's REST reference
    // (`PUT /rest/api/2/issue/{key}/assignee` with `{"name": …}`, and the
    // `username` parameter of `user/assignable/search`); none is checked
    // against an instance (#388).

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// Mounts the Server/Data Center assignable search of `PROJ-1` for the
    /// `username` text `query`, answering `users`.
    async fn mount_dc_assignable(server: &MockServer, query: &str, users: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("username", query))
            .respond_with(ResponseTemplate::new(200).set_body_json(users))
            .mount(server)
            .await;
    }

    async fn mount_dc_put(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/assignee"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn dc_assign(server: &MockServer, who: &str) -> Result<JiraAssignment> {
        let client = pat(server);
        let assignment = client.resolve_assignment("PROJ-1", who).await?;
        client.assign_issue(&assignment).await?;
        Ok(assignment)
    }

    /// A Server/Data Center user, as the user searches return it.
    fn dc_user(name: &str, display_name: &str, email: &str, active: bool) -> serde_json::Value {
        serde_json::json!({
            "name": name, "key": format!("JIRAUSER-{name}"), "displayName": display_name,
            "emailAddress": email, "active": active
        })
    }

    #[tokio::test]
    async fn on_server_a_display_name_is_sent_as_the_users_name() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "Alice Example",
            serde_json::json!([
                dc_user("alice", "Alice Example", "alice@example.com", true),
                dc_user("alice2", "Alice Examples", "alice2@example.com", true)
            ]),
        )
        .await;
        mount_dc_put(&server, serde_json::json!({"name": "alice"})).await;
        let assignment = dc_assign(&server, "Alice Example").await.unwrap();
        assert_eq!(assignment.describe(), "Alice Example (user name alice)");
        assert_eq!(
            serde_norway::to_string(&assignment).unwrap(),
            "key: PROJ-1\nassignee: user\nuser_name: alice\ndisplay_name: Alice Example\n"
        );
    }

    #[tokio::test]
    async fn on_server_an_email_or_a_user_name_is_matched_in_full() {
        let server = MockServer::start().await;
        let found = serde_json::json!([
            dc_user("alice", "Alice Example", "Alice@example.com", true),
            dc_user("alice.b", "Alice B", "alice.b@example.com", true)
        ]);
        mount_dc_assignable(&server, "alice@example.com", found.clone()).await;
        mount_dc_assignable(&server, "ALICE", found).await;
        mount_dc_put(&server, serde_json::json!({"name": "alice"})).await;
        // The first request matches the email, the second the user name,
        // ignoring case; each sends `alice`.
        let first = pat(&server)
            .resolve_assignment("PROJ-1", "alice@example.com")
            .await
            .unwrap();
        let second = pat(&server)
            .resolve_assignment("PROJ-1", "ALICE")
            .await
            .unwrap();
        assert_eq!(first.user_name.as_deref(), Some("alice"));
        assert_eq!(second.user_name.as_deref(), Some("alice"));
        pat(&server).assign_issue(&second).await.unwrap();
    }

    #[tokio::test]
    async fn on_server_me_is_the_current_users_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"name": "alice", "key": "JIRAUSER-1", "displayName": "Me"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        mount_dc_put(&server, serde_json::json!({"name": "alice"})).await;
        let assignment = dc_assign(&server, "Me").await.unwrap();
        assert_eq!(assignment.describe(), "Me (user name alice)");
    }

    #[tokio::test]
    async fn on_server_me_without_a_user_name_is_refused() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/myself"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"displayName": "Me"})),
            )
            .mount(&server)
            .await;
        let err = pat(&server).resolve_assignment("PROJ-1", "me").await;
        assert_eq!(
            err.unwrap_err().to_string(),
            "Jira did not return the current user's user name"
        );
    }

    #[tokio::test]
    async fn on_server_none_unassigns_and_default_asks_for_the_default() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/assignee"))
            .and(body_json(serde_json::json!({"name": null})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/assignee"))
            .and(body_json(serde_json::json!({"name": "-1"})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let none = dc_assign(&server, "None").await.unwrap();
        assert_eq!(none.describe(), "nobody");
        let default = dc_assign(&server, "default").await.unwrap();
        assert_eq!(default.assignee, AssigneeKind::Default);
        // Only the two PUTs: nothing was looked up.
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn on_server_a_user_name_that_looks_like_an_account_id_is_still_looked_up() {
        // No shape tells a user name from a display name there, so nothing is
        // sent as written.
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            ALICE,
            serde_json::json!([dc_user("alice", "Alice", "a@example.com", true)]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        let err = pat(&server)
            .resolve_assignment("PROJ-1", ALICE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("matches 0 active users"), "{err}");
    }

    #[tokio::test]
    async fn on_server_an_ambiguous_name_lists_the_candidates_by_user_name() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "Sam",
            serde_json::json!([
                dc_user("sam1", "Sam", "sam@example.com", true),
                dc_user("sam2", "sam", "", true),
                dc_user("sam3", "Sam", "sam3@example.com", false)
            ]),
        )
        .await;
        let err = pat(&server)
            .resolve_assignment("PROJ-1", "Sam")
            .await
            .unwrap_err()
            .to_string();
        let advice = otherwise(JiraUserId::UserName);
        assert_eq!(
            err,
            format!(
                "assignee `Sam` matches 2 active users who can be assigned PROJ-1, so it cannot \
                 be applied. The matches: Sam <sam@example.com> (user name sam1); sam \
                 (user name sam2). {advice}: {MATCH_RULE}"
            )
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn on_server_a_user_without_a_user_name_is_refused_not_sent_empty() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "Ghost",
            serde_json::json!([{"displayName": "Ghost", "key": "JIRAUSER-9", "active": true}]),
        )
        .await;
        let err = pat(&server)
            .resolve_assignment("PROJ-1", "Ghost")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Jira returned Ghost without a user name, so it cannot be assigned"),
            "{err}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn on_server_a_user_name_wins_over_another_users_display_name() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "Sam",
            serde_json::json!([
                dc_user("sam", "Sam Smith", "sam.smith@example.com", true),
                dc_user("sam2", "sam", "sam2@example.com", true)
            ]),
        )
        .await;
        mount_dc_put(&server, serde_json::json!({"name": "sam"})).await;
        let assignment = dc_assign(&server, "Sam").await.unwrap();
        assert_eq!(assignment.user_name.as_deref(), Some("sam"));
    }

    #[tokio::test]
    async fn on_server_an_inactive_user_name_does_not_win() {
        // The user name belongs to an inactive user, so the display name of
        // the one active user is the only match.
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "sam",
            serde_json::json!([
                dc_user("sam", "Sam Smith", "sam.smith@example.com", false),
                dc_user("sam2", "sam", "sam2@example.com", true)
            ]),
        )
        .await;
        let assignment = pat(&server)
            .resolve_assignment("PROJ-1", "sam")
            .await
            .unwrap();
        assert_eq!(assignment.user_name.as_deref(), Some("sam2"));
    }

    #[tokio::test]
    async fn on_cloud_an_account_id_does_not_win_over_a_display_name() {
        // Cloud keeps listing every match, an account ID among them.
        let server = MockServer::start().await;
        mount_assignable(
            &server,
            "sam-1",
            serde_json::json!([
                {"accountId": "sam-1", "displayName": "Sam", "active": true},
                {"accountId": "sam-2", "displayName": "sam-1", "active": true}
            ]),
        )
        .await;
        let err = cloud(&server)
            .resolve_assignment("PROJ-1", "sam-1")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("matches 2 active users"), "{err}");
    }

    #[tokio::test]
    async fn on_server_an_unknown_name_falls_back_to_the_site_search() {
        // Nothing assignable matches, and the site's user the name finds
        // cannot be assigned the issue.
        let server = MockServer::start().await;
        mount_dc_assignable(&server, "Bob", serde_json::json!([])).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .and(query_param("username", "Bob"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([dc_user(
                    "bob",
                    "Bob",
                    "bob@example.com",
                    true
                )])),
            )
            .expect(1)
            .mount(&server)
            .await;
        // The check by user name finds nobody.
        mount_dc_assignable(&server, "bob", serde_json::json!([])).await;
        let err = pat(&server)
            .resolve_assignment("PROJ-1", "Bob")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("1 active account of that name on the site cannot be assigned PROJ-1"),
            "{err}"
        );
        assert!(err.contains("Give their user name instead"), "{err}");
    }

    #[tokio::test]
    async fn on_server_the_site_search_finds_an_assignable_user() {
        let server = MockServer::start().await;
        mount_dc_assignable(&server, "Bob", serde_json::json!([])).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/search"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([dc_user(
                    "bob",
                    "Bob",
                    "bob@example.com",
                    true
                )])),
            )
            .mount(&server)
            .await;
        // The check by user name: the one user whose name it is.
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("username", "bob"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([dc_user(
                    "bob",
                    "Bob",
                    "bob@example.com",
                    true
                )])),
            )
            .mount(&server)
            .await;
        let assignment = pat(&server)
            .resolve_assignment("PROJ-1", "Bob")
            .await
            .unwrap();
        assert_eq!(assignment.user_name.as_deref(), Some("bob"));
    }

    #[tokio::test]
    async fn on_server_an_empty_assignee_or_key_is_refused_before_anything_is_sent() {
        let server = MockServer::start().await;
        let client = pat(&server);
        assert!(client.resolve_assignment("PROJ-1", " ").await.is_err());
        assert!(client.resolve_assignment("", "me").await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn on_server_the_request_goes_to_the_v2_path() {
        let server = MockServer::start().await;
        assert_eq!(
            pat(&server).assign_issue_path("PROJ-1").unwrap(),
            "/rest/api/2/issue/PROJ-1/assignee"
        );
        assert_eq!(
            cloud(&server).assign_issue_path("PROJ-1").unwrap(),
            "/rest/api/3/issue/PROJ-1/assignee"
        );
    }

    #[tokio::test]
    async fn on_server_a_refused_assignment_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/assignee"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["User 'ghost' does not exist."],
                "errors": {}
            })))
            .expect(1)
            .mount(&server)
            .await;
        mount_dc_assignable(
            &server,
            "ghost",
            serde_json::json!([dc_user("ghost", "Ghost", "g@example.com", true)]),
        )
        .await;
        let err = dc_assign(&server, "ghost").await.unwrap_err();
        assert!(
            format!("{err:#}").contains("User 'ghost' does not exist."),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_refused_assignment_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/assignee"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"assignee": "User cannot be assigned issues."}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = assign(&server, ALICE).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("User cannot be assigned issues."),
            "{err:#}"
        );
    }
}
