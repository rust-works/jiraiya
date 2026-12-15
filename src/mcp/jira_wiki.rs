//! What `format: "wiki"` does in the Jira tools: Server and Data Center wiki
//! markup, sent and returned as it is
//! ([ADR-0012](../../docs/adrs/adr-0012.md)).

use anyhow::{Context, Result};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{JiraVisibility, JiraVisibilityChange};
use crate::atlassian::jira_wiki::WikiDescriptionEffect;
use crate::atlassian::raw_body::{check_raw_body, RawFormat};
use crate::cli::atlassian::jira::visibility::Caller;
use crate::cli::atlassian::jira::wiki;

use super::dry_run::{dry_run_outcome_yaml, dry_run_request_yaml};

/// Whether a `format` argument asks for wiki markup.
pub(super) fn is_wiki(format: Option<&str>) -> bool {
    format.is_some_and(|format| format.eq_ignore_ascii_case("wiki"))
}

/// The description of `key` as Jira holds it; empty when it has none.
pub(super) async fn read_description(client: &AtlassianClient, key: &str) -> Result<String> {
    Ok(client
        .get_wiki_description(key)
        .await?
        .text
        .unwrap_or_default())
}

/// Replaces the description of `key` with `text`, unless it holds that
/// already.
pub(super) async fn write_description(
    client: &AtlassianClient,
    key: &str,
    text: &str,
    dry_run: bool,
) -> Result<String> {
    let effect = client.plan_wiki_description(key, text).await?;
    if effect == WikiDescriptionEffect::Unchanged {
        let would = if dry_run { "would be" } else { "was" };
        return Ok(format!(
            "No writable changes for {key}; nothing {would} sent.\n"
        ));
    }
    if dry_run {
        let (url, body) = client.wiki_description_request(key, text)?;
        return dry_run_request_yaml("PUT", client.path_of(&url), Some(body));
    }
    client.update_wiki_description(key, text).await?;
    Ok(format!("Updated {key}.\n"))
}

/// What `jira_create` creates with `format: "wiki"`.
pub(super) struct NewIssue<'a> {
    /// Project key.
    pub(super) project: &'a str,
    /// Issue type name.
    pub(super) issue_type: &'a str,
    /// Summary.
    pub(super) summary: &'a str,
    /// Description, as wiki markup.
    pub(super) description: &'a str,
}

/// Creates the issue and returns its key as YAML, or with `dry_run` the
/// request, which reads nothing from the site.
pub(super) async fn create_issue(
    client: &AtlassianClient,
    issue: &NewIssue<'_>,
    dry_run: bool,
) -> Result<String> {
    client.require_jira_wiki()?;
    check_raw_body(issue.description, RawFormat::Wiki)?;
    if dry_run {
        let body = AtlassianClient::wiki_create_body(
            issue.project,
            issue.issue_type,
            issue.summary,
            issue.description,
        );
        let path = client.path_of(&client.jira_api_url("issue"));
        return dry_run_request_yaml("POST", path, Some(body));
    }
    let created = client
        .create_wiki_issue(
            issue.project,
            issue.issue_type,
            issue.summary,
            issue.description,
        )
        .await?;
    serde_norway::to_string(&created).context("Failed to serialize result as YAML")
}

/// The comments of `key` as YAML, their bodies under `body_wiki`.
pub(super) async fn list_comments(
    client: &AtlassianClient,
    key: &str,
    limit: u32,
) -> Result<String> {
    let comments = client.get_wiki_comments(key, limit).await?;
    serde_norway::to_string(&comments).context("Failed to serialize result as YAML")
}

/// Adds a comment of `text`, or with `dry_run` returns the request.
pub(super) async fn add_comment(
    client: &AtlassianClient,
    key: &str,
    text: &str,
    visibility: Option<&JiraVisibility>,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        wiki::check_comment(client, key, text, visibility, Caller::Mcp).await?;
        let (url, body) = client.wiki_comment_request(key, text, visibility)?;
        return dry_run_outcome_yaml(
            format!("A comment would be added to {key}."),
            "POST",
            client.path_of(&url),
            Some(body),
        );
    }
    let message = wiki::add_comment(client, key, text, visibility, Caller::Mcp).await?;
    Ok(format!("{message}\n"))
}

/// Replaces a comment's body, and returns the updated comment as YAML.
pub(super) async fn edit_comment(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    text: &str,
    change: Option<&JiraVisibilityChange>,
) -> Result<String> {
    let updated = wiki::edit_comment(client, key, comment_id, text, change, Caller::Mcp).await?;
    serde_norway::to_string(&updated).context("Failed to serialize result as YAML")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::model::CallToolResult;
    use serde::de::DeserializeOwned;
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::atlassian::auth::test_util::AUTH_ENV_MUTEX;
    use crate::atlassian::auth::{ATLASSIAN_INSTANCE_URL, ATLASSIAN_PAT};
    use crate::atlassian::jira_comment_audience::mount_project_type_at;
    use crate::mcp::server::JiraiyaServer;
    use crate::test_support::wiki::{comment_json, mount_description};

    /// A body that a trim, a newline added or a conversion would change.
    const BODY: &str = "h1. Title\r\n\r\n* {{a}} [~jdoe] ${x}  \n---\n\n\n";

    /// Signs the process in to `url` with a personal access token.
    struct PatEnv {
        _lock: crate::test_support::EnvLock,
    }

    impl PatEnv {
        fn set(url: &str) -> Self {
            let lock = AUTH_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::test_support::redirect_home();
            std::env::set_var(ATLASSIAN_INSTANCE_URL, url);
            std::env::set_var(ATLASSIAN_PAT, "pat");
            Self { _lock: lock }
        }
    }

    impl Drop for PatEnv {
        fn drop(&mut self) {
            std::env::remove_var(ATLASSIAN_INSTANCE_URL);
            std::env::remove_var(ATLASSIAN_PAT);
            crate::test_support::restore_home();
        }
    }

    fn params<T: DeserializeOwned>(value: Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    /// The text of a successful result, or the error's.
    fn text<E: std::fmt::Display>(result: Result<CallToolResult, E>) -> Result<String, String> {
        let result = result.map_err(|error| error.to_string())?;
        let value = serde_json::to_value(&result).unwrap();
        let text = value["content"][0]["text"].as_str().unwrap().to_string();
        if result.is_error.unwrap_or(false) {
            Err(text)
        } else {
            Ok(text)
        }
    }

    /// The requests that are not reads.
    async fn writes(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .count()
    }

    #[tokio::test]
    async fn jira_read_gives_the_description_as_it_is() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some(BODY)).await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();

        let args = json!({"key": "PROJ-1", "format": "Wiki"});
        assert_eq!(
            text(tools.jira_read(params(args)).await),
            Ok(BODY.to_string())
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("out.wiki");
        let args = json!({"key": "PROJ-1", "format": "wiki", "output_file": file});
        text(tools.jira_read_to_file(params(args)).await).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), BODY.as_bytes());

        for args in [
            json!({"key": "PROJ-1", "format": "wiki", "all_fields": true}),
            json!({"key": "PROJ-1", "format": "wiki", "section": "Title"}),
        ] {
            text(tools.jira_read(params(args)).await).unwrap_err();
        }
        let args = json!({"keys": ["PROJ-1"], "format": "wiki"});
        text(tools.jira_read_many(params(args)).await).unwrap_err();
    }

    #[tokio::test]
    async fn jira_write_sends_the_content_as_the_description() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some("old")).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(body_json(json!({"fields": {"description": BODY}})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();
        let write = |mut args: Value| {
            args["key"] = json!("PROJ-1");
            args["format"] = json!("wiki");
            args
        };

        for args in [
            json!({"content": ""}),
            json!({"content": "---\ntype: jira\n---\nBody\n"}),
            json!({"content": "new", "assignee": "jdoe"}),
            json!({"content": "new", "fields": {}}),
            json!({"content": "new", "upload_images": true}),
            json!({}),
        ] {
            text(tools.jira_write(params(write(args))).await).unwrap_err();
        }
        let unchanged = text(
            tools
                .jira_write(params(write(json!({"content": "old"}))))
                .await,
        );
        assert!(unchanged.unwrap().contains("nothing was sent"));
        let dry_run = write(json!({"content": BODY, "dry_run": true}));
        let preview = text(tools.jira_write(params(dry_run)).await).unwrap();
        assert!(preview.contains("/rest/api/2/issue/PROJ-1"), "{preview}");
        assert_eq!(writes(&server).await, 0);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body.wiki");
        std::fs::write(&file, BODY).unwrap();
        let args = write(json!({"content_path": file}));
        assert_eq!(
            text(tools.jira_write(params(args)).await),
            Ok("Updated PROJ-1.\n".to_string())
        );
    }

    #[tokio::test]
    async fn jira_create_sends_the_description_as_it_is() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue"))
            .and(body_json(json!({"fields": {
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Task"},
                "summary": "New",
                "description": BODY,
            }})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": "1", "key": "PROJ-9", "self": "u"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();
        let create = json!({
            "format": "wiki", "project": "PROJ", "summary": "New", "description": BODY,
        });
        let with = |key: &str, value: Value| {
            let mut args = create.clone();
            args[key] = value;
            args
        };

        for args in [
            with("document", json!("---\ntype: jira\n---\n")),
            with("custom_fields", json!({})),
            with("project", Value::Null),
            with("summary", Value::Null),
            with("format", json!("adf")),
        ] {
            text(tools.jira_create(params(args)).await).unwrap_err();
        }
        let preview = text(
            tools
                .jira_create(params(with("dry_run", json!(true))))
                .await,
        )
        .unwrap();
        assert!(preview.contains("/rest/api/2/issue"), "{preview}");
        assert_eq!(writes(&server).await, 0);

        let created = text(tools.jira_create(params(create)).await).unwrap();
        assert!(created.contains("PROJ-9"), "{created}");
    }

    #[tokio::test]
    async fn jira_comments_are_wiki_markup_both_ways() {
        let server = MockServer::start().await;
        mount_project_type_at(&server, 2, "PROJ-1", "software").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0, "total": 1, "comments": [comment_json("7", BODY)]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", BODY)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(json!({"body": BODY})))
            .respond_with(ResponseTemplate::new(201).set_body_json(comment_json("8", BODY)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .and(body_json(json!({"body": "new"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", "new")))
            .expect(1)
            .mount(&server)
            .await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();

        let list = json!({"key": "PROJ-1", "action": "list", "format": "wiki"});
        let listed = text(tools.jira_comment(params(list)).await).unwrap();
        let listed: serde_norway::Value = serde_norway::from_str(&listed).unwrap();
        assert_eq!(listed[0]["body_wiki"].as_str(), Some(BODY));

        let read = json!({"key": "PROJ-1", "comment_id": "7", "format": "wiki"});
        assert_eq!(
            text(tools.jira_comment_read(params(read)).await),
            Ok(BODY.to_string())
        );
        let section = json!({
            "key": "PROJ-1", "comment_id": "7", "format": "wiki", "section": "Title",
        });
        text(tools.jira_comment_read(params(section)).await).unwrap_err();

        let add = json!({"key": "PROJ-1", "action": "add", "format": "wiki", "body": BODY});
        for (key, value) in [
            ("internal", json!(true)),
            ("upload_images", json!(true)),
            ("body", Value::Null),
        ] {
            let mut args = add.clone();
            args[key] = value;
            text(tools.jira_comment(params(args)).await).unwrap_err();
        }
        let mut dry_run = add.clone();
        dry_run["dry_run"] = json!(true);
        let preview = text(tools.jira_comment(params(dry_run)).await).unwrap();
        assert!(
            preview.contains("/rest/api/2/issue/PROJ-1/comment"),
            "{preview}"
        );
        assert_eq!(writes(&server).await, 0);
        let added = text(tools.jira_comment(params(add)).await).unwrap();
        assert!(added.contains("Comment 8 added"), "{added}");

        let edit = json!({"key": "PROJ-1", "comment_id": "7", "format": "wiki", "body": "new"});
        for (key, value) in [("upload_images", json!(true)), ("format", json!("adf"))] {
            let mut args = edit.clone();
            args[key] = value;
            text(tools.jira_comment_edit(params(args)).await).unwrap_err();
        }
        let edited = text(tools.jira_comment_edit(params(edit)).await).unwrap();
        assert!(edited.contains("body_wiki: new"), "{edited}");
    }

    #[tokio::test]
    async fn without_the_format_a_token_is_refused_and_told_of_it() {
        let server = MockServer::start().await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();
        let errors = [
            text(tools.jira_read(params(json!({"key": "PROJ-1"}))).await),
            text(
                tools
                    .jira_write(params(json!({"key": "PROJ-1", "content": "h1. A"})))
                    .await,
            ),
            text(
                tools
                    .jira_comment(params(
                        json!({"key": "PROJ-1", "action": "add", "body": "h1. A"}),
                    ))
                    .await,
            ),
        ];
        for error in errors {
            let error = error.unwrap_err();
            assert!(error.contains("nothing was sent"), "{error}");
            assert!(error.contains("--format wiki"), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
