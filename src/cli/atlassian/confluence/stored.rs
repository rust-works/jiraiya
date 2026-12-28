//! CLI command that prints a page's comments from the local store, and from
//! the repository's when `comments.store` says so. It sends no request and
//! loads no credentials.

use std::io::Read as _;

use anyhow::{bail, Context, Result};
use clap::Parser;

use crate::atlassian::auth;
use crate::atlassian::confluence_comment_settings::CommentSettings;
use crate::atlassian::confluence_store::{check_page_id, Store};
use crate::atlassian::confluence_stored::{stored_page, Against, StoredPage};
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::document::{markdown_body, JfmDocument, JfmFrontmatter};
use crate::atlassian::warnings;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{print_document, Document};

/// Prints a page's stored comments as JSON.
#[derive(Parser)]
pub struct StoredCommand {
    /// A JFM file of the page (`-` for standard input), a page ID or a page's
    /// URL. A file named only with digits is taken for an ID: write `./123`.
    #[arg(value_name = "PAGE", value_parser = pasted_url::content_id)]
    pub target: String,

    /// Outputs compact JSON instead of pretty-printed.
    #[arg(long)]
    pub compact: bool,
}

/// What a [`StoredCommand`] names.
#[derive(Debug)]
struct Target {
    page_id: String,
    /// The site a file says it is from.
    instance: Option<String>,
    against: Option<Against>,
}

/// Reads `text`, a JFM document named `name`, as the target.
fn document_target(name: &str, text: &str) -> Result<Target> {
    let document = JfmDocument::parse(text)
        .with_context(|| format!("{name} is not a Confluence page document"))?;
    let JfmFrontmatter::Confluence(frontmatter) = document.frontmatter else {
        bail!("{name} is a Jira document, not a Confluence page");
    };
    if frontmatter.page_id.is_empty() {
        bail!("{name} has no `page_id`: it has not been created on Confluence yet");
    }
    check_page_id(&frontmatter.page_id).with_context(|| format!("in {name}"))?;
    // Positions count the lines of the whole file.
    let body = markdown_body(text)?;
    let skipped = text.len().saturating_sub(body.len());
    let skipped = text
        .get(..skipped)
        .map_or(0, |head| head.matches('\n').count());
    Ok(Target {
        page_id: frontmatter.page_id,
        instance: Some(frontmatter.instance).filter(|i| !i.is_empty()),
        against: Some(Against::parse(&body, skipped)?),
    })
}

/// Reads what `target` names.
fn resolve_target(target: &str) -> Result<Target> {
    if target == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("Failed to read from stdin")?;
        return document_target("standard input", &text);
    }
    if check_page_id(target).is_ok() {
        return Ok(Target {
            page_id: target.to_string(),
            instance: None,
            against: None,
        });
    }
    let text = std::fs::read_to_string(target)
        .with_context(|| format!("{target:?} is not a page ID, a page URL or a readable file"))?;
    document_target(target, &text)
}

/// The site whose store to read: a file's own, else the configured one.
/// `selected` is `--instance`, and `configured` what requests would go to.
pub(crate) fn resolve_instance(
    file: Option<String>,
    selected: Option<&str>,
    configured: impl FnOnce() -> Option<String>,
) -> Result<String> {
    let Some(file) = file else {
        return configured()
            .context("no instance is configured: pass --instance, or give a file of the page");
    };
    if let Some(selected) = selected.filter(|url| !url.trim().is_empty()) {
        if !same_site(&file, selected) {
            bail!("the document is of a page on {file}, not {selected}");
        }
    }
    Ok(file)
}

/// The stored comments of `target`.
fn run_stored(
    target: &Target,
    instance: &str,
    store: &Store,
    shared: Option<&Store>,
) -> Result<StoredPage> {
    let page = store.page(instance, &target.page_id)?;
    let state = match shared {
        Some(shared) => page
            .read_with(&shared.page(instance, &target.page_id)?)
            // Other people's files must not hide this copy's own.
            .or_else(|err| {
                warnings::report(format!("the repository store was not read: {err:#}"));
                page.read()
            })?,
        None => page.read()?,
    };
    Ok(stored_page(
        &state,
        &target.page_id,
        instance,
        target.against.as_ref(),
    ))
}

impl StoredCommand {
    /// Executes the command.
    pub fn execute(self) -> Result<()> {
        let target = resolve_target(&self.target)?;
        let selected = std::env::var(auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV).ok();
        let instance = resolve_instance(target.instance.clone(), selected.as_deref(), || {
            auth::status().scopes.into_iter().next()?.instance_url
        })?;
        // A URL given for the page must be of the site being read.
        crate::atlassian::pasted_url::check_pasted_urls(&instance)?;
        let shared = CommentSettings::load().repo_store();
        let page = run_stored(&target, &instance, &Store::private()?, shared.as_ref())?;
        let json = if self.compact {
            serde_json::to_string(&page)
        } else {
            serde_json::to_string_pretty(&page)
        }
        .context("Failed to serialize JSON")?;
        print_document(&format!("{json}\n"), Document::Json);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const PAGE: &str = "---\ntype: confluence\ninstance: https://a.atlassian.net\npage_id: '9'\n\
                        title: T\nspace_key: S\n---\n\nText\n";

    #[test]
    fn a_file_names_its_page_and_site_and_is_placed_against() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, PAGE).unwrap();
        let target = resolve_target(path.to_str().unwrap()).unwrap();
        assert_eq!(target.page_id, "9");
        assert_eq!(target.instance.as_deref(), Some("https://a.atlassian.net"));
        assert!(target.against.is_some());
        let target = resolve_target("123").unwrap();
        assert!(target.instance.is_none() && target.against.is_none());
    }

    #[test]
    fn a_target_that_names_no_page_is_refused() {
        for (text, why) in [
            ("---\ntype: confluence\ntitle: T\n---\n", "page"),
            ("no frontmatter", "not a Confluence page document"),
        ] {
            let error = document_target("f.md", text).unwrap_err();
            assert!(format!("{error:#}").contains(why), "{error:#}");
        }
        assert!(resolve_target("nothing-here").is_err());
    }

    #[test]
    fn the_site_is_the_files_else_the_configured_one() {
        let configured = || Some("https://b.atlassian.net".to_string());
        let file = || Some("https://a.atlassian.net".to_string());
        assert_eq!(
            resolve_instance(file(), None, configured).unwrap(),
            "https://a.atlassian.net"
        );
        assert_eq!(
            resolve_instance(None, None, configured).unwrap(),
            "https://b.atlassian.net"
        );
        assert!(
            resolve_instance(file(), Some("https://A.atlassian.net/wiki/"), configured).is_ok()
        );
        assert!(resolve_instance(file(), Some("https://b.atlassian.net"), configured).is_err());
        assert!(resolve_instance(None, None, || None).is_err());
    }

    #[test]
    fn an_empty_store_is_read_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let target = document_target("f.md", PAGE).unwrap();
        let page = run_stored(&target, "https://a.atlassian.net", &Store::at(&root), None).unwrap();
        assert!(!page.synced);
        assert!(!root.exists());
    }

    #[test]
    fn what_only_the_repository_holds_is_marked_so() {
        use crate::atlassian::confluence_store::{CommentFact, Fact};
        use crate::atlassian::confluence_types::CommentKind;

        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let shared = Store::in_repo(repo.path());
        shared
            .page("https://a.atlassian.net", "9")
            .unwrap()
            .put(&Fact::Comment(CommentFact {
                comment_id: "1".into(),
                comment_kind: CommentKind::Footer,
                parent_id: None,
                author_id: "them".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                page_version: Some(1),
                anchor: None,
                original_selection: None,
            }))
            .unwrap();
        let target = document_target("f.md", PAGE).unwrap();
        let store = Store::at(mine.path().join("store"));
        let read = |shared| run_stored(&target, "https://a.atlassian.net", &store, shared).unwrap();
        assert!(read(None).threads.is_empty());
        let page = read(Some(&shared));
        assert!(page.synced && page.threads[0].comment.shared_only);
    }
}
