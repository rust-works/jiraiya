//! CLI command for restoring a Confluence page or blog post from the trash,
//! or restoring an earlier version of it.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::confluence_api::{ConfluenceApi, RESTORED_PAGE_PLACE, RESTORE_CLI};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::editor_draft::{check_restore_draft, OnEditorDraft};
use crate::atlassian::inline_comment::{check_restore_anchors, OnDetach};
use crate::atlassian::recheck::{recheck_restore, recheck_trash_restore};
use crate::cli::atlassian::helpers::{create_client, print_new_warnings, print_write_warnings};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Restores a Confluence page from the trash, or restores an earlier
/// version. Its help is on `ConfluenceSubcommands::Restore`.
#[derive(Parser)]
pub struct RestoreCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Restores this earlier version of a published page, as a new version,
    /// instead of restoring the page from the trash.
    #[arg(long)]
    pub version: Option<u32>,

    /// The message of the new version that `--version` makes.
    #[arg(long, requires = "version")]
    pub message: Option<String>,

    /// Also restores the title the version had (with `--version`). Refused
    /// when another page of the space holds that title now.
    #[arg(long, requires = "version")]
    pub restore_title: bool,

    /// Restores a version that lacks the highlight of open inline comments,
    /// detaching them from the text (with `--version`). Without it such a
    /// restore is refused.
    #[arg(long, requires = "version")]
    pub detach_comments: bool,

    /// Restores even though the page's draft in the Confluence editor differs
    /// from the page, discarding unpublished changes it may hold (with
    /// `--version`). Without it such a restore is refused.
    #[arg(long, requires = "version")]
    pub overwrite_editor_draft: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be restored without restoring it. Reads the page,
    /// and looks up in the space the title a restore from the trash or
    /// `--restore-title` brings back. With `--version`, a page with
    /// inline-comment highlights also has that version's body read, and its
    /// inline comments when the restore changes a highlight.
    #[arg(long)]
    pub dry_run: bool,
}

impl RestoreCommand {
    /// Executes the restore command.
    pub async fn execute(self) -> Result<()> {
        self.execute_as(ConfluenceContentType::Page).await
    }

    /// Restores the ID as `content_type`: a page, or a blog post for
    /// `confluence blog restore`.
    pub(crate) async fn execute_as(self, content_type: ConfluenceContentType) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.execute_with_io(content_type, &api, &mut reader, &mut writer)
            .await
    }

    /// Asks whether to restore `what`, or previews it on a dry run, adding
    /// `note` to either. True when the restore should go ahead.
    fn confirm(
        &self,
        what: &str,
        note: Option<&str>,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<bool> {
        let note = note.map(|note| format!(" {note}")).unwrap_or_default();
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Restore {what}?{note} [y/N] "),
                dry_run_message: &format!("Would restore {what}.{note}"),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        Ok(outcome == GuardOutcome::Proceed)
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        content_type: ConfluenceContentType,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let Some(version) = self.version else {
            let update = api
                .plan_trash_restore_of(content_type, &self.id, Some(RESTORE_CLI))
                .await?;
            print_write_warnings(update.unchecked.as_slice());
            let title = terminal::line(&update.title);
            let what = format!("{content_type} {} ({title}) from the trash", self.id);
            // Only a page has a place in the space's tree to lose.
            let is_page = content_type == ConfluenceContentType::Page;
            let note = is_page.then_some(RESTORED_PAGE_PLACE);
            if self.confirm(&what, note, reader, writer)? {
                // The title may have been taken while the question waited;
                // with `--force` none was asked.
                if !self.force {
                    let warnings = recheck_trash_restore(api, &update).await?;
                    print_new_warnings(&warnings, update.unchecked.as_slice());
                }
                api.send_page_update(&update).await?;
                safe_writeln!(writer, "Restored {what}.")?;
                if is_page {
                    // The restore is done: show that before another request.
                    writer.flush()?;
                    let move_with = format!(
                        "run `jiraiya confluence move {} --target PARENT_ID`",
                        self.id
                    );
                    let (placement, warning) = api.restored_placement(&self.id, &move_with).await;
                    print_write_warnings(warning.as_slice());
                    safe_writeln!(writer, "{}", terminal::line(&placement))?;
                }
            }
            return Ok(());
        };

        let restore = api
            .plan_version_restore_of(
                content_type,
                &self.id,
                version,
                self.message.as_deref(),
                self.restore_title,
                Some(RESTORE_CLI),
            )
            .await?;
        let on_detach = if self.detach_comments {
            OnDetach::Allow
        } else {
            OnDetach::Refuse(Some("pass --detach-comments"))
        };
        let on_editor_draft = if self.overwrite_editor_draft {
            OnEditorDraft::Overwrite
        } else {
            OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"))
        };
        let mut shown: Vec<String> = restore.unchecked.iter().cloned().collect();
        print_write_warnings(&shown);
        let anchor_warnings = check_restore_anchors(api, &restore, on_detach).await?;
        print_write_warnings(&anchor_warnings);
        shown.extend(anchor_warnings);
        let draft_warnings = check_restore_draft(api, &restore, on_editor_draft).await?;
        print_write_warnings(&draft_warnings);
        shown.extend(draft_warnings);
        let title = restore
            .restored_title
            .as_ref()
            .map(|title| format!(" and its title {title:?}"))
            .unwrap_or_default();
        let what = format!(
            "version {version}{title} of {content_type} {} ({}), now at version {}",
            self.id,
            terminal::line(&restore.title),
            restore.current_version
        );
        if self.confirm(&what, None, reader, writer)? {
            // The content may have changed while the question waited; with
            // `--force` none was asked.
            if !self.force {
                let warnings = recheck_restore(api, &restore, on_detach, on_editor_draft).await?;
                print_new_warnings(&warnings, &shown);
            }
            let made = api.send_version_restore(&restore).await?;
            safe_writeln!(
                writer,
                "Restored version {version}{title} of {content_type} {} as version {made}.",
                self.id
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use clap::CommandFactory;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{method, path, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Page 12345 is `status` at version 4, titled Plan, a title no other
    /// page holds.
    async fn setup(status: &str) -> (MockServer, ConfluenceApi) {
        setup_with(status, serde_json::json!([])).await
    }

    /// [`setup`], with the pages of the space that hold the title `holders`.
    async fn setup_with(status: &str, holders: serde_json::Value) -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        crate::test_support::mount_space_title_holders(&server, "1", holders).await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": status, "spaceId": "1",
                "version": {"number": 4},
                "body": {"atlas_doc_format": {"value": "{\"type\":\"doc\",\"version\":1,\"content\":[]}"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/version"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"number": 5})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    /// [`setup`] with a trashed page that, read again without its body after
    /// the restore, is answered with `read_back`.
    async fn setup_read_back(read_back: ResponseTemplate) -> (MockServer, ConfluenceApi) {
        let (server, api) = setup("trashed").await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param_is_missing("body-format"))
            .respond_with(read_back)
            .with_priority(1)
            .mount(&server)
            .await;
        (server, api)
    }

    /// A restored page, under `parent` when it has one.
    fn restored_page(parent: Option<&str>) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
            "parentId": parent, "parentType": parent.map(|_| "page"),
        }))
    }

    /// The paths and queries of the `GET`s `server` received for `route`.
    async fn gets(server: &MockServer, route: &str) -> Vec<Option<String>> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "GET" && r.url.path() == route)
            .map(|r| r.url.query().map(str::to_string))
            .collect()
    }

    fn command(version: Option<u32>) -> RestoreCommand {
        RestoreCommand {
            id: "12345".to_string(),
            version,
            message: None,
            restore_title: false,
            detach_comments: false,
            overwrite_editor_draft: false,
            force: true,
            dry_run: false,
        }
    }

    async fn run(api: &ConfluenceApi, cmd: RestoreCommand, input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(ConfluenceContentType::Page, api, &mut reader, &mut output)
            .await;
        (result, String::from_utf8(output).unwrap())
    }

    /// The bodies of the requests `server` received with `verb`.
    async fn sent(server: &MockServer, verb: &str) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == verb)
            .map(|r| r.body_json().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn the_other_content_types_id_names_the_command_that_restores_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            // From the trash and a version; asked, dry run and forced.
            for version in [None, Some(1)] {
                for (force, dry_run) in [(false, false), (true, true), (true, false)] {
                    let server = MockServer::start().await;
                    mount_read_as_the_other_type(&server, "777", asked).await;
                    let api = ConfluenceApi::new(
                        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap(),
                    );
                    let cmd = RestoreCommand {
                        id: "777".to_string(),
                        force,
                        dry_run,
                        ..command(version)
                    };
                    let mut reader = Cursor::new(b"y\n".to_vec());
                    let mut output = Vec::<u8>::new();
                    let err = cmd
                        .execute_with_io(asked, &api, &mut reader, &mut output)
                        .await
                        .unwrap_err();
                    assert_eq!(err.to_string(), other_type_hint("777", asked, RESTORE_CLI));
                    assert!(output.is_empty());
                    assert!(sent(&server, "PUT").await.is_empty());
                    assert!(sent(&server, "POST").await.is_empty());
                    assert_other_type_probed(&server, "777", asked).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn restores_a_trashed_page() {
        let (server, api) = setup_read_back(restored_page(Some("100"))).await;
        let (result, out) = run(&api, command(None), b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Restored page 12345 (Plan) from the trash.\nIt is now under page 100. Confluence \
             puts it under the space's home page, wherever it was before. To move it, run \
             `jiraiya confluence move 12345 --target PARENT_ID`.\n"
        );
        // The parent is read once the page is restored.
        assert_eq!(
            gets(&server, "/wiki/api/v2/pages/12345").await,
            [Some("body-format=atlas_doc_format".to_string()), None]
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.last().unwrap().method.as_str(), "GET");
        let puts = sent(&server, "PUT").await;
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["status"], "current");
        assert_eq!(puts[0]["version"]["number"], 5);
    }

    #[tokio::test]
    async fn a_restored_page_without_a_parent_is_reported_as_one() {
        let (_server, api) = setup_read_back(restored_page(None)).await;
        let (result, out) = run(&api, command(None), b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Restored page 12345 (Plan) from the trash.\nConfluence reports no parent for it, \
             and does not say where it was before. To move it, run `jiraiya confluence move \
             12345 --target PARENT_ID`.\n"
        );
    }

    #[tokio::test]
    async fn a_failed_read_back_does_not_fail_the_restore() {
        let (server, api) = setup_read_back(ResponseTemplate::new(500)).await;
        let (result, out) = run(&api, command(None), b"").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Restored page 12345 (Plan) from the trash.\nConfluence puts it under the \
                 space's home page, wherever it was before. To move it, "
            ),
            "{out}"
        );
        assert!(out.contains("--target PARENT_ID"), "{out}");
        assert!(!out.contains("It is now"), "{out}");
        assert_eq!(sent(&server, "PUT").await.len(), 1);
    }

    #[tokio::test]
    async fn asks_before_restoring_from_the_trash() {
        let (server, api) = setup("trashed").await;
        let mut cmd = command(None);
        cmd.force = false;
        let (result, out) = run(&api, cmd, b"n\n").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Restore page 12345 (Plan) from the trash? Confluence puts it under the \
                 space's home page, wherever it was before. [y/N] "
            ),
            "{out}"
        );
        assert!(out.contains("Cancelled."));
        assert!(sent(&server, "PUT").await.is_empty());
        assert_eq!(gets(&server, "/wiki/api/v2/pages/12345").await.len(), 1);
    }

    #[tokio::test]
    async fn a_dry_run_of_a_restore_from_the_trash_says_where_the_page_goes() {
        let (server, api) = setup("trashed").await;
        let mut cmd = command(None);
        cmd.dry_run = true;
        let (result, out) = run(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Would restore page 12345 (Plan) from the trash. Confluence puts it under the \
             space's home page, wherever it was before.\n"
        );
        assert!(sent(&server, "PUT").await.is_empty());
        assert_eq!(gets(&server, "/wiki/api/v2/pages/12345").await.len(), 1);
    }

    #[tokio::test]
    async fn a_page_whose_title_was_taken_is_refused_even_in_a_dry_run() {
        for dry_run in [true, false] {
            let (server, api) = setup_with(
                "trashed",
                serde_json::json!([{"id": "555", "title": "Plan", "status": "archived"}]),
            )
            .await;
            let mut cmd = command(None);
            cmd.dry_run = dry_run;
            let (result, out) = run(&api, cmd, b"").await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with(
                    "Page 12345 was not restored from the trash: its title \"Plan\" is taken in \
                     space ENG: archived page 555"
                ),
                "{error}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(sent(&server, "PUT").await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_page_not_in_the_trash_is_refused() {
        let (server, api) = setup("current").await;
        let (result, _) = run(&api, command(None), b"").await;
        assert!(result.unwrap_err().to_string().contains("not in the trash"));
        assert!(sent(&server, "PUT").await.is_empty());
    }

    #[tokio::test]
    async fn restores_a_version() {
        let (server, api) = setup("current").await;
        let mut cmd = command(Some(2));
        cmd.message = Some("Roll back".to_string());
        cmd.restore_title = true;
        let (result, out) = run(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Restored version 2 and its title \"Plan\" of page 12345 as version 5.\n"
        );
        assert_eq!(
            sent(&server, "POST").await,
            [serde_json::json!({
                "operationKey": "restore",
                "params": {"versionNumber": 2, "message": "Roll back", "restoreTitle": true}
            })]
        );
    }

    #[tokio::test]
    async fn a_version_whose_title_was_taken_is_refused_even_in_a_dry_run() {
        for dry_run in [true, false] {
            let (server, api) = setup_with(
                "current",
                serde_json::json!([{"id": "555", "title": "old", "status": "current"}]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param("version", "2"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Old", "status": "historical", "spaceId": "1",
                    "version": {"number": 2}
                })))
                .with_priority(1)
                .mount(&server)
                .await;
            let mut cmd = command(Some(2));
            cmd.restore_title = true;
            cmd.dry_run = dry_run;
            let (result, out) = run(&api, cmd, b"").await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with(
                    "Version 2 of page 12345 was not restored: its title \"Old\" is taken in \
                     space ENG: page 555"
                ),
                "{error}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(sent(&server, "POST").await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_dry_run_of_a_version_restore_names_the_title_it_restores() {
        let (server, api) = setup("current").await;
        let mut cmd = command(Some(3));
        cmd.restore_title = true;
        cmd.dry_run = true;
        let (result, out) = run(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Would restore version 3 and its title \"Plan\" of page 12345 (Plan), now at \
             version 4.\n"
        );
        assert!(sent(&server, "POST").await.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_of_a_version_restore_sends_nothing() {
        let (server, api) = setup("current").await;
        let mut cmd = command(Some(3));
        cmd.dry_run = true;
        let (result, out) = run(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Would restore version 3 of page 12345 (Plan), now at version 4.\n"
        );
        assert!(sent(&server, "POST").await.is_empty());
    }

    #[tokio::test]
    async fn a_version_out_of_range_is_refused() {
        let (server, api) = setup("current").await;
        let (result, _) = run(&api, command(Some(4)), b"").await;
        assert!(result.unwrap_err().to_string().contains("from 1 to 3"));
        assert!(sent(&server, "POST").await.is_empty());
    }

    #[tokio::test]
    async fn a_failing_writer_is_an_error() {
        use crate::test_support::failing_io::FailingWriter;
        for (status, version) in [("trashed", None), ("current", Some(2))] {
            let (_server, api) = setup(status).await;
            let mut reader = Cursor::new(Vec::new());
            let err = command(version)
                .execute_with_io(
                    ConfluenceContentType::Page,
                    &api,
                    &mut reader,
                    &mut FailingWriter,
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"));
        }
    }

    /// A body with the text "rollout plan", highlighted by comment marker
    /// `m` when `marked`.
    fn body(marked: bool) -> String {
        let mut text = serde_json::json!({"type": "text", "text": "rollout plan"});
        if marked {
            text["marks"] = serde_json::json!([
                {"type": "annotation", "attrs": {"id": "m", "annotationType": "inlineComment"}}
            ]);
        }
        serde_json::json!({
            "type": "doc", "version": 1,
            "content": [{"type": "paragraph", "content": [text]}]
        })
        .to_string()
    }

    /// Page 12345 at version 4, whose body has open inline comment 101 on
    /// "rollout plan", and whose version 2 has the text without the
    /// highlight.
    async fn commented_setup() -> (MockServer, ConfluenceApi) {
        use wiremock::matchers::query_param;
        let (server, api) = setup("current").await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("body-format", "atlas_doc_format"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
                "version": {"number": 4},
                "body": {"atlas_doc_format": {"value": body(true)}}
            })))
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("version", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "historical", "spaceId": "1",
                "version": {"number": 2},
                "body": {"atlas_doc_format": {"value": body(false)}}
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/inline-comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "101", "resolutionStatus": "open",
                    "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
                    "properties": {
                        "inlineMarkerRef": "m", "inlineOriginalSelection": "rollout plan"
                    }
                }]
            })))
            .mount(&server)
            .await;
        (server, api)
    }

    #[tokio::test]
    async fn a_version_that_detaches_an_open_comment_is_refused_even_with_force() {
        // Issue #329: restoring the version detached the comment silently.
        for dry_run in [false, true] {
            let (server, api) = commented_setup().await;
            let mut cmd = command(Some(2));
            cmd.dry_run = dry_run;
            let (result, out) = run(&api, cmd, b"").await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with(
                    "Refusing to restore version 2 of page 12345: its body lacks the highlight \
                     of 1 open inline comment (comment 101 on \"rollout plan\")"
                ),
                "{error}"
            );
            assert!(
                error.ends_with("To detach it anyway, pass --detach-comments"),
                "{error}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(sent(&server, "POST").await.is_empty());
        }
    }

    #[tokio::test]
    async fn detach_comments_restores_the_version_that_detaches_them() {
        let (server, api) = commented_setup().await;
        let mut cmd = command(Some(2));
        cmd.detach_comments = true;
        let (result, out) = run(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(out, "Restored version 2 of page 12345 as version 5.\n");
        assert_eq!(sent(&server, "POST").await.len(), 1);
    }

    #[tokio::test]
    async fn a_page_without_highlights_restores_without_reading_the_version() {
        let (server, api) = setup("current").await;
        let (result, _) = run(&api, command(Some(2)), b"").await;
        result.unwrap();
        let gets: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "GET")
            .map(|r| r.url.query().unwrap_or_default().to_string())
            .collect();
        // The page and its editor draft; no version of it.
        assert_eq!(
            gets,
            [
                "body-format=atlas_doc_format",
                "get-draft=true&body-format=atlas_doc_format"
            ]
        );
    }

    /// [`setup`] of a published page whose draft in the Confluence editor
    /// holds an unpublished paragraph.
    async fn edited_setup() -> (MockServer, ConfluenceApi) {
        let (server, api) = setup("current").await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Plan",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        (server, api)
    }

    #[tokio::test]
    async fn a_restore_over_unpublished_editor_changes_is_refused_even_with_force() {
        // Issue #485: the restore discarded the changes without a word.
        for dry_run in [false, true] {
            let (server, api) = edited_setup().await;
            let mut cmd = command(Some(2));
            cmd.dry_run = dry_run;
            let (result, out) = run(&api, cmd, b"").await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with("Refusing to restore version 2 of page 12345: its draft"),
                "{error}"
            );
            assert!(
                error.ends_with("To restore it anyway, pass --overwrite-editor-draft"),
                "{error}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(sent(&server, "POST").await.is_empty());
        }
    }

    #[tokio::test]
    async fn overwrite_editor_draft_restores_over_the_unpublished_changes() {
        let (server, api) = edited_setup().await;
        let mut cmd = command(Some(2));
        cmd.overwrite_editor_draft = true;
        let (result, out) = run(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(out, "Restored version 2 of page 12345 as version 5.\n");
        assert_eq!(sent(&server, "POST").await.len(), 1);
    }

    /// Restores version 2 of published page 12345, asking first and answering
    /// `y`, with an unpublished change saved in the editor while it asks when
    /// `draft_saved`. Returns the result, the output and the numbers of draft
    /// reads and restores.
    async fn restore_asking(
        draft_saved: bool,
        adjust: impl FnOnce(&mut RestoreCommand),
    ) -> (Result<()>, String, usize, usize) {
        let (server, api) = setup("current").await;
        let asked = Arc::new(AtomicBool::new(false));
        if draft_saved {
            crate::test_support::mount_editor_draft_once(
                &server,
                "pages",
                "12345",
                "Plan",
                &crate::test_support::paragraph_body("Saved meanwhile."),
                &asked,
            )
            .await;
        }
        let mut cmd = command(Some(2));
        cmd.force = false;
        adjust(&mut cmd);
        let mut reader = crate::test_support::Answer::reader("y\n", &asked);
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(ConfluenceContentType::Page, &api, &mut reader, &mut output)
            .await;
        (
            result,
            String::from_utf8(output).unwrap(),
            crate::test_support::draft_reads(&server).await,
            sent(&server, "POST").await.len(),
        )
    }

    #[tokio::test]
    async fn a_draft_saved_while_the_prompt_waits_is_not_restored_over() {
        // Issue #555: the draft was only read before the question.
        let (result, out, reads, restores) = restore_asking(true, |_| {}).await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Refusing to restore version 2 of page 12345: its draft"),
            "{error}"
        );
        assert!(
            error.ends_with("To restore it anyway, pass --overwrite-editor-draft"),
            "{error}"
        );
        assert!(out.starts_with("Restore version 2 of page 12345"), "{out}");
        assert_eq!((reads, restores), (2, 0));
    }

    #[tokio::test]
    async fn a_confirmed_restore_reads_the_draft_again_before_sending() {
        for (draft_saved, overwrite) in [(false, false), (true, true)] {
            let (result, out, reads, restores) = restore_asking(draft_saved, |cmd| {
                cmd.overwrite_editor_draft = overwrite;
            })
            .await;
            result.unwrap();
            assert!(out.ends_with("as version 5.\n"), "{out}");
            assert_eq!((reads, restores), (2, 1), "draft saved {draft_saved}");
        }
    }

    /// Serves page 12345 as `status` with the body `body`, which need not be
    /// JSON, once `from` is set, ahead of the page [`setup`] mocks.
    async fn mount_page_once(
        server: &MockServer,
        status: &str,
        body: &str,
        from: &Arc<AtomicBool>,
    ) {
        let from = Arc::clone(from);
        Mock::given(method("GET"))
            .and(move |_: &wiremock::Request| from.load(Ordering::SeqCst))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param_is_missing("get-draft"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": status, "spaceId": "404",
                "version": {"number": 4},
                "body": {"atlas_doc_format": {"value": body}}
            })))
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_body_that_cannot_be_parsed_is_restored_over_once_confirmed() {
        // A likely reason to restore, so the second read is as lenient as the
        // plan's, and needs no more requests than it.
        let (server, api) = setup("current").await;
        mount_page_once(&server, "current", "not JSON", &Arc::new(true.into())).await;
        let mut cmd = command(Some(2));
        cmd.force = false;
        let (result, _) = run(&api, cmd, b"y\n").await;
        result.unwrap();
        assert_eq!(sent(&server, "POST").await.len(), 1);
    }

    #[tokio::test]
    async fn a_page_trashed_while_the_prompt_waits_is_not_restored() {
        let (server, api) = setup("current").await;
        let asked = Arc::new(AtomicBool::new(false));
        mount_page_once(&server, "trashed", "{}", &asked).await;
        let mut cmd = command(Some(2));
        cmd.force = false;
        let mut reader = crate::test_support::Answer::reader("y\n", &asked);
        let error = cmd
            .execute_with_io(
                ConfluenceContentType::Page,
                &api,
                &mut reader,
                &mut Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().starts_with("Page 12345 is trashed"),
            "{error}"
        );
        assert!(sent(&server, "POST").await.is_empty());
    }

    #[tokio::test]
    async fn a_restore_from_the_trash_keeps_the_editor_draft_unread() {
        let (server, api) = setup("trashed").await;
        let (result, _) = run(&api, command(None), b"").await;
        result.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| !r.url.query().unwrap_or_default().contains("get-draft")));
    }

    /// Blog post 777, `status` at version 4 and dated 2026-11-29, whose
    /// version 2 was titled Old; the blog posts of its space holding a title
    /// are `holders`.
    async fn blog_setup(status: &str, holders: serde_json::Value) -> (MockServer, ConfluenceApi) {
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        crate::test_support::mount_space_title_holders(&server, "1", serde_json::json!([])).await;
        crate::test_support::mount_blog_title_lookup(&server, "1", holders).await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .and(query_param("version", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "777", "title": "Old", "status": "historical", "spaceId": "1",
                "version": {"number": 2}
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "777", "title": "Launch", "status": status, "spaceId": "1",
                "version": {"number": 4},
                "body": {"atlas_doc_format": {"value": "{\"type\":\"doc\",\"version\":1,\"content\":[]}"}},
                "_links": {"webui": "/spaces/ENG/blog/2026/11/29/777/launch"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/777/version"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"number": 5})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    async fn run_blog(
        api: &ConfluenceApi,
        cmd: RestoreCommand,
        input: &[u8],
    ) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(
                ConfluenceContentType::BlogPost,
                api,
                &mut reader,
                &mut output,
            )
            .await;
        (result, String::from_utf8(output).unwrap())
    }

    fn blog_command(version: Option<u32>) -> RestoreCommand {
        RestoreCommand {
            id: "777".to_string(),
            ..command(version)
        }
    }

    #[tokio::test]
    async fn restores_a_trashed_blog_post() {
        let (server, api) = blog_setup("trashed", serde_json::json!([])).await;
        let mut cmd = blog_command(None);
        cmd.force = false;
        let (result, out) = run_blog(&api, cmd, b"y\n").await;
        result.unwrap();
        // A blog post has no parent: nothing is said of one, or read.
        assert_eq!(
            out,
            "Restore blog post 777 (Launch) from the trash? [y/N] Restored blog post 777 \
             (Launch) from the trash.\n"
        );
        // Read before the question, and again after the answer.
        assert_eq!(gets(&server, "/wiki/api/v2/blogposts/777").await.len(), 2);
        let puts = sent(&server, "PUT").await;
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["status"], "current");
        assert_eq!(puts[0]["version"]["number"], 5);
    }

    #[tokio::test]
    async fn a_blog_post_whose_title_was_taken_on_its_date_is_refused_even_in_a_dry_run() {
        for dry_run in [true, false] {
            let (server, api) = blog_setup(
                "trashed",
                serde_json::json!([crate::test_support::dated_blog_post(
                    "555",
                    "launch",
                    "2026/11/29"
                )]),
            )
            .await;
            let mut cmd = blog_command(None);
            cmd.dry_run = dry_run;
            let (result, out) = run_blog(&api, cmd, b"").await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with(
                    "Blog post 777 was not restored from the trash: its title \"Launch\" is \
                     taken in space ENG on 2026-11-29: blog post 555"
                ),
                "{error}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(sent(&server, "PUT").await.is_empty());
        }
    }

    #[tokio::test]
    async fn restores_a_blog_post_version_with_its_title() {
        let (server, api) = blog_setup(
            "current",
            serde_json::json!([crate::test_support::dated_blog_post(
                "555",
                "Old",
                "2026/11/28"
            )]),
        )
        .await;
        let mut cmd = blog_command(Some(2));
        cmd.restore_title = true;
        let (result, out) = run_blog(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Restored version 2 and its title \"Old\" of blog post 777 as version 5.\n"
        );
        assert_eq!(
            sent(&server, "POST").await,
            [serde_json::json!({
                "operationKey": "restore",
                "params": {"versionNumber": 2, "restoreTitle": true}
            })]
        );
    }

    #[tokio::test]
    async fn a_dry_run_of_a_blog_post_version_restore_names_the_blog_post() {
        let (server, api) = blog_setup("current", serde_json::json!([])).await;
        let mut cmd = blog_command(Some(3));
        cmd.dry_run = true;
        let (result, out) = run_blog(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Would restore version 3 of blog post 777 (Launch), now at version 4.\n"
        );
        assert!(sent(&server, "POST").await.is_empty());
    }

    #[test]
    fn version_options_need_a_version() {
        for flag in [
            "--message=x",
            "--restore-title",
            "--detach-comments",
            "--overwrite-editor-draft",
        ] {
            let err = RestoreCommand::command()
                .try_get_matches_from(["restore", "12345", flag])
                .unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{flag}"
            );
        }
        RestoreCommand::command()
            .try_get_matches_from(["restore", "12345", "--version", "2", "--restore-title"])
            .unwrap();
    }

    /// End-to-end exercise of the public `execute()` wrapper.
    #[tokio::test]
    async fn execute_reads_credentials_and_restores() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let (server, _api) = setup("trashed").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        command(None).execute().await.unwrap();
        assert_eq!(sent(&server, "PUT").await.len(), 1);
    }

    /// Restores version 2 of page 12345, or of blog post 777, asking first and
    /// answering `y`, on a server prepared by `meanwhile` with what happens
    /// while it asks. Returns the result, the output and the number of
    /// restores sent.
    async fn restore_meanwhile<F>(
        content_type: ConfluenceContentType,
        meanwhile: F,
        adjust: impl FnOnce(&mut RestoreCommand),
    ) -> (Result<()>, String, usize)
    where
        F: AsyncFnOnce(&MockServer, &Arc<AtomicBool>),
    {
        let (server, api) = match content_type {
            ConfluenceContentType::Page => setup("current").await,
            ConfluenceContentType::BlogPost => blog_setup("current", serde_json::json!([])).await,
        };
        if content_type == ConfluenceContentType::Page {
            // Version 2 had another title.
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param("version", "2"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Old", "status": "historical", "spaceId": "1",
                    "version": {"number": 2},
                    "body": {"atlas_doc_format":
                        {"value": "{\"type\":\"doc\",\"version\":1,\"content\":[]}"}}
                })))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let asked = Arc::new(AtomicBool::new(false));
        meanwhile(&server, &asked).await;
        let mut cmd = match content_type {
            ConfluenceContentType::Page => command(Some(2)),
            ConfluenceContentType::BlogPost => blog_command(Some(2)),
        };
        cmd.force = false;
        adjust(&mut cmd);
        let mut reader = crate::test_support::Answer::reader("y\n", &asked);
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(content_type, &api, &mut reader, &mut output)
            .await;
        (
            result,
            String::from_utf8(output).unwrap(),
            sent(&server, "POST").await.len(),
        )
    }

    /// The collection, ID and title of the content [`restore_meanwhile`]
    /// restores, and how a message names it.
    fn restored(content_type: ConfluenceContentType) -> [&'static str; 4] {
        match content_type {
            ConfluenceContentType::Page => ["pages", "12345", "Plan", "page 12345"],
            ConfluenceContentType::BlogPost => ["blogposts", "777", "Launch", "blog post 777"],
        }
    }

    const BOTH: [ConfluenceContentType; 2] =
        [ConfluenceContentType::Page, ConfluenceContentType::BlogPost];

    #[tokio::test]
    async fn a_comment_added_while_the_prompt_waits_is_not_restored_away() {
        // Issue rust-works/jiraiya#651: the comments were only checked before the question.
        for content_type in BOTH {
            let [collection, id, title, target] = restored(content_type);
            for detach in [false, true] {
                let (result, _, restores) = restore_meanwhile(
                    content_type,
                    async |server, asked| {
                        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
                        crate::test_support::mount_comment_added_once(
                            server,
                            collection,
                            id,
                            (title, "1", 4),
                            &empty,
                            asked,
                        )
                        .await;
                    },
                    |cmd| cmd.detach_comments = detach,
                )
                .await;
                if detach {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err().to_string();
                    assert!(
                        error.starts_with(&format!(
                            "Refusing to restore version 2 of {target}: its body lacks the \
                             highlight of 1 open inline comment (comment 101 on \"rollout plan\")"
                        )),
                        "{error}"
                    );
                }
                assert_eq!(restores, usize::from(detach));
            }
        }
    }

    #[tokio::test]
    async fn a_live_doc_edited_while_the_prompt_waits_is_not_restored_over() {
        // Issue rust-works/jiraiya#736: the version stays as it was.
        for (live, title, text, with_title, changed) in [
            (true, "Plan", "Typed meanwhile.", false, Some("its body")),
            (
                true,
                "Renamed",
                "Text.",
                true,
                Some("its title (now \"Renamed\")"),
            ),
            // A restore without the version's title leaves the title alone.
            (true, "Renamed", "Text.", false, None),
            (true, "Plan", "Text.", false, None),
            // A page has its version to tell of a change.
            (false, "Plan", "Typed meanwhile.", false, None),
        ] {
            let (result, _, restores) = restore_meanwhile(
                ConfluenceContentType::Page,
                async |server, asked| {
                    let read = |title: &str, text: &str| {
                        let answer = crate::test_support::content_answer(
                            "12345",
                            "1",
                            ("current", 4),
                            title,
                            &crate::test_support::paragraph_body(text),
                        );
                        if live {
                            crate::test_support::as_live_doc(answer)
                        } else {
                            answer
                        }
                    };
                    Mock::given(method("GET"))
                        .and(path("/wiki/api/v2/pages/12345"))
                        .and(query_param_is_missing("get-draft"))
                        .and(query_param_is_missing("version"))
                        .respond_with(
                            ResponseTemplate::new(200).set_body_json(read("Plan", "Text.")),
                        )
                        .with_priority(3)
                        .mount(server)
                        .await;
                    crate::test_support::mount_content_changed_once(
                        server,
                        "pages",
                        "12345",
                        read(title, text),
                        asked,
                    )
                    .await;
                },
                |cmd| {
                    cmd.restore_title = with_title;
                    cmd.detach_comments = true;
                    cmd.overwrite_editor_draft = true;
                },
            )
            .await;
            match changed {
                Some(changed) => {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        format!(
                            "Refusing to restore version 2 of page 12345: {changed} changed since \
                             the restore was planned, at the same version. It is a live doc, \
                             whose editor publishes what is typed without a new version, so no \
                             version conflict shows this, and the restore would replace what you \
                             have not been shown. Nothing was restored: look at the page, then \
                             run the restore again"
                        )
                    );
                    assert_eq!(restores, 0);
                }
                None => {
                    result.unwrap();
                    assert_eq!(restores, 1, "{title} {text} {with_title} live {live}");
                }
            }
        }
    }

    #[tokio::test]
    async fn content_published_while_the_prompt_waits_is_not_restored_over() {
        // Issue rust-works/jiraiya#652: the restore carries no version, and replaced it.
        for content_type in BOTH {
            let [collection, id, title, target] = restored(content_type);
            let (result, out, restores) = restore_meanwhile(
                content_type,
                async |server, asked| {
                    let asked = Arc::clone(asked);
                    Mock::given(method("GET"))
                        .and(move |_: &wiremock::Request| asked.load(Ordering::SeqCst))
                        .and(path(format!("/wiki/api/v2/{collection}/{id}")))
                        .and(query_param_is_missing("get-draft"))
                        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                            "id": id, "title": title, "status": "current", "spaceId": "1",
                            "version": {"number": 5}
                        })))
                        .with_priority(1)
                        .mount(server)
                        .await;
                },
                |cmd| {
                    cmd.detach_comments = true;
                    cmd.overwrite_editor_draft = true;
                },
            )
            .await;
            assert!(out.contains("now at version 4? [y/N]"), "{out}");
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Refusing to restore version 2 of {target}: it was at version 4 when the \
                     restore was planned, and is at version 5 now, so the restore would replace \
                     a change you have not been shown. Nothing was restored: look at the {content_type}, \
                     then run the restore again"
                )
            );
            assert_eq!(restores, 0);
        }
    }

    #[tokio::test]
    async fn a_title_taken_while_the_prompt_waits_is_not_restored() {
        // Issue rust-works/jiraiya#652: the title was only looked up before the question.
        for content_type in BOTH {
            let [collection, ..] = restored(content_type);
            let (result, out, restores) = restore_meanwhile(
                content_type,
                async |server, asked| {
                    let asked = Arc::clone(asked);
                    let holder = crate::test_support::dated_blog_post("555", "Old", "2026/11/29");
                    Mock::given(method("GET"))
                        .and(move |_: &wiremock::Request| asked.load(Ordering::SeqCst))
                        .and(path(format!("/wiki/api/v2/spaces/1/{collection}")))
                        .respond_with(
                            ResponseTemplate::new(200)
                                .set_body_json(serde_json::json!({"results": [holder]})),
                        )
                        .with_priority(1)
                        .mount(server)
                        .await;
                },
                |cmd| cmd.restore_title = true,
            )
            .await;
            assert!(out.contains("and its title \"Old\""), "{out}");
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("was not restored: its title \"Old\""),
                "{error}"
            );
            assert!(error.contains("555"), "{error}");
            assert_eq!(restores, 0);
        }
    }

    #[tokio::test]
    async fn a_confirmed_restore_with_a_free_title_is_sent() {
        for content_type in BOTH {
            let (result, _, restores) = restore_meanwhile(
                content_type,
                async |_, _| {},
                |cmd| cmd.restore_title = true,
            )
            .await;
            result.unwrap();
            assert_eq!(restores, 1);
        }
    }

    /// Restores trashed page 12345, or trashed blog post 777, asking first and
    /// answering `y`, with its title taken while it asks, or, `restored`, with
    /// the content restored by someone else. Returns the result and the number
    /// of updates sent.
    async fn trash_restore_asking(
        content_type: ConfluenceContentType,
        restored: bool,
        force: bool,
    ) -> (Result<()>, usize) {
        use crate::test_support::{
            content_answer, dated_blog_post, mount_content_changed_once, mount_title_taken_once,
        };
        let (server, api) = match content_type {
            ConfluenceContentType::Page => setup("trashed").await,
            ConfluenceContentType::BlogPost => blog_setup("trashed", serde_json::json!([])).await,
        };
        let (id, collection) = match content_type {
            ConfluenceContentType::Page => ("12345", "pages"),
            ConfluenceContentType::BlogPost => ("777", "blogposts"),
        };
        let asked = Arc::new(AtomicBool::new(false));
        if restored {
            let current = content_answer(
                id,
                "1",
                ("current", 5),
                "Plan",
                &crate::test_support::paragraph_body("Back."),
            );
            mount_content_changed_once(&server, collection, id, current, &asked).await;
        } else {
            let title = match content_type {
                ConfluenceContentType::Page => "Plan",
                ConfluenceContentType::BlogPost => "Launch",
            };
            let holder = dated_blog_post("555", title, "2026/11/29");
            mount_title_taken_once(&server, collection, "1", holder, &asked).await;
        }
        let cmd = RestoreCommand {
            id: id.to_string(),
            force,
            ..command(None)
        };
        let mut reader = crate::test_support::Answer::reader("y\n", &asked);
        let result = cmd
            .execute_with_io(content_type, &api, &mut reader, &mut Vec::new())
            .await;
        (result, sent(&server, "PUT").await.len())
    }

    #[tokio::test]
    async fn a_title_taken_while_the_prompt_waits_is_not_restored_onto() {
        // Issue rust-works/jiraiya#664: the title was only looked up before the question.
        for (content_type, target) in [
            (ConfluenceContentType::Page, "Page 12345"),
            (ConfluenceContentType::BlogPost, "Blog post 777"),
        ] {
            let (result, updates) = trash_restore_asking(content_type, false, false).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(&format!(
                    "{target} was not restored from the trash: its title"
                )),
                "{message}"
            );
            assert_eq!(updates, 0);
        }
    }

    #[tokio::test]
    async fn content_restored_while_the_prompt_waits_is_not_restored_again() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let (result, updates) = trash_restore_asking(content_type, true, false).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("is current, not in the trash"),
                "{message}"
            );
            assert_eq!(updates, 0);
        }
    }

    #[tokio::test]
    async fn a_forced_restore_from_the_trash_checks_once() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let (result, updates) = trash_restore_asking(content_type, false, true).await;
            result.unwrap();
            assert_eq!(updates, 1);
        }
    }
}
