//! Which Jira REST API a client speaks, and what it refuses on Server and
//! Data Center.
//!
//! Jira Cloud serves REST API v3 (`/rest/api/3`), with rich text as ADF.
//! Server and Data Center serve only v2 (`/rest/api/2`), with rich text as
//! wiki markup, and identify users by user name rather than account ID. The
//! authentication mode tells the two apart, as it does for `auth_identity` and
//! the agile listings: an API token (Basic auth) is Cloud, a personal access
//! token (Bearer) is Server or Data Center.
//!
//! A call whose request and response are the same in both versions builds its
//! URL with `AtlassianClient::jira_api_url`. A call that has no Server/Data
//! Center form in jiraiya yet starts with
//! `AtlassianClient::require_jira_cloud`, which refuses it under a personal
//! access token before anything is sent. `docs/user-guide.md` lists both.

use anyhow::Result;
use thiserror::Error;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;

/// Why a Jira call has no Server/Data Center form in jiraiya yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerDcGap {
    /// The request or response carries rich text, which Cloud sends as ADF
    /// and Server/Data Center as wiki markup.
    RichText,
    /// Only Jira Cloud serves the endpoint.
    CloudOnly,
    /// The endpoint is served, but only Jira Cloud lets it change the field.
    CloudOnlyField,
    /// Users are named by Cloud account ID, which Server/Data Center do not
    /// have.
    AccountIds,
    /// A group is named by ID, which Server/Data Center do not have.
    GroupIds,
    /// A filter's whole share or editor list is set at once, which
    /// Server/Data Center do only one share at a time.
    ShareLists,
    /// A delete on Server/Data Center is permanent, with no trash, and a
    /// project's lead is named there by user name.
    ProjectAdmin,
    /// Server and Data Center archive issues and projects, but through
    /// requests of other shapes.
    Archiving,
}

impl ServerDcGap {
    /// The reason, for the error message.
    const fn reason(self) -> &'static str {
        match self {
            Self::RichText => {
                "it reads or writes rich text as ADF, and Server and Data Center use wiki \
                 markup instead (`--format wiki`, MCP `format: \"wiki\"`, on `jira read`, \
                 `write`, `create` and `comment list/read/add/edit` passes it through as it is)"
            }
            Self::CloudOnly => "it uses an endpoint that only Jira Cloud serves",
            Self::CloudOnlyField => {
                "it changes a field that only Jira Cloud lets an issue edit set"
            }
            Self::AccountIds => {
                "it names users by account ID, and Server and Data Center name them by user \
                 name instead"
            }
            Self::GroupIds => {
                "it names a group by ID, and Server and Data Center name groups by name \
                 instead (group:NAME)"
            }
            Self::ShareLists => {
                "it sets a filter's whole share or editor list, and Server and Data Center \
                 change them one share at a time instead (`jira filter share add/remove`, MCP \
                 `jira_filter_share_add/remove`)"
            }
            Self::ProjectAdmin => {
                "Server and Data Center have no project trash, so a delete there is permanent, \
                 and they name a project's lead by user name"
            }
            Self::Archiving => {
                "Server and Data Center archive through requests of other shapes, which jiraiya \
                 does not send"
            }
        }
    }
}

/// A Jira call refused because the client is signed in with a personal
/// access token (Server or Data Center) and the call has no form there yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "{what} is not supported on Jira Server/Data Center yet: {}, so nothing was sent. See \
     \"Jira Server and Data Center\" in the user guide for what works there",
    gap.reason()
)]
pub struct ServerDcUnsupported {
    /// What was refused, as the start of a sentence.
    pub what: &'static str,
    /// Why.
    pub gap: ServerDcGap,
}

impl AtlassianClient {
    /// `/rest/api/3/{path}` on Jira Cloud (an API token), `/rest/api/2/{path}`
    /// on Server and Data Center (a personal access token). `path` has no
    /// leading slash and is already encoded.
    pub(crate) fn jira_api_path(&self, path: &str) -> String {
        let version = match self.auth_mode() {
            AuthMode::Basic | AuthMode::OAuth => 3,
            AuthMode::Bearer => 2,
        };
        format!("/rest/api/{version}/{path}")
    }

    /// `url`, built on the instance URL, relative to it: the `path` a Jira
    /// dry run shows.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) fn path_of(&self, url: &str) -> String {
        url.strip_prefix(self.instance_url())
            .unwrap_or(url)
            .to_string()
    }

    /// The instance URL followed by [`Self::jira_api_path`].
    pub(crate) fn jira_api_url(&self, path: &str) -> String {
        format!("{}{}", self.instance_url(), self.jira_api_path(path))
    }

    /// Fails with [`ServerDcUnsupported`] when the client is signed in with a
    /// personal access token, so a call with no Server/Data Center form is
    /// refused before it sends anything. `what` names the call.
    pub(crate) fn require_jira_cloud(&self, what: &'static str, gap: ServerDcGap) -> Result<()> {
        match self.auth_mode() {
            AuthMode::Basic | AuthMode::OAuth => Ok(()),
            AuthMode::Bearer => Err(ServerDcUnsupported { what, gap }.into()),
        }
    }
}

/// What names a Jira user in requests and in the user's input: an account
/// ID on Jira Cloud, a user name on Server and Data Center (which have no
/// account IDs). The same arguments (`--account-id`, `--user`, `user:…`) take
/// whichever the client's deployment uses.
///
/// A check of an account ID's shape applies only to [`Self::AccountId`]: a
/// Server or Data Center user name would fail it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JiraUserId {
    /// Jira Cloud's `accountId`.
    AccountId,
    /// Server and Data Center's user `name`, which their `username`
    /// parameters take.
    UserName,
}

impl JiraUserId {
    /// The query parameter that names a user.
    pub(crate) const fn param(self) -> &'static str {
        match self {
            Self::AccountId => "accountId",
            Self::UserName => "username",
        }
    }

    /// The noun for messages.
    pub(crate) const fn noun(self) -> &'static str {
        match self {
            Self::AccountId => "account ID",
            Self::UserName => "user name",
        }
    }

    /// How a user field (the `assignee`, say) names the user whose ID is `id`
    /// in a create or edit: `{"accountId": ...}` on Cloud, `{"name": ...}`
    /// on Server and Data Center.
    pub(crate) fn reference(self, id: &str) -> serde_json::Value {
        match self {
            Self::AccountId => serde_json::json!({ "accountId": id }),
            Self::UserName => serde_json::json!({ "name": id }),
        }
    }

    /// Whether `returned`, the ID of a user Jira returned, names the user
    /// `wanted` names. User names are compared ignoring ASCII case, as
    /// Server and Data Center compare them. Neither is trimmed: `wanted` is
    /// compared as it is sent.
    pub(crate) fn matches(self, returned: &str, wanted: &str) -> bool {
        match self {
            Self::AccountId => returned == wanted,
            Self::UserName => !returned.is_empty() && returned.eq_ignore_ascii_case(wanted),
        }
    }
}

impl AtlassianClient {
    /// How this client's deployment names users.
    pub(crate) fn jira_user_id(&self) -> JiraUserId {
        match self.auth_mode() {
            AuthMode::Basic | AuthMode::OAuth => JiraUserId::AccountId,
            AuthMode::Bearer => JiraUserId::UserName,
        }
    }
}

/// Whether `value` holds an ADF document (an object whose `type` is `doc`)
/// at any depth, such as a textarea field value in a write.
pub(crate) fn contains_adf(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            map.get("type").and_then(serde_json::Value::as_str) == Some("doc")
                || map.values().any(contains_adf)
        }
        serde_json::Value::Array(items) => items.iter().any(contains_adf),
        _ => false,
    }
}

/// What a refused transition field that names a user by account ID is, for
/// [`AtlassianClient::require_jira_cloud`]. User fields are resolved to user
/// names there, so this is a value given as a ready-made object.
pub(crate) const TRANSITION_USER_FIELD: &str = "A transition field that names a user by account ID";

/// Whether `value` names a user by account ID (an object with an `accountId`)
/// at any depth, which Server and Data Center cannot read.
pub(crate) fn names_account_id(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            map.contains_key("accountId") || map.values().any(names_account_id)
        }
        serde_json::Value::Array(items) => items.iter().any(names_account_id),
        _ => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;

    use wiremock::MockServer;

    use super::*;
    use crate::atlassian::adf_validated::{markdown_to_validated_adf, ValidatedAdfDocument};
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::jira_bulk::BulkOperation;
    use crate::atlassian::jira_filter::{FilterListScope, FilterUpdate};
    use crate::atlassian::jira_filter_share::{FilterShareSpec, ShareScope};
    use crate::atlassian::jira_types::{AssignableScope, WorklogWriteOptions};

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    fn adf() -> ValidatedAdfDocument {
        markdown_to_validated_adf("text").unwrap()
    }

    /// Every request `server` received, as `METHOD /path?query`.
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

    /// Runs `$call` with `$c` bound to a Cloud client and then to a PAT
    /// client, against a server that answers 404 to everything. It must send
    /// `$method /rest/api/3/$path` with the first and `$method
    /// /rest/api/2/$path` with the second, and nothing to the other version.
    macro_rules! routes {
        ($server:ident, |$c:ident| $call:expr, $method:literal, $path:expr) => {{
            for (client, version) in [(cloud(&$server), 3), (pat(&$server), 2)] {
                $server.reset().await;
                let $c = &client;
                let _ = $call.await;
                let sent = sent(&$server).await;
                let expected = format!("{} /rest/api/{version}/{}", $method, $path);
                assert!(
                    sent.contains(&expected),
                    "{}: wanted {expected}, sent {sent:?}",
                    stringify!($call)
                );
                let other = format!("/rest/api/{}/", 5 - version);
                assert!(
                    !sent.iter().any(|r| r.contains(&other)),
                    "{}: {sent:?}",
                    stringify!($call)
                );
            }
        }};
    }

    /// Runs `$call` with `$c` bound to a PAT client, which must refuse it for
    /// `$gap` without sending anything, and then to a Cloud client, which
    /// must send it.
    macro_rules! refused {
        ($server:ident, |$c:ident| $call:expr, $gap:expr) => {{
            $server.reset().await;
            let client = pat(&$server);
            let $c = &client;
            let Err(err) = $call.await else {
                panic!("accepted with a PAT: {}", stringify!($call))
            };
            let refusal = err
                .downcast_ref::<ServerDcUnsupported>()
                .unwrap_or_else(|| panic!("{}: {err:#}", stringify!($call)));
            assert_eq!(refusal.gap, $gap, "{}", stringify!($call));
            assert!(
                sent(&$server).await.is_empty(),
                "{} sent a request with a PAT",
                stringify!($call)
            );

            $server.reset().await;
            let client = cloud(&$server);
            let $c = &client;
            let _ = $call.await;
            assert!(
                !sent(&$server).await.is_empty(),
                "{} sent nothing on Cloud",
                stringify!($call)
            );
        }};
    }

    #[test]
    fn the_api_version_follows_the_auth_mode() {
        let cloud = AtlassianClient::new("https://example.atlassian.net/", "a@b.c", "t").unwrap();
        assert_eq!(cloud.jira_api_path("field"), "/rest/api/3/field");
        assert_eq!(
            cloud.jira_api_url("issue/PROJ-1"),
            "https://example.atlassian.net/rest/api/3/issue/PROJ-1"
        );
        assert!(cloud
            .require_jira_cloud("Anything", ServerDcGap::CloudOnly)
            .is_ok());

        let server = AtlassianClient::with_auth(
            "https://jira.example.com",
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        assert_eq!(server.jira_api_path("field"), "/rest/api/2/field");
        assert_eq!(
            server.jira_api_url("issue/PROJ-1"),
            "https://jira.example.com/rest/api/2/issue/PROJ-1"
        );
    }

    #[test]
    fn the_refusal_names_the_call_and_the_reason() {
        let server = AtlassianClient::with_auth(
            "https://jira.example.com",
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        for (gap, reason) in [
            (ServerDcGap::RichText, "rich text as ADF"),
            (ServerDcGap::CloudOnly, "only Jira Cloud serves"),
            (
                ServerDcGap::CloudOnlyField,
                "only Jira Cloud lets an issue edit set",
            ),
            (ServerDcGap::AccountIds, "by account ID"),
            (ServerDcGap::GroupIds, "names a group by ID"),
            (ServerDcGap::ShareLists, "one share at a time"),
            (ServerDcGap::ProjectAdmin, "no project trash"),
            (ServerDcGap::Archiving, "requests of other shapes"),
        ] {
            let err = server
                .require_jira_cloud("Reading a Jira thing", gap)
                .unwrap_err();
            let message = err.to_string();
            assert!(
                message.starts_with(
                    "Reading a Jira thing is not supported on Jira Server/Data Center yet: "
                ),
                "{message}"
            );
            assert!(message.contains(reason), "{message}");
            assert!(message.contains("nothing was sent"), "{message}");
            assert!(
                message.contains("\"Jira Server and Data Center\""),
                "{message}"
            );
            assert_eq!(
                err.downcast_ref::<ServerDcUnsupported>(),
                Some(&ServerDcUnsupported {
                    what: "Reading a Jira thing",
                    gap
                })
            );
        }
    }

    #[test]
    fn contains_adf_finds_a_document_at_any_depth() {
        let doc = serde_json::json!({"type": "doc", "version": 1, "content": []});
        assert!(contains_adf(&doc));
        assert!(contains_adf(&serde_json::json!({"value": &doc})));
        assert!(contains_adf(&serde_json::json!([{"a": [doc]}])));
        for plain in [
            serde_json::json!("text"),
            serde_json::json!({"name": "Fixed"}),
            serde_json::json!([{"type": "paragraph"}]),
            serde_json::json!(null),
        ] {
            assert!(!contains_adf(&plain), "{plain}");
        }
    }

    #[test]
    fn names_account_id_finds_a_user_at_any_depth() {
        let user = serde_json::json!({"accountId": "abc1"});
        assert!(names_account_id(&user));
        assert!(names_account_id(&serde_json::json!([&user])));
        assert!(names_account_id(
            &serde_json::json!({"set": [{"user": user}]})
        ));
        for plain in [
            serde_json::json!("abc1"),
            serde_json::json!({"name": "Fixed"}),
            serde_json::json!([{"value": "High"}]),
            serde_json::json!(null),
        ] {
            assert!(!names_account_id(&plain), "{plain}");
        }
    }

    #[tokio::test]
    async fn issue_calls_route_by_auth_mode() {
        let s = MockServer::start().await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let files = [file.path().to_path_buf()];
        let options = WorklogWriteOptions::default();
        let mut resolution = BTreeMap::new();
        resolution.insert(
            "resolution".to_string(),
            serde_json::json!({"name": "Fixed"}),
        );

        routes!(
            s,
            |c| c.get_editmeta("PROJ-1"),
            "GET",
            "issue/PROJ-1/editmeta"
        );
        routes!(
            s,
            |c| c.get_issue_edit_meta("PROJ-1"),
            "GET",
            "issue/PROJ-1/editmeta"
        );
        routes!(
            s,
            |c| c.get_issue_id("PROJ-1"),
            "GET",
            "issue/PROJ-1?fields="
        );
        routes!(
            s,
            |c| c.get_issue_subtasks("PROJ-1"),
            "GET",
            "issue/PROJ-1?fields=summary,subtasks"
        );
        routes!(
            s,
            |c| c.get_issue_labels("PROJ-1"),
            "GET",
            "issue/PROJ-1?fields=labels"
        );
        routes!(
            s,
            |c| c.modify_issue_labels("PROJ-1", &["a".to_string()], &[]),
            "PUT",
            "issue/PROJ-1"
        );
        routes!(
            s,
            |c| c.delete_issue("PROJ-1", false),
            "DELETE",
            "issue/PROJ-1"
        );
        routes!(
            s,
            |c| c.delete_comment("PROJ-1", "10"),
            "DELETE",
            "issue/PROJ-1/comment/10"
        );
        routes!(
            s,
            |c| c.add_worklog("PROJ-1", "1h", None, None, &options),
            "POST",
            "issue/PROJ-1/worklog"
        );
        // An empty comment is no comment.
        routes!(
            s,
            |c| c.add_worklog(
                "PROJ-1",
                "1h",
                None,
                Some(&markdown_to_validated_adf("").unwrap()),
                &options
            ),
            "POST",
            "issue/PROJ-1/worklog"
        );
        // A start time without an offset reads the profile's time zone.
        routes!(
            s,
            |c| c.add_worklog("PROJ-1", "1h", Some("2026-11-29T09:00:00"), None, &options),
            "GET",
            "myself"
        );
        routes!(
            s,
            |c| c.update_worklog("PROJ-1", "20", Some("2h"), None, None, &options),
            "PUT",
            "issue/PROJ-1/worklog/20"
        );
        routes!(
            s,
            |c| c.delete_worklog("PROJ-1", "20", &options),
            "DELETE",
            "issue/PROJ-1/worklog/20"
        );
        routes!(
            s,
            |c| c.get_transitions("PROJ-1"),
            "GET",
            "issue/PROJ-1/transitions"
        );
        routes!(
            s,
            |c| c.get_transitions_with_fields("PROJ-1"),
            "GET",
            "issue/PROJ-1/transitions?expand=transitions.fields"
        );
        routes!(
            s,
            |c| c.get_transitions_with_screen_fields("PROJ-1"),
            "GET",
            "issue/PROJ-1/transitions?expand=transitions.fields"
        );
        routes!(
            s,
            |c| c.do_transition_with_fields("PROJ-1", "31", &resolution, None, None),
            "POST",
            "issue/PROJ-1/transitions"
        );
        routes!(
            s,
            |c| c.get_issue_links("PROJ-1"),
            "GET",
            "issue/PROJ-1?fields=issuelinks"
        );
        routes!(
            s,
            |c| c.get_remote_issue_links("PROJ-1"),
            "GET",
            "issue/PROJ-1/remotelink"
        );
        routes!(
            s,
            |c| c.create_remote_issue_link("PROJ-1", "https://example.com", "t", None, None, None),
            "POST",
            "issue/PROJ-1/remotelink"
        );
        routes!(
            s,
            |c| c.delete_remote_issue_link("PROJ-1", "30"),
            "DELETE",
            "issue/PROJ-1/remotelink/30"
        );
        routes!(s, |c| c.get_link_types(), "GET", "issueLinkType");
        routes!(
            s,
            |c| c.create_issue_link("Blocks", "PROJ-1", "PROJ-2"),
            "POST",
            "issueLink"
        );
        routes!(s, |c| c.remove_issue_link("40"), "DELETE", "issueLink/40");
        routes!(
            s,
            |c| c.get_attachments("PROJ-1"),
            "GET",
            "issue/PROJ-1?fields=attachment"
        );
        routes!(
            s,
            |c| c.upload_attachments("PROJ-1", &files),
            "POST",
            "issue/PROJ-1/attachments"
        );
        routes!(s, |c| c.delete_attachment("50"), "DELETE", "attachment/50");
        routes!(s, |c| c.get_votes("PROJ-1"), "GET", "issue/PROJ-1/votes");
        routes!(s, |c| c.add_vote("PROJ-1"), "POST", "issue/PROJ-1/votes");
        routes!(
            s,
            |c| c.remove_vote("PROJ-1"),
            "DELETE",
            "issue/PROJ-1/votes"
        );
    }

    #[tokio::test]
    async fn project_field_version_and_component_calls_route_by_auth_mode() {
        let s = MockServer::start().await;

        routes!(
            s,
            |c| c.get_project("PROJ"),
            "GET",
            "project/PROJ?expand=description,lead,issueTypes"
        );
        routes!(
            s,
            |c| c.get_project_statuses("PROJ"),
            "GET",
            "project/PROJ/statuses"
        );
        routes!(
            s,
            |c| c.get_project_all_issue_types("PROJ"),
            "GET",
            "project/PROJ"
        );
        routes!(
            s,
            |c| c.get_project_issue_types("PROJ"),
            "GET",
            "issue/createmeta/PROJ/issuetypes?startAt=0&maxResults=100"
        );
        routes!(
            s,
            |c| c.get_project_create_meta("PROJ", "Task"),
            "GET",
            "issue/createmeta/PROJ/issuetypes?startAt=0&maxResults=100"
        );
        routes!(s, |c| c.get_fields(), "GET", "field");
        routes!(
            s,
            |c| c.get_project_versions("PROJ", None, None),
            "GET",
            "project/PROJ/versions"
        );
        routes!(
            s,
            |c| c.create_project_version("PROJ", "1.0", None, None, None, false, false),
            "POST",
            "version"
        );
        routes!(
            s,
            |c| c.update_project_version("100", Some("1.1"), None, None, None, None, None),
            "PUT",
            "version/100"
        );
        routes!(
            s,
            |c| c.get_version_unresolved_count("100"),
            "GET",
            "version/100/unresolvedIssueCount"
        );
        routes!(
            s,
            |c| c.merge_project_version("100", "101"),
            "PUT",
            "version/100/mergeto/101"
        );
        routes!(
            s,
            |c| c.get_project_components("PROJ"),
            "GET",
            "project/PROJ/components"
        );
        routes!(
            s,
            |c| c.create_component("PROJ", "Backend", None),
            "POST",
            "component"
        );
        routes!(
            s,
            |c| c.update_component("200", Some("Frontend"), None),
            "PUT",
            "component/200"
        );
        routes!(
            s,
            |c| c.delete_component("200", Some("201")),
            "DELETE",
            "component/200?moveIssuesTo=201"
        );
    }

    /// Server and Data Center answer a worklog write with its comment as wiki
    /// markup, which is left out rather than reported as unreadable ADF.
    #[tokio::test]
    async fn a_worklog_written_with_a_pat_reports_no_wiki_comment() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let s = MockServer::start().await;
        let entry = serde_json::json!({
            "id": "20",
            "timeSpent": "1h",
            "timeSpentSeconds": 3600,
            "started": "2026-11-29T09:00:00.000+0000",
            "comment": "did *stuff*"
        });
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(201).set_body_json(&entry))
            .mount(&s)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/worklog/20"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&entry))
            .mount(&s)
            .await;
        let client = pat(&s);
        let options = WorklogWriteOptions::default();
        for worklog in [
            client
                .add_worklog("PROJ-1", "1h", None, None, &options)
                .await
                .unwrap(),
            client
                .update_worklog("PROJ-1", "20", Some("1h"), None, None, &options)
                .await
                .unwrap(),
        ] {
            assert_eq!(worklog.id, "20");
            assert_eq!(worklog.comment, None);
            assert_eq!(worklog.comment_unrendered, None);
        }
    }

    /// Answers the three reads of version 100's details on either API
    /// version.
    async fn mount_version_details(server: &MockServer) {
        use wiremock::matchers::path_regex;
        use wiremock::{Mock, ResponseTemplate};
        for (suffix, body) in [
            ("", serde_json::json!({"id": "100", "name": "1.0"})),
            (
                "/relatedIssueCounts",
                serde_json::json!({"issuesFixedCount": 0, "issuesAffectedCount": 0}),
            ),
            (
                "/unresolvedIssueCount",
                serde_json::json!({"issuesUnresolvedCount": 0}),
            ),
        ] {
            Mock::given(path_regex(format!("^/rest/api/[23]/version/100{suffix}$")))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(server)
                .await;
        }
    }

    /// The three concurrent reads of a version's details all go to the API
    /// version in use. They are answered, since a failed one would cancel the
    /// others before they are sent.
    #[tokio::test]
    async fn version_details_read_the_api_version_in_use() {
        let s = MockServer::start().await;
        for (client, version) in [(cloud(&s), 3), (pat(&s), 2)] {
            s.reset().await;
            mount_version_details(&s).await;
            client.get_project_version_details("100").await.unwrap();
            let mut paths = sent(&s).await;
            paths.sort();
            assert_eq!(
                paths,
                [
                    format!("GET /rest/api/{version}/version/100"),
                    format!("GET /rest/api/{version}/version/100/relatedIssueCounts"),
                    format!("GET /rest/api/{version}/version/100/unresolvedIssueCount"),
                ]
            );
        }
    }

    #[tokio::test]
    async fn version_delete_keeps_each_deployment_form_on_its_api_version() {
        let s = MockServer::start().await;
        let _ = cloud(&s)
            .delete_project_version("100", Some("101"), None, &[])
            .await;
        assert_eq!(
            sent(&s).await,
            ["POST /rest/api/3/version/100/removeAndSwap"]
        );
        s.reset().await;
        let _ = pat(&s)
            .delete_project_version("100", Some("101"), None, &[])
            .await;
        assert_eq!(
            sent(&s).await,
            ["DELETE /rest/api/2/version/100?moveFixIssuesTo=101"]
        );
    }

    #[tokio::test]
    async fn filter_calls_route_by_auth_mode() {
        let s = MockServer::start().await;
        let rename = FilterUpdate {
            name: Some("Renamed".to_string()),
            ..FilterUpdate::default()
        };

        routes!(s, |c| c.get_filter("300"), "GET", "filter/300");
        routes!(
            s,
            |c| c.get_filters(&FilterListScope::Favourite, 0),
            "GET",
            "filter/favourite"
        );
        routes!(
            s,
            |c| c.create_filter("F", "project = PROJ", None, true, &[], &[]),
            "POST",
            "filter"
        );
        routes!(s, |c| c.update_filter("300", &rename), "PUT", "filter/300");
        routes!(s, |c| c.delete_filter("300"), "DELETE", "filter/300");
        routes!(
            s,
            |c| c.get_default_share_scope(),
            "GET",
            "filter/defaultShareScope"
        );
        routes!(
            s,
            |c| c.set_default_share_scope(ShareScope::Private),
            "PUT",
            "filter/defaultShareScope"
        );
    }

    #[tokio::test]
    async fn rich_text_calls_are_refused_with_a_pat() {
        let s = MockServer::start().await;
        let body = adf();
        let options = WorklogWriteOptions::default();
        let none = BTreeMap::new();
        let mut adf_field = BTreeMap::new();
        adf_field.insert(
            "customfield_10010".to_string(),
            serde_json::to_value(adf()).unwrap(),
        );
        let gap = ServerDcGap::RichText;

        refused!(s, |c| c.get_issue("PROJ-1"), gap);
        refused!(
            s,
            |c| c.get_issue_raw_fields("PROJ-1", &["environment"]),
            gap
        );
        refused!(s, |c| c.get_issue_field_value("PROJ-1", "environment"), gap);
        refused!(s, |c| c.update_issue("PROJ-1", &body, None), gap);
        refused!(
            s,
            |c| c.update_issue_with_custom_fields("PROJ-1", None, Some("S"), &none),
            gap
        );
        refused!(
            s,
            |c| c.create_issue("PROJ", "Task", "S", Some(&body), &[]),
            gap
        );
        refused!(s, |c| c.get_comments("PROJ-1", 1), gap);
        refused!(s, |c| c.get_comment("PROJ-1", "10"), gap);
        refused!(s, |c| c.get_newest_comments("PROJ-1", 1), gap);
        refused!(s, |c| c.add_comment("PROJ-1", &body, None), gap);
        refused!(
            s,
            |c| c.create_issue_link_with_comment("Blocks", "PROJ-1", "PROJ-2", &body),
            gap
        );
        refused!(s, |c| c.update_comment("PROJ-1", "10", &body, None), gap);
        refused!(s, |c| c.get_worklogs("PROJ-1", 1), gap);
        refused!(s, |c| c.get_worklogs_in_window("PROJ-1", None, None), gap);
        refused!(
            s,
            |c| c.get_timesheet(&crate::atlassian::jira_timesheet::TimesheetQuery::new(
                jiff::civil::date(2026, 4, 1)
            )),
            gap
        );
        refused!(
            s,
            |c| c.add_worklog("PROJ-1", "1h", None, Some(&body), &options),
            gap
        );
        refused!(
            s,
            |c| c.update_worklog("PROJ-1", "20", None, None, Some(&body), &options),
            gap
        );
        refused!(
            s,
            |c| c.do_transition_with_fields("PROJ-1", "31", &none, Some(&body), None),
            gap
        );
        refused!(
            s,
            |c| c.do_transition_with_fields("PROJ-1", "31", &adf_field, None, None),
            gap
        );
    }

    #[tokio::test]
    async fn cloud_only_and_differently_shaped_calls_are_refused_with_a_pat() {
        let s = MockServer::start().await;
        let gap = ServerDcGap::CloudOnly;
        let keys = ["PROJ-1".to_string()];

        refused!(s, |c| c.get_field_contexts("customfield_10010"), gap);
        refused!(
            s,
            |c| c.get_epic_hierarchy(
                &crate::atlassian::jira_epic::EpicTarget::Keys(keys.to_vec()),
                &crate::atlassian::jira_epic::EpicProgressOptions::default(),
            ),
            gap
        );
        refused!(s, |c| c.list_labels(None, 50), gap);
        refused!(
            s,
            |c| c.pick_issues(&crate::atlassian::jira_picker::IssuePickerOptions::default()),
            gap
        );
        refused!(s, |c| c.get_field_options("customfield_10010", None), gap);
        refused!(
            s,
            |c| c.get_field_options("customfield_10010", Some("1")),
            gap
        );
        refused!(s, |c| c.get_filters(&FilterListScope::Mine, 0), gap);
        refused!(
            s,
            |c| c.get_filters(
                &FilterListScope::Search {
                    name: None,
                    owner_account_id: None
                },
                0
            ),
            gap
        );
        refused!(
            s,
            |c| c.submit_bulk_operation(BulkOperation::Watch, &serde_json::json!({})),
            gap
        );
        refused!(s, |c| c.bulk_delete_subtasks(&keys, false), gap);
        refused!(s, |c| c.bulk_task_progress("1"), gap);
        refused!(s, |c| c.bulk_transitions(&keys), gap);
        refused!(s, |c| c.bulk_editable_fields(&keys, None), gap);
        refused!(s, |c| c.issue_statuses(&keys), gap);
        refused!(
            s,
            |c| crate::atlassian::jira_bulk::resolve_issue_selection(
                c,
                &[],
                Some("project = PROJ")
            ),
            gap
        );
        refused!(
            s,
            |c| c.get_my_permissions(
                &crate::atlassian::jira_permissions::JiraPermissionTarget::Global,
                &[]
            ),
            gap
        );
        refused!(
            s,
            |c| crate::atlassian::activity::fetch_activity(
                c,
                &crate::atlassian::activity::ActivityOptions {
                    since: None,
                    until: None,
                    sources: &[],
                    account_id: None,
                    project: None,
                    space: None,
                    limit: 10,
                }
            ),
            gap
        );
        refused!(s, |c| c.get_version_related_work("10000"), gap);
        refused!(
            s,
            |c| c.get_version_release_notes(
                "10000",
                crate::atlassian::jira_release_notes::ReleaseNotesOptions::default()
            ),
            gap
        );
        refused!(
            s,
            |c| c.get_time_in_status(
                &crate::atlassian::jira_time_in_status::TimeInStatusSelection::Keys(keys.to_vec()),
                &crate::atlassian::jira_time_in_status::TimeInStatusOptions::default(),
            ),
            gap
        );

        let gap = ServerDcGap::CloudOnlyField;
        refused!(s, |c| c.set_issue_parent("PROJ-1", "PROJ-2"), gap);
        refused!(s, |c| c.remove_issue_parent("PROJ-1"), gap);
    }

    /// A frontmatter `assignee:` is looked up on both deployments (issue
    /// #986), by user name on Server and Data Center.
    #[tokio::test]
    async fn an_assignee_is_looked_up_by_user_name_with_a_pat() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("username", "Fred"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"name": "fred", "displayName": "Fred", "active": true}
            ])))
            .mount(&s)
            .await;
        let scope = AssignableScope::Issue("PROJ-1".to_string());
        let id = crate::atlassian::jira_write::resolve_assignee(&pat(&s), "Fred", &scope, "")
            .await
            .unwrap();
        assert_eq!(id, "fred");
        assert_eq!(
            sent(&s).await,
            ["GET /rest/api/2/user/assignable/search?issueKey=PROJ-1&username=Fred&startAt=0&maxResults=100"]
        );
    }

    /// What no Server/Data Center form has yet that names users: a
    /// transition field given as a Cloud account ID.
    #[tokio::test]
    async fn a_transition_field_naming_an_account_id_is_refused_with_a_pat() {
        let s = MockServer::start().await;
        let gap = ServerDcGap::AccountIds;
        // A transition that sets a user field by account ID (issue #374).
        for user in [
            serde_json::json!({"accountId": "abc1"}),
            serde_json::json!([{"accountId": "abc1"}]),
        ] {
            let fields = BTreeMap::from([("customfield_20".to_string(), user)]);
            refused!(
                s,
                |c| c.do_transition_with_fields("PROJ-1", "31", &fields, None, None),
                gap
            );
        }
    }

    /// A filter's whole share or editor list, and a group named by ID, have
    /// no Server/Data Center form.
    #[tokio::test]
    async fn share_lists_and_group_ids_are_refused_with_a_pat() {
        let s = MockServer::start().await;
        let group = FilterShareSpec::Group("team".to_string());
        let gap = ServerDcGap::ShareLists;
        refused!(
            s,
            |c| c.create_filter(
                "F",
                "project = PROJ",
                None,
                false,
                std::slice::from_ref(&group),
                &[]
            ),
            gap
        );
        refused!(
            s,
            |c| c.create_filter(
                "F",
                "project = PROJ",
                None,
                false,
                &[],
                std::slice::from_ref(&group)
            ),
            gap
        );
        for update in [
            FilterUpdate {
                share_permissions: Some(vec![]),
                ..FilterUpdate::default()
            },
            FilterUpdate {
                edit_permissions: Some(vec![group.clone()]),
                ..FilterUpdate::default()
            },
        ] {
            refused!(s, |c| c.update_filter("300", &update), gap);
        }

        let group_id = FilterShareSpec::GroupId("abc-123".to_string());
        let gap = ServerDcGap::GroupIds;
        refused!(s, |c| c.add_filter_share_permission("300", &group_id), gap);
        refused!(s, |c| c.add_filter_edit_permission("300", &group_id), gap);
    }

    /// Runs `$call` with `$c` bound to a Cloud client and then to a PAT
    /// client, against a server that answers 404 to everything. It must send
    /// `$method /rest/api/3/$path` (whatever its query) with the first and
    /// `$method /rest/api/2/$path` with the second, and nothing to the other
    /// version: the user calls name users differently in the query.
    macro_rules! routes_path {
        ($server:ident, |$c:ident| $call:expr, $method:literal, $path:expr) => {{
            for (client, version) in [(cloud(&$server), 3), (pat(&$server), 2)] {
                $server.reset().await;
                let $c = &client;
                let _ = $call.await;
                let sent = sent(&$server).await;
                let expected = format!("{} /rest/api/{version}/{}", $method, $path);
                assert!(
                    sent.iter()
                        .any(|r| r.split('?').next() == Some(expected.as_str())),
                    "{}: wanted {expected}, sent {sent:?}",
                    stringify!($call)
                );
                let other = format!("/rest/api/{}/", 5 - version);
                assert!(
                    !sent.iter().any(|r| r.contains(&other)),
                    "{}: {sent:?}",
                    stringify!($call)
                );
            }
        }};
    }

    #[tokio::test]
    async fn user_watcher_and_share_calls_route_by_auth_mode() {
        let s = MockServer::start().await;
        let group = FilterShareSpec::Group("team".to_string());
        let issue = AssignableScope::Issue("PROJ-1".to_string());

        routes_path!(s, |c| c.get_myself(), "GET", "myself");
        routes_path!(s, |c| c.search_jira_users("al", 1), "GET", "user/search");
        routes_path!(
            s,
            |c| c.search_assignable_jira_users(&issue, None, None, 1),
            "GET",
            "user/assignable/search"
        );
        routes_path!(s, |c| c.get_jira_user("abc"), "GET", "user");
        routes_path!(
            s,
            |c| c.get_jira_users(&["0123456789abcdef01234567".to_string()]),
            "GET",
            "user"
        );
        routes_path!(
            s,
            |c| c.get_watchers("PROJ-1"),
            "GET",
            "issue/PROJ-1/watchers"
        );
        routes_path!(
            s,
            |c| c.add_watcher("PROJ-1", "abc"),
            "POST",
            "issue/PROJ-1/watchers"
        );
        routes_path!(
            s,
            |c| c.remove_watcher("PROJ-1", "abc"),
            "DELETE",
            "issue/PROJ-1/watchers"
        );
        routes!(
            s,
            |c| c.get_filter_share_permissions("300"),
            "GET",
            "filter/300/permission"
        );
        routes!(
            s,
            |c| c.add_filter_share_permission("300", &group),
            "POST",
            "filter/300/permission"
        );
        routes!(
            s,
            |c| c.delete_filter_share_permission("300", "1"),
            "DELETE",
            "filter/300/permission/1"
        );
        routes_path!(s, |c| c.get_priorities(Some("PROJ")), "GET", "project/PROJ");
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn mcp_link_previews_name_the_api_version_in_use() {
        use crate::mcp::jira_tools::{
            link_create_yaml, link_parent_yaml, link_remote_create_yaml, link_remote_delete_yaml,
            link_remove_yaml,
        };
        let s = MockServer::start().await;
        // The removals' dry runs read the link to name it
        // (rust-works/jiraiya#490), from the same API version.
        for version in [3, 2] {
            for (route, body) in [
                (
                    format!("/rest/api/{version}/issueLink/40"),
                    serde_json::json!({"id": "40"}),
                ),
                (
                    format!("/rest/api/{version}/issue/PROJ-1/remotelink/30"),
                    serde_json::json!({"id": 30}),
                ),
            ] {
                crate::test_support::mount_delete_target(&s, &route, body).await;
            }
        }
        for (client, version) in [(cloud(&s), 3), (pat(&s), 2)] {
            let api = format!("path: /rest/api/{version}/");
            let previews = [
                (
                    link_remove_yaml(&client, "40", false, true).await.unwrap(),
                    "issueLink/40",
                ),
                (
                    link_create_yaml(&client, "Blocks", "PROJ-1", "PROJ-2", None, true)
                        .await
                        .unwrap(),
                    "issueLink",
                ),
                (
                    link_remote_create_yaml(
                        &client,
                        "PROJ-1",
                        "https://example.com",
                        "t",
                        None,
                        None,
                        None,
                        None,
                        true,
                    )
                    .await
                    .unwrap(),
                    "issue/PROJ-1/remotelink",
                ),
                (
                    link_remote_delete_yaml(&client, "PROJ-1", "30", false, true)
                        .await
                        .unwrap(),
                    "issue/PROJ-1/remotelink/30",
                ),
            ];
            for (yaml, path) in previews {
                assert!(yaml.contains(&format!("{api}{path}\n")), "{yaml}");
            }
        }
        // Server and Data Center do not let an issue edit set the parent.
        crate::test_support::mount_issue_place(&s, "PROJ-1", "Task").await;
        crate::test_support::mount_issue_place(&s, "PROJ-2", "Epic").await;
        let yaml = link_parent_yaml(&cloud(&s), Some("PROJ-2"), "PROJ-1", false, true)
            .await
            .unwrap();
        assert!(yaml.contains("path: /rest/api/3/issue/PROJ-1\n"), "{yaml}");
        let err = link_parent_yaml(&pat(&s), Some("PROJ-2"), "PROJ-1", false, true)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<ServerDcUnsupported>().map(|e| e.gap),
            Some(ServerDcGap::CloudOnlyField)
        );
        assert_eq!(
            sent(&s).await,
            [
                "GET /rest/api/3/issueLink/40",
                "GET /rest/api/3/issue/PROJ-1/remotelink/30",
                "GET /rest/api/2/issueLink/40",
                "GET /rest/api/2/issue/PROJ-1/remotelink/30",
                "GET /rest/api/3/issue/PROJ-1?fields=issuetype,project,parent",
                "GET /rest/api/3/issue/PROJ-2?fields=issuetype,project,parent",
            ]
        );
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn an_mcp_bulk_dry_run_is_refused_with_a_pat() {
        use crate::mcp::jira_bulk_tools::{bulk_watch_yaml, BulkWatchParams, Wait};
        let s = MockServer::start().await;
        let params = BulkWatchParams {
            keys: vec!["PROJ-1".to_string()],
            jql: None,
            wait: false,
            dry_run: true,
        };
        let err = bulk_watch_yaml(&pat(&s), BulkOperation::Watch, &params, Wait::default())
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<ServerDcUnsupported>().map(|e| e.gap),
            Some(ServerDcGap::CloudOnly)
        );
        assert!(sent(&s).await.is_empty());
        crate::test_support::mount_named_keys(&s).await;
        let yaml = bulk_watch_yaml(&cloud(&s), BulkOperation::Watch, &params, Wait::default())
            .await
            .unwrap();
        assert!(yaml.contains("/rest/api/3/bulk/issues/watch"), "{yaml}");
        // Only the read of the issues named: the dry run submits nothing.
        assert_eq!(sent(&s).await, ["POST /rest/api/3/issue/bulkfetch"]);
    }

    #[tokio::test]
    async fn a_transition_comment_is_refused_before_the_transition_with_a_pat() {
        use crate::cli::atlassian::jira::transition::TransitionComment;
        use crate::cli::atlassian::jira::visibility::Caller;
        let s = MockServer::start().await;
        let comment = TransitionComment::new(Some("Done"), None, Caller::Cli).unwrap();
        for on_screen in [false, true] {
            let err = TransitionComment::before(comment.as_ref(), &pat(&s), "PROJ-1", on_screen)
                .await
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<ServerDcUnsupported>(),
                Some(&ServerDcUnsupported {
                    what: "A transition comment",
                    gap: ServerDcGap::RichText
                })
            );
        }
        // Without a comment there is nothing to refuse.
        assert!(TransitionComment::before(None, &pat(&s), "PROJ-1", false)
            .await
            .is_ok());
        assert!(sent(&s).await.is_empty());
    }

    #[tokio::test]
    async fn a_notification_routes_whoever_it_names() {
        use crate::atlassian::jira_notify::{JiraNotification, NotifyRecipients, NotifyRole};
        let s = MockServer::start().await;
        let roles = [NotifyRole::Reporter, NotifyRole::Watchers];
        let groups = ["devs".to_string()];
        let to_people = NotifyRecipients::new(&roles, &[], &groups);
        let people = JiraNotification::from_jfm("s", "b", to_people).unwrap();
        routes!(
            s,
            |c| c.notify_issue("PROJ-1", &people),
            "POST",
            "issue/PROJ-1/notify"
        );

        // Shaped as an account ID, which Cloud requires; a personal access
        // token takes any name.
        let users = ["123456:00000000-0000-0000-0000-000000000001".to_string()];
        let to_users = NotifyRecipients::new(&[], &users, &[]);
        let named = JiraNotification::from_jfm("s", "b", to_users).unwrap();
        routes!(
            s,
            |c| c.notify_issue("PROJ-1", &named),
            "POST",
            "issue/PROJ-1/notify"
        );
    }
}
