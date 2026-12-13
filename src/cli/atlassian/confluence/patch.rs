//! CLI command for editing one section of a Confluence page or blog post.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::api::AtlassianApi;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{ConfluenceApi, PATCH_CLI};
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::check_version_message;
use crate::atlassian::content_patch::{hold_to_read, OnChangedSection, PatchChecks, PatchProduct};
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::cli::atlassian::helpers::{confirm_apply, create_client};
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::patch::{run_patch, PatchArgs};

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
        self.dispatch_asking(content_type, make_client, confirm_apply)
            .await
    }

    /// [`Self::dispatch`], putting the question before the edit to `confirm`.
    async fn dispatch_asking<F, C>(
        self,
        content_type: ConfluenceContentType,
        make_client: F,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
        C: FnOnce() -> Result<bool>,
    {
        check_version_message(self.message.as_deref())?;
        let (edit, read) = self.args.edit(PatchProduct::Confluence)?;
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
        let checks = hold_to_read(read.as_ref(), &current, &instance_url, &edit, checks)?;
        run_patch(
            &api,
            &current,
            &edit,
            checks,
            content_type.noun(),
            &self.args,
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
                || {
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
                || {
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
                    || {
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
}
