//! CLI command for editing one section of a JIRA issue's description or
//! rich-text field.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::adf_patch::PatchEdit;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::content_patch::{
    hold_to_read_for, OnChangedSection, PatchChecks, PatchProduct,
};
use crate::atlassian::custom_fields::resolve_rich_text_edit_field;
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::atlassian::jira_api::{JiraApi, JiraFieldApi};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::media_embed::{ApproveUploads, JiraAttachmentStore};
use crate::cli::atlassian::helpers::{ask_on_terminal, confirm_uploads, create_client};
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::patch::{embed_and_run_patch, PatchArgs};

/// Edits one section of a JIRA issue's description or rich-text field in place.
#[derive(Parser)]
pub struct PatchCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// What to edit.
    #[command(flatten)]
    pub args: PatchArgs,

    /// Rich-text field to edit instead of the description, by field ID (e.g.
    /// `customfield_10088`) or display name on the edit screen (e.g.
    /// `"Acceptance Criteria"`, `"Environment"`).
    #[arg(long, value_name = "FIELD")]
    pub field: Option<String>,

    /// Replaces a section with a read of it even though the section has
    /// changed since it was read, discarding what was changed. Without it
    /// such an edit (and its dry run) is refused.
    #[arg(long, conflicts_with_all = ["find", "append"])]
    pub overwrite_changed_section: bool,
}

impl PatchCommand {
    /// Edits the issue's description or rich-text field.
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
        self.dispatch_asking(make_client, &confirm_uploads, ask_on_terminal)
            .await
    }

    /// [`Self::dispatch`], putting the question before an upload to `approve`
    /// and the one before the edit to `confirm`.
    async fn dispatch_asking<F, C>(
        self,
        make_client: F,
        approve: ApproveUploads<'_>,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
        C: FnOnce(&str) -> Result<bool>,
    {
        let asked = self.args.edit(PatchProduct::Jira)?;
        let read = asked.read.clone();
        let client = make_client()?;
        let instance_url = client.instance_url().to_string();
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
        if let Some(field_arg) = &self.field {
            client.require_jira_cloud("Editing a Jira rich-text field", ServerDcGap::RichText)?;
            let editmeta = client.get_editmeta(&self.key).await?;
            let (field_id, field_name) =
                resolve_rich_text_edit_field(&editmeta, field_arg, "--field")?;
            let api = JiraFieldApi::new(client, field_id, field_name);
            let current = api.get_content(&self.key).await?;
            let target = api.jira_target();
            let store = JiraAttachmentStore::new(api.client(), &self.key);
            return embed_and_run_patch(
                &api,
                &store,
                current,
                asked,
                &|current: &ContentItem, edit: &PatchEdit| {
                    hold_to_read_for(read.as_ref(), current, &target, &instance_url, edit, checks)
                },
                "issue",
                &self.args,
                approve,
                confirm,
            )
            .await;
        }
        client.require_jira_cloud("Editing a Jira issue's description", ServerDcGap::RichText)?;
        let api = JiraApi::new(client);
        let current = api.get_content(&self.key).await?;
        let target = api.jira_target();
        let store = JiraAttachmentStore::new(api.client(), &self.key);
        embed_and_run_patch(
            &api,
            &store,
            current,
            asked,
            &|current: &ContentItem, edit: &PatchEdit| {
                hold_to_read_for(read.as_ref(), current, &target, &instance_url, edit, checks)
            },
            "issue",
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
    use crate::cli::atlassian::patch::run_patch;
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
                upload_images: false,
            },
            field: None,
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
            let edit = args.edit(PatchProduct::Jira).unwrap().edit;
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

    async fn mount_rich_text_field_issue(server: &wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        const TEXTAREA: &str = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": "customfield_10088",
                    "name": "Acceptance Criteria",
                    "custom": true,
                    "schema": {"type": "string", "custom": TEXTAREA}
                }])),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_10088": {
                        "name": "Acceptance Criteria",
                        "schema": {"type": "string", "custom": TEXTAREA}
                    }
                }
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Issue summary",
                    "description": {"version": 1, "type": "doc", "content": []},
                    "customfield_10088": sectioned_body()
                }
            })))
            .mount(server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_rich_text_field_section_is_read_and_patched_sending_only_that_field() {
        use crate::atlassian::adf_patch::SectionSelector;
        use crate::cli::atlassian::jira;

        let server = wiremock::MockServer::start().await;
        mount_rich_text_field_issue(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("field_section.md");
        let file = out.to_str().unwrap();

        jira::read::run_read_section(
            AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap(),
            "PROJ-1",
            &SectionSelector {
                heading: "Install".to_string(),
                level: None,
                occurrence: None,
            },
            Some("Acceptance Criteria"),
            Some(file),
            &server.uri(),
        )
        .await
        .unwrap();

        let document = std::fs::read_to_string(&out).unwrap();
        assert!(
            document.contains("key: PROJ-1\nfield: customfield_10088\nsection: '## Install'\n"),
            "{document}"
        );

        // `jira patch` without `--field` refuses a field section read.
        let err = PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            file,
            "--section",
            "Install",
            "--force",
        ])
        .unwrap()
        .dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("field customfield_10088 of issue PROJ-1, not of the description"),
            "{err}"
        );
        assert!(put_bodies(&server).await.is_empty());

        std::fs::write(&out, document.replace("Run it.", "Verify it.")).unwrap();
        PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            file,
            "--field",
            "Acceptance Criteria",
            "--section",
            "Install",
            "--force",
        ])
        .unwrap()
        .dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
        .await
        .unwrap();

        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Verify it.");
        assert_eq!(
            put_bodies(&server).await,
            [serde_json::json!({"fields": {"customfield_10088": expected}})]
        );

        // PAT is refused before any request when `--field` is set too.
        let pat_server = wiremock::MockServer::start().await;
        let mut pat_cmd = command();
        pat_cmd.field = Some("customfield_10088".to_string());
        let err = pat_cmd
            .dispatch(|| Ok(crate::test_support::pat_client(&pat_server.uri())))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("not supported on Jira Server/Data Center"),
            "{err}"
        );
        assert!(pat_server.received_requests().await.unwrap().is_empty());
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    /// Appends `markdown` to the `Usage` section of PROJ-1, whose description
    /// is `body`, returning the result and the updates sent.
    async fn append_to(
        body: serde_json::Value,
        markdown: &str,
        dry_run: bool,
    ) -> (Result<()>, Vec<serde_json::Value>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "PROJ-1", "fields": {
                    "summary": "S", "description": body}})),
            )
            .mount(&server)
            .await;
        mount_sectioned_issue(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, markdown).unwrap();
        let mut cmd = command();
        cmd.args.find = None;
        cmd.args.replace = None;
        cmd.args.append = true;
        cmd.args.dry_run = dry_run;
        cmd.args.file = Some(file.to_str().unwrap().to_string());
        let result = cmd
            .dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
            .await;
        (result, put_bodies(&server).await)
    }

    #[tokio::test]
    async fn a_section_edit_adding_an_attachment_image_is_not_sent() {
        for dry_run in [false, true] {
            // Also beside one the description holds already.
            for body in [sectioned_body(), crate::test_support::broken_image_body()] {
                let (result, sent) = append_to(body, "![a](attachment:a.png)\n", dry_run).await;
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains("`attachment:a.png`"), "{err}");
                assert!(sent.is_empty(), "{sent:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_section_edit_writes_back_the_attachment_image_elsewhere() {
        let (result, sent) =
            append_to(crate::test_support::broken_image_body(), "More.\n", false).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["fields"]["description"]["content"][0]["content"][0]["attrs"]["url"],
            "attachment:a.png"
        );
    }

    // ── attachment: references and --upload-images (rust-works/jiraiya#937) ──

    use crate::test_support::image_upload::{
        self, body_file, writes, MEDIA_ID, OLD_ISSUE_MEDIA_ID,
    };

    /// Appends `markdown` to the `Usage` section of PROJ-1, or of its field
    /// `field`, from a file beside `shot.png`, answering `upload` to the
    /// question before an upload. Returns the result, the writes, the updates
    /// and the questions.
    async fn embed(
        markdown: &str,
        upload: bool,
        adjust: impl FnOnce(&mut PatchCommand),
    ) -> (Result<()>, Vec<String>, Vec<serde_json::Value>, Vec<String>) {
        let server = image_upload::jira().await;
        image_upload::set_description(&server, &image_upload::usage_body("Call it."), true).await;
        let (_dir, file) = body_file(markdown);
        let mut cmd = command();
        cmd.args.find = None;
        cmd.args.replace = None;
        cmd.args.append = true;
        cmd.args.force = false;
        cmd.args.upload_images = true;
        cmd.args.file = Some(file);
        adjust(&mut cmd);
        let mut questions = Vec::new();
        let result = Box::pin(cmd.dispatch_asking(
            || AtlassianClient::new(&server.uri(), "u@t.com", "token"),
            &|_, _| Ok(upload),
            |question| {
                questions.push(question.to_string());
                Ok(true)
            },
        ))
        .await;
        let writes = writes(&server).await;
        let sent = put_bodies(&server).await;
        (result, writes, sent, questions)
    }

    const UPLOAD: &str = "POST /rest/api/3/issue/PROJ-1/attachments";
    const UPDATE: &str = "PUT /rest/api/3/issue/PROJ-1";

    #[tokio::test]
    async fn a_section_edit_embeds_attachments_and_uploads_local_images() {
        let markdown = "![o](attachment:old.png)\n\n![s](shot.png)\n";
        let (result, sent_writes, sent, questions) = embed(markdown, true, |_| {}).await;
        result.unwrap();
        assert_eq!(sent_writes, [UPLOAD, UPDATE]);
        let body = sent[0].to_string();
        assert!(
            body.contains(OLD_ISSUE_MEDIA_ID) && body.contains(MEDIA_ID),
            "{body}"
        );
        assert!(
            questions[0].contains("1 image(s) were already uploaded to PROJ-1"),
            "{questions:?}"
        );

        let (result, sent_writes, _, _) = embed(markdown, false, |_| {}).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Declined uploading"));
        assert!(sent_writes.is_empty(), "{sent_writes:?}");

        let (result, sent_writes, _, _) =
            embed(markdown, true, |cmd| cmd.args.dry_run = true).await;
        result.unwrap();
        assert!(sent_writes.is_empty(), "{sent_writes:?}");

        let (result, sent_writes, _, _) = embed(
            "![n](attachment:none.png)\n\n![s](shot.png)\n",
            true,
            |_| {},
        )
        .await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("Unknown attachment `attachment:none.png`"),
            "{err}"
        );
        assert!(sent_writes.is_empty(), "{sent_writes:?}");

        // A heading that is not there is found before anything is uploaded.
        let (result, sent_writes, _, _) = embed(markdown, true, |cmd| {
            cmd.args.section = Some("Missing".to_string());
        })
        .await;
        assert!(result.is_err());
        assert!(sent_writes.is_empty(), "{sent_writes:?}");
    }

    #[tokio::test]
    async fn a_field_section_edit_embeds_an_attachment_of_the_issue() {
        let server = image_upload::jira().await;
        mount_rich_text_field_issue(&server).await;
        // The field read and the attachment listing are both of the issue.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "S",
                        "customfield_10088": sectioned_body(),
                        "attachment": [{"id": "301", "filename": "old.png",
                            "mimeType": "image/png", "size": 9, "content": "https://x/301"}]
                    }
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        // For the redirect that gives the attachment's media ID.
        image_upload::set_description(&server, &image_upload::usage_body("Call it."), true).await;
        let (_dir, file) = body_file("![o](attachment:old.png)\n");
        let mut cmd = command();
        cmd.args.find = None;
        cmd.args.replace = None;
        cmd.args.section = Some("Install".to_string());
        cmd.args.file = Some(file);
        cmd.field = Some("customfield_10088".to_string());
        cmd.dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
            .await
            .unwrap();
        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0]["fields"]["customfield_10088"]
                .to_string()
                .contains(OLD_ISSUE_MEDIA_ID),
            "{sent:?}"
        );
    }
}
