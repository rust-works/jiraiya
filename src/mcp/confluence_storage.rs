//! What `format: "storage"` does in the Confluence tools on Server and Data
//! Center: storage format, sent and returned as it is
//! ([ADR-0012](../../docs/adrs/adr-0012.md)).

use anyhow::{bail, Result};
use rmcp::model::{CallToolResult, ContentBlock as Content};
use serde_json::json;

use crate::atlassian::api::UpdateOutcome;
use crate::atlassian::confluence_api::{
    ConfluenceApi, NewStorageContent, StorageCommentEdit, StorageVersionCheck,
};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::confluence_write::check_version_message;
use crate::atlassian::confluence_write::{
    no_new_version_message, unrecorded_message_note, would_update_verdict, NO_CHANGES_VERDICT,
};
use crate::cli::atlassian::confluence::comment::CommentKindFilter;
use crate::cli::atlassian::confluence::storage;
use crate::data::yaml::to_yaml;

use super::dry_run::{dry_run_outcome_yaml, dry_run_request_yaml, dry_run_skipped_yaml};
use super::truncate::whole_document_result;

/// Whether a `format` argument asks for storage format.
pub(super) fn is_storage(format: Option<&str>) -> bool {
    format.is_some_and(|format| format.eq_ignore_ascii_case("storage"))
}

/// Checks the `format` of a comment tool that is not writing storage format: it
/// reads `content` as JFM and nothing else, so any other value is refused
/// rather than ignored.
pub(super) fn require_jfm(format: Option<&str>) -> Result<()> {
    match format {
        Some(other) if !other.eq_ignore_ascii_case("jfm") => {
            bail!("Invalid format \"{other}\": must be \"jfm\" or \"storage\"")
        }
        _ => Ok(()),
    }
}

/// Refuses the parameters of the converted formats that were given.
pub(super) fn refuse_converted_params(params: &[(bool, &str)]) -> Result<()> {
    if let Some((_, name)) = params.iter().find(|(given, _)| *given) {
        bail!("`{name}` does not apply to `format: \"storage\"`, which sends the body as it is");
    }
    Ok(())
}

/// A read's body, and on Server and Data Center the version it is of, which a
/// write back takes.
pub(super) async fn read(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    version: Option<u32>,
) -> Result<(String, String)> {
    let content = api.read_storage_body(content_type, id, version).await?;
    let note = match version {
        Some(_) => format!("version: {}", content.version),
        None => format!(
            "version: {} (pass it as `expected_version` to write this body back)",
            content.version
        ),
    };
    Ok((content.body, note))
}

/// The answer of an inline read in storage format on Server and Data Center:
/// the body alone and whole, since a write takes it back, and the note apart
/// from it.
pub(super) fn read_result(body: String, note: String) -> CallToolResult {
    let mut result = whole_document_result(body);
    result.content.push(Content::text(note));
    result
}

/// A write of a page or blog post's body.
pub(super) struct Write<'a> {
    /// Page or blog post.
    pub(super) content_type: ConfluenceContentType,
    /// Content ID.
    pub(super) id: &'a str,
    /// The new body.
    pub(super) body: &'a str,
    /// The version it was written from.
    pub(super) expected_version: Option<u32>,
    /// Replaces whatever is there.
    pub(super) ignore_version: bool,
    /// Version message.
    pub(super) message: Option<&'a str>,
    /// Sends a body that is the one already held.
    pub(super) allow_unchanged: bool,
    /// Sends nothing.
    pub(super) dry_run: bool,
}

/// Replaces a body, unless Confluence holds it already.
pub(super) async fn write(api: &ConfluenceApi, write: &Write<'_>) -> Result<String> {
    check_version_message(write.message)?;
    let check = StorageVersionCheck::choose(
        write.expected_version,
        write.ignore_version,
        "`expected_version`",
        "`ignore_version: true`",
    )?;
    let plan = api
        .plan_storage_write(
            write.content_type,
            write.id,
            write.body,
            check,
            write.message,
        )
        .await?;
    let (noun, id) = (write.content_type.noun(), write.id);
    if plan.unchanged && !write.allow_unchanged {
        if write.dry_run {
            let detail = format!("No changes to {noun} {id}; nothing would be sent.");
            return dry_run_skipped_yaml(NO_CHANGES_VERDICT, detail);
        }
        return Ok(format!("No changes to {noun} {id}; nothing was sent.\n"));
    }
    if write.dry_run {
        let outcome = would_update_verdict(
            Some(plan.based_on),
            Some(plan.next_version()),
            plan.unchanged,
        );
        return dry_run_outcome_yaml(outcome, "PUT", plan.path(), Some(plan.request));
    }
    Ok(match api.send_storage_write(&plan).await? {
        UpdateOutcome::NewVersion(version) => format!("Updated {noun} {id} (version {version}).\n"),
        UpdateOutcome::KeptVersion(version) => {
            format!(
                "{}.{}\n",
                no_new_version_message(noun, id, version),
                unrecorded_message_note(write.message)
            )
        }
        UpdateOutcome::Unreported => format!("Updated {noun} {id}.\n"),
    })
}

/// Creates a page or blog post and gives its ID, or with `dry_run` the
/// request.
pub(super) async fn create(
    api: &ConfluenceApi,
    new: &NewStorageContent<'_>,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let request = new.request()?;
        api.require_server_dc_storage()?;
        return dry_run_request_yaml("POST", "/rest/api/content".to_string(), Some(request));
    }
    api.create_storage_content(new).await
}

/// The comments of a page or blog post as YAML, each with its `body_storage`.
pub(super) async fn list_comments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    kind: CommentKindFilter,
    limit: usize,
) -> Result<String> {
    let (comments, total) = storage::fetch_comments(api, content_type, id, kind, limit).await?;
    let yaml = to_yaml(&comments)?;
    Ok(if comments.len() < total {
        format!(
            "# Showing {} of {total} comments; pass `limit: 0` for all of them.\n{yaml}",
            comments.len()
        )
    } else {
        yaml
    })
}

/// Adds a footer comment.
pub(super) async fn add_comment(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    body: &str,
) -> Result<String> {
    let added = api.add_storage_comment(content_type, id, body).await?;
    to_yaml(&json!({"ok": true, "id": id, "comment_id": added}))
}

/// Replies to a comment.
pub(super) async fn reply(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    body: &str,
) -> Result<String> {
    let added = api.reply_storage_comment(comment_id, kind, body).await?;
    to_yaml(&json!({"ok": true, "id": added, "parent_comment_id": comment_id}))
}

/// Replaces the body of a comment.
pub(super) async fn edit_comment(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    body: &str,
    expected_version: Option<u32>,
) -> Result<String> {
    let (message, version) = match api
        .edit_storage_comment(comment_id, kind, body, expected_version)
        .await?
    {
        StorageCommentEdit::Edited(version) => (format!("Comment {comment_id} updated."), version),
        StorageCommentEdit::Unchanged(version) => (
            format!("No changes to comment {comment_id}; nothing was sent."),
            version,
        ),
    };
    to_yaml(&json!({"ok": true, "id": comment_id, "version": version, "message": message}))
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

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::mcp::server::JiraiyaServer;
    use crate::test_support::wiki::{content_json, mount_content, PatEnv, STORAGE_BODY};

    fn params<T: DeserializeOwned>(value: Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    /// The texts of a successful result, or the error's.
    fn texts<E: std::fmt::Display>(
        result: Result<CallToolResult, E>,
    ) -> Result<Vec<String>, String> {
        let result = result.map_err(|error| error.to_string())?;
        let value = serde_json::to_value(&result).unwrap();
        let texts: Vec<String> = value["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|content| content["text"].as_str().unwrap().to_string())
            .collect();
        if result.is_error.unwrap_or(false) {
            Err(texts.concat())
        } else {
            Ok(texts)
        }
    }

    async fn writes(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.method.as_str() != "GET")
            .count()
    }

    fn storage_value() -> Value {
        json!({"storage": {"value": STORAGE_BODY, "representation": "storage"}})
    }

    #[tokio::test]
    async fn reads_give_the_body_alone_and_the_version_apart() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, STORAGE_BODY).await;
        mount_content(&server, "13", "blogpost", 2, STORAGE_BODY).await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();

        let page = texts(
            tools
                .confluence_read(params(json!({"id": "12", "format": "storage"})))
                .await,
        )
        .unwrap();
        assert_eq!(page[0], STORAGE_BODY);
        assert!(page[1].starts_with("version: 7 "), "{}", page[1]);
        let post = texts(
            tools
                .confluence_blog_read(params(
                    json!({"id": "13", "format": "storage", "version": 2}),
                ))
                .await,
        )
        .unwrap();
        assert_eq!(post, [STORAGE_BODY, "version: 2"]);

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("page.xml");
        let summary = texts(
            tools
                .confluence_read_to_file(params(json!({
                    "id": "12", "format": "storage", "output_file": out.to_str().unwrap()
                })))
                .await,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), STORAGE_BODY);
        let summary: Value = serde_norway::from_str(&summary[0]).unwrap();
        assert_eq!(summary["version"], 7);
        assert_eq!(summary["format"], "storage");

        // Without the format the refusal stays, and names it.
        let refused = texts(tools.confluence_read(params(json!({"id": "12"}))).await).unwrap_err();
        assert!(refused.contains("`format: \"storage\"`"), "{refused}");
    }

    #[tokio::test]
    async fn a_write_that_made_no_version_says_the_message_was_not_recorded() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, "<p>old</p>").await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/content/12"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"version": {"number": 7}})),
            )
            .mount(&server)
            .await;
        let _env = PatEnv::set(&server.uri());
        let done = texts(
            JiraiyaServer::new()
                .confluence_write(params(json!({
                    "id": "12", "format": "storage", "content": STORAGE_BODY,
                    "expected_version": 7, "version_message": "why"
                })))
                .await,
        )
        .unwrap();
        assert!(
            done[0].contains("still at version 7. The version message was not recorded."),
            "{}",
            done[0]
        );
    }

    #[tokio::test]
    async fn writes_send_the_body_as_it_is_and_check_the_version() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, "<p>old</p>").await;
        mount_content(&server, "13", "blogpost", 7, "<p>old</p>").await;
        for (id, kind, answer) in [
            ("12", "page", json!({})),
            ("13", "blogpost", json!({"version": {"number": 8}})),
        ] {
            Mock::given(method("PUT"))
                .and(path(format!("/rest/api/content/{id}")))
                .and(body_json(json!({
                    "id": id,
                    "type": kind,
                    "title": "Title",
                    "version": {"number": 8},
                    "body": storage_value(),
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .expect(1)
                .mount(&server)
                .await;
        }
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();
        let page = |extra: Value| {
            let mut value = json!({"id": "12", "format": "storage", "content": STORAGE_BODY});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            value
        };

        for (extra, wanted) in [
            (json!({}), "needs `expected_version`"),
            (json!({"expected_version": 6}), "Version conflict"),
            (
                json!({"expected_version": 7, "detach_comments": true}),
                "`detach_comments` does not apply",
            ),
            (json!({"expected_version": 7, "content": ""}), "blank"),
        ] {
            let error = texts(tools.confluence_write(params(page(extra))).await).unwrap_err();
            assert!(error.contains(wanted), "{error}");
        }
        let preview = texts(
            tools
                .confluence_write(params(page(
                    json!({"expected_version": 7, "dry_run": true}),
                )))
                .await,
        )
        .unwrap();
        assert!(
            preview[0].contains("/rest/api/content/12"),
            "{}",
            preview[0]
        );
        let preview: Value = serde_norway::from_str(&preview[0]).unwrap();
        assert_eq!(preview["outcome"], "would update v7 -> v8");
        let skipped = texts(
            tools
                .confluence_write(params(page(
                    json!({"expected_version": 7, "content": "<p>old</p>", "dry_run": true}),
                )))
                .await,
        )
        .unwrap();
        let skipped: Value = serde_norway::from_str(&skipped[0]).unwrap();
        assert_eq!(skipped["outcome"], "no changes");
        assert_eq!(skipped["changed"], false);
        assert_eq!(writes(&server).await, 0);

        let done = texts(
            tools
                .confluence_write(params(page(json!({"expected_version": 7}))))
                .await,
        )
        .unwrap();
        assert!(done[0].contains("Updated page 12"), "{}", done[0]);
        let done = texts(
            tools
                .confluence_blog_write(params(json!({
                    "id": "13", "format": "storage", "content": STORAGE_BODY,
                    "ignore_version": true
                })))
                .await,
        )
        .unwrap();
        assert!(
            done[0].contains("Updated blog post 13 (version 8)."),
            "{}",
            done[0]
        );
        let unchanged = texts(
            tools
                .confluence_write(params(page(
                    json!({"content": "<p>old</p>", "expected_version": 7}),
                )))
                .await,
        )
        .unwrap();
        assert!(
            unchanged[0].contains("nothing was sent"),
            "{}",
            unchanged[0]
        );

        // The version is not dropped where nothing would check it.
        for result in [
            tools
                .confluence_write(params(
                    json!({"id": "12", "content": "x", "expected_version": 7}),
                ))
                .await,
            tools
                .confluence_blog_write(params(
                    json!({"id": "13", "content": "x", "expected_version": 7}),
                ))
                .await,
        ] {
            let error = texts(result).unwrap_err();
            assert!(error.contains("`expected_version` is only for"), "{error}");
        }
    }

    #[tokio::test]
    async fn creates_post_the_content_as_it_is() {
        let server = MockServer::start().await;
        for kind in ["page", "blogpost"] {
            Mock::given(method("POST"))
                .and(path("/rest/api/content"))
                .and(body_json(json!({
                    "type": kind,
                    "title": "New",
                    "space": {"key": "ENG"},
                    "body": storage_value(),
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "99"})))
                .expect(1)
                .mount(&server)
                .await;
        }
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();
        let new = json!({
            "format": "storage", "space_key": "ENG", "title": "New", "content": STORAGE_BODY
        });

        let id = texts(tools.confluence_create(params(new.clone())).await).unwrap();
        assert_eq!(id[0].trim(), "99");
        texts(tools.confluence_blog_create(params(new.clone())).await).unwrap();
        let mut preview = new;
        preview["dry_run"] = json!(true);
        let preview = texts(tools.confluence_create(params(preview)).await).unwrap();
        assert!(preview[0].contains("method: POST"), "{}", preview[0]);

        for (value, wanted) in [
            (
                json!({"format": "storage", "document": "---\ntitle: T\nspace_key: S\n---\n"}),
                "`document` is a JFM document",
            ),
            (
                json!({"format": "storage", "title": "T", "content": "x"}),
                "`space_key` is required",
            ),
            (
                json!({"format": "storage", "space_key": "S", "content": "x"}),
                "`title` is required",
            ),
            (
                json!({"format": "storage", "space_key": "S", "title": "T"}),
                "`content` or `content_path` is required",
            ),
            (
                json!({
                    "format": "storage", "space_key": "S", "title": "T", "content": "x",
                    "live": true
                }),
                "`live` does not apply",
            ),
        ] {
            let error = texts(tools.confluence_create(params(value)).await).unwrap_err();
            assert!(error.contains(wanted), "{error}");
        }
    }

    #[tokio::test]
    async fn comment_tools_pass_storage_format_through() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 1, "<p/>").await;
        let mut parent = content_json("7", "comment", 2, "<p>old</p>");
        parent["container"] = json!({"id": "12", "type": "page"});
        Mock::given(method("GET"))
            .and(path("/rest/api/content/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(parent))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12/child/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                content_json("7", "comment", 2, STORAGE_BODY),
                content_json("8", "comment", 1, STORAGE_BODY),
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "9"})))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/content/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let _env = PatEnv::set(&server.uri());
        let tools = JiraiyaServer::new();

        let listed = texts(
            tools
                .confluence_comment_list(params(json!({"id": "12", "format": "storage"})))
                .await,
        )
        .unwrap();
        let listed: Value = serde_norway::from_str(&listed[0]).unwrap();
        assert_eq!(listed[0]["body_storage"], STORAGE_BODY);
        let limited = texts(
            tools
                .confluence_comment_list(params(
                    json!({"id": "12", "format": "storage", "limit": 1}),
                ))
                .await,
        )
        .unwrap();
        assert!(limited[0].starts_with("# Showing 1 of 2"), "{}", limited[0]);

        let body = json!({"id": "12", "content": STORAGE_BODY, "format": "storage"});
        let added = texts(tools.confluence_comment_add(params(body)).await).unwrap();
        assert!(added[0].contains("comment_id: \"9\""), "{}", added[0]);
        let answer = json!({
            "comment_id": "7", "kind": "footer", "content": STORAGE_BODY, "format": "storage"
        });
        texts(tools.confluence_comment_reply(params(answer.clone())).await).unwrap();
        let edited = texts(tools.confluence_comment_edit(params(answer.clone())).await).unwrap();
        assert!(edited[0].contains("version: 3"), "{}", edited[0]);
        for request in server.received_requests().await.unwrap() {
            if request.method.as_str() != "GET" {
                let sent: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(sent["body"], storage_value());
            }
        }

        let mut same = answer.clone();
        same["content"] = json!("<p>old</p>");
        let same = texts(tools.confluence_comment_edit(params(same)).await).unwrap();
        assert!(same[0].contains("nothing was sent"), "{}", same[0]);

        let mut page_id = answer.clone();
        page_id["page_id"] = json!("12");
        let error = texts(tools.confluence_comment_edit(params(page_id)).await).unwrap_err();
        assert!(error.contains("`page_id` does not apply"), "{error}");
        let mut unknown = answer;
        unknown["format"] = json!("wiki");
        let error = texts(tools.confluence_comment_reply(params(unknown)).await).unwrap_err();
        assert!(error.contains("Invalid format"), "{error}");
    }

    #[tokio::test]
    async fn comment_tools_refuse_a_format_they_would_drop() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let tools = JiraiyaServer::new();
        // Read as JFM, this would be posted as that literal text.
        let adf = json!({"version": 1, "type": "doc", "content": []}).to_string();
        for format in ["adf", "ADF", "wiki", ""] {
            let add = json!({"id": "12", "content": adf, "format": format});
            let answer = json!({
                "comment_id": "7", "kind": "footer", "content": adf, "format": format
            });
            for result in [
                tools.confluence_comment_add(params(add)).await,
                tools.confluence_comment_reply(params(answer.clone())).await,
                tools.confluence_comment_edit(params(answer)).await,
            ] {
                let error = texts(result).unwrap_err();
                assert!(error.contains("must be \"jfm\" or \"storage\""), "{error}");
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        for format in [None, Some("jfm"), Some("JFM")] {
            super::require_jfm(format).unwrap();
        }
    }
}
