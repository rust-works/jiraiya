//! The rendered, read-only view of a Confluence page or blog post, with its
//! macros expanded by Confluence (rust-works/jiraiya#448), and the refusal of
//! it as input.
//!
//! A rendered view holds what the page shows rather than what it is made of: an
//! include's output instead of the include. Written back, it would replace the
//! macros with their output. So it is marked twice, in its frontmatter
//! (`type: confluence-rendered`) and by a comment line at the top of its body,
//! and either has it refused wherever a body is read. What Confluence leaves to
//! the browser is added by [`ConfluenceApi::fill_rendered_macros`].

use anyhow::{Context, Result};
use serde::Serialize;

#[cfg(doc)]
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::document::{frontmatter_declares_type, strip_bom};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::fence::{classify_lines, FenceLine};
use crate::atlassian::rendered_html::{html_to_markdown, sanitize};

/// The `type` in a rendered view's frontmatter.
pub const RENDERED_TYPE: &str = "confluence-rendered";

/// How the marker line of a rendered view starts. A line of a body outside its
/// code blocks that starts so makes it a rendered view. JFM written from ADF
/// escapes a line of text that starts so.
pub(crate) const MARKER_START: &str = "<!-- jiraiya:rendered-read-only";

/// The marker line a rendered view's body starts with.
const MARKER_LINE: &str = "<!-- jiraiya:rendered-read-only: a rendered view, with macros \
                           expanded by Confluence. Never write it back; read the content without \
                           the rendered option to edit it. -->";

/// Why a rendered view is refused as input.
const REFUSAL: &str = "this is a rendered, read-only view of Confluence content, which is never \
                       accepted as input: writing it would replace the macros of a page with \
                       their output. Read the content again without `--rendered` (MCP: without \
                       `rendered`), and edit and write that document";

/// A page or blog post as Confluence renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedContent {
    /// Whether this is a page or a blog post.
    pub content_type: ConfluenceContentType,
    /// The page or blog post ID.
    pub id: String,
    /// The title.
    pub title: String,
    /// The key of its space.
    pub space_key: String,
    /// Its status, such as `current`.
    pub status: String,
    /// The version rendered.
    pub version: Option<u32>,
    /// The parent page's ID.
    pub parent_id: Option<String>,
    /// The body as Confluence renders it for export. Remote, untrusted HTML.
    pub html: String,
}

/// The frontmatter of a rendered view.
#[derive(Serialize)]
struct RenderedFrontmatter<'a> {
    r#type: &'static str,
    read_only: bool,
    #[serde(skip_serializing_if = "ConfluenceContentType::is_page")]
    content_type: ConfluenceContentType,
    instance: &'a str,
    page_id: &'a str,
    title: String,
    space_key: &'a str,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<&'a str>,
}

impl RenderedContent {
    /// The view as a document: frontmatter, the marker line, and the body as
    /// readable markdown. Converting the body fetches nothing.
    ///
    /// # Errors
    ///
    /// Fails when the frontmatter cannot be serialized.
    pub fn to_document(&self, instance_url: &str) -> Result<String> {
        let frontmatter = serde_norway::to_string(&RenderedFrontmatter {
            r#type: RENDERED_TYPE,
            read_only: true,
            content_type: self.content_type,
            instance: instance_url,
            page_id: &self.id,
            title: sanitize(&self.title),
            space_key: &self.space_key,
            status: &self.status,
            version: self.version,
            parent_id: self.parent_id.as_deref(),
        })
        .context("Failed to serialize the rendered view's frontmatter to YAML")?;
        let body = html_to_markdown(&self.html, instance_url);
        let separator = if body.is_empty() { "" } else { "\n" };
        Ok(format!(
            "---\n{frontmatter}---\n\n{MARKER_LINE}\n{separator}{body}"
        ))
    }
}

/// Whether `input` is a rendered view, whole or without its frontmatter.
pub(crate) fn is_rendered(input: &str) -> bool {
    if frontmatter_declares_type(input, RENDERED_TYPE) {
        return true;
    }
    if !input.contains(MARKER_START) {
        return false;
    }
    let lines: Vec<&str> = strip_bom(input).lines().collect();
    lines
        .iter()
        .zip(classify_lines(&lines))
        .any(|(line, kind)| kind == FenceLine::Text && line.trim_start().starts_with(MARKER_START))
}

/// Refuses a rendered view as input.
///
/// # Errors
///
/// Fails when `input` is a rendered view.
pub(crate) fn refuse_rendered(input: &str) -> Result<()> {
    if is_rendered(input) {
        return Err(AtlassianError::InvalidDocument(REFUSAL.to_string()).into());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::{AdfDocument, AdfNode};
    use crate::atlassian::adf_validated::{body_to_validated_adf, markdown_to_validated_adf};
    use crate::atlassian::confluence_write::PageContent;
    use crate::atlassian::content_patch::{parse_fragment, PatchProduct};
    use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
    use crate::atlassian::create::{resolve_confluence_create, resolve_jira_create};
    use crate::atlassian::document::{markdown_body, JfmDocument};
    use crate::atlassian::jira_notify::{JiraNotification, NotifyRecipients};
    use crate::atlassian::jira_write::JiraDocument;
    use crate::test_support::{assert_rendered_macros, RENDERED_MACRO_HTML};

    const SITE: &str = "https://example.atlassian.net";

    fn rendered(content_type: ConfluenceContentType, html: &str) -> String {
        RenderedContent {
            content_type,
            id: "12345".to_string(),
            title: "A: page\u{1b}\u{202e}".to_string(),
            space_key: "SPACE".to_string(),
            status: "current".to_string(),
            version: Some(4),
            parent_id: Some("100".to_string()),
            html: html.to_string(),
        }
        .to_document(SITE)
        .unwrap()
    }

    #[test]
    fn a_document_says_what_it_is_and_holds_the_macro_output() {
        let document = rendered(ConfluenceContentType::Page, RENDERED_MACRO_HTML);
        assert_rendered_macros(&document);
        assert!(
            document.starts_with(&format!(
                "---\ntype: confluence-rendered\nread_only: true\ninstance: {SITE}\npage_id: \
                 '12345'\ntitle: 'A: page'\nspace_key: SPACE\nstatus: current\nversion: 4\n\
                 parent_id: '100'\n---\n\n{MARKER_LINE}\n\n"
            )),
            "{document}"
        );
    }

    #[test]
    fn a_blog_post_says_so_and_an_empty_body_leaves_the_marker() {
        let document = rendered(ConfluenceContentType::BlogPost, "");
        assert!(document.contains("content_type: blogpost\n"), "{document}");
        assert!(
            document.ends_with(&format!("---\n\n{MARKER_LINE}\n")),
            "{document}"
        );
        assert!(is_rendered(&document));
    }

    #[test]
    fn the_marker_line_is_one_the_detection_knows() {
        assert!(MARKER_LINE.starts_with(MARKER_START));
        assert!(!MARKER_LINE.contains('\n'));
    }

    /// The whole document, and each of what a caller may cut it down to.
    fn rendered_inputs() -> Vec<String> {
        let document = rendered(ConfluenceContentType::Page, RENDERED_MACRO_HTML);
        let (_, body) = document.split_once("\n---\n").unwrap();
        let (frontmatter, rest) = document.split_once(MARKER_START).unwrap();
        let (_, markdown) = rest.split_once('\n').unwrap();
        vec![
            document.clone(),
            document.replace('\n', "\r\n"),
            format!("\u{feff}{document}"),
            // Without the frontmatter, or without the marker.
            body.to_string(),
            format!("{frontmatter}{markdown}"),
            // The frontmatter without the lines that say it is JFM.
            "---\ntype: \"confluence-rendered\" # mine\n---\ntext\n".to_string(),
            // Text put before the marker, and the marker indented or alone.
            format!("# Mine\n\n{body}"),
            "  <!-- jiraiya:rendered-read-only -->".to_string(),
            "\u{feff}<!-- jiraiya:rendered-read-only -->".to_string(),
        ]
    }

    #[track_caller]
    fn assert_refused<T: std::fmt::Debug>(result: Result<T>, input: &str) {
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("rendered, read-only view"),
            "{error}\n{input}"
        );
    }

    #[test]
    fn every_place_a_body_is_read_refuses_a_rendered_view() {
        for input in rendered_inputs() {
            let i = input.as_str();
            assert!(is_rendered(i), "{i}");
            assert_refused(refuse_rendered(i), i);
            assert_refused(markdown_to_adf(i), i);
            assert_refused(markdown_to_validated_adf(i), i);
            assert_refused(body_to_validated_adf(i), i);
            assert_refused(PageContent::from_markdown(i), i);
            assert_refused(AdfDocument::from_json_str(i), i);
            for product in [PatchProduct::Confluence, PatchProduct::Jira] {
                for adf in [false, true] {
                    assert_refused(parse_fragment(i, adf, product), i);
                }
            }
            assert_refused(resolve_jira_create(i, None, None, None, Vec::new()), i);
            assert_refused(
                JiraNotification::from_jfm(
                    "Subject",
                    i,
                    NotifyRecipients {
                        reporter: true,
                        ..NotifyRecipients::default()
                    },
                ),
                i,
            );
        }
    }

    #[test]
    fn every_document_parse_refuses_a_rendered_view() {
        let document = rendered(ConfluenceContentType::Page, "<p>x</p>");
        let d = document.as_str();
        assert_refused(JfmDocument::parse(d), d);
        assert_refused(PageContent::from_document(d), d);
        assert_refused(markdown_body(d), d);
        assert_refused(JiraDocument::parse(d), d);
        assert_refused(
            resolve_confluence_create(ConfluenceContentType::Page, d, None, None, None),
            d,
        );
    }

    #[test]
    fn a_source_document_is_not_taken_for_a_rendered_view() {
        for input in [
            "",
            "text",
            "---\ntype: confluence\npage_id: '1'\n---\n\nbody\n",
            // A horizontal rule, then a line that names the type.
            "text\n\n---\n\ntype: confluence-rendered\n",
            // The marker as code, or inside a line.
            "```\n<!-- jiraiya:rendered-read-only -->\n```\n",
            "- item\n\n  ```\n  <!-- jiraiya:rendered-read-only -->\n  ```\n",
            "Text about <!-- jiraiya:rendered-read-only --> in a line",
            "`<!-- jiraiya:rendered-read-only -->`",
        ] {
            assert!(!is_rendered(input), "{input:?}");
            markdown_to_adf(input).unwrap();
        }
    }

    /// A page whose own text is the marker reads and writes back as before.
    #[test]
    fn a_page_that_quotes_the_marker_round_trips() {
        let quoted = || AdfNode::text(MARKER_LINE);
        for node in [
            AdfNode::paragraph(vec![quoted()]),
            AdfNode::paragraph(vec![quoted(), AdfNode::hard_break(), quoted()]),
            AdfNode::heading(2, vec![quoted(), AdfNode::hard_break(), quoted()]),
            AdfNode::bullet_list(vec![AdfNode::list_item(vec![
                AdfNode::paragraph(vec![quoted(), AdfNode::hard_break(), quoted()]),
                AdfNode::paragraph(vec![quoted()]),
            ])]),
            AdfNode::blockquote(vec![AdfNode::paragraph(vec![quoted()])]),
            AdfNode::code_block(None, MARKER_LINE),
        ] {
            let mut doc = AdfDocument::new();
            doc.content.push(node);
            let markdown = adf_to_markdown(&doc).unwrap();
            assert!(!is_rendered(&markdown), "{markdown}");
            assert_eq!(markdown_to_adf(&markdown).unwrap(), doc, "{markdown}");
        }
    }

    /// A rendered view of a page that shows the marker, in text or code, is
    /// still refused for its own marker only.
    #[test]
    fn page_text_cannot_move_the_marker() {
        let html = format!(
            "<p>{}</p><pre>{MARKER_LINE}</pre>",
            MARKER_LINE.replace('<', "&lt;")
        );
        let document = rendered(ConfluenceContentType::Page, &html);
        assert!(is_rendered(&document), "{document}");
        let (_, rest) = document.split_once(MARKER_LINE).unwrap();
        assert!(!is_rendered(rest), "{rest}");
    }
}
