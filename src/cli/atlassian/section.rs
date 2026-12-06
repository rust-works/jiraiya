//! `--section` of `confluence read`, `confluence blog read`, `jira read` and
//! `jira comment read`, which read one section of a body
//! (rust-works/jiraiya#533, rust-works/jiraiya#534).

use anyhow::{bail, Result};
use clap::Args;

use crate::atlassian::adf_patch::SectionSelector;
use crate::atlassian::api::ContentItem;
use crate::atlassian::section_view::{section_document_for, JiraSectionTarget};
use crate::cli::atlassian::format::ContentFormat;
use crate::cli::atlassian::helpers::output_text;
use crate::utils::terminal::{safe_eprintln, Document};

/// Which section to read, when not the whole body.
#[derive(Args, Debug, Clone, Default)]
pub struct SectionArgs {
    /// Outputs only the section under this heading, given as `read` shows it
    /// or as plain text; a leading `##` gives its level. The section is the
    /// heading and what follows it, up to the next heading of its level or
    /// higher in the same container, as for `patch --section`. The output is
    /// marked as one section: `write` refuses it, and `patch --section` of the
    /// same heading takes it back, edited, as the section's new body. JFM
    /// only.
    #[arg(long, value_name = "HEADING", conflicts_with_all = ["web", "print"])]
    pub section: Option<String>,

    /// The level of the section's heading (1 to 6), to choose among headings
    /// of the same text.
    #[arg(long, requires = "section", value_parser = clap::value_parser!(u8).range(1..=6))]
    pub level: Option<u8>,

    /// Which of the headings that match to take, counting from 1 in document
    /// order. Without it, more than one match is refused.
    #[arg(long, value_name = "N", requires = "section")]
    pub occurrence: Option<usize>,
}

impl SectionArgs {
    /// The section asked for, if one is. Refused with `--format adf`: the ADF
    /// of a section would be a whole document to a write.
    pub(crate) fn selector(&self, format: &ContentFormat) -> Result<Option<SectionSelector>> {
        section_selector(self.section.as_deref(), self.level, self.occurrence, format)
    }
}

/// Which section to read, for a command that has no `--web` flag (`jira comment
/// read`).
#[derive(Args, Debug, Clone, Default)]
pub struct PlainSectionArgs {
    /// Outputs only the section under this heading, given as `read` shows it
    /// or as plain text; a leading `##` gives its level. The section is the
    /// heading and what follows it, up to the next heading of its level or
    /// higher in the same container, as for `patch --section`. The output is
    /// marked as one section: `edit` and `write` refuse it, and `patch
    /// --section` of the same heading takes it back, edited, as the section's
    /// new body. JFM only.
    #[arg(long, value_name = "HEADING")]
    pub section: Option<String>,

    /// The level of the section's heading (1 to 6), to choose among headings
    /// of the same text.
    #[arg(long, requires = "section", value_parser = clap::value_parser!(u8).range(1..=6))]
    pub level: Option<u8>,

    /// Which of the headings that match to take, counting from 1 in document
    /// order. Without it, more than one match is refused.
    #[arg(long, value_name = "N", requires = "section")]
    pub occurrence: Option<usize>,
}

impl PlainSectionArgs {
    /// The section asked for, if one is. Refused with `--format adf`.
    pub(crate) fn selector(&self, format: &ContentFormat) -> Result<Option<SectionSelector>> {
        section_selector(self.section.as_deref(), self.level, self.occurrence, format)
    }
}

fn section_selector(
    section: Option<&str>,
    level: Option<u8>,
    occurrence: Option<usize>,
    format: &ContentFormat,
) -> Result<Option<SectionSelector>> {
    let Some(heading) = section else {
        return Ok(None);
    };
    if matches!(format, ContentFormat::Adf) {
        bail!(
            "--section outputs JFM only: the ADF of one section would be taken by `write \
             --format adf` as the whole body. Leave out --format adf"
        );
    }
    Ok(Some(SectionSelector {
        heading: heading.to_string(),
        level,
        occurrence,
    }))
}

/// Outputs the section `selector` names of `item`, to `out_file` or standard
/// output.
pub(crate) fn output_section(
    item: &ContentItem,
    selector: &SectionSelector,
    out_file: Option<&str>,
    instance_url: &str,
) -> Result<()> {
    output_section_for(
        item,
        selector,
        &JiraSectionTarget::Description,
        out_file,
        instance_url,
    )
}

/// As [`output_section`], recording `jira_target` (`field` or `comment_id`) for
/// Jira rich-text fields and comments.
pub(crate) fn output_section_for(
    item: &ContentItem,
    selector: &SectionSelector,
    jira_target: &JiraSectionTarget,
    out_file: Option<&str>,
    instance_url: &str,
) -> Result<()> {
    let document = section_document_for(item, instance_url, selector, jira_target)?;
    output_text(&document, Document::Text, out_file)?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clap::Parser;
    use wiremock::MockServer;

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::confluence_types::ConfluenceContentType;
    use crate::cli::atlassian::confluence::blog::{BlogCommand, BlogSubcommands};
    use crate::cli::atlassian::confluence::{blog, patch, read, write};
    use crate::cli::atlassian::jira;
    use crate::test_support::{
        mount_sectioned_content, mount_sectioned_issue, put_bodies, sectioned_body,
    };

    fn refused<C: Parser>(args: &[&str]) -> bool {
        C::try_parse_from(std::iter::once("read").chain(args.iter().copied())).is_err()
    }

    #[test]
    fn section_flags_exclude_what_they_cannot_go_with() {
        for args in [
            &["1", "--level", "2"][..],
            &["1", "--occurrence", "1"],
            &["1", "--section", "S", "--level", "7"],
            &["1", "--section", "S", "--web"],
        ] {
            assert!(refused::<read::ReadCommand>(args), "{args:?}");
            assert!(refused::<blog::ReadCommand>(args), "{args:?}");
        }
        assert!(refused::<read::ReadCommand>(&[
            "1",
            "--section",
            "S",
            "--rendered"
        ]));
        assert!(refused::<blog::ReadCommand>(&[
            "1",
            "--section",
            "S",
            "--rendered"
        ]));
        for args in [
            &["PROJ-1", "--level", "2"][..],
            &["PROJ-1", "--field", "customfield_10088"],
            &["PROJ-1", "--section", "S", "--fields", "duedate"],
            &["PROJ-1", "--section", "S", "--all-fields"],
            &[
                "PROJ-1",
                "--section",
                "S",
                "--field",
                "ac",
                "--fields",
                "duedate",
            ],
            &["PROJ-1", "--section", "S", "--print"],
        ] {
            assert!(refused::<jira::read::ReadCommand>(args), "{args:?}");
        }
        for args in [
            &["PROJ-1", "10010", "--level", "2"][..],
            &["PROJ-1", "10010", "--occurrence", "1"],
            &["PROJ-1", "10010", "--section", "S", "--level", "7"],
        ] {
            assert!(refused::<jira::comment::ReadCommand>(args), "{args:?}");
        }
    }

    #[tokio::test]
    async fn adf_and_several_keys_are_refused_before_any_credential_is_read() {
        let adf = ["read", "1", "--section", "S", "--format", "adf"];
        for err in [
            read::ReadCommand::try_parse_from(adf)
                .unwrap()
                .execute()
                .await,
            blog::ReadCommand::try_parse_from(adf)
                .unwrap()
                .execute()
                .await,
            jira::read::ReadCommand::try_parse_from([
                "read",
                "PROJ-1",
                "--section",
                "S",
                "--format",
                "adf",
            ])
            .unwrap()
            .execute()
            .await,
            jira::comment::ReadCommand::try_parse_from([
                "read",
                "PROJ-1",
                "10010",
                "--section",
                "S",
                "--format",
                "adf",
            ])
            .unwrap()
            .execute()
            .await,
        ] {
            let err = err.unwrap_err().to_string();
            assert!(err.starts_with("--section outputs JFM only"), "{err}");
        }
        let storage = ["read", "1", "--section", "S", "--format", "storage"];
        for err in [
            read::ReadCommand::try_parse_from(storage)
                .unwrap()
                .execute()
                .await,
            blog::ReadCommand::try_parse_from(storage)
                .unwrap()
                .execute()
                .await,
        ] {
            let err = err.unwrap_err().to_string();
            assert!(err.starts_with("--section outputs JFM only"), "{err}");
            assert!(err.contains("storage"), "{err}");
        }
        let err =
            jira::read::ReadCommand::try_parse_from(["read", "PROJ-1,PROJ-2", "--section", "S"])
                .unwrap()
                .execute()
                .await
                .unwrap_err()
                .to_string();
        assert_eq!(err, "--section reads one issue: give one key");
    }

    /// Reads section `Install` of page 12345 to a file, as `confluence read
    /// --section` does, runs `then` on the file's path and returns what was
    /// read.
    async fn read_page_section(
        server: &MockServer,
        dir: &std::path::Path,
    ) -> (std::path::PathBuf, String) {
        mount_sectioned_content(server, ConfluenceContentType::Page, "12345").await;
        let out = dir.join("section.md");
        read::ReadCommand::try_parse_from([
            "read",
            "12345",
            "--section",
            "Install",
            "--out-file",
            out.to_str().unwrap(),
        ])
        .unwrap()
        .execute()
        .await
        .unwrap();
        let document = std::fs::read_to_string(&out).unwrap();
        (out, document)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_page_section_is_read_refused_by_write_and_taken_back_by_patch() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let (out, document) = read_page_section(&server, dir.path()).await;
        assert!(
            document.starts_with("---\ntype: confluence-section\n"),
            "{document}"
        );
        assert!(document.ends_with("## Install\n\nRun it.\n"), "{document}");
        assert!(!document.contains("Usage"), "{document}");

        let file = out.to_str().unwrap();
        for format in ["jfm", "adf"] {
            let err = write::WriteCommand::try_parse_from([
                "write", "12345", file, "--format", format, "--force",
            ])
            .unwrap()
            .execute()
            .await
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("a read of one section, not a whole body"),
                "{err:#}"
            );
        }

        // Put back unedited, nothing changes.
        let patch = |file: &str, extra: &[&str]| {
            patch::PatchCommand::try_parse_from(
                ["patch", "12345", file, "--section", "Install", "--force"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .unwrap()
        };
        patch(file, &[]).execute().await.unwrap();
        assert!(put_bodies(&server).await.is_empty());

        std::fs::write(&out, document.replace("Run it.", "Build it.")).unwrap();
        patch(file, &[]).execute().await.unwrap();
        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Build it.");
        assert_eq!(written, expected);

        // A read of an older version is refused, as a write of one is.
        std::fs::write(&out, document.replace("version: 3", "version: 2")).unwrap();
        let err = patch(file, &[]).execute().await.unwrap_err().to_string();
        assert!(err.contains("changed after version 2"), "{err}");
        patch(file, &["--version", "3"]).execute().await.unwrap();

        let err = patch(file, &["--append"])
            .execute()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("appending it would repeat"), "{err}");
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_blog_post_section_is_read() {
        let server = MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "777").await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("section.md");
        let read = |heading: &str| BlogCommand {
            command: BlogSubcommands::Read(
                blog::ReadCommand::try_parse_from([
                    "read",
                    "777",
                    "--section",
                    heading,
                    "--out-file",
                    out.to_str().unwrap(),
                ])
                .unwrap(),
            ),
        };
        read("## Usage").execute().await.unwrap();
        let document = std::fs::read_to_string(&out).unwrap();
        assert!(document.contains("content_type: blogpost\n"), "{document}");
        assert!(document.ends_with("## Usage\n\nCall it.\n"), "{document}");

        // Without `--out-file` the section goes to standard output.
        BlogCommand {
            command: BlogSubcommands::Read(
                blog::ReadCommand::try_parse_from(["read", "777", "--section", "Usage"]).unwrap(),
            ),
        }
        .execute()
        .await
        .unwrap();

        let err = read("Nope").execute().await.unwrap_err().to_string();
        assert_eq!(
            err,
            "There is no heading \"Nope\". The headings are: \"Install\" (h2), \"Usage\" (h2)"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_issue_section_is_read_refused_by_write_and_taken_back_by_patch() {
        let server = MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("section.md");
        let file = out.to_str().unwrap();
        jira::read::ReadCommand::try_parse_from([
            "read",
            "PROJ-1",
            "--section",
            "Install",
            "--out-file",
            file,
        ])
        .unwrap()
        .execute()
        .await
        .unwrap();
        let document = std::fs::read_to_string(&out).unwrap();
        assert!(
            document.starts_with("---\ntype: jira-section\n"),
            "{document}"
        );
        assert!(document.ends_with("## Install\n\nRun it.\n"), "{document}");

        let err = jira::write::WriteCommand::try_parse_from(["write", "PROJ-1", file, "--force"])
            .unwrap()
            .execute()
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("a read of one section, not a whole body"),
            "{err:#}"
        );

        std::fs::write(&out, document.replace("Run it.", "Build it.")).unwrap();
        jira::patch::PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            file,
            "--section",
            "Install",
            "--force",
        ])
        .unwrap()
        .execute()
        .await
        .unwrap();
        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Build it.");
        assert_eq!(
            sent[0],
            serde_json::json!({"fields": {"description": expected}})
        );
    }
}
