//! Rich text passed through as Server and Data Center store it
//! ([ADR-0012](../../docs/adrs/adr-0012.md)): Jira's wiki markup, and
//! Confluence's storage format.
//!
//! Nothing here converts or rewrites a body. A body is the caller's bytes, and
//! this module only refuses input that is plainly something else, which sent
//! as it is would replace a body with a document's source.

use anyhow::{bail, Result};

use crate::atlassian::document::{declares_jfm_frontmatter, frontmatter_lines, strip_bom};
use crate::atlassian::section_view::refuse_view;

/// A body format that is sent and returned as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawFormat {
    /// Jira Server and Data Center wiki markup.
    Wiki,
    /// Confluence storage format, on Server and Data Center.
    Storage,
}

impl RawFormat {
    /// The value `--format` (MCP `format`) takes for it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Wiki => "wiki",
            Self::Storage => "storage",
        }
    }

    /// What it is called in a message.
    pub(crate) const fn noun(self) -> &'static str {
        match self {
            Self::Wiki => "wiki markup",
            Self::Storage => "storage format",
        }
    }
}

/// Refuses `input` as a body of `format` when it is a JFM document, a view
/// that a read gave, or an ADF document.
///
/// Markdown that has no frontmatter cannot be told apart from the raw format,
/// which the caller named, so it is taken as given.
///
/// # Errors
///
/// When `input` is one of those. The message says that nothing was sent.
pub(crate) fn check_raw_body(input: &str, format: RawFormat) -> Result<()> {
    refuse_view(input)?;
    let (name, noun) = (format.name(), format.noun());
    if is_jfm_document(input) {
        bail!(
            "The input opens with JFM frontmatter, so it is a JFM document and not {noun}. \
             Format {name} sends the input as it is, frontmatter and all, so nothing was sent. \
             Give the body alone, as a read with format {name} gives it"
        );
    }
    if is_adf_document(input) {
        bail!(
            "The input is an ADF document and not {noun}. Format {name} sends the input as it \
             is, so nothing was sent"
        );
    }
    Ok(())
}

/// Whether `input` opens with the frontmatter of a JFM document: one a read
/// gives, or one written by hand for a create, which may leave out `type` and
/// `instance`.
fn is_jfm_document(input: &str) -> bool {
    if declares_jfm_frontmatter(input) {
        return true;
    }
    let has = |wanted: &[&str]| frontmatter_lines(input).any(|(key, _)| wanted.contains(&key));
    (has(&["summary"]) && has(&["project", "key"]))
        || (has(&["title"]) && has(&["space_key", "page_id"]))
}

/// Whether `input` is an ADF document, as a read with format `adf` gives one.
fn is_adf_document(input: &str) -> bool {
    let text = strip_bom(input).trim();
    text.starts_with('{')
        && serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| value["type"] == "doc")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_taken_as_it_is() {
        for body in [
            "",
            "h2. Title\n\n* one\n{code}\n---\n{code}\n",
            // A rule, and the em dash, are wiki markup that starts with dashes.
            "----\ntext\n",
            "---\nsummary of the meeting\n---\n",
            "---\nsummary: only one of the two\n---\n",
            "## a numbered list in wiki markup",
            "{\"type\": \"paragraph\"}",
            "{color:red}x{color}",
            "\u{feff}text\r\n\r\n",
        ] {
            check_raw_body(body, RawFormat::Wiki).unwrap();
        }
    }

    #[test]
    fn storage_format_is_taken_as_it_is_and_a_document_is_refused() {
        let body = "<h2>T</h2>\r\n<ac:structured-macro ac:name=\"toc\"/>\r\n\r\n";
        check_raw_body(body, RawFormat::Storage).unwrap();
        let message = check_raw_body(
            "---\ntype: confluence\npage_id: '1'\n---\n\nBody\n",
            RawFormat::Storage,
        )
        .unwrap_err()
        .to_string();
        assert!(message.contains("not storage format"), "{message}");
        assert!(message.contains("Format storage"), "{message}");
    }

    #[test]
    fn a_jfm_document_is_refused() {
        for body in [
            "---\ntype: jira\nkey: PROJ-1\n---\n\nBody\n",
            "\u{feff}\n---\r\ninstance: https://example.atlassian.net\r\n---\r\nBody\r\n",
            "---\nproject: PROJ\nsummary: New\n---\nBody\n",
            "---\nkey: PROJ-1\nsummary: New\n",
            "---\ntype: confluence\n---\nBody\n",
            "---\ntitle: T\nspace_key: S\n---\nBody\n",
        ] {
            let message = check_raw_body(body, RawFormat::Wiki)
                .unwrap_err()
                .to_string();
            assert!(message.contains("JFM document"), "{body:?}: {message}");
            assert!(message.contains("nothing was sent"), "{message}");
        }
    }

    #[test]
    fn an_adf_document_and_a_section_read_are_refused() {
        let adf = "\n{\"version\": 1, \"type\": \"doc\", \"content\": []}\n";
        let message = check_raw_body(adf, RawFormat::Wiki)
            .unwrap_err()
            .to_string();
        assert!(message.contains("ADF document"), "{message}");

        let section = "---\ntype: jira-section\nkey: PROJ-1\n---\n\n## A\n";
        let message = check_raw_body(section, RawFormat::Wiki)
            .unwrap_err()
            .to_string();
        assert!(message.contains("section"), "{message}");
    }
}
