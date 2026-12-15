//! Who a new Jira comment is shown to, and the internal comment of a Service
//! Management request (rust-works/jiraiya#757).
//!
//! In a Jira Service Management project an ordinary comment is public: the
//! request's customers see it. Atlassian's description of the platform API's
//! `jsdPublic` says it defaults to `true` for a comment created there, and
//! points to the Service Management API to create one that is not public.
//!
//! That operation, `POST /rest/servicedeskapi/request/{issueIdOrKey}/comment`
//! with `"public": false`, is the only one used for an internal comment. No
//! comment property is set to mark one, and nothing here posts a public comment
//! in place of an internal one that could not be posted. It takes the body as a
//! string, not ADF, so only plain text is sent to it (see
//! [`internal_comment_text`]).
//!
//! Checked on a Jira Cloud Service Management project (rust-works/jiraiya#779),
//! by what Jira's APIs report; what the portal shows a customer was not read.
//!
//! - A comment added through the platform API reads back with `jsdPublic:
//!   true`, also when it has a visibility restriction. One added as above reads
//!   back with `jsdPublic: false`.
//! - Editing through the platform API keeps that: a `PUT` of the comment with a
//!   `body`, with or without `visibility`, left an internal comment internal.
//!   The same `PUT` with a `properties` list that sets `sd.public.comment` to
//!   `{"internal": false}` made it public, so jiraiya's comment body never
//!   carries `properties`. Setting or deleting that property by its own
//!   endpoint left the reported visibility unchanged.
//! - The string body is read as wiki markup.
//! - An issue of a service project that is not a customer request is answered
//!   `404`, and nothing is added to it.

use std::collections::BTreeSet;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_bulk::describe_keys;
use crate::atlassian::jira_bulk_read::field_of;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::path_segment;

/// The project type of a Jira Service Management project.
const SERVICE_PROJECT_TYPE: &str = "service_desk";

/// The project types that have no customers.
const TEAM_PROJECT_TYPES: [&str; 3] = ["software", "business", "product_discovery"];

/// The ID of the comment field, as a bulk edit names it.
const COMMENT_FIELD: &str = "comment";

/// Who an ordinary comment on an issue is shown to, by its project's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommentAudience {
    /// A project of this type has no customers.
    Team(String),
    /// A Service Management project: the request's customers see it.
    Customers,
    /// A project of this type, for which that is not known.
    Unrecognised(String),
}

impl CommentAudience {
    /// The audience in a project of type `kind` (Jira's `projectTypeKey`).
    fn of_project_type(kind: &str) -> Self {
        if kind == SERVICE_PROJECT_TYPE {
            Self::Customers
        } else if TEAM_PROJECT_TYPES.contains(&kind) {
            Self::Team(kind.to_string())
        } else {
            Self::Unrecognised(kind.to_string())
        }
    }
}

/// The part of an issue's `project` field that is read.
#[derive(Debug, Default, Deserialize)]
struct ProjectOfType {
    #[serde(rename = "projectTypeKey")]
    project_type_key: Option<String>,
}

impl ProjectOfType {
    /// The audience in this project. A project whose type Jira does not give
    /// is an error, not an audience: it may be a Service Management one.
    fn audience(project: Option<Self>) -> Result<CommentAudience> {
        project
            .and_then(|p| p.project_type_key)
            .filter(|kind| !kind.is_empty())
            .map(|kind| CommentAudience::of_project_type(&kind))
            .ok_or_else(|| anyhow!("Jira did not give the type of the issue's project"))
    }
}

/// An issue read for its project alone.
#[derive(Deserialize)]
struct IssueWithProject {
    #[serde(default)]
    fields: ProjectField,
}

/// The fields of an [`IssueWithProject`].
#[derive(Default, Deserialize)]
struct ProjectField {
    #[serde(default)]
    project: Option<ProjectOfType>,
}

/// The comment the Service Management API created, as far as it is read.
#[derive(Deserialize)]
struct CreatedRequestComment {
    id: String,
    #[serde(default)]
    public: Option<bool>,
}

/// The issues of a bulk edit whose new comment someone outside the team may
/// see.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct BulkAudience {
    /// Those in a Service Management project.
    pub(crate) customers: Vec<String>,
    /// Those in a project of a type that is not recognised.
    pub(crate) unrecognised: Vec<String>,
}

/// Whether a bulk edit of `edits` (its `editedFieldsInput`) and `actions` (its
/// `selectedActions`) edits the comment field, which adds a comment to each
/// issue. Only a raw edit can: no `--set-field` form takes a comment.
pub(crate) fn edits_comments(edits: &Value, actions: &[String]) -> bool {
    let is_comment = |id: &str| id.eq_ignore_ascii_case(COMMENT_FIELD);
    actions.iter().any(|action| is_comment(action))
        || edits.as_object().is_some_and(|entries| {
            entries.values().any(|value| {
                value
                    .as_array()
                    .map_or_else(|| std::slice::from_ref(value), Vec::as_slice)
                    .iter()
                    .filter_map(|entry| entry.get("fieldId").and_then(Value::as_str))
                    .any(is_comment)
            })
        })
}

impl AtlassianClient {
    /// Who an ordinary comment on the issue `key` is shown to.
    ///
    /// # Errors
    ///
    /// When the issue cannot be read, or Jira gives no project type for it.
    pub(crate) async fn comment_audience(&self, key: &str) -> Result<CommentAudience> {
        let url = format!(
            "{}?fields=project",
            self.jira_api_url(&format!("issue/{}", path_segment("issue key", key)?))
        );
        let response = self.get_json(&url).await?;
        let issue: IssueWithProject = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse the issue's project",
        )
        .await?;
        ProjectOfType::audience(issue.fields.project)
    }

    /// Which of the issues `keys` names have an ordinary comment seen outside
    /// the team.
    ///
    /// # Errors
    ///
    /// When a request fails, a key names no issue that can be read, or Jira
    /// gives no project type for one.
    pub(crate) async fn bulk_comment_audience(&self, keys: &[String]) -> Result<BulkAudience> {
        let read = self
            .read_current_issues(keys, &["project".to_string()])
            .await?;
        if !read.missing.is_empty() {
            bail!("Failed to read {}", describe_keys(&read.missing));
        }
        let mut audience = BulkAudience::default();
        for mut issue in read.issues {
            let project: Option<ProjectOfType> = field_of(&mut issue, "project")?;
            match ProjectOfType::audience(project)
                .with_context(|| format!("Failed to read the project of {}", issue.key))?
            {
                CommentAudience::Team(_) => {}
                CommentAudience::Customers => audience.customers.push(issue.key),
                CommentAudience::Unrecognised(_) => audience.unrecognised.push(issue.key),
            }
        }
        Ok(audience)
    }

    /// The URL [`Self::add_internal_comment`] posts to.
    pub(crate) fn internal_comment_url(&self, key: &str) -> Result<String> {
        Ok(format!(
            "{}/rest/servicedeskapi/request/{}/comment",
            self.instance_url(),
            path_segment("issue key", key)?
        ))
    }

    /// Adds an internal comment, one customers are not shown, to the Service
    /// Management request `key`, and returns its ID.
    ///
    /// Sends one request, [`internal_comment_body`] to the Service Management
    /// API, and no other whatever it answers.
    ///
    /// # Errors
    ///
    /// When Jira refuses or does not confirm the comment, and when its answer
    /// does not say the comment is not public. Each says what to check.
    pub(crate) async fn add_internal_comment(&self, key: &str, text: &str) -> Result<String> {
        self.require_jira_cloud("Adding an internal Jira comment", ServerDcGap::RichText)?;
        let url = self.internal_comment_url(key)?;
        let sent = async {
            let response = self.post_json(&url, &internal_comment_body(text)).await?;
            Self::ensure_success(response).await
        };
        let response = sent.await.map_err(|err| internal_post_failed(key, err))?;
        let created: CreatedRequestComment = response.json().await.with_context(|| {
            format!(
                "Jira accepted the internal comment on {key}, but its answer could not be read, \
                 so it is not confirmed to be internal: check it in Jira before adding it again"
            )
        })?;
        if created.public != Some(false) {
            bail!(
                "Jira added comment {id} to {key} but did not confirm that it is internal, so \
                 customers may be able to see it: check it in Jira now, and delete it with `jira \
                 comment delete` (MCP: `jira_comment_delete`) if they should not",
                id = created.id
            );
        }
        Ok(created.id)
    }
}

/// The request body of an internal comment of `text`.
pub(crate) fn internal_comment_body(text: &str) -> Value {
    serde_json::json!({ "body": text, "public": false })
}

/// `err`, from posting an internal comment to `key`, saying what became of it.
fn internal_post_failed(key: &str, err: anyhow::Error) -> anyhow::Error {
    // With a refusal, nothing was added. Without an answer, or after a server
    // error, the internal comment may have been.
    let (refused, about_the_request) = match err.downcast_ref::<AtlassianError>() {
        Some(AtlassianError::ApiRequestFailed { status, .. }) => (
            (400..500).contains(status),
            matches!(status, 400 | 403 | 404),
        ),
        Some(
            AtlassianError::CredentialsRejected { .. } | AtlassianError::OAuthScopeMismatch(_),
        ) => (true, false),
        _ => (false, false),
    };
    if !refused {
        return err.context(format!(
            "Jira did not confirm the internal comment on {key}: check the issue before adding \
             it again, with `jira comment list {key}` (MCP: `jira_comment` with \
             `action: list`). No public comment was posted in its place"
        ));
    }
    // A rate limit or a rejected login says nothing of the issue.
    let hint = if about_the_request {
        ". The Service Management API takes one only on a customer request, from someone \
         allowed to comment on it internally"
    } else {
        ""
    };
    err.context(format!(
        "the internal comment was not added to {key}, and no public comment was posted in its \
         place{hint}"
    ))
}

/// The text of `adf` as the Service Management API takes a comment, a string:
/// paragraphs separated by a blank line, with their line breaks, bare URLs and
/// emoji short names.
///
/// Jira reads the string as wiki markup, so the text may not hold what would
/// then mention someone or open a macro (see [`wiki_constructs`]). Other wiki
/// markup is sent as written, and Jira formats it.
///
/// # Errors
///
/// When `adf` holds anything else (a list, a heading, bold text, a mention, a
/// link with its own text, ...), which a string cannot be relied on to carry;
/// when its text holds a wiki mention or macro; or when no text is left. The
/// error names what it found.
pub(crate) fn internal_comment_text(adf: &AdfDocument) -> Result<String> {
    let mut unsupported = BTreeSet::new();
    let paragraphs: Vec<String> = adf
        .content
        .iter()
        .map(|node| paragraph_text(node, &mut unsupported))
        .collect();
    if !unsupported.is_empty() {
        bail!(
            "An internal comment is sent to the Service Management API as plain text, which \
             cannot carry {}, so nothing was posted. Write it as plain paragraphs",
            unsupported.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    let text = paragraphs.join("\n\n");
    let wiki = wiki_constructs(&text);
    if !wiki.is_empty() {
        bail!(
            "An internal comment is sent to the Service Management API as a string, which Jira \
             reads as wiki markup, so it cannot hold {}, and nothing was posted. Write it \
             without them",
            wiki.join(" or ")
        );
    }
    if text.trim().is_empty() {
        bail!("The internal comment holds no text, so nothing was posted");
    }
    Ok(text)
}

/// What `text` holds that Jira, reading it as wiki markup, turns into
/// something else than the text: a `[~` user mention, or a macro such as
/// `{code}` or `{color:red}`.
fn wiki_constructs(text: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    if text.contains("[~") {
        found.push("a `[~` mention");
    }
    let opens_macro = |after: &str| {
        let rest = after.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        rest.len() < after.len() && rest.starts_with(['}', ':'])
    };
    if text.split('{').skip(1).any(opens_macro) {
        found.push("a `{...}` macro");
    }
    found
}

/// The text of the paragraph `node`; what it holds that is not plain text is
/// added to `unsupported`.
fn paragraph_text(node: &AdfNode, unsupported: &mut BTreeSet<String>) -> String {
    if node.node_type != "paragraph" {
        unsupported.insert(format!("a {} node", node.node_type));
        return String::new();
    }
    note_marks(node, None, unsupported);
    let mut text = String::new();
    for inline in node.content.iter().flatten() {
        let attr = |name: &str| {
            inline
                .attrs
                .as_ref()
                .and_then(|a| a.get(name))
                .and_then(Value::as_str)
        };
        let (piece, link) = match inline.node_type.as_str() {
            "text" => (inline.text.as_deref(), inline.text.as_deref()),
            "hardBreak" => (Some("\n"), None),
            "inlineCard" => (attr("url"), None),
            // An empty one would drop the emoji from the comment.
            "emoji" => (
                ["text", "shortName"]
                    .into_iter()
                    .find_map(|name| attr(name).filter(|value| !value.is_empty())),
                None,
            ),
            _ => (None, None),
        };
        match piece {
            Some(piece) => text.push_str(piece),
            None => {
                unsupported.insert(format!("a {} node", inline.node_type));
            }
        }
        note_marks(inline, link, unsupported);
    }
    text
}

/// Adds the marks of `node` to `unsupported`, but for a link whose address is
/// `text`, the node's own text: the address is then all there is to it.
fn note_marks(node: &AdfNode, text: Option<&str>, unsupported: &mut BTreeSet<String>) {
    for mark in node.marks.iter().flatten() {
        let href = mark
            .attrs
            .as_ref()
            .and_then(|a| a.get("href"))
            .and_then(Value::as_str);
        if mark.mark_type == "link" && href.is_some() && href == text {
            continue;
        }
        unsupported.insert(format!("a {} mark", mark.mark_type));
    }
}

/// Answers the read of `key`'s project with the project type `kind`.
#[cfg(test)]
pub(crate) async fn mount_project_type(server: &wiremock::MockServer, key: &str, kind: &str) {
    mount_project_type_at(server, 3, key, kind).await;
}

/// [`mount_project_type`] under REST API `version`.
#[cfg(test)]
pub(crate) async fn mount_project_type_at(
    server: &wiremock::MockServer,
    version: u8,
    key: &str,
    kind: &str,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/rest/api/{version}/issue/{key}"
        )))
        .and(wiremock::matchers::query_param("fields", "project"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "1",
                "key": key,
                "fields": {"project": {"key": "PROJ", "projectTypeKey": kind}}
            })),
        )
        .mount(server)
        .await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::adf_validated::body_to_validated_adf;

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    const REQUEST_COMMENT: &str = "/rest/servicedeskapi/request/SD-1/comment";

    #[test]
    fn a_project_type_says_who_sees_a_comment() {
        assert_eq!(
            CommentAudience::of_project_type("service_desk"),
            CommentAudience::Customers
        );
        for kind in TEAM_PROJECT_TYPES {
            assert_eq!(
                CommentAudience::of_project_type(kind),
                CommentAudience::Team(kind.to_string())
            );
        }
        assert_eq!(
            CommentAudience::of_project_type("customer_service"),
            CommentAudience::Unrecognised("customer_service".to_string())
        );
    }

    #[tokio::test]
    async fn the_audience_is_read_from_the_issues_project() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        assert_eq!(
            client(&server).comment_audience("SD-1").await.unwrap(),
            CommentAudience::Customers
        );
    }

    #[tokio::test]
    async fn a_project_without_a_type_is_not_an_audience() {
        for fields in [
            json!({}),
            json!({"project": null}),
            json!({"project": {"key": "SD"}}),
            json!({"project": {"projectTypeKey": ""}}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"id": "1", "key": "SD-1", "fields": fields})),
                )
                .mount(&server)
                .await;
            let err = client(&server).comment_audience("SD-1").await.unwrap_err();
            assert!(err.to_string().contains("did not give the type"), "{err}");
        }
    }

    #[tokio::test]
    async fn an_unreadable_issue_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(client(&server).comment_audience("SD-1").await.is_err());
    }

    #[tokio::test]
    async fn an_internal_comment_is_posted_as_not_public() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(REQUEST_COMMENT))
            .and(body_json(json!({"body": "team only", "public": false})))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"id": "7", "public": false})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let id = client(&server)
            .add_internal_comment("SD-1", "team only")
            .await
            .unwrap();
        assert_eq!(id, "7");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_answer_that_does_not_say_internal_is_an_error_naming_the_comment() {
        for answer in [json!({"id": "7", "public": true}), json!({"id": "7"})] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(201).set_body_json(answer))
                .mount(&server)
                .await;
            let err = client(&server)
                .add_internal_comment("SD-1", "note")
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("added comment 7 to SD-1"), "{err}");
            assert!(err.contains("customers may be able to see it"), "{err}");
            // Reported, not deleted or replaced.
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn an_unreadable_answer_is_not_taken_as_internal() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_string("<html>"))
            .mount(&server)
            .await;
        let err = client(&server)
            .add_internal_comment("SD-1", "note")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not confirmed to be internal"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_failed_internal_comment_posts_nothing_in_its_place() {
        for (status, says) in [
            (400, "was not added"),
            (401, "was not added"),
            (403, "was not added"),
            (404, "was not added"),
            (500, "did not confirm"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let err = client(&server)
                .add_internal_comment("SD-1", "note")
                .await
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(says), "{status}: {text}");
            assert!(
                text.contains("no public comment was posted")
                    || text.contains("No public comment was posted"),
                "{status}: {text}"
            );
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests.iter().all(|r| r.url.path() == REQUEST_COMMENT),
                "{status}: {requests:?}"
            );
        }
    }

    /// An error that is no answer of Jira's leaves the comment's fate open.
    #[test]
    fn a_lost_connection_does_not_say_the_comment_was_not_added() {
        let err = internal_post_failed("SD-1", anyhow!("connection reset"));
        let text = format!("{err:#}");
        assert!(text.contains("did not confirm"), "{text}");
        assert!(text.contains("No public comment was posted"), "{text}");
    }

    #[test]
    fn a_missing_oauth_scope_is_a_refusal() {
        let err = internal_post_failed(
            "SD-1",
            AtlassianError::OAuthScopeMismatch("needs a scope".to_string()).into(),
        );
        assert!(format!("{err:#}").contains("was not added"), "{err:#}");
    }

    /// A rate limit or a rejected login is not blamed on the issue.
    #[test]
    fn only_a_refusal_of_the_request_is_blamed_on_the_issue() {
        for (status, blamed) in [
            (400, true),
            (403, true),
            (404, true),
            (401, false),
            (429, false),
        ] {
            let err = internal_post_failed(
                "SD-1",
                AtlassianError::ApiRequestFailed {
                    status,
                    body: String::new(),
                }
                .into(),
            );
            let text = format!("{err:#}");
            assert!(text.contains("was not added"), "{status}: {text}");
            assert_eq!(
                text.contains("customer request"),
                blamed,
                "{status}: {text}"
            );
        }
    }

    #[tokio::test]
    async fn server_and_data_center_send_nothing() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = client
            .add_internal_comment("SD-1", "note")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not supported"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn text_of(jfm: &str) -> Result<String> {
        internal_comment_text(&body_to_validated_adf(jfm).unwrap())
    }

    #[test]
    fn plain_text_is_sent_as_written() {
        assert_eq!(
            text_of("Line one\nline two\\\nline three\n\nSecond: a\\*b a_b_c").unwrap(),
            "Line one\nline two\nline three\n\nSecond: a*b a_b_c"
        );
        assert_eq!(
            text_of("See https://example.com/a?b=1 :smile: @here").unwrap(),
            "See https://example.com/a?b=1 :smile: @here"
        );
    }

    #[test]
    fn a_link_whose_text_is_its_address_is_plain_text() {
        let doc: AdfDocument = serde_json::from_value(json!({
            "version": 1, "type": "doc", "content": [{"type": "paragraph", "content": [{
                "type": "text", "text": "https://example.com",
                "marks": [{"type": "link", "attrs": {"href": "https://example.com"}}]
            }]}]
        }))
        .unwrap();
        assert_eq!(internal_comment_text(&doc).unwrap(), "https://example.com");
    }

    #[test]
    fn formatting_is_refused_by_name() {
        for (jfm, names) in [
            ("# Title", "a heading node"),
            ("- one\n- two", "a bulletList node"),
            ("some **bold** text", "a strong mark"),
            ("[the page](https://example.com)", "a link mark"),
            ("```\ncode\n```", "a codeBlock node"),
            (":status[Done]{color=green}", "a status node"),
        ] {
            let err = text_of(jfm).unwrap_err().to_string();
            assert!(err.contains(names), "{jfm}: {err}");
            assert!(err.contains("nothing was posted"), "{jfm}: {err}");
        }
    }

    /// The string may be read as wiki markup, where these would mention
    /// someone or open a macro. A JFM backslash does not keep them: it is not
    /// sent.
    #[test]
    fn a_wiki_mention_or_macro_is_refused() {
        for (jfm, names) in [
            ("ask [~accountid:abc] first", "a `[~` mention"),
            ("\\[~someone]", "a `[~` mention"),
            ("run {code} now", "a `{...}` macro"),
            ("{color:red}stop", "a `{...}` macro"),
        ] {
            let err = text_of(jfm).unwrap_err().to_string();
            assert!(err.contains(names), "{jfm}: {err}");
            assert!(err.contains("nothing was posted"), "{jfm}: {err}");
        }
    }

    #[test]
    fn other_braces_and_brackets_are_sent_as_written() {
        for text in ["a {} b", "{ \"key\": 1 }", "{1}", "{name", "[urgent] ~5"] {
            assert_eq!(text_of(text).unwrap(), text);
        }
    }

    /// An emoji with an empty `text` keeps its short name, and one with
    /// neither is refused rather than dropped.
    #[test]
    fn an_emoji_is_never_dropped() {
        let emoji = |short_name: &str| -> AdfDocument {
            serde_json::from_value(json!({
                "version": 1, "type": "doc", "content": [{"type": "paragraph", "content": [
                    {"type": "emoji", "attrs": {"shortName": short_name, "text": ""}}
                ]}]
            }))
            .unwrap()
        };
        assert_eq!(internal_comment_text(&emoji(":a:")).unwrap(), ":a:");
        let err = internal_comment_text(&emoji("")).unwrap_err().to_string();
        assert!(
            err.contains("a emoji node") || err.contains("emoji node"),
            "{err}"
        );
    }

    #[test]
    fn a_comment_with_no_text_is_refused() {
        let doc: AdfDocument = serde_json::from_value(json!({
            "version": 1, "type": "doc", "content": [{"type": "paragraph"}]
        }))
        .unwrap();
        let err = internal_comment_text(&doc).unwrap_err().to_string();
        assert!(err.contains("holds no text"), "{err}");
    }

    #[test]
    fn a_paragraph_mark_is_refused() {
        let doc: AdfDocument = serde_json::from_value(json!({
            "version": 1, "type": "doc", "content": [{
                "type": "paragraph",
                "marks": [{"type": "alignment", "attrs": {"align": "center"}}],
                "content": [{"type": "inlineCard", "attrs": {"data": {}}}]
            }]
        }))
        .unwrap();
        let err = internal_comment_text(&doc).unwrap_err().to_string();
        assert!(
            err.contains("a alignment mark") || err.contains("alignment mark"),
            "{err}"
        );
        assert!(err.contains("inlineCard node"), "{err}");
    }

    #[test]
    fn a_bulk_edit_of_the_comment_field_is_recognised() {
        let comment = json!({"richTextFields": [{"fieldId": "comment"}]});
        let single = json!({"anything": {"fieldId": "Comment"}});
        let other = json!({"richTextFields": [{"fieldId": "environment"}], "priority": {}});
        let actions = |ids: &[&str]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(edits_comments(&comment, &[]));
        assert!(edits_comments(&single, &[]));
        assert!(edits_comments(
            &other,
            &actions(&["environment", "comment"])
        ));
        assert!(!edits_comments(&other, &actions(&["environment"])));
        assert!(!edits_comments(&json!(null), &[]));
    }

    async fn mount_bulk(server: &MockServer, issues: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": issues})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_bulk_audience_names_the_issues_seen_outside_the_team() {
        let server = MockServer::start().await;
        let issue = |id: &str, key: &str, kind: &str| json!({"id": id, "key": key, "fields": {"project": {"projectTypeKey": kind}}});
        mount_bulk(
            &server,
            json!([
                issue("1", "SD-1", "service_desk"),
                issue("2", "SW-1", "software"),
                issue("3", "CS-1", "customer_service"),
            ]),
        )
        .await;
        let keys = ["SD-1", "SW-1", "CS-1"].map(String::from);
        let audience = client(&server).bulk_comment_audience(&keys).await.unwrap();
        assert_eq!(
            audience,
            BulkAudience {
                customers: vec!["SD-1".to_string()],
                unrecognised: vec!["CS-1".to_string()],
            }
        );
    }

    #[tokio::test]
    async fn a_bulk_audience_needs_every_issue_and_its_type() {
        // No project type.
        let server = MockServer::start().await;
        mount_bulk(&server, json!([{"id": "1", "key": "SD-1", "fields": {}}])).await;
        let keys = ["SD-1".to_string()];
        let err = client(&server)
            .bulk_comment_audience(&keys)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("project of SD-1"), "{err:#}");

        // An issue that cannot be read.
        let server = MockServer::start().await;
        mount_bulk(&server, json!([])).await;
        Mock::given(method("GET"))
            .and(query_param("fields", "project"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = client(&server)
            .bulk_comment_audience(&keys)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to read SD-1"), "{err:#}");
    }
}
