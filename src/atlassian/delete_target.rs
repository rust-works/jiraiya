//! Reads the target of a Jira delete before its dry run or its confirmation
//! prompt (rust-works/jiraiya#490).
//!
//! A dry run that only echoed the ID said "Would delete version 99999." for a
//! version that did not exist, so it could not confirm the right thing was
//! about to go. Each method here reads one kind of target and returns a short
//! description that names it (`version 10001 (1.0)`), for the prompt and the
//! dry run to show. A target Jira does not return fails with an error that
//! says so, before anything is deleted.

use anyhow::Result;
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_types::{WorklogEstimate, WorklogWriteOptions};
use crate::atlassian::request_url::path_segment;
use crate::utils::terminal;

/// Explains a failed read of a delete's target. A 404 means the target does
/// not exist, or the caller may not see it: Jira and Confluence answer both
/// the same way. Other errors are returned unchanged.
pub fn missing_target(err: anyhow::Error, target: &str) -> anyhow::Error {
    missing_target_of(err, target, "deleted")
}

/// [`missing_target`] for a removal that is not a delete: the message says
/// nothing was `done` (`removed`, `revoked`).
pub fn missing_target_of(err: anyhow::Error, target: &str, done: &str) -> anyhow::Error {
    let missing = matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 404, .. })
    );
    if missing {
        err.context(format!(
            "{} does not exist, or you cannot see it, so nothing was {done}",
            capitalised(target)
        ))
    } else {
        err
    }
}

/// `target` with its first character upper-cased, to start a sentence with
/// a description from this module.
pub fn capitalised(target: &str) -> String {
    let mut chars = target.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// An issue as read before its delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueDeleteTarget {
    /// `PROJ-1 (Fix the bug)`.
    pub name: String,
    /// Its sub-tasks, which are deleted with it, when it has any.
    pub subtasks: Option<DeletedSubtasks>,
}

/// The sub-tasks of an issue about to be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedSubtasks {
    /// `2 sub-tasks`.
    pub count: String,
    /// `PROJ-2 (First), PROJ-3 (Second)`.
    pub list: String,
}

/// `target`, naming a worklog, followed by what deleting it with `options`
/// does beyond removing it.
///
/// A `target` that already ends in parentheses takes the effects inside them:
/// `worklog 100 on PROJ-1 (2h, by A User; watchers not emailed)`.
pub fn with_worklog_effects(target: &str, options: &WorklogWriteOptions) -> String {
    with_effects(target, &delete_effects(options))
}

/// `target` followed by `effects` (` (…)` or empty), joining the two pairs of
/// parentheses.
fn with_effects(target: &str, effects: &str) -> String {
    match (target.strip_suffix(')'), effects.strip_prefix(" (")) {
        (Some(open), Some(more)) => format!("{open}; {more}"),
        _ => format!("{target}{effects}"),
    }
}

/// What a worklog delete's options do beyond removing the worklog: ` (…)`, or
/// empty when every option is Jira's default.
fn delete_effects(options: &WorklogWriteOptions) -> String {
    let mut effects = Vec::new();
    match &options.estimate {
        None => {}
        Some(WorklogEstimate::Auto) => {
            effects.push("remaining estimate increased by the time removed".to_string());
        }
        Some(WorklogEstimate::Leave) => {
            effects.push("remaining estimate left unchanged".to_string());
        }
        Some(WorklogEstimate::New(estimate)) => {
            effects.push(format!("remaining estimate set to {estimate}"));
        }
        Some(WorklogEstimate::Manual(amount)) => {
            effects.push(format!("remaining estimate increased by {amount}"));
        }
    }
    if !options.notify_users {
        effects.push("watchers not emailed".to_string());
    }
    if effects.is_empty() {
        String::new()
    } else {
        format!(" ({})", effects.join("; "))
    }
}

/// A string field of `value`, when it is present and not blank.
fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The date part of a Jira timestamp (`2026-11-01T10:00:00.000+0000`).
fn date(timestamp: &str) -> &str {
    timestamp.get(..10).unwrap_or(timestamp)
}

/// `target (details)`, leaving out blank details, or `target` alone when
/// there are none. The details come from the site and the result is shown in a
/// prompt, so each is put on one line ([`terminal::line()`]).
fn named(target: &str, details: &[String]) -> String {
    let details: Vec<String> = details
        .iter()
        .map(|d| terminal::line(d).trim().to_string())
        .filter(|d| !d.is_empty())
        .collect();
    if details.is_empty() {
        target.to_string()
    } else {
        format!("{target} ({})", details.join(", "))
    }
}

/// `by NAME` and the date of `timestamp_field`, for a comment or worklog.
fn authored(value: &Value, timestamp_field: &str, prefix: &str) -> Vec<String> {
    let mut details = Vec::new();
    if let Some(author) = text(value, "/author/displayName") {
        details.push(format!("by {author}"));
    }
    if let Some(when) = text(value, timestamp_field) {
        details.push(format!("{prefix}{}", date(when)));
    }
    details
}

impl AtlassianClient {
    /// Reads `url` as JSON, explaining a 404 as a missing `target`.
    async fn read_delete_target(&self, url: &str, target: &str) -> Result<Value> {
        self.read_target(url, target, "deleted").await
    }

    /// [`Self::read_delete_target`] for a removal that says nothing was
    /// `done`.
    async fn read_target(&self, url: &str, target: &str, done: &str) -> Result<Value> {
        let response = self.get_json(url).await?;
        let response = Self::ensure_success(response)
            .await
            .map_err(|err| missing_target_of(err, target, done))?;
        Self::parse_json(response, "Failed to parse the item to delete").await
    }

    /// Names project version `version_id`: `version 10001 (1.0)`.
    ///
    /// `GET /rest/api/3/version/{id}`.
    pub async fn version_delete_target(&self, version_id: &str) -> Result<String> {
        let target = format!("version {version_id}");
        let url = self.jira_api_url(&format!(
            "version/{}",
            path_segment("version ID", version_id)?
        ));
        let version = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = text(&version, "/name")
            .map(str::to_string)
            .into_iter()
            .collect();
        Ok(named(&target, &details))
    }

    /// Names component `component_id`: `component 10001 (Backend in PROJ)`.
    ///
    /// `GET /rest/api/3/component/{id}`.
    pub async fn component_delete_target(&self, component_id: &str) -> Result<String> {
        let target = format!("component {component_id}");
        let url = self.jira_api_url(&format!(
            "component/{}",
            path_segment("component ID", component_id)?
        ));
        let component = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = match (text(&component, "/name"), text(&component, "/project")) {
            (Some(name), Some(project)) => vec![format!("{name} in {project}")],
            (Some(name), None) => vec![name.to_string()],
            _ => Vec::new(),
        };
        Ok(named(&target, &details))
    }

    /// Names comment `comment_id` on issue `key`:
    /// `comment 10001 on PROJ-1 (by A User, 2026-11-01)`.
    ///
    /// `GET /rest/api/3/issue/{key}/comment/{id}`.
    pub async fn comment_delete_target(&self, key: &str, comment_id: &str) -> Result<String> {
        let target = format!("comment {comment_id} on {key}");
        let url = self.jira_api_url(&format!(
            "issue/{}/comment/{}",
            path_segment("issue key", key)?,
            path_segment("comment ID", comment_id)?
        ));
        let comment = self.read_delete_target(&url, &target).await?;
        Ok(named(&target, &authored(&comment, "/created", "")))
    }

    /// Names worklog `worklog_id` on issue `key`:
    /// `worklog 100 on PROJ-1 (2h, by A User, started 2026-11-01)`.
    ///
    /// `GET /rest/api/3/issue/{key}/worklog/{id}`.
    pub async fn worklog_delete_target(&self, key: &str, worklog_id: &str) -> Result<String> {
        let target = format!("worklog {worklog_id} on {key}");
        let url = self.jira_api_url(&format!(
            "issue/{}/worklog/{}",
            path_segment("issue key", key)?,
            path_segment("worklog ID", worklog_id)?
        ));
        let worklog = self.read_delete_target(&url, &target).await?;
        let mut details: Vec<String> = text(&worklog, "/timeSpent")
            .map(str::to_string)
            .into_iter()
            .collect();
        details.extend(authored(&worklog, "/started", "started "));
        Ok(named(&target, &details))
    }

    /// Names attachment `attachment_id`: `attachment 10001 (report.pdf)`.
    ///
    /// `GET /rest/api/3/attachment/{id}`.
    pub async fn attachment_delete_target(&self, attachment_id: &str) -> Result<String> {
        let target = format!("attachment {attachment_id}");
        let url = self.jira_api_url(&format!(
            "attachment/{}",
            path_segment("attachment ID", attachment_id)?
        ));
        let attachment = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = text(&attachment, "/filename")
            .map(str::to_string)
            .into_iter()
            .collect();
        Ok(named(&target, &details))
    }

    /// Names remote link `link_id` on issue `key`:
    /// `remote link 10010 on PROJ-1 (Design doc)`.
    ///
    /// `GET /rest/api/3/issue/{key}/remotelink/{id}`.
    pub async fn remote_link_delete_target(&self, key: &str, link_id: &str) -> Result<String> {
        let target = format!("remote link {link_id} on {key}");
        let url = self.jira_api_url(&format!(
            "issue/{}/remotelink/{}",
            path_segment("issue key", key)?,
            path_segment("remote link ID", link_id)?
        ));
        let link = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = text(&link, "/object/title")
            .or_else(|| text(&link, "/object/url"))
            .map(str::to_string)
            .into_iter()
            .collect();
        Ok(named(&target, &details))
    }

    /// Names issue link `link_id`: `link 10001 (PROJ-1 blocks PROJ-2)`.
    ///
    /// `GET /rest/api/3/issueLink/{id}`. The inward issue is the one the link
    /// type's outward phrase describes, as `jira link create` takes them.
    pub async fn issue_link_delete_target(&self, link_id: &str) -> Result<String> {
        let target = format!("link {link_id}");
        let url = self.jira_api_url(&format!("issueLink/{}", path_segment("link ID", link_id)?));
        // A link is removed, not deleted, in the commands' own words.
        let link = self.read_target(&url, &target, "removed").await?;
        let inward = text(&link, "/inwardIssue/key");
        let outward = text(&link, "/outwardIssue/key");
        let phrase = text(&link, "/type/outward").or_else(|| text(&link, "/type/name"));
        let details = match (inward, phrase, outward) {
            (Some(inward), Some(phrase), Some(outward)) => {
                vec![format!("{inward} {phrase} {outward}")]
            }
            _ => Vec::new(),
        };
        Ok(named(&target, &details))
    }

    /// Reads issue `key` to name it and the sub-tasks that would go with it.
    /// An issue with sub-tasks is refused without `delete_subtasks`, as Jira
    /// refuses the delete; `allow` says how to set it (`--delete-subtasks`).
    ///
    /// `GET /rest/api/3/issue/{key}?fields=summary,subtasks`.
    pub async fn issue_delete_target(
        &self,
        key: &str,
        delete_subtasks: bool,
        allow: &str,
    ) -> Result<IssueDeleteTarget> {
        let issue = self.get_issue_subtasks(key).await?;
        let name = format!("{key} ({})", terminal::line(&issue.summary));
        let subtasks = (!issue.subtasks.is_empty()).then(|| DeletedSubtasks {
            count: issue.subtask_count(),
            list: terminal::line(&issue.subtask_list()),
        });
        if let Some(subtasks) = subtasks.as_ref().filter(|_| !delete_subtasks) {
            anyhow::bail!(
                "Not deleting {name}: it has {}: {}. Jira refuses to delete an issue with \
                 sub-tasks unless they are deleted with it; pass {allow} to do that",
                subtasks.count,
                subtasks.list
            );
        }
        Ok(IssueDeleteTarget { name, subtasks })
    }

    /// Names saved filter `filter_id`: `filter 10000 (My bugs)`.
    pub async fn filter_delete_target(&self, filter_id: &str) -> Result<String> {
        let target = format!("filter {filter_id}");
        let filter = self
            .get_filter(filter_id)
            .await
            .map_err(|err| missing_target(err, &target))?;
        Ok(named(&target, &[filter.name]))
    }

    /// Names sprint `sprint_id`: `sprint 5 (Sprint 5, closed)`.
    pub async fn sprint_delete_target(&self, sprint_id: u64) -> Result<String> {
        let target = format!("sprint {sprint_id}");
        let sprint = self
            .get_sprint(sprint_id)
            .await
            .map_err(|err| missing_target(err, &target))?;
        Ok(named(&target, &[sprint.name, sprint.state]))
    }

    /// Reads the watchers of issue `key` to name the watcher `user` that a
    /// removal would take off it: `watcher abc123 (A User)`.
    ///
    /// `None` means `user` is not watching the issue, so there is nothing to
    /// remove. When Jira lists only some of the watchers (the caller may not
    /// see them all) it cannot say, and the watcher is named by `user` alone:
    /// the removal itself finds out. A missing issue fails, and so does a
    /// `user` Jira does not know, as the removal does.
    ///
    /// `GET /rest/api/3/issue/{key}/watchers`.
    pub async fn watcher_removal_target(&self, key: &str, user: &str) -> Result<Option<String>> {
        self.require_account_id("The watcher", user)?;
        let list = self
            .get_watchers(key)
            .await
            .map_err(|err| missing_target_of(err, &format!("issue {key}"), "removed"))?;
        let target = format!("watcher {user}");
        match self.watching_in(&list, key, user).await? {
            Some(false) => Ok(None),
            Some(true) => {
                let kind = self.jira_user_id();
                let name = list
                    .watchers
                    .iter()
                    .find(|w| kind.matches(w.id(), user))
                    .map(|w| w.display_name.clone())
                    .filter(|name| name != user);
                Ok(Some(named(&target, &name.into_iter().collect::<Vec<_>>())))
            }
            None => Ok(Some(target)),
        }
    }

    /// Reads the votes on issue `key` and says whether the current user has
    /// voted, so a withdrawal has a vote to take. A missing issue fails, as
    /// does one whose votes cannot be read.
    ///
    /// `GET /rest/api/3/issue/{key}/votes`.
    pub async fn vote_removal_target(&self, key: &str) -> Result<bool> {
        Ok(self.get_votes(key).await?.has_voted)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    /// Answers `GET route` with `body`.
    async fn serve(server: &MockServer, route: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    /// The whole error chain, one message per line.
    fn chain(err: &anyhow::Error) -> String {
        format!("{err:#}")
    }

    #[test]
    fn delete_effects_name_every_non_default_option() {
        let with = |estimate, notify_users| WorklogWriteOptions {
            estimate,
            notify_users,
            visibility: None,
        };
        assert_eq!(delete_effects(&with(None, true)), "");
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::Auto), true)),
            " (remaining estimate increased by the time removed)"
        );
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::Leave), false)),
            " (remaining estimate left unchanged; watchers not emailed)"
        );
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::New("0m".to_string())), true)),
            " (remaining estimate set to 0m)"
        );
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::Manual("1h".to_string())), true)),
            " (remaining estimate increased by 1h)"
        );
        assert_eq!(
            delete_effects(&with(None, false)),
            " (watchers not emailed)"
        );
    }

    #[test]
    fn with_effects_shares_the_targets_parentheses() {
        assert_eq!(
            with_effects("worklog 1 on P-1 (2h)", " (watchers not emailed)"),
            "worklog 1 on P-1 (2h; watchers not emailed)"
        );
        assert_eq!(
            with_effects("worklog 1 on P-1", " (watchers not emailed)"),
            "worklog 1 on P-1 (watchers not emailed)"
        );
        assert_eq!(
            with_effects("worklog 1 on P-1 (2h)", ""),
            "worklog 1 on P-1 (2h)"
        );
    }

    #[tokio::test]
    async fn each_target_is_named_from_what_jira_returns() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/api/3/version/10001",
            serde_json::json!({"id": "10001", "name": "1.0"}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/component/10002",
            serde_json::json!({"id": "10002", "name": "Backend", "project": "PROJ"}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/comment/10003",
            serde_json::json!({
                "id": "10003",
                "author": {"displayName": "A User"},
                "created": "2026-11-01T10:00:00.000+0000"
            }),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/worklog/100",
            serde_json::json!({
                "id": "100",
                "timeSpent": "2h",
                "author": {"displayName": "A User"},
                "started": "2026-11-02T09:00:00.000+0000"
            }),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/attachment/10004",
            serde_json::json!({"id": "10004", "filename": "report.pdf"}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/remotelink/10010",
            serde_json::json!({"id": 10010, "object": {"url": "https://example.com", "title": "Design doc"}}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issueLink/10005",
            serde_json::json!({
                "id": "10005",
                "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                "inwardIssue": {"key": "PROJ-1"},
                "outwardIssue": {"key": "PROJ-2"}
            }),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/filter/10000",
            serde_json::json!({"id": "10000", "name": "My bugs", "jql": "assignee = currentUser()"}),
        )
        .await;
        serve(
            &server,
            "/rest/agile/1.0/sprint/5",
            serde_json::json!({"id": 5, "name": "Sprint 5", "state": "closed"}),
        )
        .await;
        let client = mock_client(&server.uri());

        assert_eq!(
            client.version_delete_target("10001").await.unwrap(),
            "version 10001 (1.0)"
        );
        assert_eq!(
            client.component_delete_target("10002").await.unwrap(),
            "component 10002 (Backend in PROJ)"
        );
        assert_eq!(
            client
                .comment_delete_target("PROJ-1", "10003")
                .await
                .unwrap(),
            "comment 10003 on PROJ-1 (by A User, 2026-11-01)"
        );
        assert_eq!(
            client.worklog_delete_target("PROJ-1", "100").await.unwrap(),
            "worklog 100 on PROJ-1 (2h, by A User, started 2026-11-02)"
        );
        assert_eq!(
            client.attachment_delete_target("10004").await.unwrap(),
            "attachment 10004 (report.pdf)"
        );
        assert_eq!(
            client
                .remote_link_delete_target("PROJ-1", "10010")
                .await
                .unwrap(),
            "remote link 10010 on PROJ-1 (Design doc)"
        );
        assert_eq!(
            client.issue_link_delete_target("10005").await.unwrap(),
            "link 10005 (PROJ-1 blocks PROJ-2)"
        );
        assert_eq!(
            client.filter_delete_target("10000").await.unwrap(),
            "filter 10000 (My bugs)"
        );
        assert_eq!(
            client.sprint_delete_target(5).await.unwrap(),
            "sprint 5 (Sprint 5, closed)"
        );
    }

    /// What Jira leaves out is left out of the name, rather than failing.
    #[tokio::test]
    async fn a_target_without_details_is_named_by_its_id() {
        let server = MockServer::start().await;
        let bare = serde_json::json!({"id": "1"});
        for route in [
            "/rest/api/3/version/1",
            "/rest/api/3/component/1",
            "/rest/api/3/issue/PROJ-1/comment/1",
            "/rest/api/3/issue/PROJ-1/worklog/1",
            "/rest/api/3/attachment/1",
            "/rest/api/3/issue/PROJ-1/remotelink/1",
            "/rest/api/3/issueLink/1",
        ] {
            serve(&server, route, bare.clone()).await;
        }
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/remotelink/2",
            serde_json::json!({"id": 2, "object": {"url": "https://example.com/x"}}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/component/2",
            serde_json::json!({"id": "2", "name": "Backend"}),
        )
        .await;
        let client = mock_client(&server.uri());

        assert_eq!(
            client.version_delete_target("1").await.unwrap(),
            "version 1"
        );
        assert_eq!(
            client.component_delete_target("1").await.unwrap(),
            "component 1"
        );
        assert_eq!(
            client.comment_delete_target("PROJ-1", "1").await.unwrap(),
            "comment 1 on PROJ-1"
        );
        assert_eq!(
            client.worklog_delete_target("PROJ-1", "1").await.unwrap(),
            "worklog 1 on PROJ-1"
        );
        assert_eq!(
            client.attachment_delete_target("1").await.unwrap(),
            "attachment 1"
        );
        assert_eq!(
            client
                .remote_link_delete_target("PROJ-1", "1")
                .await
                .unwrap(),
            "remote link 1 on PROJ-1"
        );
        assert_eq!(
            client.issue_link_delete_target("1").await.unwrap(),
            "link 1"
        );
        assert_eq!(
            client
                .remote_link_delete_target("PROJ-1", "2")
                .await
                .unwrap(),
            "remote link 2 on PROJ-1 (https://example.com/x)"
        );
        assert_eq!(
            client.component_delete_target("2").await.unwrap(),
            "component 2 (Backend)"
        );
    }

    #[tokio::test]
    async fn a_missing_target_says_it_does_not_exist() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"errorMessages": ["Not here"]})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let cases = [
            (
                client.version_delete_target("99999").await,
                "Version 99999 does not exist",
            ),
            (
                client.component_delete_target("99999").await,
                "Component 99999 does not exist",
            ),
            (
                client.comment_delete_target("PROJ-1", "99999").await,
                "Comment 99999 on PROJ-1 does not exist",
            ),
            (
                client.worklog_delete_target("PROJ-1", "99999").await,
                "Worklog 99999 on PROJ-1 does not exist",
            ),
            (
                client.attachment_delete_target("99999").await,
                "Attachment 99999 does not exist",
            ),
            (
                client.remote_link_delete_target("PROJ-1", "99999").await,
                "Remote link 99999 on PROJ-1 does not exist",
            ),
            (
                client.issue_link_delete_target("99999").await,
                "Link 99999 does not exist",
            ),
            (
                client.filter_delete_target("99999").await,
                "Filter 99999 does not exist",
            ),
            (
                client.sprint_delete_target(99999).await,
                "Sprint 99999 does not exist",
            ),
        ];
        for (result, expected) in cases {
            let err = result.unwrap_err();
            assert!(
                err.to_string().starts_with(expected),
                "{expected:?} not in {err}"
            );
            assert!(
                err.to_string().ends_with("so nothing was deleted")
                    || err.to_string().ends_with("so nothing was removed"),
                "{err}"
            );
            // Jira's own reason stays in the chain.
            assert!(chain(&err).contains("Not here"), "{}", chain(&err));
        }
        // Nothing but the reads went out.
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() == "GET"));
    }

    /// Only a 404 means missing: another failure is reported as it is.
    #[tokio::test]
    async fn other_failures_are_not_called_missing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = client.version_delete_target("1").await.unwrap_err();
        assert!(!err.to_string().contains("does not exist"), "{err}");
        assert!(err.to_string().contains("400"), "{err}");
    }

    #[test]
    fn missing_target_leaves_other_errors_alone() {
        let err = missing_target(anyhow::anyhow!("plain"), "version 1");
        assert_eq!(err.to_string(), "plain");
        assert_eq!(capitalised(""), "");
        assert_eq!(date("2026"), "2026");
    }

    /// A bad ID is refused before any request.
    #[tokio::test]
    async fn an_id_that_is_not_one_path_segment_is_refused() {
        let client = mock_client("http://127.0.0.1:1");
        assert!(client.version_delete_target("a/b").await.is_err());
        assert!(client.component_delete_target("a/b").await.is_err());
        assert!(client.comment_delete_target("PROJ-1", "a/b").await.is_err());
        assert!(client.worklog_delete_target("a/b", "1").await.is_err());
        assert!(client.attachment_delete_target("a/b").await.is_err());
        assert!(client
            .remote_link_delete_target("PROJ-1", "a/b")
            .await
            .is_err());
        assert!(client.issue_link_delete_target("a/b").await.is_err());
    }

    const WATCHERS: &str = "/rest/api/3/issue/PROJ-1/watchers";
    const FRED: &str = "000000000000000000000abc";

    /// Answers `GET .../PROJ-1/watchers` with `watchers` and a `watchCount`.
    async fn serve_watchers(server: &MockServer, watchers: Value, count: u32) {
        serve(
            server,
            WATCHERS,
            serde_json::json!({"watchCount": count, "watchers": watchers}),
        )
        .await;
    }

    #[tokio::test]
    async fn a_watcher_is_named_from_the_list() {
        let server = MockServer::start().await;
        serve_watchers(
            &server,
            serde_json::json!([{"accountId": FRED, "displayName": "A User"}]),
            1,
        )
        .await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, Some(format!("watcher {FRED} (A User)")));
    }

    #[tokio::test]
    async fn a_watcher_whose_name_is_their_id_is_named_by_it() {
        let server = MockServer::start().await;
        serve_watchers(
            &server,
            serde_json::json!([{"accountId": FRED, "displayName": FRED}]),
            1,
        )
        .await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, Some(format!("watcher {FRED}")));
    }

    /// A complete list without the user says there is nothing to remove.
    #[tokio::test]
    async fn a_user_who_is_not_watching_has_nothing_to_remove() {
        let server = MockServer::start().await;
        serve_watchers(
            &server,
            serde_json::json!([{"accountId": "other", "displayName": "B"}]),
            1,
        )
        .await;
        serve(
            &server,
            "/rest/api/3/user",
            serde_json::json!({"accountId": FRED, "displayName": "A"}),
        )
        .await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, None);
    }

    /// A list that shows fewer watchers than there are cannot say, so the
    /// watcher is named by the user given and the removal finds out.
    #[tokio::test]
    async fn a_partial_list_cannot_say_who_is_watching() {
        let server = MockServer::start().await;
        serve_watchers(&server, serde_json::json!([]), 3).await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, Some(format!("watcher {FRED}")));
    }

    /// An account Jira does not know is refused, as its removal is.
    #[tokio::test]
    async fn an_unknown_watcher_account_is_refused() {
        let server = MockServer::start().await;
        serve_watchers(&server, serde_json::json!([]), 0).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Jira found no user"), "{err}");
    }

    #[tokio::test]
    async fn a_watcher_read_on_a_missing_issue_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(WATCHERS))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not here"))
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "Issue PROJ-1 does not exist, or you cannot see it, so nothing was removed"
            ),
            "{err}"
        );
        assert!(chain(&err).contains("Not here"), "{}", chain(&err));
    }

    #[tokio::test]
    async fn a_name_that_cannot_be_a_watcher_is_refused_before_any_read() {
        let client = mock_client("http://127.0.0.1:1");
        let err = client
            .watcher_removal_target("PROJ-1", "Some Name")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not an account ID"), "{err}");
        assert!(client.watcher_removal_target("a/b", FRED).await.is_err());
    }

    #[tokio::test]
    async fn a_vote_is_there_to_withdraw_when_hasvoted_is_set() {
        for has_voted in [true, false] {
            let server = MockServer::start().await;
            serve(
                &server,
                "/rest/api/3/issue/PROJ-1/votes",
                serde_json::json!({"votes": 1, "hasVoted": has_voted}),
            )
            .await;
            let found = mock_client(&server.uri())
                .vote_removal_target("PROJ-1")
                .await
                .unwrap();
            assert_eq!(found, has_voted);
        }
    }

    #[tokio::test]
    async fn a_vote_read_on_a_missing_issue_fails() {
        let server = MockServer::start().await;
        let err = mock_client(&server.uri())
            .vote_removal_target("PROJ-1")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Jira could not read the votes on PROJ-1"),
            "{err:#}"
        );
    }
}
