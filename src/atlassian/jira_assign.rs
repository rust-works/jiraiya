//! Assigning a Jira issue: `PUT /rest/api/3/issue/{key}/assignee`.
//!
//! The assignee is named the way a person would: a display name or email,
//! an account ID, `me`, `none` (unassign) or `default` (the project's default
//! assignee). A name or email is looked up among the users who can be
//! assigned the issue, with the app-account fallback, by the same resolver as
//! frontmatter `assignee:` (`resolve_assignee_user`); a name that several
//! users share is refused with each of them listed. A value with the shape of
//! an account ID (`is_account_id`) is sent as written.
//!
//! Every form becomes an account ID in the request (`null` to unassign, `-1`
//! for the default), which Server and Data Center do not have, so the call is
//! refused there before anything is sent.

use anyhow::{bail, Result};
use serde::Serialize;

use crate::atlassian::account_id::is_account_id;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::AssignableScope;
use crate::atlassian::jira_write::resolve_assignee_user;
use crate::atlassian::request_url::path_segment;

/// Who an assignment gives the issue to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AssigneeKind {
    /// A user, by account ID.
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
    /// The user's account ID, for [`AssigneeKind::User`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// The user's display name, when it was looked up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl JiraAssignment {
    /// The request body: the account ID, `null` to unassign, or `-1` for the
    /// project's default assignee.
    #[must_use]
    pub fn body(&self) -> serde_json::Value {
        let account_id = match self.assignee {
            AssigneeKind::User => serde_json::json!(self.account_id),
            AssigneeKind::Nobody => serde_json::Value::Null,
            AssigneeKind::Default => serde_json::json!("-1"),
        };
        serde_json::json!({ "accountId": account_id })
    }

    /// The assignee in words, for messages: `Alice (account ID …)`,
    /// `account ID …`, `nobody` or `the project's default assignee`.
    #[must_use]
    pub fn describe(&self) -> String {
        let id = self.account_id.as_deref().unwrap_or_default();
        match (self.assignee, self.display_name.as_deref()) {
            (AssigneeKind::User, Some(name)) => format!("{name} (account ID {id})"),
            (AssigneeKind::User, None) => format!("account ID {id}"),
            (AssigneeKind::Nobody, _) => "nobody".to_string(),
            (AssigneeKind::Default, _) => "the project's default assignee".to_string(),
        }
    }

    fn user(key: &str, account_id: String, display_name: Option<String>) -> Self {
        Self {
            key: key.to_string(),
            assignee: AssigneeKind::User,
            account_id: Some(account_id),
            display_name,
        }
    }

    fn other(key: &str, assignee: AssigneeKind) -> Self {
        Self {
            key: key.to_string(),
            assignee,
            account_id: None,
            display_name: None,
        }
    }
}

/// What to do when a name or email matches no single user who can be
/// assigned the issue. Jira hides some email addresses, and one it hides
/// cannot be matched, so the account ID is what always works.
const OTHERWISE: &str = "Give their account ID instead (`jira user search`, MCP \
     `jira_user_search`, finds it): a display name or email must match in full, and an email \
     only matches where Jira shows it to you";

impl AtlassianClient {
    /// Resolves `who` (a display name, email, account ID, `me`, `none` or
    /// `default`; the keywords in any case) to the assignment of `key`. Only
    /// reads: `me` reads the current user, and a name or email is looked up
    /// among the users who can be assigned `key`.
    ///
    /// # Errors
    ///
    /// When the key or `who` is empty, the client uses a personal access
    /// token (Server and Data Center have no account IDs), or a name or email
    /// matches no single user who can be assigned the issue.
    pub async fn resolve_assignment(&self, key: &str, who: &str) -> Result<JiraAssignment> {
        self.assign_issue_path(key)?;
        let who = who.trim();
        if who.is_empty() {
            bail!(
                "Name the assignee: a display name, email, account ID, `me`, `none` or `default`"
            );
        }
        let keyword = who.to_ascii_lowercase();
        Ok(match keyword.as_str() {
            "none" => JiraAssignment::other(key, AssigneeKind::Nobody),
            "default" => JiraAssignment::other(key, AssigneeKind::Default),
            "me" => {
                let me = self.get_myself().await?;
                JiraAssignment::user(key, me.account_id, Some(me.display_name))
            }
            _ if is_account_id(who) => JiraAssignment::user(key, who.to_string(), None),
            _ => {
                let scope = AssignableScope::Issue(key.to_string());
                let user = resolve_assignee_user(self, who, &scope, OTHERWISE).await?;
                JiraAssignment::user(key, user.account_id, user.display_name)
            }
        })
    }

    /// The path, relative to the instance, that assigns `key`.
    ///
    /// # Errors
    ///
    /// When the key is empty, or the client uses a personal access token.
    pub fn assign_issue_path(&self, key: &str) -> Result<String> {
        self.require_jira_cloud("Assigning an issue", ServerDcGap::AccountIds)?;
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
    use crate::atlassian::jira_deployment::ServerDcUnsupported;

    const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";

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
            "assignee `Nobody Here` matches 0 active users who can be assigned PROJ-1, so it \
             cannot be applied; `jira user assignable --issue PROJ-1` (`jira_user_assignable`) \
             lists them. Give their account ID instead (`jira user search`, MCP \
             `jira_user_search`, finds it): a display name or email must match in full, and an \
             email only matches where Jira shows it to you"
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
                 (account ID sam-2). {OTHERWISE}"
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

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_anything_is_sent() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        for who in ["me", "none", "Alice"] {
            let err = client.resolve_assignment("PROJ-1", who).await.unwrap_err();
            let refused = err.downcast_ref::<ServerDcUnsupported>().unwrap();
            assert_eq!(refused.gap, ServerDcGap::AccountIds);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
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
