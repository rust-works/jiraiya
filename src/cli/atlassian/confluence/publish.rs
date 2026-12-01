//! CLI command for publishing a Confluence page's or blog post's draft.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::confluence_api::{ConfluenceApi, PUBLISH_CLI};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::cli::atlassian::helpers::{create_client, print_write_warnings};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Publishes a Confluence draft that has never been published, as version 1.
///
/// A published page is refused: the API cannot publish its unpublished
/// changes. Publish them in the Confluence editor after checking them there, as
/// a change made through the API can leave the editor's draft out of date.
#[derive(Parser)]
pub struct PublishCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be published without publishing it. Reads the page
    /// and looks its title up in the space.
    #[arg(long)]
    pub dry_run: bool,
}

impl PublishCommand {
    /// Executes the publish command.
    pub async fn execute(self) -> Result<()> {
        self.execute_as(ConfluenceContentType::Page).await
    }

    /// Publishes the draft as `content_type`: a page, or a blog post for
    /// `confluence blog publish`.
    pub(crate) async fn execute_as(self, content_type: ConfluenceContentType) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.execute_with_io(content_type, &api, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        content_type: ConfluenceContentType,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let update = api
            .plan_publish_of(content_type, &self.id, Some(PUBLISH_CLI))
            .await?;
        print_write_warnings(update.unchecked.as_slice());
        let title = terminal::line(&update.title);
        let what = format!(
            "{content_type} {} ({title}) as version {}",
            self.id, update.version
        );

        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Publish {what}? [y/N] "),
                dry_run_message: &format!("Would publish {what}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }

        api.send_page_update(&update).await?;
        safe_writeln!(writer, "Published {what}.")?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use std::io::Cursor;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn adf(text: &str) -> String {
        serde_json::json!({
            "version": 1, "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
        })
        .to_string()
    }

    /// Page 12345 is `status`, titled Plan, a title no other page holds.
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
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": adf("draft")}}
            })))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    fn command(force: bool, dry_run: bool) -> PublishCommand {
        PublishCommand {
            id: "12345".to_string(),
            force,
            dry_run,
        }
    }

    async fn run(api: &ConfluenceApi, cmd: PublishCommand, input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(ConfluenceContentType::Page, api, &mut reader, &mut output)
            .await;
        (result, String::from_utf8(output).unwrap())
    }

    async fn puts(server: &MockServer) -> Vec<serde_json::Value> {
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
    async fn the_other_content_types_id_names_the_command_that_publishes_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for (force, dry_run) in [(false, false), (true, true), (true, false)] {
                let server = MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let api = ConfluenceApi::new(
                    AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap(),
                );
                let cmd = PublishCommand {
                    id: "777".to_string(),
                    force,
                    dry_run,
                };
                let mut reader = Cursor::new(b"y\n".to_vec());
                let mut output = Vec::<u8>::new();
                let err = cmd
                    .execute_with_io(asked, &api, &mut reader, &mut output)
                    .await
                    .unwrap_err();
                assert_eq!(err.to_string(), other_type_hint("777", asked, PUBLISH_CLI));
                assert!(output.is_empty());
                assert!(puts(&server).await.is_empty());
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    #[tokio::test]
    async fn a_draft_with_media_confluence_cannot_find_is_not_published() {
        // Issue rust-works/jiraiya#483: publishing sends the draft's body as
        // read, which would unlink the image.
        for (force, dry_run) in [(true, false), (false, true)] {
            let server = MockServer::start().await;
            let body = serde_json::json!({"version": 1, "type": "doc", "content": [
                {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                    {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID",
                        "collection": "", "__fileMimeType": "image/png"}}]}]});
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": "draft", "spaceId": "1",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })))
                .mount(&server)
                .await;
            let api =
                ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
            let (result, out) = run(&api, command(force, dry_run), b"y\n").await;
            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with("Refusing to publish page 12345: its body holds an image whose"),
                "{err}"
            );
            assert!(
                err.ends_with(
                    "Restore the attachment first, or remove it from the draft. To unlink it \
                     anyway, write the draft with `--unlink-media` (`unlink_media: true` over \
                     MCP) first, which keeps it a draft, then publish it"
                ),
                "{err}"
            );
            assert!(out.is_empty());
            assert!(puts(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_draft_body_that_is_not_adf_is_published_unchecked() {
        let server = MockServer::start().await;
        crate::test_support::mount_space_title_holders(&server, "1", serde_json::json!([])).await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "draft", "spaceId": "1",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "not ADF"}}
            })))
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let (result, out) = run(&api, command(true, true), b"").await;
        result.unwrap();
        assert!(
            out.contains("Would publish page 12345 (Plan) as version 1."),
            "{out}"
        );
    }

    #[tokio::test]
    async fn publishes_the_draft_when_forced() {
        let (server, api) = setup("draft").await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run(&api, command(true, false), b"").await;
        result.unwrap();
        assert_eq!(out, "Published page 12345 (Plan) as version 1.\n");
        let sent = puts(&server).await;
        assert_eq!(sent[0]["status"], "current");
        assert_eq!(sent[0]["version"]["number"], 1);
        assert_eq!(sent[0]["body"]["value"], adf("draft"));
    }

    #[tokio::test]
    async fn asks_before_publishing() {
        let (server, api) = setup("draft").await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run(&api, command(false, false), b"y\n").await;
        result.unwrap();
        assert!(out.starts_with("Publish page 12345 (Plan) as version 1? [y/N] "));
        assert!(out.ends_with("Published page 12345 (Plan) as version 1.\n"));
    }

    #[tokio::test]
    async fn a_declined_prompt_or_a_dry_run_publishes_nothing() {
        for (cmd, input, expected) in [
            (command(false, false), &b"n\n"[..], "Cancelled."),
            (
                command(true, true),
                &b""[..],
                "Would publish page 12345 (Plan) as version 1.",
            ),
        ] {
            let (server, api) = setup("draft").await;
            let (result, out) = run(&api, cmd, input).await;
            result.unwrap();
            assert!(out.contains(expected), "{out}");
            assert!(puts(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn refuses_a_published_page() {
        let (server, api) = setup("current").await;
        let (result, out) = run(&api, command(false, false), b"y\n").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("already published"));
        assert!(out.is_empty());
        assert!(puts(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_draft_whose_title_another_page_holds_is_refused_even_in_a_dry_run() {
        for dry_run in [true, false] {
            let (server, api) =
                setup_with("draft", serde_json::json!([{"id": "555", "title": "PLAN"}])).await;
            let (result, out) = run(&api, command(true, dry_run), b"").await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with(
                    "Page 12345 was not published: its title \"Plan\" is taken in space ENG: \
                     page 555 is titled \"PLAN\""
                ),
                "{error}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(puts(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_failed_publish_is_an_error() {
        let (server, api) = setup("draft").await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let (result, out) = run(&api, command(true, false), b"").await;
        assert!(result.unwrap_err().to_string().contains("403"));
        assert!(!out.contains("Published"));
    }

    #[tokio::test]
    async fn a_failing_writer_is_an_error() {
        use crate::test_support::failing_io::FailingWriter;
        let (server, api) = setup("draft").await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut reader = Cursor::new(Vec::new());
        let err = command(true, false)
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

    #[tokio::test]
    async fn publishes_a_draft_blog_post() {
        let _now = crate::atlassian::blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "777", "title": "Launch", "status": "draft", "spaceId": "1",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": adf("post")}}
            })))
            .mount(&server)
            .await;
        crate::test_support::mount_blog_title_lookup(
            &server,
            "1",
            serde_json::json!([crate::test_support::dated_blog_post(
                "555",
                "Launch",
                "2026/11/29"
            )]),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let cmd = PublishCommand {
            id: "777".to_string(),
            force: false,
            dry_run: false,
        };
        let mut reader = Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::BlogPost,
            &api,
            &mut reader,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.starts_with("Publish blog post 777 (Launch) as version 1? [y/N] "));
        assert!(out.ends_with("Published blog post 777 (Launch) as version 1.\n"));
        let sent = puts(&server).await;
        assert_eq!(sent[0]["status"], "current");
        assert_eq!(sent[0]["version"]["number"], 1);
    }

    #[tokio::test]
    async fn publishes_a_blog_post_whose_title_could_not_be_checked() {
        let _now = crate::atlassian::blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "777", "title": "Launch", "status": "draft", "spaceId": "1",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": adf("post")}}
            })))
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let cmd = PublishCommand {
            id: "777".to_string(),
            force: true,
            dry_run: true,
        };
        let mut reader = Cursor::new(Vec::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::BlogPost,
            &api,
            &mut reader,
            &mut output,
        )
        .await
        .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Would publish blog post 777 (Launch) as version 1."));
        assert!(puts(&server).await.is_empty());
    }

    /// End-to-end exercise of the public `execute()` wrapper.
    #[tokio::test]
    async fn execute_reads_credentials_and_publishes() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let (server, _api) = setup("draft").await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        command(true, false).execute().await.unwrap();
    }
}
