//! CLI command for editing one section of a Confluence page or blog post.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::api::AtlassianApi;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{ConfluenceApi, PATCH_CLI};
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::content_patch::{PatchChecks, PatchProduct};
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::patch::{run_patch, PatchArgs};

/// Edits one section of a Confluence page in place.
///
/// Replaces the body of the section under a heading (`--section`), appends
/// to it (`--append`), or replaces text (`--find`/`--replace`), leaving the
/// rest of the page as it is in ADF: its inline-comment highlights, macros
/// and ids are not touched. The page is read, edited and written back on
/// condition that nobody changed it in between; `--version` also refuses a
/// page that is no longer at the version you read.
///
/// An edit that drops the highlight of an open inline comment would detach
/// the comment from the text, so it is refused (dry run included) unless
/// `--detach-comments` is given; `--force` does not skip this check.
///
/// An edit of a published page whose draft in the Confluence editor differs
/// from it, and may hold unpublished changes, is refused the same way unless
/// `--overwrite-editor-draft` is given.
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
    /// cannot find (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, unlinking them. Without it such an edit is
    /// refused.
    #[arg(long)]
    pub unlink_media: bool,

    /// Makes an edit even though the page's draft in the Confluence editor
    /// differs from the page, discarding unpublished changes it may hold.
    /// Without it such an edit is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,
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
        let edit = self.args.edit(PatchProduct::Confluence)?;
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
        };
        let (client, _) = make_client()?;
        let confluence = ConfluenceApi::new(client);
        let api = confluence.content(content_type);
        let current = confluence
            .hint_content_type(
                api.get_content(&self.id).await,
                content_type,
                &self.id,
                PATCH_CLI,
            )
            .await?;
        run_patch(
            &api,
            &current,
            &edit,
            checks,
            content_type.noun(),
            &self.args,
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

    fn command(id: &str, file: &std::path::Path) -> PatchCommand {
        PatchCommand {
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
}
