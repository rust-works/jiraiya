//! Jira Server and Data Center wiki markup, sent and returned as it is
//! ([ADR-0012](../../docs/adrs/adr-0012.md)).
//!
//! REST API v2 gives a description and a comment body as a string of wiki
//! markup and takes one back. These calls are what `--format wiki` (MCP
//! `format: "wiki"`) does: the string is the caller's, byte for byte, with no
//! frontmatter and no conversion. Jira Cloud (an API token) takes ADF, so
//! each call refuses it before anything is sent.
//!
//! The requests follow the Data Center REST reference:
//! `GET`, `PUT` and `POST /rest/api/2/issue`, and
//! `/rest/api/2/issue/{key}/comment`. They have been tested against a mock
//! server only.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{
    JiraCommentEntry, JiraCreateResponse, JiraCreatedIssue, JiraReportedVisibility, JiraVisibility,
    JiraVisibilityChange,
};
use crate::atlassian::raw_body::{check_raw_body, RawFormat};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

/// What Jira Cloud is told when wiki markup is asked for.
const CLOUD_TAKES_ADF: &str = "Wiki markup is the body format of Jira Server and Data Center, \
     which a personal access token signs in to. Jira Cloud takes ADF, so nothing was sent: use \
     format jfm or adf";

/// An issue's description as wiki markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JiraWikiDescription {
    /// The issue's key, as Jira gives it.
    pub(crate) key: String,
    /// The description; `None` when the issue has none.
    pub(crate) text: Option<String>,
}

/// What writing a description would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WikiDescriptionEffect {
    /// The issue holds these bytes already, or has no description and none was
    /// given, so nothing is to be sent.
    Unchanged,
    /// The description is replaced.
    Overwrite {
        /// The bytes of the one replaced.
        replaced: usize,
    },
}

/// A comment with its body as wiki markup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct JiraWikiComment {
    /// Comment ID.
    pub(crate) id: String,
    /// Author display name.
    pub(crate) author: String,
    /// Author user name, when Jira gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) author_name: Option<String>,
    /// The body, as Jira holds it.
    pub(crate) body_wiki: String,
    /// ISO 8601 creation timestamp.
    pub(crate) created: String,
    /// ISO 8601 last-update timestamp, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) updated: Option<String>,
    /// The group or project role the comment is restricted to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) visibility: Option<JiraReportedVisibility>,
    /// Jira's `jsdPublic`, when it gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) jsd_public: Option<bool>,
}

impl JiraWikiComment {
    fn from_entry(entry: JiraCommentEntry) -> Result<Self> {
        // Never read as an empty body: writing that back would erase it.
        let Some(Value::String(body_wiki)) = entry.body else {
            bail!(
                "Jira gave no wiki markup for the body of comment {}",
                entry.id
            );
        };
        let (author, author_name) = entry.author.map_or_else(Default::default, |a| {
            (a.display_name.unwrap_or_default(), a.name)
        });
        Ok(Self {
            id: entry.id,
            author,
            author_name,
            body_wiki,
            created: entry.created.unwrap_or_default(),
            updated: entry.updated,
            visibility: entry.visibility,
            jsd_public: entry.jsd_public,
        })
    }
}

/// An issue read for its description alone. `fields` is required: an answer
/// without it is not an issue with no description.
#[derive(Deserialize)]
struct IssueWithDescription {
    key: String,
    fields: Map<String, Value>,
}

/// Refuses `text` as a comment body: what [`check_raw_body`] refuses, and a
/// blank one.
pub(crate) fn check_wiki_comment(text: &str) -> Result<()> {
    check_raw_body(text, RawFormat::Wiki)?;
    if text.trim().is_empty() {
        bail!("The comment body is blank, so nothing was sent");
    }
    Ok(())
}

impl AtlassianClient {
    /// Fails when the client is signed in to Jira Cloud, which takes no wiki
    /// markup here.
    pub(crate) fn require_jira_wiki(&self) -> Result<()> {
        match self.auth_mode() {
            AuthMode::Bearer => Ok(()),
            AuthMode::Basic | AuthMode::OAuth => bail!(CLOUD_TAKES_ADF),
        }
    }

    /// Reads the description of issue `key`.
    pub(crate) async fn get_wiki_description(&self, key: &str) -> Result<JiraWikiDescription> {
        self.require_jira_wiki()?;
        let url = format!("{}?fields=description", self.issue_url(key)?);
        let response = self
            .get_json(&url)
            .await
            .context("Failed to send request to JIRA API")?;
        let mut issue: IssueWithDescription = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue response",
        )
        .await?;
        let text = match issue.fields.remove("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text),
            Some(_) => bail!(
                "Jira gave a description of {} that is not wiki markup",
                issue.key
            ),
        };
        Ok(JiraWikiDescription {
            key: issue.key,
            text,
        })
    }

    /// Checks `text` as the new description of `key` and compares it with the
    /// current one, which it reads.
    ///
    /// # Errors
    ///
    /// When `text` is not a body ([`check_raw_body`]), when the issue cannot
    /// be read, and when a blank `text` would clear a description.
    pub(crate) async fn plan_wiki_description(
        &self,
        key: &str,
        text: &str,
    ) -> Result<WikiDescriptionEffect> {
        check_raw_body(text, RawFormat::Wiki)?;
        let current = self.get_wiki_description(key).await?.text;
        let current = current.as_deref().unwrap_or_default();
        if current == text {
            return Ok(WikiDescriptionEffect::Unchanged);
        }
        if text.trim().is_empty() && !current.trim().is_empty() {
            bail!(
                "The new description is blank and {key} has one, so nothing was sent. Format \
                 wiki does not clear a description"
            );
        }
        Ok(WikiDescriptionEffect::Overwrite {
            replaced: current.len(),
        })
    }

    /// The `PUT` that [`Self::update_wiki_description`] sends: its URL and
    /// body.
    pub(crate) fn wiki_description_request(
        &self,
        key: &str,
        text: &str,
    ) -> Result<(String, Value)> {
        Ok((
            self.edit_url(self.issue_url(key)?),
            serde_json::json!({ "fields": { "description": text } }),
        ))
    }

    /// Replaces the description of `key` with `text`. Jira has no version of
    /// an issue to hold the write to.
    pub(crate) async fn update_wiki_description(&self, key: &str, text: &str) -> Result<()> {
        self.require_jira_wiki()?;
        let (url, body) = self.wiki_description_request(key, text)?;
        let response = self
            .put_json(&url, &body)
            .await
            .context("Failed to send update request to JIRA API")?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// The body of the `POST` that creates an issue with a wiki markup
    /// description; an empty one is left out.
    pub(crate) fn wiki_create_body(
        project_key: &str,
        issue_type: &str,
        summary: &str,
        description: &str,
    ) -> Value {
        let mut fields = serde_json::json!({
            "project": { "key": project_key },
            "issuetype": { "name": issue_type },
            "summary": summary,
        });
        if !description.is_empty() {
            fields["description"] = Value::String(description.to_string());
        }
        serde_json::json!({ "fields": fields })
    }

    /// Creates an issue whose description is `description`.
    pub(crate) async fn create_wiki_issue(
        &self,
        project_key: &str,
        issue_type: &str,
        summary: &str,
        description: &str,
    ) -> Result<JiraCreatedIssue> {
        self.require_jira_wiki()?;
        check_raw_body(description, RawFormat::Wiki)?;
        let url = self.jira_api_url("issue");
        let body = Self::wiki_create_body(project_key, issue_type, summary, description);
        let create = Create::new(
            format!("The issue {summary:?} may have been created in project {project_key}"),
            format!(
                "with `jira search --jql 'project = \"{project_key}\" ORDER BY created DESC'` \
                 (MCP: `jira_search` with that `jql`), where a new issue can take a moment to \
                 appear"
            ),
        );
        let response = self.post_create(&url, &body, &create).await?;
        let created: JiraCreateResponse = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse JIRA create response",
            &create,
        )
        .await?;
        Ok(JiraCreatedIssue {
            key: created.key,
            id: created.id,
            self_url: created.self_url,
        })
    }

    /// Lists the comments of `key`, oldest first; `limit` 0 is all of them.
    pub(crate) async fn get_wiki_comments(
        &self,
        key: &str,
        limit: u32,
    ) -> Result<Vec<JiraWikiComment>> {
        self.require_jira_wiki()?;
        self.comment_entries(key, limit)
            .await?
            .into_iter()
            .map(JiraWikiComment::from_entry)
            .collect()
    }

    /// Reads one comment.
    pub(crate) async fn get_wiki_comment(
        &self,
        key: &str,
        comment_id: &str,
    ) -> Result<JiraWikiComment> {
        self.require_jira_wiki()?;
        JiraWikiComment::from_entry(self.comment_entry(key, comment_id).await?)
    }

    /// The `POST` that [`Self::add_wiki_comment`] sends: its URL and body.
    pub(crate) fn wiki_comment_request(
        &self,
        key: &str,
        text: &str,
        visibility: Option<&JiraVisibility>,
    ) -> Result<(String, Value)> {
        let mut body = serde_json::json!({ "body": text });
        if let Some(visibility) = visibility {
            body["visibility"] = serde_json::to_value(visibility)
                .context("Failed to serialize comment visibility")?;
        }
        Ok((format!("{}/comment", self.issue_url(key)?), body))
    }

    /// Adds a comment of `text` to `key`. The caller warns of who may see it.
    pub(crate) async fn add_wiki_comment(
        &self,
        key: &str,
        text: &str,
        visibility: Option<&JiraVisibility>,
    ) -> Result<JiraWikiComment> {
        self.require_jira_wiki()?;
        check_wiki_comment(text)?;
        let (url, body) = self.wiki_comment_request(key, text, visibility)?;
        let create = Create::new(
            format!("The comment may have been added to {key}"),
            format!(
                "with `jira comment list {key} --format wiki` (MCP: `jira_comment` with \
                 `action: list`)"
            ),
        );
        let response = self.post_create(&url, &body, &create).await?;
        let entry: JiraCommentEntry = Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse the added comment",
            &create,
        )
        .await?;
        JiraWikiComment::from_entry(entry)
    }

    /// Replaces the body of comment `comment_id` with `text`, and changes its
    /// restriction when `change` is given.
    ///
    /// Without a `change`, the comment is read and its restriction is sent
    /// back with the body, so that no server can take its absence to mean
    /// that there is to be none.
    pub(crate) async fn update_wiki_comment(
        &self,
        key: &str,
        comment_id: &str,
        text: &str,
        change: Option<&JiraVisibilityChange>,
    ) -> Result<JiraWikiComment> {
        self.require_jira_wiki()?;
        check_wiki_comment(text)?;
        let url = format!(
            "{}/comment/{}",
            self.issue_url(key)?,
            path_segment("comment ID", comment_id)?
        );
        let mut body = serde_json::json!({ "body": text });
        let kept = match change {
            Some(change) => {
                body["visibility"] = serde_json::to_value(change)
                    .context("Failed to serialize comment visibility")?;
                None
            }
            None => self.get_wiki_comment(key, comment_id).await?.visibility,
        };
        if let Some(kept) = &kept {
            body["visibility"] =
                serde_json::to_value(kept).context("Failed to serialize comment visibility")?;
        }
        let response = self.put_json(&self.edit_url(url), &body).await?;
        let entry: JiraCommentEntry = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse updated comment response",
        )
        .await?;
        let updated = JiraWikiComment::from_entry(entry)?;
        if let (Some(kept), None) = (&kept, &updated.visibility) {
            bail!(
                "Jira updated comment {comment_id} on {key} but did not keep its restriction to \
                 {kept}, so everyone who can see the issue may read it: check it in Jira now"
            );
        }
        Ok(updated)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_types::{JiraVisibilityTarget, JiraVisibilityType};
    use crate::test_support::wiki::{comment_json, mount_description};

    fn pat_client(server: &MockServer) -> AtlassianClient {
        crate::test_support::pat_client(&server.uri())
    }

    fn cloud_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    /// Wiki markup that a conversion, a trim or a template would change.
    const AWKWARD: &str = "\u{feff}h2. Title \r\n\r\n* {{mono}} [~jdoe] ${not.a.variable}\n\
                           {code:java}\n\tif (a < b && c > d) {}\n{code}\n\
                           ---\nü 😀 \\\\ %s {0}  \n\n";

    #[tokio::test]
    async fn a_description_is_read_and_sent_byte_for_byte() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some(AWKWARD)).await;
        let client = pat_client(&server);

        let read = client.get_wiki_description("PROJ-1").await.unwrap();
        assert_eq!(read.text.as_deref(), Some(AWKWARD));
        assert_eq!(read.key, "PROJ-1");
        assert_eq!(
            client
                .plan_wiki_description("PROJ-1", AWKWARD)
                .await
                .unwrap(),
            WikiDescriptionEffect::Unchanged
        );

        let changed = format!("{AWKWARD}\n");
        assert_eq!(
            client
                .plan_wiki_description("PROJ-1", &changed)
                .await
                .unwrap(),
            WikiDescriptionEffect::Overwrite {
                replaced: AWKWARD.len()
            }
        );
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(body_json(
                serde_json::json!({"fields": {"description": changed}}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client
            .update_wiki_description("PROJ-1", &changed)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_blank_description_clears_nothing() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some("kept")).await;
        mount_description(&server, "PROJ-2", None).await;
        let client = pat_client(&server);

        for blank in ["", "\n", "  \r\n"] {
            let message = client
                .plan_wiki_description("PROJ-1", blank)
                .await
                .unwrap_err()
                .to_string();
            assert!(message.contains("blank"), "{message}");
        }
        // What a read of an issue without a description gives, written back.
        assert_eq!(
            client.plan_wiki_description("PROJ-2", "").await.unwrap(),
            WikiDescriptionEffect::Unchanged
        );
    }

    #[tokio::test]
    async fn an_answer_that_is_not_wiki_markup_is_not_an_empty_body() {
        for fields in [
            serde_json::json!({"key": "PROJ-1", "fields": {"description": {"type": "doc"}}}),
            serde_json::json!({"key": "PROJ-1"}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(fields))
                .mount(&server)
                .await;
            let client = pat_client(&server);
            client.get_wiki_description("PROJ-1").await.unwrap_err();
            client
                .plan_wiki_description("PROJ-1", "new")
                .await
                .unwrap_err();
        }

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "7", "body": null})),
            )
            .mount(&server)
            .await;
        let message = pat_client(&server)
            .get_wiki_comment("PROJ-1", "7")
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("no wiki markup"), "{message}");
    }

    #[tokio::test]
    async fn an_issue_is_created_with_the_description_as_given() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue"))
            .and(body_json(serde_json::json!({"fields": {
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Task"},
                "summary": "New",
                "description": AWKWARD,
            }})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "1", "key": "PROJ-9", "self": "u"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let created = pat_client(&server)
            .create_wiki_issue("PROJ", "Task", "New", AWKWARD)
            .await
            .unwrap();
        assert_eq!(created.key, "PROJ-9");
        assert_eq!(
            AtlassianClient::wiki_create_body("PROJ", "Task", "New", "")["fields"]
                .get("description"),
            None
        );
    }

    #[tokio::test]
    async fn comments_are_listed_from_every_page() {
        let server = MockServer::start().await;
        for (start, id, body) in [("0", "1", AWKWARD), ("1", "2", "second")] {
            Mock::given(method("GET"))
                .and(path("/rest/api/2/issue/PROJ-1/comment"))
                .and(query_param("startAt", start))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": start.parse::<u32>().unwrap(),
                    "total": 2,
                    "comments": [comment_json(id, body)],
                })))
                .mount(&server)
                .await;
        }
        let comments = pat_client(&server)
            .get_wiki_comments("PROJ-1", 0)
            .await
            .unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].body_wiki, AWKWARD);
        assert_eq!(comments[0].author_name.as_deref(), Some("jdoe"));

        // What a caller is shown as YAML or JSON holds the same bytes.
        let yaml = serde_norway::to_string(&comments[0]).unwrap();
        let read: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(read["body_wiki"].as_str(), Some(AWKWARD), "{yaml}");
    }

    #[tokio::test]
    async fn an_edit_sends_the_restriction_the_comment_has() {
        let server = MockServer::start().await;
        let restricted = |body: &str| {
            let mut comment = comment_json("7", body);
            comment["visibility"] = serde_json::json!({"type": "role", "value": "Developers"});
            comment
        };
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(restricted("old")))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .and(body_json(serde_json::json!({
                "body": "new",
                "visibility": {"type": "role", "value": "Developers"},
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(restricted("new")))
            .expect(1)
            .mount(&server)
            .await;
        let updated = pat_client(&server)
            .update_wiki_comment("PROJ-1", "7", "new", None)
            .await
            .unwrap();
        assert_eq!(updated.body_wiki, "new");
    }

    #[tokio::test]
    async fn an_edit_that_loses_the_restriction_is_an_error() {
        let server = MockServer::start().await;
        let mut current = comment_json("7", "old");
        current["visibility"] = serde_json::json!({"type": "role", "value": "Developers"});
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(current))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", "new")))
            .mount(&server)
            .await;
        let message = pat_client(&server)
            .update_wiki_comment("PROJ-1", "7", "new", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("did not keep"), "{message}");
    }

    #[tokio::test]
    async fn a_new_or_removed_restriction_is_sent_without_reading_the_comment() {
        let group = JiraVisibility::new(
            "comment",
            JiraVisibilityType::Group,
            JiraVisibilityTarget::Name("jira-users".to_string()),
        )
        .unwrap();
        for (change, sent) in [
            (
                JiraVisibilityChange::Restrict(group),
                serde_json::json!({"type": "group", "value": "jira-users"}),
            ),
            (JiraVisibilityChange::Remove, Value::Null),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .and(body_json(
                    serde_json::json!({"body": "new", "visibility": sent}),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", "new")))
                .expect(1)
                .mount(&server)
                .await;
            pat_client(&server)
                .update_wiki_comment("PROJ-1", "7", "new", Some(&change))
                .await
                .unwrap();
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_blank_comment_or_a_document_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = pat_client(&server);
        for text in ["", " \n", "---\ntype: jira\n---\nBody\n"] {
            client
                .add_wiki_comment("PROJ-1", text, None)
                .await
                .unwrap_err();
            client
                .update_wiki_comment("PROJ-1", "7", text, None)
                .await
                .unwrap_err();
        }
        client
            .create_wiki_issue("PROJ", "Task", "s", "---\ntype: jira\n---\n")
            .await
            .unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn jira_cloud_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = cloud_client(&server);
        let errors = [
            client.get_wiki_description("PROJ-1").await.unwrap_err(),
            client
                .plan_wiki_description("PROJ-1", "x")
                .await
                .unwrap_err(),
            client
                .update_wiki_description("PROJ-1", "x")
                .await
                .unwrap_err(),
            client
                .create_wiki_issue("PROJ", "Task", "s", "x")
                .await
                .unwrap_err(),
            client.get_wiki_comments("PROJ-1", 0).await.unwrap_err(),
            client.get_wiki_comment("PROJ-1", "7").await.unwrap_err(),
            client
                .add_wiki_comment("PROJ-1", "x", None)
                .await
                .unwrap_err(),
            client
                .update_wiki_comment("PROJ-1", "7", "x", None)
                .await
                .unwrap_err(),
        ];
        for err in errors {
            assert_eq!(err.to_string(), CLOUD_TAKES_ADF);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
