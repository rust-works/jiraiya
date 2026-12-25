//! CLI command for deleting Confluence pages (and, through
//! `confluence blog delete`, blog posts).

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::confluence_api::{
    former_parent_note, ChildrenMove, ConfluenceApi, ContentRemoval, SubtreeDeletePlan,
    SubtreeDeleteReport, DELETE_CLI, SUBTREE_CLI,
};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::recheck::{read_asked_removal, recheck_removal};
use crate::cli::atlassian::format::{Cell, Columnar, Listing, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_write, safe_writeln};

/// Deletes a Confluence page.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what the delete would do without doing it: move the page (or,
    /// with `--recursive`, the whole subtree) to the trash, purge it or
    /// discard it, or refuse. Reads the page to name it and check its status.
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

    /// Moves the page and every page and folder under it to the trash, leaves
    /// first (Confluence Cloud only). Cannot be combined with `--purge` or
    /// `--draft`.
    #[arg(long, conflicts_with_all = ["purge", "draft"])]
    pub recursive: bool,

    /// With `--recursive`, refuses to delete unless the subtree has N items
    /// (root included), as `--dry-run` counts them.
    #[arg(long, value_name = "N", requires = "recursive")]
    pub expect_count: Option<usize>,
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
        let mut reader = crate::cli::confirm::stdin_reader();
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
        if self.recursive {
            return self
                .execute_recursive(api, instance_url, reader, writer)
                .await;
        }
        // What the question was asked about, when one was asked.
        let mut asked = None;
        api.ensure_removal_supported(self.draft)?;
        if !self.force || self.dry_run {
            // When the ID is the other content type's, the read's error names
            // the command that deletes it.
            let subject = api
                .hint_content_type(
                    api.removal_subject(content_type, &self.id).await,
                    content_type,
                    &self.id,
                    DELETE_CLI,
                )
                .await?;
            let status = &subject.status;
            let removal = api
                .plan_content_removal(content_type, &self.id, status, self.purge, self.draft)
                .map_err(|e| {
                    if self.dry_run {
                        let verb = if self.draft { "Discarding" } else { "Deleting" };
                        e.context(format!(
                            "{verb} {content_type} {} ({}) would be refused",
                            self.id,
                            terminal::line(&subject.title)
                        ))
                    } else {
                        e
                    }
                })?;
            // A dry run asks nothing, so nothing is read for it to be held to.
            let about = if self.dry_run {
                None
            } else {
                Some(read_asked_removal(api, content_type, &self.id, removal, &subject).await?)
            };
            let title = terminal::line(about.as_ref().map_or(&subject.title, |a| &a.title));
            let children = api.children_move(content_type, removal, subject.parent.as_ref());
            let (prompt, dry_run_message) = removal_messages(
                content_type,
                &self.id,
                &title,
                status,
                removal,
                children.as_ref(),
            );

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
                GuardOutcome::Proceed => asked = about,
            }
        }

        // The content is read again, so a change while the question waited is
        // caught rather than acted on as if it had not happened. After the
        // question the ID is known to be the type's; under `--force` this is
        // the first read.
        let (removal, parent) = if let Some(asked) = &asked {
            let parent = recheck_removal(api, content_type, asked).await?;
            (asked.removal, parent)
        } else {
            let planned = api
                .plan_removal(content_type, &self.id, self.purge, self.draft)
                .await;
            api.hint_content_type(planned, content_type, &self.id, DELETE_CLI)
                .await?
        };
        api.send_removal(content_type, &self.id, removal, parent.as_ref())
            .await?;
        if self.draft {
            safe_writeln!(
                writer,
                "Discarded {} {} from {}.",
                content_type.draft_noun(),
                self.id,
                instance_url
            )?;
        } else {
            let note = former_parent_note(removal, parent.as_ref())
                .map(|note| format!(" {note}"))
                .unwrap_or_default();
            let done = removal.done(
                &format!("{content_type} {}", self.id),
                &format!(" on {instance_url}"),
            );
            safe_writeln!(writer, "{done}.{note}")?;
        }

        Ok(())
    }

    /// Walks, previews, confirms, rechecks and trashes a page subtree
    /// (`--recursive`).
    async fn execute_recursive(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        if self.purge || self.draft {
            anyhow::bail!("`--recursive` cannot be combined with `--purge` or `--draft`");
        }
        let mut plan = api
            .plan_subtree_delete(&self.id, SUBTREE_CLI)
            .await
            .map_err(|e| {
                if self.dry_run {
                    e.context(format!(
                        "Deleting the subtree of page {} would be refused",
                        self.id
                    ))
                } else {
                    e
                }
            })?;
        if let Some(expected) = self.expect_count {
            plan.expect_count(expected, SUBTREE_CLI)?;
        }

        if !self.force || self.dry_run {
            let (prompt, dry_run_message) = subtree_messages(&plan);
            safe_write!(writer, "{}\n", plan.format_tree())?;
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
            if outcome != GuardOutcome::Proceed {
                return Ok(());
            }

            let again = api.plan_subtree_delete(&self.id, SUBTREE_CLI).await?;
            if let Some(expected) = self.expect_count {
                again.expect_count(expected, SUBTREE_CLI)?;
            }
            if again != plan {
                anyhow::bail!(
                    "Refusing to delete the subtree of page {}: the page or what is under it \
                     changed while you were asked, so nothing was deleted. Run the command again",
                    self.id
                );
            }
            plan = again;
        }

        let report = api
            .apply_subtree_delete(&plan, self.expect_count, SUBTREE_CLI)
            .await?;
        if report.failure.is_some() {
            write_subtree_failure_table(&report, writer)?;
        }
        if let Some(failure) = report.failure {
            anyhow::bail!(failure);
        }

        let suffix = if plan.count() > 1 {
            ""
        } else {
            " (nothing was under it)"
        };
        let note = plan
            .restore_note(true)
            .map(|note| format!(" {note}"))
            .unwrap_or_default();
        safe_writeln!(
            writer,
            "Moved {}{suffix} to the trash on {instance_url}.{note}",
            plan.target_phrase()
        )?;
        Ok(())
    }
}

/// Confirmation prompt and dry-run summary line for `plan` (printed beneath
/// [`SubtreeDeletePlan::format_tree`]).
fn subtree_messages(plan: &SubtreeDeletePlan) -> (String, String) {
    let target = plan.target_phrase();
    let how = if plan.count() > 1 {
        ", leaves first"
    } else {
        " (nothing is under it)"
    };
    let note = plan
        .restore_note(false)
        .map(|note| format!(" {note}"))
        .unwrap_or_default();
    let prompt = format!("Move {target} to the trash{how}?{note} [y/N] ");
    let dry_run = format!(
        "Would move {target} to the trash{how}.{note} Pass --expect-count {} to hold a scripted \
         run to this count.",
        plan.count()
    );
    (prompt, dry_run)
}

/// Renders per-item outcomes when a subtree delete stops on a failure.
fn write_subtree_failure_table(
    report: &SubtreeDeleteReport,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let rows = report.results.iter().map(|item| {
        vec![
            Cell::new(&item.id),
            Cell::new(item.kind.noun()),
            Cell::new(item.outcome.label()),
            Cell::new(&item.title),
            Cell::new(item.detail.as_deref().unwrap_or_default()),
        ]
    });
    Listing::new(Table::new(["ID", "TYPE", "OUTCOME", "TITLE", "DETAIL"]).rows(rows)).write(
        Columnar::Table,
        writer,
        &mut io::sink(),
    )
}

/// The confirmation question and the dry-run line for `removal` of
/// `content_type` `id`, titled `title`, whose status is `status`: each says
/// what the delete will do, and where `children` go.
fn removal_messages(
    content_type: ConfluenceContentType,
    id: &str,
    title: &str,
    status: &str,
    removal: ContentRemoval,
    children: Option<&ChildrenMove>,
) -> (String, String) {
    let (mut question, mut dry_run) = match removal {
        ContentRemoval::Trash => {
            // Name any status but the usual one, such as an archived page.
            let status = if status == "current" {
                String::new()
            } else {
                format!("{status} ")
            };
            (
                format!("Move {status}{content_type} {id} ({title}) to the trash?"),
                format!("Would move {status}{content_type} {id} ({title}) to the trash."),
            )
        }
        ContentRemoval::TrashThenPurge => (
            format!(
                "Delete {content_type} {id} ({title}) permanently? It is moved to the trash, \
                 then purged, and cannot be restored."
            ),
            format!(
                "Would delete {content_type} {id} ({title}) permanently: move it to the trash, \
                 then purge it."
            ),
        ),
        ContentRemoval::Purge => (
            format!(
                "Purge trashed {content_type} {id} ({title})? It is deleted permanently and \
                 cannot be restored."
            ),
            format!("Would purge trashed {content_type} {id} ({title}): delete it permanently."),
        ),
        ContentRemoval::Discard => {
            let draft = content_type.draft_noun();
            (
                format!(
                    "Discard {draft} {id} ({title})? It is deleted permanently, not moved to the \
                     trash."
                ),
                format!("Would discard {draft} {id} ({title}) permanently."),
            )
        }
    };
    if let Some(children) = children {
        question = format!("{question} {}", children.when_asked());
        dry_run = format!("{dry_run} {}", children.in_a_dry_run());
    }
    (format!("{question} [y/N] "), dry_run)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::test_support::{
        as_live_doc, content_answer, mount_content_changed_once, paragraph_body, Answer,
    };
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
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

    /// A draft cannot be discarded on Server and Data Center, so no refusal to
    /// delete one points to `--draft`: in a dry run, before the question, or
    /// when the content is read again after it.
    #[tokio::test]
    async fn a_refused_draft_under_a_pat_is_not_sent_to_the_draft_flag() {
        for (dry_run, published_reads) in [(true, 0), (false, 0), (false, 1)] {
            let server = MockServer::start().await;
            for (status, times) in [("current", published_reads), ("draft", u64::MAX)] {
                if times == 0 {
                    continue;
                }
                Mock::given(method("GET"))
                    .and(path("/rest/api/content/12345"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "id": "12345", "type": "page", "status": status, "title": "D"
                    })))
                    .up_to_n_times(times)
                    .mount(&server)
                    .await;
            }
            let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
            let cmd = DeleteCommand {
                id: "12345".to_string(),
                force: false,
                dry_run,
                purge: false,
                draft: false,
                recursive: false,
                expect_count: None,
            };

            let (result, _) = run_as(ConfluenceContentType::Page, &api, cmd, b"y\n").await;

            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("discard it in Confluence itself"), "{err}");
            assert!(!err.contains("--draft"), "{err}");
            assert!(deletes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_dry_run_under_a_pat_reads_the_status_without_the_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12345"))
            .and(query_param("status", "any"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "type": "blogpost", "status": "current", "title": "News"
            })))
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: true,
            draft: false,
            recursive: false,
            expect_count: None,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(
            ConfluenceContentType::BlogPost,
            &api,
            &server.uri(),
            &mut input,
            &mut output,
        )
        .await
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("News"), "{output}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn discarding_a_draft_is_refused_under_a_pat_before_any_request() {
        let server = MockServer::start().await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: true,
            recursive: false,
            expect_count: None,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let error = cmd
            .execute_with_io(
                ConfluenceContentType::Page,
                &api,
                &server.uri(),
                &mut input,
                &mut output,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Discarding a Confluence draft is not supported"),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn delete_command_struct_fields() {
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
        assert!(out.contains("Moved page 12345 to the trash on https://example.atlassian.net."));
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
            recursive: false,
            expect_count: None,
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
        assert_eq!(
            out,
            "Would move page 12345 (Architecture Overview) to the trash. Any pages and folders \
             under it would move up to the top level of the space, not be deleted, and a restore \
             would not move them back.\n"
        );
        assert!(!out.contains("Moved page 12345 to the trash on"));
    }

    #[tokio::test]
    async fn execute_with_dry_run_and_purge_says_it_trashes_then_purges() {
        let (_server, api) = setup_mock().await;

        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: true,
            draft: false,
            recursive: false,
            expect_count: None,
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
        assert_eq!(
            out,
            "Would delete page 12345 (Architecture Overview) permanently: move it to the trash, \
             then purge it. Any pages and folders under it would move up to the top level of the \
             space, not be deleted.\n"
        );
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
            recursive: false,
            expect_count: None,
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
        assert!(out.starts_with(
            "Move page 12345 (Architecture Overview) to the trash? Any pages and folders under it \
             are not deleted: they move up to the top level of the space, and a restore does not \
             move them back. [y/N] "
        ));
        assert!(out.contains("Moved page 12345 to the trash on https://example.atlassian.net."));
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
            recursive: false,
            expect_count: None,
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
        assert!(!out.contains("Moved page 12345 to the trash on"));
    }

    /// Page 12345, `current` under `parent` of `kind`, which a `DELETE`
    /// removes.
    async fn page_under(kind: &str, parent: &str) -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Notes", "status": "current", "spaceId": "98765",
                "version": {"number": 1}, "parentId": parent, "parentType": kind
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
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    #[tokio::test]
    async fn moving_a_page_to_the_trash_names_the_parent_it_was_under() {
        for kind in ["page", "folder"] {
            // Forced, which reads the page once, and asked.
            for (force, answer) in [(true, &b""[..]), (false, b"y\n")] {
                let (_server, api) = page_under(kind, "456").await;
                let cmd = DeleteCommand {
                    id: "12345".to_string(),
                    force,
                    dry_run: false,
                    purge: false,
                    draft: false,
                    recursive: false,
                    expect_count: None,
                };
                let (result, out) = run_with(&api, cmd, answer).await;
                result.unwrap();
                let done = format!(
                    ". It was under {kind} 456; a restore from the trash puts it under the \
                     space's home page.\n"
                );
                assert!(out.ends_with(&done), "{out}");
            }
        }
    }

    /// The question and the dry run say where a page's children go: up to
    /// the page or folder it is under, as the result names it afterwards.
    #[tokio::test]
    async fn the_question_and_the_dry_run_name_where_the_children_move_up_to() {
        for kind in ["page", "folder"] {
            let (server, api) = page_under(kind, "456").await;
            let dry_run = DeleteCommand {
                id: "12345".to_string(),
                force: false,
                dry_run: true,
                purge: false,
                draft: false,
                recursive: false,
                expect_count: None,
            };
            let (result, out) = run_with(&api, dry_run, b"").await;
            result.unwrap();
            assert_eq!(
                out,
                format!(
                    "Would move page 12345 (Notes) to the trash. Any pages and folders under it \
                     would move up to {kind} 456, not be deleted, and a restore would not move \
                     them back.\n"
                )
            );
            assert!(crate::test_support::writes_sent(&server).await.is_empty());

            let asked = DeleteCommand {
                id: "12345".to_string(),
                force: false,
                dry_run: false,
                purge: false,
                draft: false,
                recursive: false,
                expect_count: None,
            };
            let (result, out) = run_with(&api, asked, b"n\n").await;
            result.unwrap();
            assert!(
                out.starts_with(&format!(
                    "Move page 12345 (Notes) to the trash? Any pages and folders under it are \
                     not deleted: they move up to {kind} 456, and a restore does not move them \
                     back. [y/N] "
                )),
                "{out}"
            );
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    /// Server and Data Center do not read a page's parent, so say nothing of
    /// where its children go; and a blog post has none.
    #[tokio::test]
    async fn no_children_are_mentioned_where_there_is_nothing_to_say() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "type": "page", "status": "current", "title": "News"
            })))
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: false,
            recursive: false,
            expect_count: None,
        };
        let (result, out) = run_with(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(out, "Would move page 12345 (News) to the trash.\n");
    }

    #[tokio::test]
    async fn a_purge_names_no_parent() {
        let (_server, api) = page_under("page", "456").await;
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: true,
            draft: false,
            recursive: false,
            expect_count: None,
        };
        let (result, out) = run_with(&api, cmd, b"").await;
        result.unwrap();
        assert!(
            out.starts_with("Moved page 12345 to the trash on ")
                && out.ends_with(", then purged it (deleted permanently).\n"),
            "{out}"
        );
        assert!(!out.contains("456"), "{out}");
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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

    /// Deletes content 777 of `content_type`, with `purge` or `draft`,
    /// answering `y`: it is read as `asked_about` until the question waits,
    /// and as `then` from there on. Returns the result, the `DELETE` queries
    /// sent and the number of reads that asked for a body.
    async fn delete_changed_while_asked(
        content_type: ConfluenceContentType,
        (purge, draft): (bool, bool),
        asked_about: serde_json::Value,
        then: serde_json::Value,
    ) -> (Result<()>, Vec<Option<String>>, usize) {
        let server = MockServer::start().await;
        let collection = content_type.collection();
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/{collection}/777")))
            .respond_with(ResponseTemplate::new(200).set_body_json(asked_about))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let asked = Arc::new(AtomicBool::new(false));
        mount_content_changed_once(&server, collection, "777", then, &asked).await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let cmd = DeleteCommand {
            id: "777".to_string(),
            force: false,
            dry_run: false,
            purge,
            draft,
            recursive: false,
            expect_count: None,
        };
        let mut reader = Answer::reader("y\n", &asked);
        let result = cmd
            .execute_with_io(
                content_type,
                &api,
                "https://example.atlassian.net",
                &mut reader,
                &mut Vec::new(),
            )
            .await;
        let body_reads = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.query().is_some_and(|q| q.contains("body-format")))
            .count();
        (result, deletes(&server).await, body_reads)
    }

    /// Content 777 in `status` at `version`, titled `title` and holding a
    /// paragraph of `text`.
    fn held(status_and_version: (&str, u32), title: &str, text: &str) -> serde_json::Value {
        content_answer("777", "1", status_and_version, title, &paragraph_body(text))
    }

    const BOTH_TYPES: [ConfluenceContentType; 2] =
        [ConfluenceContentType::Page, ConfluenceContentType::BlogPost];

    #[tokio::test]
    async fn a_draft_saved_while_the_question_waits_is_not_discarded() {
        for content_type in BOTH_TYPES {
            for (then, changed) in [
                (held(("draft", 1), "Notes", "Newer."), "its body"),
                (
                    held(("draft", 1), "Plan", "Draft."),
                    "its title (now \"Plan\")",
                ),
                (
                    held(("draft", 1), "Plan", "Newer."),
                    "its title (now \"Plan\") and its body",
                ),
            ] {
                let (result, sent, _) = delete_changed_while_asked(
                    content_type,
                    (false, true),
                    held(("draft", 1), "Notes", "Draft."),
                    then,
                )
                .await;
                assert_eq!(
                    result.unwrap_err().to_string(),
                    format!(
                        "Draft {} 777 was not discarded: {changed} changed while you were asked, \
                         and a discarded draft is deleted permanently. Nothing was deleted: look \
                         at the draft, then run the command again",
                        content_type.noun()
                    )
                );
                assert!(sent.is_empty(), "{sent:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_unchanged_draft_is_discarded_after_being_read_twice_with_its_body() {
        for content_type in BOTH_TYPES {
            let draft = held(("draft", 1), "Notes", "Draft.");
            let (result, sent, body_reads) =
                delete_changed_while_asked(content_type, (false, true), draft.clone(), draft).await;
            result.unwrap();
            assert_eq!(sent, [Some("draft=true".to_string())]);
            assert_eq!(body_reads, 2);
        }
    }

    #[tokio::test]
    async fn a_discard_needs_neither_the_space_nor_a_body_it_can_parse() {
        let draft = |body: &str| {
            serde_json::json!({
                "id": "777", "title": "Notes", "status": "draft", "spaceId": "refused",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": body}}
            })
        };
        for (then, discarded) in [("not JSON", true), ("not JSON either", false)] {
            let (result, sent, _) = delete_changed_while_asked(
                ConfluenceContentType::Page,
                (false, true),
                draft("not JSON"),
                draft(then),
            )
            .await;
            assert_eq!(result.is_ok(), discarded, "{then}: {result:?}");
            assert_eq!(sent.len(), usize::from(discarded), "{then}");
        }
    }

    #[tokio::test]
    async fn a_draft_published_while_the_question_waits_is_not_discarded() {
        let (result, sent, _) = delete_changed_while_asked(
            ConfluenceContentType::Page,
            (false, true),
            held(("draft", 1), "Notes", "Draft."),
            held(("current", 1), "Notes", "Draft."),
        )
        .await;
        let err = result.unwrap_err().to_string();
        assert!(err.starts_with("Page 777 is published"), "{err}");
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[tokio::test]
    async fn content_changed_while_a_purge_is_asked_about_is_not_purged() {
        for content_type in BOTH_TYPES {
            for status in ["current", "trashed"] {
                let mut unversioned = held((status, 1), "Notes", "Text.");
                unversioned.as_object_mut().unwrap().remove("version");
                for (then, changed) in [
                    (
                        held((status, 2), "Notes", "Newer."),
                        "its version (now 2, not 1)",
                    ),
                    (
                        held((status, 1), "Plan", "Text."),
                        "its title (now \"Plan\")",
                    ),
                    (
                        held((status, 3), "Plan", "Newer."),
                        "its version (now 3, not 1) and its title (now \"Plan\")",
                    ),
                    (unversioned, "its version (now not given, not 1)"),
                ] {
                    let (result, sent, body_reads) = delete_changed_while_asked(
                        content_type,
                        (true, false),
                        held((status, 1), "Notes", "Text."),
                        then,
                    )
                    .await;
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        format!(
                            "{} 777 was not deleted: {changed} changed while you were asked, and \
                             a purge cannot be undone. Nothing was deleted: look at the {}, then \
                             run the command again",
                            content_type.capitalized(),
                            content_type.noun()
                        )
                    );
                    assert!(sent.is_empty(), "{sent:?}");
                    assert_eq!(body_reads, 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn an_unchanged_purge_and_an_edited_move_to_the_trash_go_ahead() {
        let current = || held(("current", 1), "Notes", "Text.");
        for (purge, then, expected) in [
            (true, current(), vec![None, Some("purge=true".to_string())]),
            // The trash can be restored from.
            (false, held(("current", 2), "Plan", "Newer."), vec![None]),
        ] {
            let (result, sent, _) = delete_changed_while_asked(
                ConfluenceContentType::Page,
                (purge, false),
                current(),
                then,
            )
            .await;
            result.unwrap();
            assert_eq!(sent, expected);
        }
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
            recursive: false,
            expect_count: None,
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

    #[tokio::test]
    async fn the_other_content_types_id_names_the_command_that_deletes_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            // Asked, a dry run, forced (whose first read is the status), and
            // a draft's discard.
            for (force, dry_run, draft) in [
                (false, false, false),
                (true, true, false),
                (true, false, false),
                (true, false, true),
            ] {
                let server = MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let api = ConfluenceApi::new(
                    AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap(),
                );
                let cmd = DeleteCommand {
                    id: "777".to_string(),
                    force,
                    dry_run,
                    purge: false,
                    draft,
                    recursive: false,
                    expect_count: None,
                };
                let (result, out) = run_as(asked, &api, cmd, b"y\n").await;
                let err = result.unwrap_err();
                assert_eq!(err.to_string(), other_type_hint("777", asked, DELETE_CLI));
                assert_eq!(out, "");
                assert!(deletes(&server).await.is_empty());
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    #[tokio::test]
    async fn a_folders_id_names_the_command_that_deletes_it() {
        use crate::test_support::{assert_looked_up_as_folder, mount_read_as_folder};
        for (force, dry_run, draft) in [
            (false, false, false),
            (true, true, false),
            (true, false, false),
            (true, false, true),
        ] {
            let server = MockServer::start().await;
            mount_read_as_folder(&server, "777").await;
            let api =
                ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
            let cmd = DeleteCommand {
                id: "777".to_string(),
                force,
                dry_run,
                purge: false,
                draft,
                recursive: false,
                expect_count: None,
            };
            let (result, out) = run_as(ConfluenceContentType::Page, &api, cmd, b"y\n").await;
            let err = result.unwrap_err();
            assert_eq!(
                err.to_string(),
                "777 is a folder, not a page: use `confluence folder delete` for a folder, which \
                 only moves it to the trash"
            );
            assert_eq!(out, "");
            assert!(deletes(&server).await.is_empty());
            assert_looked_up_as_folder(&server, "777", 1).await;
        }
    }

    #[tokio::test]
    async fn a_page_gone_after_the_question_is_not_taken_for_a_blog_post() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
                "version": {"number": 1}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let mut cmd = discard(false, false);
        cmd.draft = false;
        let (result, _) = run_with(&api, cmd, b"y\n").await;
        let err = result.unwrap_err();
        assert!(err.to_string().starts_with("Page 12345 not found"), "{err}");
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert!(paths.iter().all(|p| !p.contains("blogposts")), "{paths:?}");
        assert!(deletes(&server).await.is_empty());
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
            .contains("discard it with `--draft`"));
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
            "Blog post 777 is a draft that has never been published, so it was not deleted: \
             discard it with `--draft` (`draft: true` over MCP), which deletes it permanently \
             rather than moving it to the trash"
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

    // ── rust-works/jiraiya#196: the dry run and question say what it does ──

    /// A server holding page 12345 (Notes) or blog post 777 (Launch) in
    /// `status`, that accepts every `DELETE` of it.
    async fn site_with(
        content_type: ConfluenceContentType,
        status: &str,
    ) -> (MockServer, ConfluenceApi, DeleteCommand) {
        let (server, api, id, collection) = match content_type {
            ConfluenceContentType::Page => {
                let (server, api) = setup_page_in(status).await;
                (server, api, "12345", "pages")
            }
            ConfluenceContentType::BlogPost => {
                let (server, api) = setup_blog_post_in(status).await;
                (server, api, "777", "blogposts")
            }
        };
        Mock::given(method("DELETE"))
            .and(path(format!("/wiki/api/v2/{collection}/{id}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let cmd = DeleteCommand {
            id: id.to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: false,
            expect_count: None,
        };
        (server, api, cmd)
    }

    /// `noun id (title)` of the item [`site_with`] holds.
    fn named(content_type: ConfluenceContentType) -> String {
        match content_type {
            ConfluenceContentType::Page => "page 12345 (Notes)".to_string(),
            ConfluenceContentType::BlogPost => "blog post 777 (Launch)".to_string(),
        }
    }

    const BOTH: [ConfluenceContentType; 2] =
        [ConfluenceContentType::Page, ConfluenceContentType::BlogPost];

    /// Each status the delete acts on, with `--purge` or not: the dry run
    /// line, the question, and the `DELETE` queries a "y" sends.
    #[tokio::test]
    async fn the_dry_run_and_the_question_say_what_the_delete_does() {
        type Case = (
            &'static str,
            bool,
            &'static str,
            &'static str,
            &'static [Option<&'static str>],
        );
        let cases: [Case; 5] = [
            (
                "current",
                false,
                "Would move {} to the trash.@DRY@\n",
                "Move {} to the trash?@ASK@ [y/N] ",
                &[None],
            ),
            (
                "archived",
                false,
                "Would move archived {} to the trash.@DRY@\n",
                "Move archived {} to the trash?@ASK@ [y/N] ",
                &[None],
            ),
            (
                "current",
                true,
                "Would delete {} permanently: move it to the trash, then purge it.@DRY@\n",
                "Delete {} permanently? It is moved to the trash, then purged, and cannot be \
                 restored.@ASK@ [y/N] ",
                &[None, Some("purge=true")],
            ),
            (
                "archived",
                true,
                "Would delete {} permanently: move it to the trash, then purge it.@DRY@\n",
                "Delete {} permanently? It is moved to the trash, then purged, and cannot be \
                 restored.@ASK@ [y/N] ",
                &[None, Some("purge=true")],
            ),
            (
                "trashed",
                true,
                "Would purge trashed {}: delete it permanently.\n",
                "Purge trashed {}? It is deleted permanently and cannot be restored. [y/N] ",
                &[Some("purge=true")],
            ),
        ];
        for content_type in BOTH {
            let name = named(content_type);
            for (status, purge, dry_run_line, question, queries) in cases {
                let case = format!("{content_type} {status} purge={purge}");
                // A page's children move up, unless it is already in the trash;
                // a blog post has none.
                let (dry, ask) = match (content_type, status) {
                    (ConfluenceContentType::BlogPost, _) | (_, "trashed") => ("", ""),
                    (_, _) if purge => (
                        " Any pages and folders under it would move up to the top level of the \
                         space, not be deleted.",
                        " Any pages and folders under it are not deleted: they move up to the \
                         top level of the space.",
                    ),
                    _ => (
                        " Any pages and folders under it would move up to the top level of the \
                         space, not be deleted, and a restore would not move them back.",
                        " Any pages and folders under it are not deleted: they move up to the \
                         top level of the space, and a restore does not move them back.",
                    ),
                };
                let dry_run_line = dry_run_line.replace("@DRY@", dry);
                let question = question.replace("@ASK@", ask);

                let (server, api, cmd) = site_with(content_type, status).await;
                let dry_run = DeleteCommand {
                    purge,
                    dry_run: true,
                    ..cmd
                };
                let (result, out) = run_as(content_type, &api, dry_run, b"").await;
                result.unwrap();
                assert_eq!(out, dry_run_line.replace("{}", &name), "{case}");
                assert!(deletes(&server).await.is_empty(), "{case}");

                let (server, api, cmd) = site_with(content_type, status).await;
                let asked = DeleteCommand { purge, ..cmd };
                let (result, out) = run_as(content_type, &api, asked, b"y\n").await;
                result.unwrap();
                assert!(
                    out.starts_with(&question.replace("{}", &name)),
                    "{case}: {out}"
                );
                let sent: Vec<Option<String>> = queries
                    .iter()
                    .map(|query| query.map(str::to_string))
                    .collect();
                assert_eq!(deletes(&server).await, sent, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn a_status_that_changes_while_asking_stops_the_delete() {
        let server = MockServer::start().await;
        // Current when the question is asked, trashed when it is answered.
        for status in ["current", "trashed"] {
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Notes", "status": status, "spaceId": "98765",
                    "version": {"number": 1}
                })))
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let cmd = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: false,
            purge: true,
            draft: false,
            recursive: false,
            expect_count: None,
        };

        let (result, out) = run_with(&api, cmd, b"y\n").await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Page 12345 changed while you were asked, so nothing was deleted: it would now be \
             purged from the trash (deleted permanently), not moved to the trash, then purged \
             (deleted permanently). Run the command again"
        );
        assert!(
            out.starts_with("Delete page 12345 (Notes) permanently?"),
            "{out}"
        );
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_of_a_trashed_item_without_purge_says_it_would_be_refused() {
        for content_type in BOTH {
            let (server, api, cmd) = site_with(content_type, "trashed").await;
            let cmd = DeleteCommand {
                dry_run: true,
                ..cmd
            };
            let (result, out) = run_as(content_type, &api, cmd, b"").await;
            let err = result.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Deleting {} would be refused", named(content_type))
            );
            assert!(
                format!("{err:#}").contains("is already in the trash; pass --purge"),
                "{err:#}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(deletes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_trashed_item_without_purge_is_refused_before_asking() {
        for content_type in BOTH {
            let (server, api, cmd) = site_with(content_type, "trashed").await;
            let (result, out) = run_as(content_type, &api, cmd, b"y\n").await;
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("is already in the trash; pass --purge"),
                "{err}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(deletes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_dry_run_of_a_draft_without_the_flag_says_it_would_be_refused() {
        for content_type in BOTH {
            let (server, api, cmd) = site_with(content_type, "draft").await;
            let cmd = DeleteCommand {
                purge: true,
                dry_run: true,
                ..cmd
            };
            let (result, out) = run_as(content_type, &api, cmd, b"").await;
            let err = result.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Deleting {} would be refused", named(content_type))
            );
            assert!(
                format!("{err:#}").contains("discard it with `--draft`"),
                "{err:#}"
            );
            assert!(out.is_empty(), "{out}");
            assert!(deletes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_dry_run_of_discarding_a_published_item_says_it_would_be_refused() {
        for content_type in BOTH {
            for status in ["current", "archived", "trashed"] {
                let (server, api, cmd) = site_with(content_type, status).await;
                let cmd = DeleteCommand {
                    draft: true,
                    dry_run: true,
                    ..cmd
                };
                let (result, out) = run_as(content_type, &api, cmd, b"").await;
                let err = result.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("Discarding {} would be refused", named(content_type))
                );
                assert!(format!("{err:#}").contains("discarded"), "{err:#}");
                assert!(out.is_empty(), "{out}");
                assert!(deletes(&server).await.is_empty());
            }
        }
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
            recursive: false,
            expect_count: None,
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
            recursive: false,
            expect_count: None,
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
            out.contains("Move blog post 777 (Release notes) to the trash? [y/N]"),
            "{out}"
        );
        assert!(
            out.contains("Moved blog post 777 to the trash on https://example.atlassian.net."),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_live_doc_edited_while_a_purge_is_asked_about_is_not_purged() {
        // Issue rust-works/jiraiya#736: neither version nor title changes.
        for status in ["current", "trashed"] {
            let live = |text: &str| as_live_doc(held((status, 1), "Notes", text));
            for (then, expected) in [("Typed meanwhile.", false), ("Text.", true)] {
                let (result, sent, body_reads) = delete_changed_while_asked(
                    ConfluenceContentType::Page,
                    (true, false),
                    live("Text."),
                    live(then),
                )
                .await;
                assert_eq!(body_reads, 2, "{status}");
                if expected {
                    result.unwrap();
                    assert!(sent.contains(&Some("purge=true".to_string())), "{sent:?}");
                } else {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "Page 777 was not deleted: its body changed while you were asked, and a \
                         purge cannot be undone. Nothing was deleted: look at the page, then run \
                         the command again"
                    );
                    assert!(sent.is_empty(), "{sent:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_live_doc_edited_while_asked_about_is_still_moved_to_the_trash() {
        // The trash can be restored from, so its body is not read.
        let live = |text: &str| as_live_doc(held(("current", 1), "Notes", text));
        let (result, sent, body_reads) = delete_changed_while_asked(
            ConfluenceContentType::Page,
            (false, false),
            live("Text."),
            live("Typed meanwhile."),
        )
        .await;
        result.unwrap();
        assert_eq!(sent, [None]);
        assert_eq!(body_reads, 0);
    }

    // ── Subtree delete (`--recursive`) ─────────────────────────────────

    async fn setup_subtree_site() -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100",
                "title": "Root",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "parentId": "50",
                "parentType": "page"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "ENG",
                "homepageId": "1"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/direct-children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {"id": "200", "type": "folder", "title": "Specs", "status": "current"},
                    {"id": "400", "type": "page", "title": "Roadmap", "status": "current"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/folders/200/direct-children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {"id": "300", "type": "page", "title": "API Design", "status": "current"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/300/direct-children"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/400/direct-children"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    async fn delete_request_paths(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[test]
    fn recursive_flag_constraints_are_enforced_by_clap() {
        use clap::CommandFactory;
        for bad in [
            vec!["delete", "100", "--recursive", "--purge"],
            vec!["delete", "100", "--recursive", "--draft"],
            vec!["delete", "100", "--expect-count", "3"],
        ] {
            assert!(
                DeleteCommand::command().try_get_matches_from(&bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(DeleteCommand::command()
            .try_get_matches_from(["delete", "100", "--recursive", "--expect-count", "4"])
            .is_ok());
    }

    #[tokio::test]
    async fn recursive_dry_run_prints_tree_and_sends_no_delete() {
        let (server, api) = setup_subtree_site().await;
        let cmd = DeleteCommand {
            id: "100".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: None,
        };
        let (result, out) = run_with(&api, cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "└── Root (100)\n    ├── Specs (200) [folder]\n    │   └── API Design (300)\n    └── Roadmap (400)\n\n\
             Would move page 100 (Root) and 3 items under it (2 pages and 1 folder; 4 in all) to \
             the trash, leaves first. Page 100 is under page 50; restoring from the trash puts \
             each item under the space's home page on its own. Pass --expect-count 4 to hold a \
             scripted run to this count.\n"
        );
        assert!(delete_request_paths(&server).await.is_empty());
    }

    #[tokio::test]
    async fn recursive_prompt_yes_trashes_leaves_first_and_no_cancels() {
        let (server, api) = setup_subtree_site().await;
        let cancelled_cmd = DeleteCommand {
            id: "100".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: None,
        };
        let (result, out) = run_with(&api, cancelled_cmd, b"n\n").await;
        result.unwrap();
        assert!(out.contains("└── Root (100)\n"), "{out}");
        assert!(out.contains("Cancelled."), "{out}");
        assert!(delete_request_paths(&server).await.is_empty());

        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let yes_cmd = DeleteCommand {
            id: "100".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: Some(4),
        };
        let (result, out) = run_with(&api, yes_cmd, b"y\n").await;
        result.unwrap();
        assert!(
            out.contains(
                "Moved page 100 (Root) and 3 items under it (2 pages and 1 folder; 4 in all) to \
                 the trash on https://example.atlassian.net. Page 100 was under page 50;"
            ),
            "{out}"
        );
        assert_eq!(
            delete_request_paths(&server).await,
            [
                "/wiki/api/v2/pages/300",
                "/wiki/api/v2/folders/200",
                "/wiki/api/v2/pages/400",
                "/wiki/api/v2/pages/100",
            ]
        );
    }

    #[tokio::test]
    async fn recursive_recheck_refuses_when_child_added_while_prompt_waits() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "100", "title": "Root", "status": "current", "spaceId": "98765"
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
        // First walk sees no children; second walk (after y) sees a newly added child.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/direct-children"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/direct-children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "200", "type": "page", "title": "Late Child", "status": "current"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/200/direct-children"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let cmd = DeleteCommand {
            id: "100".to_string(),
            force: false,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: None,
        };
        let (result, out) = run_with(&api, cmd, b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("changed while you were asked, so nothing was deleted"),
            "{err}"
        );
        assert!(
            out.contains("Move page 100 (Root) to the trash (nothing is under it)?"),
            "{out}"
        );
        assert!(delete_request_paths(&server).await.is_empty());
    }

    #[tokio::test]
    async fn recursive_leaf_page_and_partial_failure_and_refusals() {
        // Leaf page under --recursive --force.
        let (server, api) = setup_mock().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/direct-children"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let leaf_cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: Some(1),
        };
        let (result, out) = run_with(&api, leaf_cmd, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Moved page 12345 (Architecture Overview) (nothing was under it) to the trash on \
             https://example.atlassian.net.\n"
        );

        // Partial failure prints outcome table and exits non-zero.
        let (server, api) = setup_subtree_site().await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/300"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;
        let fail_cmd = DeleteCommand {
            id: "100".to_string(),
            force: true,
            dry_run: false,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: None,
        };
        let (result, out) = run_with(&api, fail_cmd, b"").await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Subtree delete of page 100 did not complete"),
            "{err}"
        );
        assert!(
            out.contains("300") && out.contains("failed") && out.contains("not tried"),
            "{out}"
        );
        assert_eq!(
            delete_request_paths(&server).await,
            ["/wiki/api/v2/pages/300"]
        );

        // Dry run refusal wraps context cleanly; programmatic purge+recursive guard refuses too.
        let (_server, trashed_api) = setup_page_in("trashed").await;
        let dry_refused = DeleteCommand {
            id: "12345".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: false,
            recursive: true,
            expect_count: None,
        };
        let (result, _) = run_with(&trashed_api, dry_refused, b"").await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("Deleting the subtree of page 12345 would be refused"),
            "{err}"
        );

        let conflict_cmd = DeleteCommand {
            id: "12345".to_string(),
            force: true,
            dry_run: false,
            purge: true,
            draft: false,
            recursive: true,
            expect_count: None,
        };
        let (result, _) = run_with(&trashed_api, conflict_cmd, b"").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("cannot be combined"));
    }
}
