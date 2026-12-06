//! CLI command for publishing a local Markdown folder as a Confluence page tree.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_push::{
    apply_push, plan_push, AppliedPage, PlannedPage, PlannedPageAction, PlannedParent, PushOptions,
    PushPlan, PUSH_CLI,
};
use crate::atlassian::pasted_url::offline_reason;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::ask;
use crate::utils::terminal::{self, safe_eprintln, safe_writeln};

/// Publishes a local Markdown folder as a Confluence page tree.
#[derive(Parser)]
pub struct PushCommand {
    /// Local directory containing Markdown (`.md`) files to publish.
    #[arg(default_value = ".")]
    pub dir: PathBuf,

    /// Space key (e.g., "ENG"). Overrides frontmatter and `manifest.json`;
    /// required when neither gives a space key. Also takes a URL in the space.
    #[arg(long, value_parser = space_key)]
    pub space: Option<String>,

    /// ID of the Confluence page or folder to place top-level pages of `DIR`
    /// under. Also takes its URL.
    #[arg(long, value_parser = page_id)]
    pub parent: Option<String>,

    /// Prepends PREFIX to every page's resolved title.
    #[arg(long, value_name = "PREFIX")]
    pub title_prefix: Option<String>,

    /// Version message stored on pages updated during this push, shown by
    /// `confluence history`. Unchanged pages are skipped.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,

    /// Overwrites existing pages even when their Confluence version has moved
    /// past the version recorded in `manifest.json` or frontmatter.
    #[arg(long)]
    pub ignore_version: bool,

    /// Updates a page even when the new body drops the highlight of open
    /// inline comments, detaching them from the text.
    #[arg(long)]
    pub detach_comments: bool,

    /// Updates a published page even when its draft in the Confluence editor
    /// differs from the published page, discarding unpublished changes.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// Allows bodies holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`) or cross-page stored file media on new pages.
    #[arg(long)]
    pub unlink_media: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Validates the folder, checks Confluence, and shows planned creates,
    /// attachment uploads/updates, and unified JFM diffs without writing.
    #[arg(long)]
    pub dry_run: bool,
}

fn non_blank<'a>(what: &str, input: &'a str) -> Result<&'a str, String> {
    if input.trim().is_empty() {
        return Err(format!("{what} must not be blank"));
    }
    Ok(input)
}

fn space_key(input: &str) -> Result<String, String> {
    pasted_url::space_key(non_blank("space key", input)?)
}

fn page_id(input: &str) -> Result<String, String> {
    pasted_url::page_id(non_blank("parent ID", input)?)
}

impl PushCommand {
    /// Executes the push command.
    pub async fn execute(self) -> Result<()> {
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.run_with_io(create_client, &mut reader, &mut writer)
            .await
    }

    /// Testable seam accepting an explicit client factory and IO streams.
    pub(crate) async fn run_with_io<F>(
        self,
        make_client: F,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        let options = PushOptions {
            input_dir: self.dir.clone(),
            space_key: self.space.clone(),
            parent_id: self.parent.clone(),
            title_prefix: self.title_prefix.clone(),
            version_message: self.message.clone(),
            ignore_version: self.ignore_version,
            detach_comments: self.detach_comments,
            overwrite_editor_draft: self.overwrite_editor_draft,
            unlink_media: self.unlink_media,
            hints: PUSH_CLI,
        };

        if self.dry_run {
            let api = match make_client() {
                Ok((client, _)) => Some(ConfluenceApi::new(client)),
                Err(err) => {
                    let err = offline_reason(err)?;
                    safe_eprintln!(
                        "warning: the site was not read ({err:#}); checking the local folder alone"
                    );
                    None
                }
            };
            let plan = plan_push(api.as_ref(), options).await?;
            return write_dry_run(&plan, writer);
        }

        let (client, _) = make_client()?;
        let api = ConfluenceApi::new(client);
        let plan = plan_push(Some(&api), options).await?;
        for warning in &plan.warnings {
            safe_eprintln!("warning: {}", terminal::line(warning));
        }

        if !plan.has_changes() {
            safe_writeln!(
                writer,
                "No changes detected: all {} page(s) in space {} are up to date.",
                plan.counts.total,
                plan.space_key
            )?;
            return Ok(());
        }

        if !self.force {
            write_confirmation_preview(&plan, writer)?;
            let prompt = format!(
                "Push to space {} (create {}, update {})? [y/N] ",
                plan.space_key, plan.counts.created, plan.counts.updated
            );
            if !ask(&prompt, reader, writer)? {
                safe_writeln!(writer, "Cancelled.")?;
                return Ok(());
            }
        }

        let initial_warnings = plan.warnings.len();
        let report = apply_push(&api, plan, |applied| {
            print_applied_progress(applied);
        })
        .await?;
        for warning in report.warnings.iter().skip(initial_warnings) {
            safe_eprintln!("warning: {}", terminal::line(warning));
        }

        safe_writeln!(
            writer,
            "Done. Created: {}, Updated: {}, Unchanged: {} (manifest: {}).",
            report.counts.created,
            report.counts.updated,
            report.counts.unchanged,
            terminal::line(&report.manifest_path)
        )?;
        Ok(())
    }
}

fn print_applied_progress(applied: &AppliedPage) {
    let mut notes = Vec::new();
    if let Some(v) = applied.version {
        notes.push(format!("v{v}"));
    }
    if !applied.attachments_uploaded.is_empty() {
        notes.push(format!(
            "uploaded: {}",
            applied.attachments_uploaded.join(", ")
        ));
    }
    if !applied.attachments_updated.is_empty() {
        notes.push(format!(
            "updated attachments: {}",
            applied.attachments_updated.join(", ")
        ));
    }
    let suffix = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join("; "))
    };
    safe_eprintln!(
        "  [{}] {} -> {} {:?}{}",
        applied.outcome,
        terminal::line(&applied.path),
        applied.page_id,
        terminal::line(&applied.title),
        terminal::line(&suffix)
    );
}

fn describe_parent(parent: &PlannedParent) -> String {
    match parent {
        PlannedParent::SpaceTop => "space top".to_string(),
        PlannedParent::Existing { id } => format!("parent {id}"),
        PlannedParent::NewPage { path } => format!("under new {path}"),
    }
}

fn write_confirmation_preview(plan: &PushPlan, writer: &mut (dyn Write + Send)) -> Result<()> {
    safe_writeln!(
        writer,
        "Planned changes in space {}:",
        terminal::line(&plan.space_key)
    )?;
    for page in &plan.pages {
        match &page.action {
            PlannedPageAction::Create {
                attachments_to_upload,
            } => {
                let att = if attachments_to_upload.is_empty() {
                    String::new()
                } else {
                    format!(", upload: {}", attachments_to_upload.join(", "))
                };
                safe_writeln!(
                    writer,
                    "  [create] {} -> {:?} ({}{})",
                    terminal::line(&page.path),
                    terminal::line(&page.title),
                    terminal::line(&describe_parent(&page.parent)),
                    terminal::line(&att)
                )?;
            }
            PlannedPageAction::Update {
                page_id,
                title_from,
                attachments_to_upload,
                attachments_to_update,
                ..
            } => {
                let mut details = Vec::new();
                if let Some(old) = title_from {
                    details.push(format!("was: {old:?}"));
                }
                if !attachments_to_upload.is_empty() {
                    details.push(format!("upload: {}", attachments_to_upload.join(", ")));
                }
                if !attachments_to_update.is_empty() {
                    details.push(format!(
                        "update attachment: {}",
                        attachments_to_update.join(", ")
                    ));
                }
                let extra = if details.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", details.join("; "))
                };
                safe_writeln!(
                    writer,
                    "  [update] {} -> {} {:?}{}",
                    terminal::line(&page.path),
                    page_id,
                    terminal::line(&page.title),
                    terminal::line(&extra)
                )?;
            }
            PlannedPageAction::Unchanged { .. } => {}
        }
    }
    Ok(())
}

fn write_dry_run(plan: &PushPlan, writer: &mut (dyn Write + Send)) -> Result<()> {
    for warning in &plan.warnings {
        safe_eprintln!("warning: {}", terminal::line(warning));
    }
    let space_header = match &plan.space_id {
        Some(id) => format!("{} (ID {id})", terminal::line(&plan.space_key)),
        None => terminal::line(&plan.space_key),
    };
    safe_writeln!(
        writer,
        "Dry run — pushing {} to space {space_header}:",
        terminal::line(&plan.input_dir.display().to_string())
    )?;
    for page in &plan.pages {
        write_dry_run_page(page, writer)?;
    }
    safe_writeln!(
        writer,
        "\nPlan: {} to create, {} to update, {} unchanged.",
        plan.counts.created,
        plan.counts.updated,
        plan.counts.unchanged
    )?;
    Ok(())
}

fn write_dry_run_page(page: &PlannedPage, writer: &mut (dyn Write + Send)) -> Result<()> {
    match &page.action {
        PlannedPageAction::Create {
            attachments_to_upload,
        } => {
            let mut details = vec![describe_parent(&page.parent)];
            if page.status != "current" {
                details.push(format!("status: {}", page.status));
            }
            if !attachments_to_upload.is_empty() {
                details.push(format!("upload: {}", attachments_to_upload.join(", ")));
            }
            safe_writeln!(
                writer,
                "  [create]    {} -> {:?} ({})",
                terminal::line(&page.path),
                terminal::line(&page.title),
                terminal::line(&details.join("; "))
            )?;
        }
        PlannedPageAction::Update {
            page_id,
            base_version,
            title_from,
            diff,
            attachments_to_upload,
            attachments_to_update,
            ..
        } => {
            let mut details = Vec::new();
            if let Some(v) = base_version {
                details.push(format!("v{v}"));
            }
            if let Some(old) = title_from {
                details.push(format!("was: {old:?}"));
            }
            if !attachments_to_upload.is_empty() {
                details.push(format!("upload: {}", attachments_to_upload.join(", ")));
            }
            if !attachments_to_update.is_empty() {
                details.push(format!(
                    "update attachment: {}",
                    attachments_to_update.join(", ")
                ));
            }
            let suffix = if details.is_empty() {
                String::new()
            } else {
                format!(" ({})", details.join("; "))
            };
            safe_writeln!(
                writer,
                "  [update]    {} -> {} {:?}{}",
                terminal::line(&page.path),
                page_id,
                terminal::line(&page.title),
                terminal::line(&suffix)
            )?;
            if let Some(diff_text) = diff {
                for line in diff_text.lines() {
                    safe_writeln!(writer, "    {}", terminal::line(line))?;
                }
            }
        }
        PlannedPageAction::Unchanged { page_id, version } => {
            let ver = version.map_or_else(String::new, |v| format!(" (v{v})"));
            safe_writeln!(
                writer,
                "  [unchanged] {} -> {} {:?}{ver}",
                terminal::line(&page.path),
                page_id,
                terminal::line(&page.title)
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Cursor;

    use serde_json::json;
    use tempfile::TempDir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::adf_validated::fill_missing_local_ids;
    use crate::atlassian::confluence_push::{
        write_manifest, ManifestAttachment, PushManifestEntry,
    };
    use crate::atlassian::convert::markdown_to_adf;

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];

    fn base_cmd(dir: &std::path::Path) -> PushCommand {
        PushCommand {
            dir: dir.to_path_buf(),
            space: Some("ENG".to_string()),
            parent: None,
            title_prefix: None,
            message: None,
            ignore_version: false,
            detach_comments: false,
            overwrite_editor_draft: false,
            unlink_media: false,
            force: false,
            dry_run: false,
        }
    }

    fn client_for(server: &MockServer) -> Result<(AtlassianClient, String)> {
        let uri = server.uri();
        let client = AtlassianClient::new(&uri, "user@example.com", "token")?;
        Ok((client, uri))
    }

    #[test]
    fn cli_parsers_reject_blank_space_and_parent_and_accept_valid_inputs() {
        assert!(PushCommand::try_parse_from(["push", "--space", "   "]).is_err());
        assert!(PushCommand::try_parse_from(["push", "--parent", "  "]).is_err());
        let parsed = PushCommand::try_parse_from([
            "push",
            "docs",
            "--space",
            "ENG",
            "--parent",
            "123",
            "--title-prefix",
            "i451-",
            "--message",
            "sync",
            "--ignore-version",
            "--detach-comments",
            "--overwrite-editor-draft",
            "--unlink-media",
            "--force",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(parsed.space.as_deref(), Some("ENG"));
        assert_eq!(parsed.parent.as_deref(), Some("123"));
        assert_eq!(parsed.title_prefix.as_deref(), Some("i451-"));
        assert!(parsed.force && parsed.dry_run && parsed.ignore_version);
    }

    #[tokio::test]
    async fn offline_and_connected_dry_run_render_creates_updates_diffs_and_unchanged() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("pic.png"), TINY_PNG).unwrap();
        fs::write(
            dir.path().join("index.md"),
            "# New Title\n\nUpdated text.\n\n![Pic](pic.png)\n",
        )
        .unwrap();
        fs::write(dir.path().join("same.md"), "# Same\n\nUnchanged body.\n").unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(
            dir.path().join("sub/index.md"),
            "---\nstatus: draft\n---\n# Draft Child\n\n![Pic](../pic.png)\n",
        )
        .unwrap();

        let mut m = BTreeMap::new();
        m.insert(
            "10".to_string(),
            PushManifestEntry {
                title: "Old Title".to_string(),
                path: "index.md".to_string(),
                parent_id: None,
                root: None,
                space_key: Some("ENG".to_string()),
                version: Some(2),
                attachments: BTreeMap::from([(
                    "pic.png".to_string(),
                    ManifestAttachment {
                        id: "att1".to_string(),
                        file_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
                        sha256: "sha256:old".to_string(),
                    },
                )]),
            },
        );
        m.insert(
            "11".to_string(),
            PushManifestEntry {
                title: "Same".to_string(),
                path: "same.md".to_string(),
                parent_id: Some("10".to_string()),
                root: None,
                space_key: Some("ENG".to_string()),
                version: Some(1),
                attachments: BTreeMap::new(),
            },
        );
        write_manifest(dir.path(), &m).unwrap();

        // 1. Offline dry-run (when no credentials exist):
        let mut cmd = base_cmd(dir.path());
        cmd.dry_run = true;
        let mut reader = Cursor::new(Vec::<u8>::new());
        let mut out = Vec::new();
        cmd.run_with_io(
            || Err(anyhow::anyhow!("not configured")),
            &mut reader,
            &mut out,
        )
        .await
        .unwrap();
        let offline_text = String::from_utf8(out).unwrap();
        assert!(offline_text.contains("Dry run"), "{offline_text}");
        assert!(offline_text.contains("[create]"), "{offline_text}");
        assert!(offline_text.contains("status: draft"), "{offline_text}");
        assert!(
            offline_text.contains("update attachment: pic.png"),
            "{offline_text}"
        );

        // 2. Connected dry-run showing `[update]` unified diff + `[unchanged]` + `[create]`:
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": "100", "key": "ENG", "name": "Eng"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "100", "key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        let old_adf = markdown_to_adf("Original text.\n").unwrap();
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10",
                "title": "Old Title",
                "status": "current",
                "spaceId": "100",
                "version": {"number": 2},
                "body": {"atlas_doc_format": {"value": serde_json::to_string(&old_adf).unwrap()}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/10/inline-comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/10/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "att1",
                    "title": "pic.png",
                    "fileId": "11111111-1111-1111-1111-111111111111",
                    "version": {"number": 1}
                }]
            })))
            .mount(&server)
            .await;

        let mut same_adf = markdown_to_adf("Unchanged body.\n").unwrap();
        fill_missing_local_ids(&mut same_adf);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/11"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "11",
                "title": "Same",
                "status": "current",
                "spaceId": "100",
                "parentId": "10",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": serde_json::to_string(&same_adf).unwrap()}}
            })))
            .mount(&server)
            .await;

        let mut cmd2 = base_cmd(dir.path());
        cmd2.dry_run = true;
        let mut reader2 = Cursor::new(Vec::<u8>::new());
        let mut out2 = Vec::new();
        cmd2.run_with_io(|| client_for(&server), &mut reader2, &mut out2)
            .await
            .unwrap();
        let connected = String::from_utf8(out2).unwrap();
        assert!(connected.contains("ENG (ID 100)"), "{connected}");
        assert!(connected.contains("-Original text."), "{connected}");
        assert!(connected.contains("+Updated text."), "{connected}");
        assert!(
            connected.contains("[unchanged] same.md -> 11 \"Same\" (v1)"),
            "{connected}"
        );
        assert!(
            connected.contains("Plan: 1 to create, 1 to update, 1 unchanged."),
            "{connected}"
        );
    }

    #[tokio::test]
    async fn interactive_confirmation_prompt_and_unchanged_skip_work() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": "100", "key": "ENG", "name": "Eng"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "100", "key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1001",
                "title": "Root",
                "status": "current",
                "spaceId": "100",
                "version": {"number": 1}
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("index.md"), "# Root\n\nHello.\n").unwrap();

        // 1. Answering `n` cancels without POSTing:
        let cmd_cancel = base_cmd(dir.path());
        let mut reader_no = Cursor::new(b"n\n".to_vec());
        let mut out_no = Vec::new();
        cmd_cancel
            .run_with_io(|| client_for(&server), &mut reader_no, &mut out_no)
            .await
            .unwrap();
        let text_no = String::from_utf8(out_no).unwrap();
        assert!(
            text_no.contains("Planned changes in space ENG:"),
            "{text_no}"
        );
        assert!(text_no.contains("Cancelled."), "{text_no}");
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() == "GET"));

        // 2. Answering `y` applies and creates page 1001:
        let cmd_yes = base_cmd(dir.path());
        let mut reader_yes = Cursor::new(b"y\n".to_vec());
        let mut out_yes = Vec::new();
        cmd_yes
            .run_with_io(|| client_for(&server), &mut reader_yes, &mut out_yes)
            .await
            .unwrap();
        let text_yes = String::from_utf8(out_yes).unwrap();
        assert!(
            text_yes.contains("Done. Created: 1, Updated: 0, Unchanged: 0"),
            "{text_yes}"
        );

        // 3. Re-running when everything is up to date reports "No changes detected":
        let mut root_adf = markdown_to_adf("Hello.\n").unwrap();
        fill_missing_local_ids(&mut root_adf);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1001"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1001",
                "title": "Root",
                "status": "current",
                "spaceId": "100",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": serde_json::to_string(&root_adf).unwrap()}}
            })))
            .mount(&server)
            .await;

        let cmd_same = base_cmd(dir.path());
        let mut reader_same = Cursor::new(Vec::<u8>::new());
        let mut out_same = Vec::new();
        cmd_same
            .run_with_io(|| client_for(&server), &mut reader_same, &mut out_same)
            .await
            .unwrap();
        let text_same = String::from_utf8(out_same).unwrap();
        assert!(text_same.contains("No changes detected"), "{text_same}");
    }
}
