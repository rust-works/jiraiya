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
}
