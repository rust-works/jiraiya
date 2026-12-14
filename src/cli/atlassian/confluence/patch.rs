//! CLI command for editing one section of a Confluence page or blog post.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::adf_patch::PatchEdit;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{ConfluenceApi, PATCH_CLI};
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::check_version_message;
use crate::atlassian::content_patch::{hold_to_read, OnChangedSection, PatchChecks, PatchProduct};
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::atlassian::media_embed::{ApproveUploads, ConfluenceAttachmentStore};
use crate::cli::atlassian::helpers::{ask_on_terminal, confirm_uploads, create_client};
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::patch::{embed_and_run_patch, PatchArgs};

/// Edits one section of a Confluence page in place.
#[derive(Parser)]
pub struct PatchCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// What to edit.
    #[command(flatten)]
    pub args: PatchArgs,

    /// The version of the page the edit is based on, as `read` shows it.
    /// The edit is refused when the page is at another version.
    #[arg(long, value_name = "N")]
    pub version: Option<u32>,

    /// Makes an edit that drops the highlight of open inline comments,
    /// detaching them from the text. Without it such an edit is refused.
    #[arg(long)]
    pub detach_comments: bool,

    /// Makes an edit of a page holding media whose attachment Confluence
    /// cannot find (`id=UNKNOWN_MEDIA_ID`) as `UNKNOWN_ATTACHMENT`, unlinking
    /// them. Unchanged media already on the page keeps its reference from
    /// storage format without this flag; any other unknown media is refused
    /// without it.
    #[arg(long)]
    pub unlink_media: bool,

    /// Makes an edit even though the page's draft in the Confluence editor
    /// differs from the page, discarding unpublished changes it may hold.
    /// Without it such an edit is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// A message to store with the new version, which `confluence history`
    /// shows. Nothing is sent, the message included, when the edit leaves the
    /// body as it is. A draft keeps no message.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

impl PatchCommand {
    /// Edits the page.
    pub async fn execute(self) -> Result<()> {
        self.execute_as(ConfluenceContentType::Page).await
    }

    /// Edits the page or blog post `self.id`.
    pub(crate) async fn execute_as(self, content_type: ConfluenceContentType) -> Result<()> {
        self.dispatch(content_type, create_client).await
    }

    /// Runs the command, building a client with `make_client` once the edit
    /// has been read.
    async fn dispatch<F>(self, content_type: ConfluenceContentType, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        self.dispatch_asking(content_type, make_client, &confirm_uploads, ask_on_terminal)
            .await
    }

    /// [`Self::dispatch`], putting the question before an upload to `approve`
    /// and the one before the edit to `confirm`.
    async fn dispatch_asking<F, C>(
        self,
        content_type: ConfluenceContentType,
        make_client: F,
        approve: ApproveUploads<'_>,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
        C: FnOnce(&str) -> Result<bool>,
    {
        check_version_message(self.message.as_deref())?;
        let asked = self.args.edit(PatchProduct::Confluence)?;
        let read = asked.read.clone();
        let checks = PatchChecks {
            expected_version: self.version,
            on_detach: if self.detach_comments {
                OnDetach::Allow
            } else {
                OnDetach::Refuse(Some("pass --detach-comments"))
            },
            on_unknown_media: if self.unlink_media {
                OnUnknownMedia::Unlink
            } else {
                OnUnknownMedia::Refuse(Some("pass --unlink-media"))
            },
            on_editor_draft: if self.overwrite_editor_draft {
                OnEditorDraft::Overwrite
            } else {
                OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"))
            },
            // A page has its version, and a changed section of a live doc is
            // not replaced.
            stale_read: None,
            on_changed_section: OnChangedSection::Refuse(None),
        };
        let (client, instance_url) = make_client()?;
        let confluence = ConfluenceApi::new(client);
        let api = confluence
            .content(content_type)
            .with_version_message(self.message);
        let current = confluence
            .hint_content_type(
                api.get_content(&self.id).await,
                content_type,
                &self.id,
                PATCH_CLI,
            )
            .await?;
        let store = ConfluenceAttachmentStore::new(&confluence, &self.id).of_type(content_type);
        embed_and_run_patch(
            &api,
            &store,
            current,
            asked,
            &|current: &ContentItem, edit: &PatchEdit| {
                hold_to_read(read.as_ref(), current, &instance_url, edit, checks)
            },
            content_type.noun(),
            &self.args,
            approve,
            confirm,
        )
        .await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::atlassian::format::ContentFormat;
    use crate::test_support::{mount_sectioned_content, put_bodies, sectioned_body};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn command(id: &str, file: &std::path::Path) -> PatchCommand {
        PatchCommand {
            message: None,
            id: id.to_string(),
            args: PatchArgs {
                file: Some(file.to_str().unwrap().to_string()),
                section: Some("Install".to_string()),
                level: None,
                occurrence: None,
                append: false,
                find: None,
                replace: None,
                all: false,
                nth: None,
                format: ContentFormat::Jfm,
                force: true,
                dry_run: false,
                upload_images: false,
            },
            version: None,
            detach_comments: false,
            unlink_media: false,
            overwrite_editor_draft: false,
        }
    }

    /// Runs `adjust`ed `patch` of page 12345 against a mock, returning the
    /// result and the updates sent.
    async fn patch(adjust: impl FnOnce(&mut PatchCommand)) -> (Result<()>, Vec<serde_json::Value>) {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, "Build it.\n").unwrap();
        let mut cmd = command("12345", &file);
        adjust(&mut cmd);
        let result = cmd
            .dispatch(ConfluenceContentType::Page, || {
                let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                Ok((client, server.uri()))
            })
            .await;
        (result, put_bodies(&server).await)
    }

    #[tokio::test]
    async fn the_section_is_replaced_and_the_rest_sent_as_it_was() {
        let (result, sent) = patch(|_| {}).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["version"]["number"], 4);
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Build it.");
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn a_dry_run_sends_nothing() {
        let (result, sent) = patch(|cmd| cmd.args.dry_run = true).await;
        result.unwrap();
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_find_that_changes_nothing_sends_nothing() {
        for dry_run in [false, true] {
            let (result, sent) = patch(|cmd| {
                cmd.args.section = None;
                cmd.args.file = None;
                cmd.args.find = Some("Call".to_string());
                cmd.args.replace = Some("Call".to_string());
                cmd.args.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert!(sent.is_empty(), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn an_edit_over_unpublished_editor_changes_needs_overwrite_editor_draft() {
        for overwrite in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
            crate::test_support::mount_editor_draft(
                &server,
                "pages",
                "12345",
                "Plan",
                &crate::test_support::paragraph_body("Unpublished."),
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("section.md");
            std::fs::write(&file, "Build it.\n").unwrap();
            let mut cmd = command("12345", &file);
            cmd.overwrite_editor_draft = overwrite;
            let result = cmd
                .dispatch(ConfluenceContentType::Page, || {
                    let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                    Ok((client, server.uri()))
                })
                .await;
            assert_eq!(result.is_ok(), overwrite, "{result:?}");
            if let Err(err) = result {
                assert!(
                    err.to_string().ends_with("pass --overwrite-editor-draft"),
                    "{err}"
                );
            }
            assert_eq!(put_bodies(&server).await.len(), usize::from(overwrite));
        }
    }

    /// Patches page 12345, asking first and answering `agreed`, with an
    /// unpublished change saved in the editor while it asks when `saved`.
    /// Returns the result and the numbers of draft reads and updates.
    async fn patch_asking(saved: bool, agreed: bool) -> (Result<()>, usize, usize) {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        let asked = Arc::new(AtomicBool::new(false));
        if saved {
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
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, "Build it.\n").unwrap();
        let mut cmd = command("12345", &file);
        cmd.args.force = false;
        let result = cmd
            .dispatch_asking(
                ConfluenceContentType::Page,
                || {
                    let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                    Ok((client, server.uri()))
                },
                &confirm_uploads,
                |_| {
                    asked.store(true, Ordering::SeqCst);
                    Ok(agreed)
                },
            )
            .await;
        (
            result,
            crate::test_support::draft_reads(&server).await,
            put_bodies(&server).await.len(),
        )
    }

    #[tokio::test]
    async fn a_draft_saved_while_the_prompt_waits_is_not_patched_over() {
        // Issue #555: the draft was only read before the question.
        let (result, reads, updates) = patch_asking(true, true).await;
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with("Refusing to write page 12345: its draft"),
            "{message}"
        );
        assert_eq!((reads, updates), (2, 0));
    }

    #[tokio::test]
    async fn a_patch_is_sent_only_once_agreed_to() {
        let (result, reads, updates) = patch_asking(false, true).await;
        result.unwrap();
        assert_eq!((reads, updates), (2, 1));

        let (result, reads, updates) = patch_asking(true, false).await;
        result.unwrap();
        assert_eq!((reads, updates), (1, 0));
    }

    #[tokio::test]
    async fn another_version_than_the_one_named_is_refused() {
        let (result, sent) = patch(|cmd| cmd.version = Some(2)).await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with("Version conflict: page 12345 changed after version 2"),
            "{err}"
        );
        assert!(sent.is_empty());

        let (result, sent) = patch(|cmd| {
            cmd.version = Some(3);
            cmd.detach_comments = true;
            cmd.unlink_media = true;
        })
        .await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn execute_patches_with_the_environments_credentials() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "777").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, "Build it.\n").unwrap();
        command("777", &file)
            .execute_as(ConfluenceContentType::BlogPost)
            .await
            .unwrap();
        assert_eq!(put_bodies(&server).await.len(), 1);

        let err = command("777", &file).execute().await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("777 is a blog post, not a page: use `confluence blog patch`"),
            "{err:#}"
        );
    }

    /// Patches page 12345, or blog post 777, asking first and answering `y`,
    /// with an inline comment added outside the section while it asks. Returns
    /// the result and the numbers of comment listings and updates.
    async fn patch_commented_while_asking(
        content_type: ConfluenceContentType,
        detach: bool,
    ) -> (Result<()>, usize, usize) {
        let id = match content_type {
            ConfluenceContentType::Page => "12345",
            ConfluenceContentType::BlogPost => "777",
        };
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, content_type, id).await;
        let asked = Arc::new(AtomicBool::new(false));
        crate::test_support::mount_comment_added_once(
            &server,
            content_type.collection(),
            id,
            ("Plan", "1", 3),
            &sectioned_body(),
            &asked,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, "Build it.\n").unwrap();
        let mut cmd = command(id, &file);
        cmd.args.force = false;
        cmd.detach_comments = detach;
        let result = cmd
            .dispatch_asking(
                content_type,
                || {
                    let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                    Ok((client, server.uri()))
                },
                &confirm_uploads,
                |_| {
                    asked.store(true, Ordering::SeqCst);
                    Ok(true)
                },
            )
            .await;
        (
            result,
            crate::test_support::comment_listing_count(&server).await,
            put_bodies(&server).await.len(),
        )
    }

    #[tokio::test]
    async fn a_comment_added_while_the_prompt_waits_is_not_patched_away() {
        // Issue rust-works/jiraiya#651: the comments were only checked before the question.
        for (content_type, target) in [
            (ConfluenceContentType::Page, "page 12345"),
            (ConfluenceContentType::BlogPost, "blog post 777"),
        ] {
            let (result, listings, updates) =
                patch_commented_while_asking(content_type, false).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(&format!(
                    "Refusing to write {target}: the new body drops the highlight of 1 open \
                     inline comment (comment 101 on \"rollout plan\")"
                )),
                "{message}"
            );
            assert!(
                message.ends_with(
                    "To detach it anyway, pass --detach-comments. Running the patch again \
                     instead keeps a comment added while the question waited, if it is outside \
                     what the patch replaces"
                ),
                "{message}"
            );
            assert_eq!((listings, updates), (1, 0));

            let (result, listings, updates) =
                patch_commented_while_asking(content_type, true).await;
            result.unwrap();
            assert_eq!((listings, updates), (1, 1));
        }
    }

    #[tokio::test]
    async fn a_draft_saved_again_while_the_prompt_waits_is_not_patched_away() {
        // Issue rust-works/jiraiya#663: a draft stays at version 1.
        for (content_type, id) in [
            (ConfluenceContentType::Page, "12345"),
            (ConfluenceContentType::BlogPost, "777"),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, content_type, id).await;
            let draft = |body: &serde_json::Value| {
                crate::test_support::content_answer(id, "1", ("draft", 1), "Plan", body)
            };
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/{}/{id}",
                    content_type.collection()
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(draft(&sectioned_body())),
                )
                .with_priority(2)
                .mount(&server)
                .await;
            let mut saved = sectioned_body();
            saved["content"].as_array_mut().unwrap().push(
                crate::test_support::paragraph_body("Saved meanwhile.")["content"][0].clone(),
            );
            let asked = Arc::new(AtomicBool::new(false));
            crate::test_support::mount_content_changed_once(
                &server,
                content_type.collection(),
                id,
                draft(&saved),
                &asked,
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("section.md");
            std::fs::write(&file, "Build it.\n").unwrap();
            let mut cmd = command(id, &file);
            cmd.args.force = false;
            let err = cmd
                .dispatch_asking(
                    content_type,
                    || {
                        let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                        Ok((client, server.uri()))
                    },
                    &confirm_uploads,
                    |_| {
                        asked.store(true, Ordering::SeqCst);
                        Ok(true)
                    },
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(&format!(
                    "Refusing to write draft {} {id}: its body changed since the write was planned",
                    content_type.noun()
                )),
                "{err}"
            );
            assert!(put_bodies(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_message_is_stored_with_the_version_the_edit_makes() {
        // Issue rust-works/jiraiya#509.
        for dry_run in [false, true] {
            let (result, sent) = patch(|cmd| {
                cmd.message = Some("Why".to_string());
                cmd.args.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert_eq!(sent.len(), usize::from(!dry_run), "{sent:?}");
            if let Some(sent) = sent.first() {
                assert_eq!(sent["version"]["message"], "Why");
            }
        }
    }

    #[tokio::test]
    async fn a_message_does_not_send_an_edit_that_changes_nothing() {
        let (result, sent) = patch(|cmd| {
            cmd.message = Some("Why".to_string());
            cmd.args.section = None;
            cmd.args.file = None;
            cmd.args.find = Some("Call".to_string());
            cmd.args.replace = Some("Call".to_string());
        })
        .await;
        result.unwrap();
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[tokio::test]
    async fn a_message_confluence_makes_no_version_for_does_not_fail_the_edit() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        crate::test_support::mount_kept_version(&server, "pages", "12345", 3).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, "Build it.\n").unwrap();
        let mut cmd = command("12345", &file);
        cmd.message = Some("Why".to_string());
        cmd.dispatch(ConfluenceContentType::Page, || {
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
            Ok((client, server.uri()))
        })
        .await
        .unwrap();
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_blank_message_is_refused_and_nothing_is_sent() {
        let (result, sent) = patch(|cmd| cmd.message = Some(String::new())).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
        assert!(sent.is_empty(), "{sent:?}");
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[tokio::test]
    async fn a_section_edit_adding_an_attachment_image_is_not_sent() {
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
            crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([]))
                .await;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("section.md");
            std::fs::write(&file, "![a](attachment:a.png)\n").unwrap();
            let mut cmd = command("12345", &file);
            cmd.args.append = true;
            cmd.args.dry_run = dry_run;
            let result = cmd
                .dispatch(ConfluenceContentType::Page, || {
                    let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                    Ok((client, server.uri()))
                })
                .await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("`attachment:a.png`"), "{err}");
            assert!(put_bodies(&server).await.is_empty());
        }
    }

    /// Replaces the `section` of a page holding a broken image before its
    /// first heading, returning the body sent.
    async fn repair(section: &str, markdown: &str) -> serde_json::Value {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
                    "version": {"number": 3},
                    "body": {"atlas_doc_format": {
                        "value": crate::test_support::broken_image_body().to_string()}}
                })),
            )
            .mount(&server)
            .await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, markdown).unwrap();
        let mut cmd = command("12345", &file);
        cmd.args.section = Some(section.to_string());
        cmd.dispatch(ConfluenceContentType::Page, || {
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
            Ok((client, server.uri()))
        })
        .await
        .unwrap();
        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_section_edit_writes_back_the_attachment_image_elsewhere() {
        let sent = repair("Usage", "Use it.\n").await;
        assert_eq!(
            sent["content"][0]["content"][0]["attrs"]["url"],
            "attachment:a.png"
        );
    }

    // ── attachment: references and --upload-images (rust-works/jiraiya#937) ──

    use crate::test_support::image_upload::{self, body_file, writes, MEDIA_ID, OLD_MEDIA_ID};

    /// What a patch of the `Usage` section of page 12345 did.
    struct Embedding {
        result: Result<()>,
        writes: Vec<String>,
        /// The body sent, when one was.
        sent: String,
        asked_to_upload: bool,
        questions: Vec<String>,
    }

    /// Patches the `Usage` section of page 12345, holding `held`, with
    /// `markdown`, a file beside `shot.png`, answering `upload` to the question
    /// before an upload.
    async fn embed(
        held: &str,
        markdown: &str,
        upload: bool,
        adjust: impl FnOnce(&mut PatchCommand),
    ) -> Embedding {
        let server = image_upload::confluence().await;
        image_upload::set_page_body(&server, &image_upload::usage_body(held)).await;
        image_upload::attach_old_png(&server, "pages", "12345").await;
        let (_dir, file) = body_file(markdown);
        let mut cmd = command("12345", std::path::Path::new(&file));
        cmd.args.section = Some("Usage".to_string());
        cmd.args.force = false;
        adjust(&mut cmd);
        let asked = AtomicBool::new(false);
        let approve = |_: &str, _: &[std::path::PathBuf]| {
            asked.store(true, Ordering::SeqCst);
            Ok(upload)
        };
        let mut questions = Vec::new();
        let result = Box::pin(cmd.dispatch_asking(
            ConfluenceContentType::Page,
            || {
                let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
                Ok((client, server.uri()))
            },
            &approve,
            |question| {
                questions.push(question.to_string());
                Ok(true)
            },
        ))
        .await;
        let writes = writes(&server).await;
        let sent = if writes.iter().any(|w| w.starts_with("PUT ")) {
            image_upload::sent_adf(&server, "PUT /wiki/api/v2/pages/12345").await
        } else {
            String::new()
        };
        Embedding {
            result,
            writes,
            sent,
            asked_to_upload: asked.load(Ordering::SeqCst),
            questions,
        }
    }

    const UPLOAD: &str = "POST /wiki/rest/api/content/12345/child/attachment";
    const UPDATE: &str = "PUT /wiki/api/v2/pages/12345";

    #[tokio::test]
    async fn a_section_edit_embeds_an_attachment_of_the_page() {
        for append in [false, true] {
            let done = embed("Call it.", "![o](attachment:old.png)\n", true, |cmd| {
                cmd.args.append = append;
            })
            .await;
            done.result.unwrap();
            assert_eq!(done.writes, [UPDATE]);
            assert!(done.sent.contains(OLD_MEDIA_ID), "{}", done.sent);
            assert!(!done.sent.contains("attachment:"), "{}", done.sent);
            assert_eq!(done.sent.contains("Call it."), append, "{}", done.sent);
            assert_eq!(done.questions, ["\nApply changes? [y/N] "]);
        }
    }

    #[tokio::test]
    async fn a_section_edit_naming_no_attachment_is_not_sent() {
        let markdown = "![o](attachment:old.png)\n\n![n](attachment:none.png)\n\n![s](shot.png)\n";
        for dry_run in [false, true] {
            let done = embed("Call it.", markdown, true, |cmd| {
                cmd.args.upload_images = true;
                cmd.args.dry_run = dry_run;
            })
            .await;
            let err = format!("{:#}", done.result.unwrap_err());
            assert!(
                err.contains("Unknown attachment `attachment:none.png`"),
                "{err}"
            );
            assert!(done.writes.is_empty(), "{:?}", done.writes);
            assert!(!done.asked_to_upload);
        }
    }

    #[tokio::test]
    async fn local_images_are_uploaded_once_the_edit_is_checked_and_agreed_to() {
        let markdown = "![s](shot.png)\n";
        let done = embed("Call it.", markdown, true, |cmd| {
            cmd.args.upload_images = true;
        })
        .await;
        done.result.unwrap();
        assert_eq!(done.writes, [UPLOAD, UPDATE]);
        assert!(done.sent.contains(MEDIA_ID), "{}", done.sent);
        assert!(done.asked_to_upload);
        assert!(
            done.questions[0].contains("1 image(s) were already uploaded to page 12345"),
            "{:?}",
            done.questions
        );

        // `--force` asks nothing before the upload.
        let done = embed("Call it.", markdown, false, |cmd| {
            cmd.args.upload_images = true;
            cmd.args.force = true;
        })
        .await;
        done.result.unwrap();
        assert!(!done.asked_to_upload);
        assert_eq!(done.writes, [UPLOAD, UPDATE]);

        let done = embed("Call it.", markdown, false, |cmd| {
            cmd.args.upload_images = true;
        })
        .await;
        let err = done.result.unwrap_err().to_string();
        assert!(err.contains("Declined uploading"), "{err}");
        assert!(done.writes.is_empty(), "{:?}", done.writes);

        // A dry run and a path without `--upload-images` upload nothing.
        let done = embed("Call it.", markdown, true, |cmd| {
            cmd.args.upload_images = true;
            cmd.args.dry_run = true;
        })
        .await;
        done.result.unwrap();
        assert!(done.writes.is_empty(), "{:?}", done.writes);
        let done = embed("Call it.", markdown, true, |_| {}).await;
        done.result.unwrap();
        assert_eq!(done.writes, [UPDATE]);
        assert!(done.sent.contains("shot.png"), "{}", done.sent);

        // An edit refused for what is known before the upload uploads nothing.
        let done = embed("Call it.", markdown, true, |cmd| {
            cmd.args.upload_images = true;
            cmd.version = Some(2);
        })
        .await;
        let err = done.result.unwrap_err().to_string();
        assert!(err.starts_with("Version conflict"), "{err}");
        assert!(done.writes.is_empty() && !done.asked_to_upload);
        let done = embed("Call it.", markdown, true, |cmd| {
            cmd.args.upload_images = true;
            cmd.args.section = Some("Missing".to_string());
        })
        .await;
        assert!(done.result.is_err());
        assert!(done.writes.is_empty() && !done.asked_to_upload);
    }

    #[tokio::test]
    async fn a_replace_writes_back_the_broken_image_its_section_holds() {
        let held = "![a](attachment:a.png)";
        let markdown = "![a](attachment:a.png)\n\nUse it.\n";
        let done = embed(held, markdown, true, |_| {}).await;
        done.result.unwrap();
        assert!(done.sent.contains("attachment:a.png"), "{}", done.sent);

        // One more than the section holds is not added, and an append adds
        // whatever it names.
        let twice = "![a](attachment:a.png)\n\n![a](attachment:a.png)\n";
        for (markdown, append) in [(twice, false), (markdown, true)] {
            let done = embed(held, markdown, true, |cmd| cmd.args.append = append).await;
            let err = format!("{:#}", done.result.unwrap_err());
            assert!(
                err.contains("Unknown attachment `attachment:a.png`"),
                "{err}"
            );
            assert!(done.writes.is_empty(), "{:?}", done.writes);
        }
    }

    /// A name JFM writes with its parentheses escaped is the same reference.
    #[tokio::test]
    async fn a_replace_writes_back_a_held_reference_written_with_escapes() {
        let held = r"![a](attachment:screenshot \(1\).png)";
        let markdown = format!("{held}\n\nUse it.\n");
        let done = embed(held, &markdown, true, |_| {}).await;
        done.result.unwrap();
        assert!(
            done.sent.contains("attachment:screenshot (1).png"),
            "{}",
            done.sent
        );
    }

    #[tokio::test]
    async fn an_image_added_to_a_section_read_is_embedded() {
        let server = image_upload::confluence().await;
        image_upload::set_page_body(&server, &image_upload::usage_body("Call it.")).await;
        image_upload::attach_old_png(&server, "pages", "12345").await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        let document = format!(
            "---\ntype: confluence-section\npage_id: '12345'\nsection: '## Usage'\n\
             instance: {}\n---\n\n## Usage\n\n![o](attachment:old.png)\n",
            server.uri()
        );
        std::fs::write(&file, document).unwrap();
        let mut cmd = command("12345", &file);
        cmd.args.section = Some("Usage".to_string());
        cmd.dispatch(ConfluenceContentType::Page, || {
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "token")?;
            Ok((client, server.uri()))
        })
        .await
        .unwrap();
        let sent = image_upload::sent_adf(&server, UPDATE).await;
        assert!(sent.contains(OLD_MEDIA_ID), "{sent}");
    }

    #[test]
    fn upload_images_is_not_for_a_find() {
        let parse = |args: &[&str]| {
            PatchCommand::try_parse_from(["patch", "12345", "--upload-images"].iter().chain(args))
        };
        assert!(parse(&["--section", "S"]).unwrap().args.upload_images);
        assert!(parse(&["--find", "a", "--replace", "b"]).is_err());
    }
}
