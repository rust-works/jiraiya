//! CLI command for editing one section of a JIRA issue's description.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::api::AtlassianApi;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::content_patch::{hold_to_read, OnChangedSection, PatchChecks, PatchProduct};
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::atlassian::jira_api::JiraApi;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::cli::atlassian::helpers::{confirm_apply, create_client};
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::patch::{run_patch, PatchArgs};

/// Edits one section of a JIRA issue's description in place.
#[derive(Parser)]
pub struct PatchCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// What to edit.
    #[command(flatten)]
    pub args: PatchArgs,

    /// Replaces a section with a read of it even though the section has
    /// changed since it was read, discarding what was changed. Without it
    /// such an edit (and its dry run) is refused.
    #[arg(long, conflicts_with_all = ["find", "append"])]
    pub overwrite_changed_section: bool,
}

impl PatchCommand {
    /// Edits the issue's description.
    pub async fn execute(self) -> Result<()> {
        self.dispatch(|| create_client().map(|(client, _)| client))
            .await
    }

    /// Runs the command, building a client with `make_client` once the edit
    /// has been read.
    async fn dispatch<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        let (edit, read) = self.args.edit(PatchProduct::Jira)?;
        let client = make_client()?;
        client.require_jira_cloud("Editing a Jira issue's description", ServerDcGap::RichText)?;
        let instance_url = client.instance_url().to_string();
        let api = JiraApi::new(client);
        let current = api.get_content(&self.key).await?;
        let checks = PatchChecks {
            expected_version: None,
            on_detach: OnDetach::Allow,
            on_unknown_media: OnUnknownMedia::Refuse(None),
            on_editor_draft: OnEditorDraft::Refuse(None),
            stale_read: None,
            on_changed_section: if self.overwrite_changed_section {
                OnChangedSection::Overwrite
            } else {
                OnChangedSection::Refuse(Some("pass --overwrite-changed-section"))
            },
        };
        let checks = hold_to_read(read.as_ref(), &current, &instance_url, &edit, checks)?;
        run_patch(
            &api,
            &current,
            &edit,
            checks,
            "issue",
            &self.args,
            confirm_apply,
        )
        .await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::atlassian::format::ContentFormat;
    use crate::test_support::{mount_sectioned_issue, put_bodies, sectioned_body};

    fn command() -> PatchCommand {
        PatchCommand {
            key: "PROJ-1".to_string(),
            args: PatchArgs {
                file: None,
                section: Some("Usage".to_string()),
                level: None,
                occurrence: None,
                append: false,
                find: Some("Call".to_string()),
                replace: Some("Use".to_string()),
                all: false,
                nth: None,
                format: ContentFormat::Jfm,
                force: true,
                dry_run: false,
            },
            overwrite_changed_section: false,
        }
    }

    #[tokio::test]
    async fn a_find_in_the_description_sends_only_the_description() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        command()
            .dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
            .await
            .unwrap();
        let mut expected = sectioned_body();
        expected["content"][3]["content"][0]["text"] = serde_json::json!("Use it.");
        assert_eq!(
            put_bodies(&server).await,
            [serde_json::json!({"fields": {"description": expected}})]
        );
    }

    #[tokio::test]
    async fn a_section_changed_since_its_read_is_replaced_only_with_the_flag() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        // A read whose digest is not of what the section holds.
        let document = format!(
            "---\ntype: jira-section\nkey: PROJ-1\nsection: '## Usage'\ndigest: sha256:{}\n---\n\n\
             ## Usage\n\nUse it.\n",
            "0".repeat(64)
        );
        std::fs::write(&file, document).unwrap();
        let replace = |overwrite_changed_section| {
            let mut cmd = command();
            cmd.args.file = Some(file.to_str().unwrap().to_string());
            cmd.args.find = None;
            cmd.args.replace = None;
            cmd.overwrite_changed_section = overwrite_changed_section;
            cmd.dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
        };
        let err = replace(false).await.unwrap_err().to_string();
        assert!(
            err.contains("has changed since it was read")
                && err.ends_with("pass --overwrite-changed-section"),
            "{err}"
        );
        assert!(put_bodies(&server).await.is_empty());
        replace(true).await.unwrap();
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[test]
    fn overwriting_a_changed_section_goes_with_a_replace_only() {
        let parse = |args: &[&str]| {
            PatchCommand::try_parse_from(
                ["patch", "PROJ-1", "--overwrite-changed-section"]
                    .iter()
                    .chain(args),
            )
        };
        assert!(
            parse(&["--section", "S"])
                .unwrap()
                .overwrite_changed_section
        );
        assert!(parse(&["--section", "S", "--append"]).is_err());
        assert!(parse(&["--find", "a", "--replace", "b"]).is_err());
    }

    #[tokio::test]
    async fn a_find_that_changes_nothing_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        for dry_run in [false, true] {
            let mut cmd = command();
            cmd.args.replace = Some("Call".to_string());
            cmd.args.dry_run = dry_run;
            cmd.dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
                .await
                .unwrap();
        }
        assert!(put_bodies(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let err = command()
            .dispatch(|| Ok(crate::test_support::pat_client(&server.uri())))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("not supported on Jira Server/Data Center"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn execute_patches_with_the_environments_credentials() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let mut cmd = command();
        cmd.args.dry_run = true;
        cmd.execute().await.unwrap();
        assert!(put_bodies(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_description_has_no_editor_draft_to_read_again_after_the_prompt() {
        for agreed in [true, false] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_issue(&server).await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap();
            let api = JiraApi::new(client);
            let current = api.get_content("PROJ-1").await.unwrap();
            let mut args = command().args;
            args.force = false;
            let checks = PatchChecks {
                expected_version: None,
                on_detach: OnDetach::Allow,
                on_unknown_media: OnUnknownMedia::Refuse(None),
                on_editor_draft: OnEditorDraft::Refuse(None),
                stale_read: None,
                on_changed_section: OnChangedSection::Refuse(None),
            };
            let edit = args.edit(PatchProduct::Jira).unwrap().0;
            run_patch(&api, &current, &edit, checks, "issue", &args, || Ok(agreed))
                .await
                .unwrap();
            assert_eq!(put_bodies(&server).await.len(), usize::from(agreed));
            // Read to plan the edit, and again only to send it.
            let reads = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.method == wiremock::http::Method::GET)
                .count();
            assert_eq!(reads, 1 + usize::from(agreed));
        }
    }
}
