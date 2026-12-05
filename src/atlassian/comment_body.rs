//! The check every comment makes of its body before it is sent: that there is
//! one (issue rust-works/jiraiya#633).
//!
//! Confluence refuses a comment with no content as `HTTP 400 … Could not
//! create content with type comment`, which says nothing about the body, and
//! stores one of blank paragraphs as a blank comment. Jira refuses some blank
//! bodies and stores others. A transition that has no screen would move the
//! issue and only then fail to post such a comment.
//!
//! A worklog comment is not checked: an empty one means no comment, and on an
//! edit clears it.

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::convert::adf_to_markdown;

/// A comment body that was refused because it is blank.
#[derive(Debug, thiserror::Error)]
#[error(
    "The comment body from {input} is blank: it holds no text or other content, so nothing was \
     sent"
)]
pub struct BlankCommentBody {
    /// Where the body came from: a file, or a flag or parameter.
    pub input: String,
}

/// Refuses the comment body `adf`, taken from `input`, when it is blank: when
/// it holds nothing but paragraphs that are empty or hold only whitespace and
/// line breaks.
pub fn check_comment_body(adf: &AdfDocument, input: &str) -> Result<(), BlankCommentBody> {
    if adf.content.iter().all(is_blank_paragraph) {
        return Err(BlankCommentBody {
            input: input.to_string(),
        });
    }
    Ok(())
}

/// Whether `node` is a paragraph that shows nothing.
fn is_blank_paragraph(node: &AdfNode) -> bool {
    node.node_type == "paragraph" && node.content.iter().flatten().all(is_blank_inline)
}

/// Whether the inline `node` shows nothing.
fn is_blank_inline(node: &AdfNode) -> bool {
    match node.node_type.as_str() {
        "text" => node.text.as_deref().unwrap_or_default().trim().is_empty(),
        "hardBreak" => true,
        _ => false,
    }
}

/// Renders a comment's raw ADF JSON body as trimmed JFM markdown.
///
/// Returns `Ok(None)` when there is no body (absent, JSON `null`, or an ADF
/// document that renders to empty/whitespace). Returns `Err(reason)` when the
/// ADF JSON cannot be parsed or converted, so callers can report it rather
/// than mistaking an unrenderable comment for an empty one.
pub fn render_comment_body_jfm(
    body_adf: Option<&serde_json::Value>,
) -> std::result::Result<Option<String>, String> {
    let Some(adf_value) = body_adf.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let md = serde_json::from_value::<AdfDocument>(adf_value.clone())
        .map_err(anyhow::Error::from)
        .and_then(|adf| adf_to_markdown(&adf))
        .map_err(|err| err.to_string())?;
    let trimmed = md.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::atlassian::adf_validated::body_to_validated_adf;

    fn doc(content: Value) -> AdfDocument {
        serde_json::from_value(json!({"version": 1, "type": "doc", "content": content})).unwrap()
    }

    #[test]
    fn a_body_showing_nothing_is_blank() {
        for content in [
            json!([]),
            json!([{"type": "paragraph"}]),
            json!([{"type": "paragraph", "content": []}]),
            json!([{"type": "paragraph", "content": [{"type": "text", "text": " \t\u{a0}"}]}]),
            json!([{"type": "paragraph", "content": [{"type": "hardBreak"}]}]),
            json!([{"type": "paragraph"}, {"type": "paragraph"}]),
        ] {
            let error = check_comment_body(&doc(content.clone()), "`body`").unwrap_err();
            assert_eq!(
                error.to_string(),
                "The comment body from `body` is blank: it holds no text or other content, so \
                 nothing was sent",
                "{content}"
            );
        }
    }

    #[test]
    fn markdown_of_whitespace_or_frontmatter_alone_is_blank() {
        for input in [
            "",
            " \n\n\t\n",
            "\u{feff}",
            "::paragraph\n",
            "---\ntype: jira\n---\n",
            "---\ntype: confluence\n---\n\n  \n",
        ] {
            let adf = body_to_validated_adf(input).unwrap();
            assert!(check_comment_body(&adf, "x").is_err(), "{input:?}");
        }
    }

    #[test]
    fn a_body_with_something_to_show_is_not_blank() {
        for content in [
            json!([{"type": "paragraph", "content": [{"type": "text", "text": "a"}]}]),
            json!([{"type": "paragraph"},
                   {"type": "paragraph", "content": [{"type": "text", "text": "."}]}]),
            json!([{"type": "paragraph", "content": [{"type": "emoji",
                   "attrs": {"shortName": ":smile:"}}]}]),
            json!([{"type": "rule"}]),
            json!([{"type": "codeBlock"}]),
            json!([{"type": "bulletList", "content": [{"type": "listItem",
                   "content": [{"type": "paragraph"}]}]}]),
        ] {
            assert!(
                check_comment_body(&doc(content.clone()), "x").is_ok(),
                "{content}"
            );
        }
    }

    #[test]
    fn render_comment_body_jfm_handles_missing_and_empty_bodies() {
        assert_eq!(render_comment_body_jfm(None), Ok(None));
        assert_eq!(render_comment_body_jfm(Some(&Value::Null)), Ok(None));
        assert_eq!(
            render_comment_body_jfm(Some(&json!({"version": 1, "type": "doc", "content": []}))),
            Ok(None)
        );
    }

    #[test]
    fn render_comment_body_jfm_converts_valid_adf_to_trimmed_markdown() {
        let adf = json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Hello "},
                    {"type": "text", "text": "world", "marks": [{"type": "strong"}]}
                ]
            }]
        });
        assert_eq!(
            render_comment_body_jfm(Some(&adf)),
            Ok(Some("Hello **world**".to_string()))
        );
    }

    #[test]
    fn render_comment_body_jfm_reports_unparseable_adf() {
        let err = render_comment_body_jfm(Some(&json!({"not": "adf"}))).unwrap_err();
        assert!(!err.is_empty());
    }
}
