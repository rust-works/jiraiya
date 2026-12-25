//! CLI command for changing the owner of a Confluence page.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::confluence_api::{
    owner_unchanged_message, ConfluenceApi, OwnerChange, OWNER_CLI,
};
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::cli::atlassian::helpers::{create_client, print_new_warnings, print_write_warnings};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Changes the owner of a Confluence page.
#[derive(Parser)]
pub struct SetOwnerCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Atlassian `accountId` of the new owner (see `confluence user search`).
    #[arg(long)]
    pub account_id: String,

    /// Sends the change even when the account already owns the page. Without
    /// it nothing is sent.
    #[arg(long)]
    pub allow_unchanged: bool,

    /// Changes the owner even though the page's draft in the Confluence editor
    /// differs from the page, discarding unpublished changes it may hold.
    /// Without it such a change is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be changed without changing it. Reads the page and
    /// its editor draft.
    #[arg(long)]
    pub dry_run: bool,
}

impl SetOwnerCommand {
    /// Executes the set-owner command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let on_draft = if self.overwrite_editor_draft {
            OnEditorDraft::Overwrite
        } else {
            OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"))
        };
        let planned = api
            .plan_owner_change(
                &self.id,
                &self.account_id,
                self.allow_unchanged,
                on_draft,
                Some(OWNER_CLI),
            )
            .await?;
        let Some(change) = planned else {
            safe_writeln!(
                writer,
                "{}",
                owner_unchanged_message(&self.id, &self.account_id, "pass --allow-unchanged")
            )?;
            return Ok(());
        };
        print_write_warnings(&change.warnings);

        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt(&change),
                dry_run_message: &format!("Would change {}.", terminal::line(&change.describe())),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }

        // The page may have been edited, or given another owner, while the
        // question waited; with `--force` none was asked.
        let change = if self.force {
            change
        } else {
            let now = api.replan_owner_change(&change, on_draft).await?;
            print_new_warnings(&now.warnings, &change.warnings);
            now
        };
        let kept = api.send_owner_change(&change).await?;
        safe_writeln!(writer, "{}", terminal::line(&change.done_message(kept)))?;
        Ok(())
    }
}

/// The question asked before `change` is sent.
fn prompt(change: &OwnerChange) -> String {
    let change_it = format!("Change {}?", terminal::line(&change.describe()));
    if change.keeps_owner() {
        format!("{change_it} [y/N] ")
    } else {
        format!("{change_it} Only the new owner or an administrator can change it back. [y/N] ")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::test_support::{mount_editor_draft, paragraph_body};
    use serde_json::{json, Value};
    use std::io::Cursor;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const MINE: &str = "0123456789abcdef01234567";
    const THEIRS: &str = "123456:00000000-0000-0000-0000-000000000000";

    /// Page 12345 as read: `status`, at version 3, owned by `owner` and
    /// holding `body`.
    fn page(status: &str, owner: &str, body: &Value) -> Value {
        json!({
            "id": "12345", "title": "Plan", "status": status, "spaceId": "1",
            "version": {"number": 3}, "ownerId": owner,
            "body": {"atlas_doc_format": {"value": body.to_string()}}
        })
    }

    /// A server that reads page 12345 as `page`, with no editor draft of its
    /// own, and answers an update with `answer`.
    async fn serve(page: Value, answer: ResponseTemplate) -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(answer)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    /// The answer to an update that leaves the page owned by `owner` at
    /// `version`.
    fn answer(owner: &str, version: u32) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_json(json!({"ownerId": owner, "version": {"number": version}}))
    }

    async fn published() -> (MockServer, ConfluenceApi) {
        serve(
            page("current", MINE, &paragraph_body("kept")),
            answer(THEIRS, 4),
        )
        .await
    }

    fn command(account_id: &str, force: bool, dry_run: bool) -> SetOwnerCommand {
        SetOwnerCommand {
            id: "12345".to_string(),
            account_id: account_id.to_string(),
            allow_unchanged: false,
            overwrite_editor_draft: false,
            force,
            dry_run,
        }
    }

    async fn run(api: &ConfluenceApi, cmd: SetOwnerCommand, input: &str) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.as_bytes().to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd.execute_with_io(api, &mut reader, &mut output).await;
        (result, String::from_utf8(output).unwrap())
    }

    async fn puts(server: &MockServer) -> Vec<Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| r.body_json().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn sends_the_page_back_as_read_with_the_new_owner() {
        let (server, api) = published().await;
        let (result, output) = run(&api, command(THEIRS, true, false), "").await;
        result.unwrap();
        assert_eq!(
            output,
            format!("Changed the owner of page 12345 (Plan) from {MINE} to {THEIRS}.\n")
        );
        assert_eq!(
            puts(&server).await,
            [json!({
                "id": "12345", "status": "current", "title": "Plan",
                "body": {
                    "representation": "atlas_doc_format",
                    "value": paragraph_body("kept").to_string()
                },
                "version": {"number": 4, "message": null},
                "ownerId": THEIRS
            })]
        );
    }

    #[tokio::test]
    async fn asks_first_and_reads_the_page_again_after_a_yes() {
        for (input, sent) in [("n\n", 0), ("y\n", 1)] {
            let (server, api) = published().await;
            let (result, output) = run(&api, command(THEIRS, false, false), input).await;
            result.unwrap();
            assert!(
                output.starts_with(&format!(
                    "Change the owner of page 12345 (Plan) from {MINE} to {THEIRS}? Only the new \
                     owner or an administrator can change it back. [y/N] "
                )),
                "{output}"
            );
            assert_eq!(puts(&server).await.len(), sent);
            let reads = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| {
                    r.method.as_str() == "GET"
                        && r.url.query() == Some("body-format=atlas_doc_format")
                })
                .count();
            assert_eq!(reads, 1 + sent);
        }
    }

    #[tokio::test]
    async fn an_owner_changed_while_the_question_waited_is_not_overwritten() {
        let server = MockServer::start().await;
        let body = paragraph_body("kept");
        // The first read finds one owner, and every later one another.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page("current", MINE, &body)))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(
                "current",
                "qm:another",
                &body,
            )))
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let mut command = command(THEIRS, false, false);
        command.overwrite_editor_draft = true;
        let (result, _) = run(&api, command, "y\n").await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("changed while the question waited"),
            "{error}"
        );
        assert!(puts(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_says_what_would_change_and_sends_nothing() {
        let (server, api) = published().await;
        let (result, output) = run(&api, command(THEIRS, false, true), "").await;
        result.unwrap();
        assert_eq!(
            output,
            format!("Would change the owner of page 12345 (Plan) from {MINE} to {THEIRS}.\n")
        );
        assert!(puts(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_account_that_owns_the_page_is_written_only_with_allow_unchanged() {
        let (server, api) = serve(
            page("current", MINE, &paragraph_body("kept")),
            answer(MINE, 3),
        )
        .await;
        let (result, output) = run(&api, command(MINE, false, false), "").await;
        result.unwrap();
        assert_eq!(
            output,
            format!(
                "Page 12345 is already owned by {MINE}, so nothing was changed. To send the \
                 change anyway, pass --allow-unchanged\n"
            )
        );
        assert!(puts(&server).await.is_empty());

        let mut resend = command(MINE, false, false);
        resend.allow_unchanged = true;
        let (result, output) = run(&api, resend, "y\n").await;
        result.unwrap();
        assert_eq!(
            output,
            format!(
                "Change the owner of page 12345 (Plan) to {MINE}, which already owns it? [y/N] \
                 Sent page 12345 (Plan) with its owner, {MINE}, as before. Confluence made no \
                 new version: the page is still at version 3.\n"
            )
        );
        assert_eq!(puts(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn only_a_published_page_is_changed() {
        for (status, remedy) in [("draft", ": publish the draft first"), ("trashed", "")] {
            let (server, api) = serve(
                page(status, MINE, &paragraph_body("kept")),
                answer(THEIRS, 4),
            )
            .await;
            let (result, _) = run(&api, command(THEIRS, true, false), "").await;
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Page 12345 is {status}, and only a published page's owner is changed{remedy}"
                )
            );
            assert!(puts(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_value_that_is_not_an_account_id_is_refused_before_any_request() {
        let (server, api) = published().await;
        let (result, _) = run(&api, command("carol", true, false), "").await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("The new owner \"carol\" is not an account ID"),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_editor_draft_that_differs_is_overwritten_only_when_asked() {
        for overwrite in [false, true] {
            let (server, api) = published().await;
            mount_editor_draft(&server, "pages", "12345", "Plan", &paragraph_body("typed")).await;
            let mut cmd = command(THEIRS, true, false);
            cmd.overwrite_editor_draft = overwrite;
            let (result, _) = run(&api, cmd, "").await;
            if overwrite {
                result.unwrap();
                assert_eq!(puts(&server).await.len(), 1);
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("--overwrite-editor-draft"), "{error}");
                assert!(puts(&server).await.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn media_confluence_cannot_find_is_not_sent_back() {
        let body = json!({"version": 1, "type": "doc", "content": [
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID",
                    "collection": ""}}
            ]}
        ]});
        let (server, api) = serve(page("current", MINE, &body), answer(THEIRS, 4)).await;
        let (result, _) = run(&api, command(THEIRS, true, false), "").await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Refusing to change the owner of page 12345:"),
            "{error}"
        );
        assert!(error.ends_with("remove it from the page"), "{error}");
        assert!(puts(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_live_doc_is_warned_of_and_refused_in_the_words_of_an_owner_change() {
        let mut live = page("current", MINE, &paragraph_body("kept"));
        live["subtype"] = json!("live");
        let (server, api) = serve(live, answer(THEIRS, 3)).await;
        let plan = |on_draft| api.plan_owner_change("12345", THEIRS, false, on_draft, None);

        let change = plan(OnEditorDraft::Refuse(None)).await.unwrap().unwrap();
        assert_eq!(change.warnings.len(), 1, "{:?}", change.warnings);
        assert!(
            change.warnings[0].starts_with("page 12345 is a live doc, and changing its owner"),
            "{:?}",
            change.warnings
        );

        mount_editor_draft(&server, "pages", "12345", "Plan", &paragraph_body("typed")).await;
        let error = plan(OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft")))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Refusing to change the owner of page 12345:"),
            "{error}"
        );
        assert!(error.contains("Wait, then change the owner."), "{error}");
        assert!(
            error.ends_with("To change the owner anyway, pass --overwrite-editor-draft"),
            "{error}"
        );

        let change = plan(OnEditorDraft::Overwrite).await.unwrap().unwrap();
        assert_eq!(change.warnings.len(), 2, "{:?}", change.warnings);
        assert!(
            change.warnings[1].contains("the owner change can discard"),
            "{:?}",
            change.warnings
        );
    }

    #[tokio::test]
    async fn confluences_refusals_are_reported() {
        for (status, body, expected) in [
            (409, "Version must be incremented", "version"),
            (
                403,
                "no",
                "Confluence did not change the owner of page 12345",
            ),
        ] {
            let (_server, api) = serve(
                page("current", MINE, &paragraph_body("kept")),
                ResponseTemplate::new(status).set_body_string(body),
            )
            .await;
            let (result, output) = run(&api, command(THEIRS, true, false), "").await;
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains(expected), "{error}");
            assert!(output.is_empty(), "{output}");
        }
    }

    #[tokio::test]
    async fn an_answer_naming_another_owner_is_not_a_success() {
        let (_server, api) = serve(
            page("current", MINE, &paragraph_body("kept")),
            answer(MINE, 4),
        )
        .await;
        let (result, output) = run(&api, command(THEIRS, true, false), "").await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&format!("names {MINE} as the owner, not {THEIRS}")),
            "{error}"
        );
        assert!(output.is_empty(), "{output}");
    }

    #[tokio::test]
    async fn an_answer_that_cannot_be_read_does_not_undo_the_change() {
        let (_server, api) = serve(
            page("current", MINE, &paragraph_body("kept")),
            ResponseTemplate::new(200).set_body_string("not JSON"),
        )
        .await;
        let (result, output) = run(&api, command(THEIRS, true, false), "").await;
        result.unwrap();
        assert!(
            output.starts_with("Changed the owner of page 12345"),
            "{output}"
        );
    }

    #[tokio::test]
    async fn a_blog_posts_id_says_its_owner_cannot_be_changed() {
        use crate::atlassian::confluence_types::ConfluenceContentType;
        use crate::test_support::mount_read_as_the_other_type;
        let server = MockServer::start().await;
        mount_read_as_the_other_type(&server, "777", ConfluenceContentType::Page).await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let mut cmd = command(THEIRS, true, false);
        cmd.id = "777".to_string();
        let (result, _) = run(&api, cmd, "").await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("the API cannot change the owner of a blog post"),
            "{error}"
        );
        assert!(puts(&server).await.is_empty());
    }
}
