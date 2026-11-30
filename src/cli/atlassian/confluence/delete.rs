//! CLI command for deleting Confluence pages (and, through
//! `confluence blog delete`, blog posts).

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::api::{AtlassianApi, ContentMetadata};
use crate::atlassian::confluence_api::{ensure_discardable, ConfluenceApi};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};

/// Deletes a Confluence page.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Confluence page ID (e.g., 12345678).
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the page to
    /// name it.
    #[arg(long)]
    pub dry_run: bool,

    /// Deletes the page permanently instead of moving it to the trash
    /// (requires space admin). A page not yet in the trash is moved there
    /// first; a page already there can only be purged.
    #[arg(long)]
    pub purge: bool,

    /// Discards a draft that has never been published. Confluence deletes it
    /// permanently: it does not go to the trash.
    #[arg(long, conflicts_with = "purge")]
    pub draft: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        self.execute_as(ConfluenceContentType::Page).await
    }

    /// Deletes the page or blog post `self.id`.
    pub(crate) async fn execute_as(self, content_type: ConfluenceContentType) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.execute_with_io(content_type, &api, &instance_url, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit API, instance URL, and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        content_type: ConfluenceContentType,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        if !self.force || self.dry_run {
            let item = api.content(content_type).get_content(&self.id).await?;
            let status = match &item.metadata {
                ContentMetadata::Confluence { status, .. } => status.as_deref(),
                ContentMetadata::Jira { .. } => None,
            };
            if self.draft {
                ensure_discardable(content_type, &self.id, status.unwrap_or("current"))?;
            } else if status == Some("draft") {
                anyhow::bail!(
                    "{} {} is a draft that has never been published: discard it with --draft, \
                     which deletes it permanently",
                    content_type.capitalized(),
                    self.id
                );
            }
            let draft = content_type.draft_noun();
            let (prompt, dry_run_message) = if self.draft {
                (
                    format!(
                        "Discard {draft} {} ({})? It is deleted permanently, not moved to the \
                         trash. [y/N] ",
                        self.id, item.title
                    ),
                    format!(
                        "Would discard {draft} {} ({}) permanently.",
                        self.id, item.title
                    ),
                )
            } else {
                let suffix = if self.purge { " (purge)" } else { "" };
                (
                    format!(
                        "Delete {content_type} {} ({}){}? [y/N] ",
                        self.id, item.title, suffix
                    ),
                    format!(
                        "Would delete {content_type} {} ({}){}.",
                        self.id, item.title, suffix
                    ),
                )
            };

            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &prompt,
                    dry_run_message: &dry_run_message,
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;

            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
        }

        if self.draft {
            api.discard_content(content_type, &self.id).await?;
            writeln!(
                writer,
                "Discarded {} {} from {}.",
                content_type.draft_noun(),
                self.id,
                instance_url
            )?;
        } else {
            api.delete_content(content_type, &self.id, self.purge)
                .await?;
            writeln!(
                writer,
                "Deleted {content_type} {} from {}.",
                self.id, instance_url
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
    use std::io::Cursor;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn setup_mock() -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Architecture Overview",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}},
                "parentId": null
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        (server, api)
    }

    #[test]
    fn delete_command_struct_fields() {
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
        };
        assert_eq!(cmd.id, "12345");
        assert!(!cmd.force);
        assert!(!cmd.dry_run);
        assert!(!cmd.purge);
    }

    #[test]
    fn delete_command_force_mode() {
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
        };
        assert!(cmd.force);
    }

    #[test]
    fn delete_command_dry_run_mode() {
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: false,
        };
        assert!(cmd.dry_run);
    }

    #[test]
    fn delete_command_purge_mode() {
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: true,
            draft: false,
        };
        assert!(cmd.purge);
    }

    #[tokio::test]
    async fn execute_with_force_calls_delete() {
        let (server, api) = setup_mock().await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::Page,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Deleted page 12345"));
    }

    #[tokio::test]
    async fn execute_with_dry_run_does_not_call_delete() {
        let (_server, api) = setup_mock().await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::Page,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Would delete page 12345 (Architecture Overview)."));
        assert!(!out.contains("Deleted page 12345"));
    }

    #[tokio::test]
    async fn execute_with_dry_run_and_purge_includes_suffix() {
        let (_server, api) = setup_mock().await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: true,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::Page,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("(purge)"));
    }

    #[tokio::test]
    async fn execute_with_prompt_yes_calls_delete() {
        let (server, api) = setup_mock().await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::Page,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete page 12345 (Architecture Overview)?"));
        assert!(out.contains("Deleted page 12345"));
    }

    #[tokio::test]
    async fn execute_with_prompt_no_does_not_call_delete() {
        let (_server, api) = setup_mock().await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::Page,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Cancelled."));
        assert!(!out.contains("Deleted page 12345"));
    }

    #[tokio::test]
    async fn execute_with_force_and_purge_appends_query_param() {
        let (server, api) = setup_mock().await;
        // The page is current, so it is trashed before it is purged.
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param_is_missing("purge"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("purge", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: true,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::Page,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn execute_with_force_propagates_delete_api_error() {
        let (server, api) = setup_mock().await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(
                ConfluenceContentType::Page,
                &api,
                "https://example.atlassian.net",
                &mut input,
                &mut output,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn execute_lookup_error_aborts_before_prompt() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(
                ConfluenceContentType::Page,
                &api,
                "https://example.atlassian.net",
                &mut input,
                &mut output,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Force-mode + failing writer covers `?` on the post-API writeln.
    #[tokio::test]
    async fn execute_with_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let (server, api) = setup_mock().await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(
                ConfluenceContentType::Page,
                &api,
                "https://example.atlassian.net",
                &mut input,
                &mut writer,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Dry-run with a failing writer covers `?` on guard_destructive_with_io.
    #[tokio::test]
    async fn execute_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let (_server, api) = setup_mock().await;
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(
                ConfluenceContentType::Page,
                &api,
                "https://example.atlassian.net",
                &mut input,
                &mut writer,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// A server holding page 12345 in `status`.
    async fn setup_page_in(status: &str) -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Notes", "status": status, "spaceId": "98765",
                "version": {"number": 1}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    fn discard(force: bool, dry_run: bool) -> DeleteCommand {
        DeleteCommand {
            id: "12345".to_string(),
            force,
            dry_run,
            purge: false,
            draft: true,
        }
    }

    async fn run_with(
        api: &ConfluenceApi,
        cmd: DeleteCommand,
        input: &[u8],
    ) -> (Result<()>, String) {
        run_as(ConfluenceContentType::Page, api, cmd, input).await
    }

    async fn run_as(
        content_type: ConfluenceContentType,
        api: &ConfluenceApi,
        cmd: DeleteCommand,
        input: &[u8],
    ) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(
                content_type,
                api,
                "https://example.atlassian.net",
                &mut reader,
                &mut output,
            )
            .await;
        (result, String::from_utf8(output).unwrap())
    }

    async fn deletes(server: &MockServer) -> Vec<Option<String>> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.query().map(str::to_string))
            .collect()
    }

    #[tokio::test]
    async fn a_draft_is_discarded_after_asking() {
        let (server, api) = setup_page_in("draft").await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("draft", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run_with(&api, discard(false, false), b"y\n").await;
        result.unwrap();
        assert!(out.starts_with(
            "Discard draft 12345 (Notes)? It is deleted permanently, not moved to the trash."
        ));
        assert!(out.ends_with("Discarded draft 12345 from https://example.atlassian.net.\n"));
        assert_eq!(deletes(&server).await, [Some("draft=true".to_string())]);
    }

    #[tokio::test]
    async fn a_dry_run_of_a_discard_sends_nothing() {
        let (server, api) = setup_page_in("draft").await;
        let (result, out) = run_with(&api, discard(true, true), b"").await;
        result.unwrap();
        assert_eq!(out, "Would discard draft 12345 (Notes) permanently.\n");
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_forced_discard_still_checks_the_page_is_a_draft() {
        let (server, api) = setup_page_in("current").await;
        let (result, _) = run_with(&api, discard(true, false), b"").await;
        assert!(result.unwrap_err().to_string().contains("is published"));
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn discarding_a_published_page_is_refused_before_asking() {
        let (server, api) = setup_page_in("current").await;
        let (result, out) = run_with(&api, discard(false, false), b"y\n").await;
        assert!(result.unwrap_err().to_string().contains("is published"));
        assert!(out.is_empty());
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn deleting_a_draft_without_the_flag_is_refused() {
        let (server, api) = setup_page_in("draft").await;
        let cmd = DeleteCommand {
            draft: false,
            ..discard(false, false)
        };
        let (result, out) = run_with(&api, cmd, b"y\n").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("discard it with --draft"));
        assert!(out.is_empty());
        assert!(deletes(&server).await.is_empty());
    }

    /// A server holding blog post 777 in `status`.
    async fn setup_blog_post_in(status: &str) -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "777", "title": "Launch", "status": status, "spaceId": "98765",
                "version": {"number": 1}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    fn discard_blog_post(force: bool, dry_run: bool) -> DeleteCommand {
        DeleteCommand {
            id: "777".to_string(),
            ..discard(force, dry_run)
        }
    }

    #[tokio::test]
    async fn a_draft_blog_post_is_discarded_after_asking() {
        let (server, api) = setup_blog_post_in("draft").await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .and(query_param("draft", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run_as(
            ConfluenceContentType::BlogPost,
            &api,
            discard_blog_post(false, false),
            b"y\n",
        )
        .await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Discard draft blog post 777 (Launch)? It is deleted permanently, not moved to \
                 the trash."
            ),
            "{out}"
        );
        assert!(
            out.ends_with("Discarded draft blog post 777 from https://example.atlassian.net.\n"),
            "{out}"
        );
        assert_eq!(deletes(&server).await, [Some("draft=true".to_string())]);
    }

    #[tokio::test]
    async fn a_dry_run_of_a_blog_post_discard_sends_nothing() {
        let (server, api) = setup_blog_post_in("draft").await;
        let (result, out) = run_as(
            ConfluenceContentType::BlogPost,
            &api,
            discard_blog_post(true, true),
            b"",
        )
        .await;
        result.unwrap();
        assert_eq!(
            out,
            "Would discard draft blog post 777 (Launch) permanently.\n"
        );
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn discarding_a_published_blog_post_is_refused_before_asking() {
        let (server, api) = setup_blog_post_in("current").await;
        let (result, out) = run_as(
            ConfluenceContentType::BlogPost,
            &api,
            discard_blog_post(false, false),
            b"y\n",
        )
        .await;
        let err = result.unwrap_err().to_string();
        assert!(err.starts_with("Blog post 777 is published"), "{err}");
        assert!(out.is_empty());
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn deleting_a_draft_blog_post_without_the_flag_is_refused() {
        let (server, api) = setup_blog_post_in("draft").await;
        let cmd = DeleteCommand {
            draft: false,
            ..discard_blog_post(false, false)
        };
        let (result, out) = run_as(ConfluenceContentType::BlogPost, &api, cmd, b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert_eq!(
            err,
            "Blog post 777 is a draft that has never been published: discard it with --draft, \
             which deletes it permanently"
        );
        assert!(out.is_empty());
        assert!(deletes(&server).await.is_empty());
    }

    /// A forced discard with a failing writer covers `?` on the report, after
    /// the draft is discarded.
    #[tokio::test]
    async fn a_discard_reports_a_failed_write() {
        use crate::test_support::failing_io::FailingWriter;
        let (server, api) = setup_blog_post_in("draft").await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .and(query_param("draft", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut input = Cursor::new(Vec::<u8>::new());
        let err = discard_blog_post(true, false)
            .execute_with_io(
                ConfluenceContentType::BlogPost,
                &api,
                "https://example.atlassian.net",
                &mut input,
                &mut FailingWriter,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[test]
    fn draft_and_purge_conflict() {
        use clap::CommandFactory;
        let err = DeleteCommand::command()
            .try_get_matches_from(["delete", "1", "--draft", "--purge"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    /// End-to-end exercise of the public `execute()` wrapper.
    #[tokio::test]
    async fn execute_with_force_drives_create_client_and_calls_delete() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        crate::test_support::mount_page_status(&server, "12345", "current").await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
        };
        cmd.execute().await.unwrap();
    }

    #[tokio::test]
    async fn a_blog_post_is_named_and_deleted_from_the_blogposts_collection() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "777",
                "title": "Release notes",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);

        let cmd = DeleteCommand {
            id: "777".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
        };
        let mut input = Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::BlogPost,
            &api,
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.contains("Delete blog post 777 (Release notes)? [y/N]"),
            "{out}"
        );
        assert!(
            out.contains("Deleted blog post 777 from https://example.atlassian.net."),
            "{out}"
        );
    }
}
