//! CLI command that copies a page's comments and history into the local store.

use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::Parser;

use crate::atlassian::confluence_api::{ConfluenceApi, BLOG_FLAG_CLI};
use crate::atlassian::confluence_store::{check_page_id, Store};
use crate::atlassian::confluence_sync::{sync_page, SyncReport};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::document::{JfmDocument, JfmFrontmatter};
use crate::cli::atlassian::format::{
    print_listing, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Copies the comments and version history of a page into the local store.
#[derive(Parser)]
pub struct SyncCommand {
    /// Confluence page ID, the page's URL, or a JFM file of the page. A file
    /// named only with digits is taken for an ID: write `./123`.
    #[arg(value_name = "PAGE", value_parser = pasted_url::content_id)]
    pub target: String,

    /// The ID is a blog post's. A file says for itself.
    #[arg(long)]
    pub blog: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// The page a [`SyncCommand`] names.
#[derive(Debug)]
struct Target {
    page_id: String,
    content_type: ConfluenceContentType,
    /// The site a file says it is from.
    instance: Option<String>,
}

/// Reads the page `target` names: an ID as it is, or the frontmatter of a JFM
/// file, which is only read.
fn resolve_target(target: &str, blog: bool) -> Result<Target> {
    if check_page_id(target).is_ok() {
        return Ok(Target {
            page_id: target.to_string(),
            content_type: ConfluenceContentType::from_blog_flag(blog),
            instance: None,
        });
    }
    if !Path::new(target).is_file() {
        bail!("{target:?} is not a page ID, a page URL or a file");
    }
    let text =
        std::fs::read_to_string(target).with_context(|| format!("Failed to read {target}"))?;
    let document = JfmDocument::parse(&text)
        .with_context(|| format!("{target} is not a Confluence page document"))?;
    let JfmFrontmatter::Confluence(frontmatter) = document.frontmatter else {
        bail!("{target} is a Jira document, not a Confluence page");
    };
    if frontmatter.page_id.is_empty() {
        bail!("{target} has no `page_id`: it has not been created on Confluence yet");
    }
    check_page_id(&frontmatter.page_id).with_context(|| format!("in {target}"))?;
    if blog && frontmatter.content_type.is_page() {
        bail!("{target} is a page's document, so --blog does not apply");
    }
    Ok(Target {
        page_id: frontmatter.page_id,
        content_type: frontmatter.content_type,
        instance: Some(frontmatter.instance).filter(|i| !i.is_empty()),
    })
}

impl SyncCommand {
    /// Executes the command.
    pub async fn execute(self) -> Result<()> {
        // Before credentials are loaded, so a bad file is reported first.
        let target = resolve_target(&self.target, self.blog)?;
        let (client, _instance_url) = create_client()?;
        let report = run_sync(&ConfluenceApi::new(client), target, &Store::private()?).await?;
        print_listing(&report, &self.output, || sync_listing(&report))
    }
}

/// Syncs `target` into `store`.
async fn run_sync(api: &ConfluenceApi, target: Target, store: &Store) -> Result<SyncReport> {
    if let Some(instance) = &target.instance {
        if !same_site(instance, api.instance_url()) {
            bail!(
                "the document is of a page on {instance}, not {}: pass --instance, or select the \
                 profile for that site",
                api.instance_url()
            );
        }
    }
    let result = sync_page(
        api,
        target.content_type,
        &target.page_id,
        store,
        jiff::Timestamp::now(),
    )
    .await;
    api.hint_content_type(result, target.content_type, &target.page_id, BLOG_FLAG_CLI)
        .await
}

impl JsonlSerialize for SyncReport {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        crate::cli::atlassian::format::write_scalar_jsonl(self, out)
    }
}

/// The report as a table of its fields. A list of comments is shown by ID.
fn sync_listing(report: &SyncReport) -> Listing {
    let texts: Vec<String> = report.texts_read.iter().map(u32::to_string).collect();
    let version = report
        .page_version
        .map_or_else(String::new, |v| v.to_string());
    let rows: [(&str, String); 11] = [
        ("PAGE", format!("{} ({})", report.title, report.page_id)),
        ("VERSION", version),
        ("COMMENTS", report.comments.to_string()),
        ("NEW", report.new_comments.join(", ")),
        ("EDITED", report.edited_comments.join(", ")),
        ("STATUS CHANGED", report.status_changes.join(", ")),
        ("NO LONGER LISTED", report.no_longer_listed.join(", ")),
        ("LISTED AGAIN", report.listed_again.join(", ")),
        ("NEW PAGE VERSIONS", report.new_page_versions.to_string()),
        ("TEXTS READ", texts.join(", ")),
        ("STORE", report.store.clone()),
    ];
    Listing::new(Table::fields(
        rows.into_iter()
            .map(|(name, value)| (Cell::new(name), Cell::new(value))),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;

    fn file(dir: &Path, text: &str) -> String {
        let path = dir.join("page.md");
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    }

    #[test]
    fn an_id_is_taken_as_it_is() {
        let target = resolve_target("123", true).unwrap();
        assert_eq!(target.page_id, "123");
        assert_eq!(target.content_type, ConfluenceContentType::BlogPost);
        assert!(target.instance.is_none());
    }

    #[test]
    fn a_file_names_its_page_and_site() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            dir.path(),
            "---\ntype: confluence\ninstance: https://a.atlassian.net\npage_id: '9'\n---\n\nText\n",
        );
        let target = resolve_target(&path, false).unwrap();
        assert_eq!(target.page_id, "9");
        assert_eq!(target.content_type, ConfluenceContentType::Page);
        assert_eq!(target.instance.as_deref(), Some("https://a.atlassian.net"));
        let refused = resolve_target(&path, true).unwrap_err().to_string();
        assert!(refused.contains("--blog"), "{refused}");
    }

    #[test]
    fn a_target_that_names_no_page_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for (text, why) in [
            ("---\ntype: confluence\n---\n", "no `page_id`"),
            (
                "---\ntype: confluence\npage_id: ../x\n---\n",
                "invalid page ID",
            ),
            (
                "---\ntype: jira\ninstance: i\nkey: A-1\nsummary: s\n---\n",
                "Jira",
            ),
            ("no frontmatter", "not a Confluence page document"),
        ] {
            let error = resolve_target(&file(dir.path(), text), false).unwrap_err();
            assert!(format!("{error:#}").contains(why), "{error:#}");
        }
        assert!(resolve_target("nothing-here", false).is_err());
    }

    #[tokio::test]
    async fn a_document_of_another_site_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let target = Target {
            page_id: "9".into(),
            content_type: ConfluenceContentType::Page,
            instance: Some("https://other.atlassian.net".into()),
        };
        let dir = tempfile::tempdir().unwrap();
        let error = run_sync(&api, target, &Store::at(dir.path()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--instance"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn the_table_shows_what_was_found() {
        let report = SyncReport {
            page_id: "9".into(),
            title: "T".into(),
            new_comments: vec!["1".into(), "2".into()],
            ..SyncReport::default()
        };
        let text = sync_listing(&report).table_view();
        assert!(text.contains("T (9)") && text.contains("1, 2"), "{text}");
    }
}
