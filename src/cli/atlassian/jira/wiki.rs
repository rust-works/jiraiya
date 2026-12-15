//! What `--format wiki` does on the Jira commands: Server and Data Center
//! wiki markup, sent and returned as it is
//! ([ADR-0012](../../../../docs/adrs/adr-0012.md)).

use anyhow::{Context, Result};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{JiraVisibility, JiraVisibilityChange};
use crate::atlassian::jira_wiki::{check_wiki_comment, JiraWikiComment, WikiDescriptionEffect};
use crate::atlassian::pasted_url::offline_reason;
use crate::atlassian::raw_body::{check_raw_body, RawFormat};
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::{output_text, print_no_notify};
use crate::cli::atlassian::jira::comment_audience::{check_wiki_comment_audience, AddedBy};
use crate::cli::atlassian::jira::visibility::{check_visibility_applied, Caller, RestrictedItem};
use crate::utils::terminal::{
    self, safe_eprintln, safe_print, safe_println, safe_writeln, Document,
};

/// Writes the description of `key`, as Jira holds it, to `out_file` or
/// standard output.
pub(crate) async fn run_read_description(
    client: &AtlassianClient,
    key: &str,
    out_file: Option<&str>,
) -> Result<()> {
    let description = client.get_wiki_description(key).await?;
    if description.text.is_none() {
        safe_eprintln!("warning: {} has no description", description.key);
    }
    output_body(description.text.as_deref().unwrap_or_default(), out_file)
}

/// Writes `text` with nothing added to it.
fn output_body(text: &str, out_file: Option<&str>) -> Result<()> {
    output_text(text, Document::Text, out_file)?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    Ok(())
}

/// Replaces the description of `key` with `text`, asking `confirm` first
/// unless `force`.
pub(crate) async fn run_write_description<C>(
    client: &AtlassianClient,
    key: &str,
    text: &str,
    force: bool,
    dry_run: bool,
    confirm: C,
) -> Result<()>
where
    C: FnOnce() -> Result<bool>,
{
    let effect = client.plan_wiki_description(key, text).await?;
    let WikiDescriptionEffect::Overwrite { replaced } = effect else {
        safe_println!("No writable changes for {key}; nothing was sent.");
        return Ok(());
    };
    let change = format!(
        "  description: will overwrite ({replaced} bytes of wiki markup with {})",
        text.len()
    );
    if dry_run {
        let (url, body) = client.wiki_description_request(key, text)?;
        safe_println!("Dry run for {key}:\n{change}\n");
        return print_request("PUT", &client.path_of(&url), &body);
    }
    if !force {
        safe_println!("About to update {key}:\n{change}");
        print_no_notify(client);
        if !confirm()? {
            return Ok(());
        }
    }
    client.update_wiki_description(key, text).await?;
    safe_println!("Updated {key} successfully.");
    Ok(())
}

/// The dry run of a description write. Without credentials only the input is
/// checked.
pub(crate) async fn run_write_dry_run<F>(key: &str, text: &str, make_client: F) -> Result<()>
where
    F: FnOnce() -> Result<AtlassianClient>,
{
    match make_client() {
        Ok(client) => run_write_description(&client, key, text, true, true, || Ok(false)).await,
        Err(err) => {
            let err = offline_reason(err)?;
            check_raw_body(text, RawFormat::Wiki)?;
            safe_eprintln!(
                "warning: {key} was not read ({err:#}), so the description was not compared \
                 with its current one"
            );
            safe_println!(
                "Dry run for {key}:\n  description: {} bytes of wiki markup",
                { text.len() }
            );
            safe_println!(
                "{}",
                terminal::json(&serde_json::to_string_pretty(&serde_json::json!({
                    "fields": { "description": text }
                }))?)
            );
            Ok(())
        }
    }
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

/// What `jira create --format wiki` creates.
pub(crate) struct NewWikiIssue<'a> {
    /// Project key.
    pub(crate) project: &'a str,
    /// Issue type name.
    pub(crate) issue_type: &'a str,
    /// Summary.
    pub(crate) summary: &'a str,
    /// Description, as wiki markup.
    pub(crate) description: &'a str,
}

/// Creates the issue and prints its key, or with `dry_run` the request. A dry
/// run checks the input only: it reads nothing from the site.
pub(crate) async fn run_create<F>(
    issue: &NewWikiIssue<'_>,
    dry_run: bool,
    make_client: F,
) -> Result<()>
where
    F: FnOnce() -> Result<AtlassianClient>,
{
    check_raw_body(issue.description, RawFormat::Wiki)?;
    let body = AtlassianClient::wiki_create_body(
        issue.project,
        issue.issue_type,
        issue.summary,
        issue.description,
    );
    if dry_run {
        // A client, when there is one, refuses Jira Cloud as the create would.
        match make_client() {
            Ok(client) => client.require_jira_wiki()?,
            Err(err) => {
                offline_reason(err)?;
            }
        }
        safe_println!("Dry run: the issue would be created with");
        safe_println!("{}", terminal::json(&serde_json::to_string_pretty(&body)?));
        return Ok(());
    }
    let client = make_client()?;
    let created = client
        .create_wiki_issue(
            issue.project,
            issue.issue_type,
            issue.summary,
            issue.description,
        )
        .await?;
    safe_println!("{}", created.key);
    Ok(())
}

/// Lists the comments of `key` with their bodies as wiki markup.
pub(crate) async fn run_list_comments(
    client: &AtlassianClient,
    key: &str,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let comments = client.get_wiki_comments(key, limit).await?;
    print_listing(&comments, output, || comments_listing(&comments))
}

/// The columns of `jira comment list`, and a block for each comment in
/// `table`.
fn comments_listing(comments: &[JiraWikiComment]) -> Listing {
    let columns = [
        "ID",
        "AUTHOR",
        "CREATED",
        "RESTRICTED TO",
        "BODY",
        "JSD PUBLIC",
    ];
    let rows = comments.iter().map(|comment| {
        let restriction = comment.visibility.as_ref().map(ToString::to_string);
        vec![
            Cell::new(&comment.id),
            Cell::new(&comment.author),
            Cell::new(&comment.created),
            Cell::new(restriction.unwrap_or_default()),
            Cell::new(&comment.body_wiki),
            Cell::new(
                comment
                    .jsd_public
                    .map(|public| public.to_string())
                    .unwrap_or_default(),
            ),
        ]
    });
    let blocks: Vec<String> = comments
        .iter()
        .map(|comment| {
            let restriction = comment
                .visibility
                .as_ref()
                .map(|v| format!(" | restricted to {v}"))
                .unwrap_or_default();
            let header = format!(
                "ID {} | {} | {}{restriction}",
                comment.id, comment.author, comment.created
            );
            format!(
                "--- {} ---\n{}\n",
                terminal::line(&header),
                comment.body_wiki
            )
        })
        .collect();
    let text = if blocks.is_empty() {
        "No comments.\n".to_string()
    } else {
        blocks.join("\n")
    };
    Listing::new(Table::new(columns).rows(rows)).text(text)
}

/// Writes the body of one comment, as Jira holds it, to `out_file` or
/// standard output.
pub(crate) async fn run_read_comment(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    out_file: Option<&str>,
) -> Result<()> {
    let comment = client.get_wiki_comment(key, comment_id).await?;
    output_body(&comment.body_wiki, out_file)
}

/// Checks and adds a comment of `text`, warning when customers may see it, and
/// returns the line that reports it.
pub(crate) async fn add_comment(
    client: &AtlassianClient,
    key: &str,
    text: &str,
    visibility: Option<&JiraVisibility>,
    caller: Caller,
) -> Result<String> {
    check_comment(client, key, text, visibility, caller).await?;
    let created = client.add_wiki_comment(key, text, visibility).await?;
    let id = &created.id;
    check_visibility_applied(
        RestrictedItem::Comment,
        caller,
        &format!("added comment {id} to {key}"),
        created.visibility.as_ref(),
        visibility
            .cloned()
            .map(JiraVisibilityChange::Restrict)
            .as_ref(),
    )?;
    Ok(match &created.visibility {
        Some(applied) => format!("Comment {id} added to {key} (restricted to {applied})."),
        None => format!("Comment {id} added to {key}."),
    })
}

/// The checks made before a comment is added, or shown as it would be.
pub(crate) async fn check_comment(
    client: &AtlassianClient,
    key: &str,
    text: &str,
    visibility: Option<&JiraVisibility>,
    caller: Caller,
) -> Result<()> {
    client.require_jira_wiki()?;
    check_wiki_comment(text)?;
    check_visibility_target(client, visibility)?;
    check_wiki_comment_audience(client, key, visibility, AddedBy::WikiComment, caller).await
}

/// Server and Data Center name groups by name only.
fn check_visibility_target(
    client: &AtlassianClient,
    visibility: Option<&JiraVisibility>,
) -> Result<()> {
    use crate::atlassian::jira_deployment::ServerDcGap;
    use crate::atlassian::jira_types::JiraVisibilityTarget;
    if matches!(
        visibility,
        Some(JiraVisibility {
            target: JiraVisibilityTarget::Id(_),
            ..
        })
    ) {
        client.require_jira_cloud("Restricting to a group ID", ServerDcGap::GroupIds)?;
    }
    Ok(())
}

/// `jira comment add --format wiki`.
pub(crate) async fn run_add_comment(
    client: &AtlassianClient,
    key: &str,
    text: &str,
    visibility: Option<&JiraVisibility>,
    dry_run: bool,
    writer: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    if dry_run {
        check_comment(client, key, text, visibility, Caller::Cli).await?;
        let (url, body) = client.wiki_comment_request(key, text, visibility)?;
        let body = serde_json::to_string_pretty(&body).context("Failed to render the request")?;
        safe_writeln!(
            writer,
            "A comment would be added to {key}.\n\nPOST {}\n{}",
            terminal::line(&client.path_of(&url)),
            terminal::json(&body)
        )?;
        return Ok(());
    }
    let message = add_comment(client, key, text, visibility, Caller::Cli).await?;
    safe_writeln!(writer, "{}", terminal::line(&message))?;
    Ok(())
}

/// Replaces a comment's body, and its restriction when `change` is given, and
/// checks that Jira applied the change.
pub(crate) async fn edit_comment(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    text: &str,
    change: Option<&JiraVisibilityChange>,
    caller: Caller,
) -> Result<JiraWikiComment> {
    client.require_jira_wiki()?;
    if let Some(JiraVisibilityChange::Restrict(visibility)) = change {
        check_visibility_target(client, Some(visibility))?;
    }
    let updated = client
        .update_wiki_comment(key, comment_id, text, change)
        .await?;
    check_visibility_applied(
        RestrictedItem::Comment,
        caller,
        &format!("updated comment {comment_id} on {key}"),
        updated.visibility.as_ref(),
        change,
    )?;
    Ok(updated)
}

/// `jira comment edit --format wiki`.
pub(crate) async fn run_edit_comment(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    text: &str,
    change: Option<&JiraVisibilityChange>,
) -> Result<()> {
    let updated = edit_comment(client, key, comment_id, text, change, Caller::Cli).await?;
    safe_println!("Comment {comment_id} updated on {key}.");
    let yaml =
        terminal::stdout_yaml(&updated).context("Failed to serialize updated comment as YAML")?;
    safe_print!("{}", yaml);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs;

    use clap::Parser;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_comment_audience::mount_project_type_at;
    use crate::cli::atlassian::format::write_listing;
    use crate::cli::atlassian::jira::comment::{CommentCommand, CommentSubcommands};
    use crate::cli::atlassian::jira::create::CreateCommand;
    use crate::cli::atlassian::jira::read::ReadCommand;
    use crate::cli::atlassian::jira::write::WriteCommand;
    use crate::test_support::wiki::{comment_json, mount_description};

    /// A body that a trim, a newline added or a conversion would change.
    const BODY: &str = "h1. Title\r\n\r\n* {{a}} [~jdoe] ${x}  \n---\n\n\n";

    fn pat(server: &MockServer) -> AtlassianClient {
        crate::test_support::pat_client(&server.uri())
    }

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    /// A file holding `text`, in a directory to keep alive.
    fn file(text: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body");
        fs::write(&path, text).unwrap();
        let path = path.to_str().unwrap().to_string();
        (dir, path)
    }

    fn comment(args: &[&str]) -> CommentSubcommands {
        CommentCommand::try_parse_from(std::iter::once("comment").chain(args.iter().copied()))
            .unwrap()
            .command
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
    async fn a_read_written_to_a_file_is_the_description_and_writes_back_unchanged() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some(BODY)).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.wiki").to_str().unwrap().to_string();

        let read =
            ReadCommand::try_parse_from(["read", "PROJ-1", "--format", "wiki", "--out-file", &out])
                .unwrap();
        read.execute_wiki(&["PROJ-1".to_string()], || Ok((pat(&server), server.uri())))
            .await
            .unwrap();
        assert_eq!(fs::read(&out).unwrap(), BODY.as_bytes());

        let write =
            WriteCommand::try_parse_from(["write", "PROJ-1", &out, "--format", "wiki"]).unwrap();
        write
            .dispatch_asking(
                || Ok(pat(&server)),
                &crate::cli::atlassian::helpers::confirm_uploads,
                |_| panic!("asked about a write that changes nothing"),
            )
            .await
            .unwrap();
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn a_read_refuses_what_would_give_more_than_the_description() {
        for args in [
            &["read", "PROJ-1", "PROJ-2"][..],
            &["read", "PROJ-1", "--all-fields"],
            &["read", "PROJ-1", "--fields", "duedate"],
            &["read", "PROJ-1", "--section", "Title"],
        ] {
            let read =
                ReadCommand::try_parse_from(args.iter().copied().chain(["--format", "wiki"]))
                    .unwrap();
            let keys = read.keys.clone();
            let err = read
                .execute_wiki(&keys, || panic!("made a client"))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("--format wiki"), "{err}");
        }
    }

    async fn write(server: &MockServer, text: &str, args: &[&str], answer: bool) -> Result<()> {
        let (_dir, path) = file(text);
        let command = WriteCommand::try_parse_from(
            ["write", "PROJ-1", &path, "--format", "wiki"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .unwrap();
        command
            .dispatch_asking(
                || Ok(pat(server)),
                &crate::cli::atlassian::helpers::confirm_uploads,
                |_| Ok(answer),
            )
            .await
    }

    #[tokio::test]
    async fn a_write_sends_the_file_as_the_description() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some("old")).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(query_param("notifyUsers", "false"))
            .and(body_json(
                serde_json::json!({"fields": {"description": BODY}}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        // Declined, and a dry run: nothing is sent.
        write(&server, BODY, &[], false).await.unwrap();
        write(&server, BODY, &["--dry-run"], true).await.unwrap();
        assert_eq!(writes(&server).await, 0);

        let (_dir, path) = file(BODY);
        let command = WriteCommand::try_parse_from([
            "write",
            "PROJ-1",
            &path,
            "--format",
            "wiki",
            "--force",
            "--no-notify",
        ])
        .unwrap();
        command
            .dispatch_asking(
                || Ok(pat(&server).with_edit_notifications(false)),
                &crate::cli::atlassian::helpers::confirm_uploads,
                |_| panic!("asked despite --force"),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_write_never_sends_a_document_a_blank_body_or_other_fields() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-1", Some("old")).await;
        for text in ["", "\n", "---\ntype: jira\nkey: PROJ-1\n---\n\nBody\n"] {
            write(&server, text, &["--force"], true).await.unwrap_err();
        }
        for args in [
            &["--assignee", "jdoe"][..],
            &["--reporter", "jdoe"],
            &["--set-field", "Priority=High"],
            &["--upload-images"],
        ] {
            let err = write(&server, "new", args, true).await.unwrap_err();
            assert!(err.to_string().contains("nothing else"), "{err}");
        }
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn a_dry_run_without_credentials_checks_the_input() {
        let offline = || anyhow::bail!("no credentials");
        run_write_dry_run("PROJ-1", BODY, offline).await.unwrap();
        run_write_dry_run("PROJ-1", "---\ntype: jira\n---\n", offline)
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn cloud_takes_no_wiki_markup() {
        let server = MockServer::start().await;
        run_write_dry_run("PROJ-1", BODY, || Ok(cloud(&server)))
            .await
            .unwrap_err();
        let (_dir, path) = file(BODY);
        for dry_run in [&["--dry-run"][..], &[]] {
            let command = CreateCommand::try_parse_from(
                [
                    "create",
                    &path,
                    "--format",
                    "wiki",
                    "--project",
                    "PROJ",
                    "--summary",
                    "s",
                ]
                .into_iter()
                .chain(dry_run.iter().copied()),
            )
            .unwrap();
            let err = command.dispatch(|| Ok(cloud(&server))).await.unwrap_err();
            assert!(err.to_string().contains("Jira Cloud takes ADF"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_create_sends_the_file_as_the_description() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue"))
            .and(body_json(serde_json::json!({"fields": {
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Bug"},
                "summary": "New",
                "description": BODY,
            }})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "1", "key": "PROJ-9", "self": "u"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, path) = file(BODY);
        let create = |args: &[&str]| {
            CreateCommand::try_parse_from(
                ["create", &path, "--format", "wiki"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap()
        };
        let full = ["--project", "PROJ", "--type", "Bug", "--summary", "New"];
        create(&full).dispatch(|| Ok(pat(&server))).await.unwrap();

        let dry_run: Vec<&str> = full.into_iter().chain(["--dry-run"]).collect();
        create(&dry_run)
            .dispatch(|| anyhow::bail!("no credentials"))
            .await
            .unwrap();
        for missing in [
            &["--summary", "New"][..],
            &["--project", "PROJ"],
            &["--project", "PROJ", "--summary", "s", "--set-field", "A=1"],
        ] {
            create(missing)
                .dispatch(|| panic!("made a client"))
                .await
                .unwrap_err();
        }
    }

    #[tokio::test]
    async fn a_missing_description_is_saved_as_an_empty_file() {
        let server = MockServer::start().await;
        mount_description(&server, "PROJ-2", None).await;
        let (_dir, out) = file("left over");
        run_read_description(&pat(&server), "PROJ-2", Some(&out))
            .await
            .unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"");
    }

    #[tokio::test]
    async fn comments_are_listed_and_read_as_wiki_markup() {
        let server = MockServer::start().await;
        let mut restricted = comment_json("8", "internal");
        restricted["visibility"] = serde_json::json!({"type": "role", "value": "Developers"});
        restricted["jsdPublic"] = serde_json::json!(false);
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "total": 2, "comments": [comment_json("7", BODY), restricted]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", BODY)))
            .mount(&server)
            .await;
        let client = pat(&server);
        for output in [OutputFormat::Table, OutputFormat::Json, OutputFormat::Csv] {
            run_list_comments(&client, "PROJ-1", 0, &output)
                .await
                .unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.wiki").to_str().unwrap().to_string();
        let CommentSubcommands::Read(read) = comment(&[
            "read",
            "PROJ-1",
            "7",
            "--format",
            "wiki",
            "--out-file",
            &out,
        ]) else {
            panic!("not a read")
        };
        read.dispatch(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap();
        assert_eq!(fs::read(&out).unwrap(), BODY.as_bytes());

        let CommentSubcommands::Read(read) =
            comment(&["read", "PROJ-1", "7", "--format", "wiki", "--section", "A"])
        else {
            panic!("not a read")
        };
        read.dispatch(|| panic!("made a client")).await.unwrap_err();
    }

    #[test]
    fn a_comment_listing_keeps_the_whole_body_in_csv() {
        let comments: Vec<JiraWikiComment> = Vec::new();
        let csv = |comments: &[JiraWikiComment], output: &OutputFormat| {
            let mut shown = Vec::new();
            write_listing(&comments.to_vec(), output, &mut shown, || {
                comments_listing(comments)
            })
            .unwrap();
            String::from_utf8(shown).unwrap()
        };
        assert!(csv(&comments, &OutputFormat::Table).contains("No comments."));
        let comment = JiraWikiComment {
            id: "7".to_string(),
            author: "J Doe".to_string(),
            author_name: None,
            body_wiki: BODY.to_string(),
            created: String::new(),
            updated: None,
            visibility: None,
            jsd_public: None,
        };
        assert!(csv(&[comment], &OutputFormat::Csv).contains(BODY));
    }

    #[tokio::test]
    async fn an_added_comment_is_sent_as_it_is() {
        let server = MockServer::start().await;
        mount_project_type_at(&server, 2, "PROJ-1", "service_desk").await;
        let mut created = comment_json("9", BODY);
        created["visibility"] = serde_json::json!({"type": "role", "value": "Developers"});
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({
                "body": BODY,
                "visibility": {"type": "role", "value": "Developers"},
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(created))
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, path) = file(BODY);
        let add = |args: &[&str]| {
            let base = ["add", "PROJ-1", &path, "--format", "wiki"];
            let all: Vec<&str> = base.into_iter().chain(args.iter().copied()).collect();
            let CommentSubcommands::Add(add) = comment(&all) else {
                panic!("not an add")
            };
            add
        };
        let role = [
            "--visibility-type",
            "role",
            "--visibility-value",
            "Developers",
        ];
        let dry_run: Vec<&str> = role.into_iter().chain(["--dry-run"]).collect();
        add(&dry_run)
            .execute_wiki(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap();
        assert_eq!(writes(&server).await, 0);
        add(&role)
            .execute_wiki(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap();

        add(&["--internal"])
            .execute_wiki(|| panic!("made a client"))
            .await
            .unwrap_err();
        let err = add(&["--visibility-type", "group", "--visibility-id", "abc"])
            .execute_wiki(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("group"), "{err}");
        assert_eq!(writes(&server).await, 1);
    }

    #[tokio::test]
    async fn no_comment_is_added_when_its_audience_cannot_be_read() {
        let server = MockServer::start().await;
        let (_dir, path) = file(BODY);
        let CommentSubcommands::Add(add) = comment(&["add", "PROJ-1", &path, "--format", "wiki"])
        else {
            panic!("not an add")
        };
        let err = add
            .execute_wiki(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nothing was sent"), "{err}");
        assert_eq!(writes(&server).await, 0);
    }

    #[tokio::test]
    async fn an_edited_comment_is_sent_as_it_is() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", "old")))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/7"))
            .and(body_json(serde_json::json!({"body": BODY})))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json("7", BODY)))
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, path) = file(BODY);
        let CommentSubcommands::Edit(edit) =
            comment(&["edit", "PROJ-1", "7", &path, "--format", "wiki"])
        else {
            panic!("not an edit")
        };
        edit.execute_wiki(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap();

        // A restriction is checked before it is sent: Server/DC takes no group ID.
        let CommentSubcommands::Edit(restrict) = comment(&[
            "edit",
            "PROJ-1",
            "7",
            &path,
            "--format",
            "wiki",
            "--visibility-type",
            "group",
            "--visibility-id",
            "abc",
        ]) else {
            panic!("not an edit")
        };
        let err = restrict
            .execute_wiki(|| Ok((pat(&server), server.uri())))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("group"), "{err}");

        let CommentSubcommands::Edit(edit) = comment(&[
            "edit",
            "PROJ-1",
            "7",
            &path,
            "--format",
            "wiki",
            "--upload-images",
        ]) else {
            panic!("not an edit")
        };
        edit.execute_wiki(|| panic!("made a client"))
            .await
            .unwrap_err();
    }
}
