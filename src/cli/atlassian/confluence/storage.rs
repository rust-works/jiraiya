//! What `--format storage` does on the Confluence commands for Server and Data
//! Center: storage format, sent and returned as it is
//! ([ADR-0012](../../../../docs/adrs/adr-0012.md)).

use anyhow::{Context, Result};

use crate::atlassian::confluence_api::{
    ConfluenceApi, NewStorageContent, StorageComment, StorageCommentEdit, StorageVersionCheck,
};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::confluence_write::{
    unrecorded_message_note, would_update_verdict, written_message, NO_CHANGES_VERDICT,
};
use crate::cli::atlassian::confluence::comment::CommentKindFilter;
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::output_text;
use crate::utils::terminal::{self, safe_eprintln, safe_println, Document};

/// Writes the body of a page or blog post, as Confluence holds it, to
/// `out_file` or standard output, and reports its version, which a write back
/// takes, on standard error.
pub(crate) async fn run_read(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    version: Option<u32>,
    out_file: Option<&str>,
) -> Result<()> {
    let content = api.read_storage_body(content_type, id, version).await?;
    // Nothing is added to the body, not even a final newline.
    output_text(&content.body, Document::Text, out_file)?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    let noun = content_type.noun();
    match version {
        Some(_) => safe_eprintln!("Version {} of {noun} {id}", content.version),
        None => safe_eprintln!(
            "The {noun} is at version {0}: a write with --format storage takes \
             --expected-version {0}",
            content.version
        ),
    }
    Ok(())
}

/// What `write --format storage` writes, and how.
pub(crate) struct WriteStorage<'a> {
    /// Page or blog post.
    pub(crate) content_type: ConfluenceContentType,
    /// Content ID.
    pub(crate) id: &'a str,
    /// The new body.
    pub(crate) body: &'a str,
    /// The version it may replace.
    pub(crate) check: StorageVersionCheck,
    /// Version message.
    pub(crate) message: Option<&'a str>,
    /// Sends a body that is the one already held.
    pub(crate) allow_unchanged: bool,
    /// Asks no question.
    pub(crate) force: bool,
    /// Sends nothing.
    pub(crate) dry_run: bool,
}

/// Replaces the body of a page or blog post, asking `confirm` first unless
/// forced.
pub(crate) async fn run_write<C>(
    api: &ConfluenceApi,
    write: &WriteStorage<'_>,
    confirm: C,
) -> Result<()>
where
    C: FnOnce() -> Result<bool>,
{
    let plan = api
        .plan_storage_write(
            write.content_type,
            write.id,
            write.body,
            write.check,
            write.message,
        )
        .await?;
    let (noun, id) = (write.content_type.noun(), write.id);
    if plan.unchanged && !write.allow_unchanged {
        if write.dry_run {
            safe_println!("{NO_CHANGES_VERDICT}");
        }
        safe_println!("No changes to {noun} {id}; nothing was sent.");
        return Ok(());
    }
    if write.dry_run {
        safe_println!(
            "{}",
            would_update_verdict(
                Some(plan.based_on),
                Some(plan.next_version()),
                plan.unchanged
            )
        );
        safe_println!(
            "Dry run for {noun} {id}, which is at version {}:",
            plan.based_on
        );
        return print_request("PUT", &plan.path(), &plan.request);
    }
    if !write.force {
        safe_println!(
            "About to replace the body of {noun} {id} (version {}) with {} bytes of storage \
             format.",
            plan.based_on,
            write.body.len()
        );
        if !confirm()? {
            return Ok(());
        }
    }
    let outcome = api.send_storage_write(&plan).await?;
    let mut report = written_message(write.content_type, id, outcome);
    if outcome.kept().is_some() {
        report.push_str(unrecorded_message_note(write.message));
    }
    safe_println!("{report}");
    Ok(())
}

/// Creates a page or blog post and prints its ID, or with `dry_run` the
/// request.
pub(crate) async fn run_create(
    api: &ConfluenceApi,
    new: &NewStorageContent<'_>,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        let request = new.request()?;
        api.require_server_dc_storage()?;
        safe_println!("Dry run: would create {}", new.content_type.noun());
        return print_request("POST", "/rest/api/content", &request);
    }
    safe_println!("{}", api.create_storage_content(new).await?);
    Ok(())
}

/// Prints the request a dry run would send.
fn print_request(method: &str, path: &str, body: &serde_json::Value) -> Result<()> {
    let body = serde_json::to_string_pretty(body).context("Failed to render the request")?;
    safe_println!(
        "{method} {}\n{}",
        terminal::line(path),
        terminal::json(&body)
    );
    Ok(())
}

/// The comments of `kind` on a page or blog post, at most `limit` of them (0
/// for all), and how many there are. With [`CommentKindFilter::All`] they are
/// in the order they were written.
pub(crate) async fn fetch_comments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    kind: CommentKindFilter,
    limit: usize,
) -> Result<(Vec<StorageComment>, usize)> {
    let mut comments = api.list_storage_comments(content_type, id).await?;
    match kind {
        CommentKindFilter::Footer => comments.retain(|c| c.kind == CommentKind::Footer),
        CommentKindFilter::Inline => comments.retain(|c| c.kind == CommentKind::Inline),
        CommentKindFilter::All => comments.sort_by(|a, b| a.created.cmp(&b.created)),
    }
    let total = comments.len();
    if limit > 0 {
        comments.truncate(limit);
    }
    Ok((comments, total))
}

/// Lists the comments of a page or blog post with their storage bodies.
pub(crate) async fn run_list_comments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    kind: CommentKindFilter,
    limit: usize,
    output: &OutputFormat,
) -> Result<()> {
    let (comments, total) = fetch_comments(api, content_type, id, kind, limit).await?;
    if comments.len() < total {
        safe_eprintln!(
            "Showing {} of {total} comments. Pass --limit 0 to see all of them.",
            comments.len()
        );
    }
    print_listing(&comments, output, || comments_listing(&comments))
}

/// The table and text of a listing of storage comments.
fn comments_listing(comments: &[StorageComment]) -> Listing {
    let columns = [
        "ID", "AUTHOR", "CREATED", "KIND", "VERSION", "REPLY TO", "BODY",
    ];
    let rows = comments.iter().map(|comment| {
        vec![
            Cell::new(&comment.id),
            Cell::new(&comment.author),
            Cell::new(&comment.created),
            Cell::new(comment.kind.to_string()),
            Cell::new(comment.version.to_string()),
            Cell::new(comment.parent_comment_id.clone().unwrap_or_default()),
            Cell::new(&comment.body_storage),
        ]
    });
    let text = if comments.is_empty() {
        "No comments.\n".to_string()
    } else {
        comments
            .iter()
            .map(|comment| {
                let reply = comment
                    .parent_comment_id
                    .as_deref()
                    .map(|parent| format!(", reply to {parent}"))
                    .unwrap_or_default();
                format!(
                    "{} [{}] {} {} (version {}{reply})\n{}\n",
                    comment.id,
                    comment.kind,
                    comment.author,
                    comment.created,
                    comment.version,
                    comment.body_storage
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    Listing::new(Table::new(columns).rows(rows)).text(text)
}

/// Adds a footer comment.
pub(crate) async fn run_add_comment(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    body: &str,
) -> Result<()> {
    let added = api.add_storage_comment(content_type, id, body).await?;
    let noun = content_type.noun();
    let flag = if content_type == ConfluenceContentType::BlogPost {
        " --blog"
    } else {
        ""
    };
    match added {
        Some(comment) => safe_println!("Added comment {comment} to {noun} {id}."),
        None => safe_println!(
            "Added a comment to {noun} {id}. Confluence did not return its ID; `jiraiya \
             confluence comment list {id}{flag} --format storage` shows it."
        ),
    }
    Ok(())
}

/// Replies to a comment.
pub(crate) async fn run_reply(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    body: &str,
) -> Result<()> {
    match api.reply_storage_comment(comment_id, kind, body).await? {
        Some(reply) => safe_println!("Added reply {reply} to {kind} comment {comment_id}."),
        None => safe_println!(
            "Added a reply to {kind} comment {comment_id}. Confluence did not return its ID; \
             `jiraiya confluence comment list --format storage` on its page or blog post shows it."
        ),
    }
    Ok(())
}

/// Replaces the body of a comment.
pub(crate) async fn run_edit_comment(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    body: &str,
    expected_version: Option<u32>,
) -> Result<()> {
    match api
        .edit_storage_comment(comment_id, kind, body, expected_version)
        .await?
    {
        StorageCommentEdit::Edited(version) => {
            safe_println!("Updated {kind} comment {comment_id} to version {version}.");
        }
        StorageCommentEdit::Unchanged(version) => safe_println!(
            "No changes to {kind} comment {comment_id} (version {version}); nothing was sent."
        ),
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clap::Parser;
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::cli::atlassian::confluence::create::CreateCommand;
    use crate::cli::atlassian::confluence::read::run_read_storage_content;
    use crate::cli::atlassian::confluence::write::WriteCommand;
    use crate::test_support::wiki::{content_json, mount_content, PatEnv, STORAGE_BODY};

    use ConfluenceContentType::{BlogPost, Page};

    fn dc(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(crate::test_support::pat_client(&server.uri()))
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

    fn body_file(body: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body.xml");
        std::fs::write(&file, body).unwrap();
        let file = file.to_str().unwrap().to_string();
        (dir, file)
    }

    async fn mount_put(server: &MockServer, body: &str, times: u64) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/content/12"))
            .and(body_json(json!({
                "id": "12",
                "type": "page",
                "title": "Title",
                "version": {"number": 8},
                "body": {"storage": {"value": body, "representation": "storage"}},
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn what_a_read_saves_is_what_a_write_sends() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, STORAGE_BODY).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.xml");
        let out = out.to_str().unwrap();
        run_read_storage_content(&dc(&server), Page, "12", None, Some(out))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(out).unwrap(), STORAGE_BODY);
        // Printed, with a version that is not the current one.
        run_read(&dc(&server), Page, "12", Some(7), None)
            .await
            .unwrap();

        // Written straight back, there is nothing to send.
        let write = WriteStorage {
            content_type: Page,
            id: "12",
            body: STORAGE_BODY,
            check: StorageVersionCheck::Expected(7),
            message: None,
            allow_unchanged: false,
            force: true,
            dry_run: false,
        };
        run_write(&dc(&server), &write, || Ok(false)).await.unwrap();
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn a_write_asks_first_and_a_dry_run_sends_nothing() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, "<p>old</p>").await;
        mount_put(&server, STORAGE_BODY, 1).await;
        let write = |force, dry_run| WriteStorage {
            content_type: Page,
            id: "12",
            body: STORAGE_BODY,
            check: StorageVersionCheck::Expected(7),
            message: None,
            allow_unchanged: false,
            force,
            dry_run,
        };
        let api = dc(&server);
        run_write(&api, &write(false, true), || Ok(true))
            .await
            .unwrap();
        run_write(&api, &write(false, false), || Ok(false))
            .await
            .unwrap();
        assert_eq!(writes(&server).await, 0);
        run_write(&api, &write(false, false), || Ok(true))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_write_command_sends_the_file_as_it_is() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 7, "<p>old</p>").await;
        mount_put(&server, STORAGE_BODY, 1).await;
        let _env = PatEnv::set(&server.uri());
        let (_dir, file) = body_file(STORAGE_BODY);
        let command = WriteCommand::try_parse_from([
            "write",
            "12",
            &file,
            "--format",
            "storage",
            "--expected-version",
            "7",
            "--force",
        ])
        .unwrap();
        command.execute().await.unwrap();
    }

    #[tokio::test]
    async fn the_write_command_refuses_what_it_cannot_do_before_any_request() {
        let server = MockServer::start().await;
        let _env = PatEnv::set(&server.uri());
        let (_dir, file) = body_file("<p/>");
        let storage = ["--format", "storage"];
        for (args, wanted) in [
            (&[][..], "needs --expected-version"),
            (
                &["--ignore-version", "--detach-comments"],
                "--detach-comments",
            ),
            (
                &["--ignore-version", "--allow-mismatch"],
                "--allow-mismatch",
            ),
            (&["--ignore-version", "--unlink-media"], "--unlink-media"),
            (&["--ignore-version", "--upload-images"], "--upload-images"),
            (
                &["--ignore-version", "--overwrite-editor-draft"],
                "--overwrite-editor-draft",
            ),
        ] {
            let command = WriteCommand::try_parse_from(
                ["write", "12", &file].iter().chain(&storage).chain(args),
            )
            .unwrap();
            let error = command.execute().await.unwrap_err().to_string();
            assert!(error.contains(wanted), "{error}");
        }
        // The version flag is not ignored where nothing would check it.
        let command =
            WriteCommand::try_parse_from(["write", "12", &file, "--expected-version", "7"])
                .unwrap();
        let error = command.execute().await.unwrap_err().to_string();
        assert!(error.contains("only for --format storage"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_create_command_sends_the_file_as_it_is() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/content"))
            .and(body_json(json!({
                "type": "page",
                "title": "New",
                "space": {"key": "ENG"},
                "body": {"storage": {"value": STORAGE_BODY, "representation": "storage"}},
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "99"})))
            .expect(1)
            .mount(&server)
            .await;
        let _env = PatEnv::set(&server.uri());
        let (_dir, file) = body_file(STORAGE_BODY);
        let base = [
            "create", &file, "--format", "storage", "--space", "ENG", "--title", "New",
        ];
        for extra in [&["--dry-run"][..], &[]] {
            CreateCommand::try_parse_from(base.iter().chain(extra))
                .unwrap()
                .execute()
                .await
                .unwrap();
        }
        for (args, wanted) in [
            (&["create", &file, "--format", "storage"][..], "--space"),
            (
                &["create", &file, "--format", "storage", "--space", "ENG"],
                "--title",
            ),
            (
                &[
                    "create",
                    &file,
                    "--format",
                    "storage",
                    "--space",
                    "ENG",
                    "--title",
                    "N",
                    "--private",
                ],
                "--private",
            ),
        ] {
            let error = CreateCommand::try_parse_from(args)
                .unwrap()
                .execute()
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(wanted), "{error}");
        }
    }

    #[tokio::test]
    async fn comments_are_listed_by_kind_and_limit() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "blogpost", 1, "<p/>").await;
        let comment = |id: &str, location: &str, created: &str| {
            let mut value = content_json(id, "comment", 1, "<p>a,b</p>");
            value["history"] = json!({"createdDate": created});
            value["extensions"] = json!({"location": location});
            if id == "2" {
                value["ancestors"] = json!([{"id": "1", "type": "comment"}]);
            }
            value
        };
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12/child/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                comment("2", "inline", "2026-02-01"),
                comment("1", "footer", "2026-01-01"),
            ]})))
            .mount(&server)
            .await;
        let api = dc(&server);
        for (kind, limit, ids, total) in [
            (CommentKindFilter::All, 0, &["1", "2"][..], 2),
            (CommentKindFilter::All, 1, &["1"], 2),
            (CommentKindFilter::Footer, 0, &["1"], 1),
            (CommentKindFilter::Inline, 25, &["2"], 1),
        ] {
            let (comments, of) = fetch_comments(&api, BlogPost, "12", kind, limit)
                .await
                .unwrap();
            let got: Vec<_> = comments.iter().map(|c| c.id.as_str()).collect();
            assert_eq!((got.as_slice(), of), (ids, total), "{kind:?} {limit}");
        }
        let (comments, _) = fetch_comments(&api, BlogPost, "12", CommentKindFilter::All, 0)
            .await
            .unwrap();
        let csv = comments_listing(&comments).csv_view();
        assert!(csv.contains("\"<p>a,b</p>\""), "{csv}");
        let mut text = Vec::new();
        crate::cli::atlassian::format::write_listing(
            &comments,
            &OutputFormat::Table,
            &mut text,
            || comments_listing(&comments),
        )
        .unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("reply to 1"), "{text}");
        assert!(comments_listing(&[]).table_view().contains("No comments."));
        for output in [OutputFormat::Table, OutputFormat::Json] {
            run_list_comments(&api, BlogPost, "12", CommentKindFilter::All, 1, &output)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_comment_without_a_returned_id_or_change_is_still_reported() {
        let server = MockServer::start().await;
        mount_content(&server, "12", "page", 1, "<p/>").await;
        let mut parent = content_json("7", "comment", 2, "<p>old</p>");
        parent["container"] = json!({"id": "12", "type": "page"});
        Mock::given(method("GET"))
            .and(path("/rest/api/content/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(parent))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(2)
            .mount(&server)
            .await;
        let api = dc(&server);
        run_add_comment(&api, Page, "12", "<p>c</p>").await.unwrap();
        run_reply(&api, "7", CommentKind::Footer, "<p>r</p>")
            .await
            .unwrap();
        run_edit_comment(&api, "7", CommentKind::Footer, "<p>old</p>", Some(2))
            .await
            .unwrap();
        assert_eq!(writes(&server).await, 2);
    }

    #[tokio::test]
    async fn the_comment_commands_send_the_file_as_it_is() {
        use crate::cli::atlassian::confluence::comment::{
            AddCommand, EditCommand, ListCommand, ReplyCommand,
        };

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
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "8"})))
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
        let (_dir, file) = body_file(STORAGE_BODY);

        ListCommand::try_parse_from(["list", "12", "--format", "storage"])
            .unwrap()
            .execute()
            .await
            .unwrap();
        AddCommand::try_parse_from(["add", "12", &file, "--format", "storage"])
            .unwrap()
            .execute()
            .await
            .unwrap();
        let reply = [
            "reply", "7", &file, "--format", "storage", "--kind", "footer",
        ];
        ReplyCommand::try_parse_from(reply)
            .unwrap()
            .execute()
            .await
            .unwrap();
        let edit = [
            "edit", "7", &file, "--format", "storage", "--kind", "footer",
        ];
        EditCommand::try_parse_from(edit)
            .unwrap()
            .execute()
            .await
            .unwrap();
        for request in server.received_requests().await.unwrap() {
            if request.method.as_str() != "GET" {
                let sent: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(sent["body"]["storage"]["value"], STORAGE_BODY);
            }
        }

        let refused = AddCommand::try_parse_from([
            "add",
            "12",
            &file,
            "--format",
            "storage",
            "--upload-images",
        ])
        .unwrap()
        .execute()
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("--upload-images"), "{refused}");
    }
}
