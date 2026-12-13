//! The marks Jira refuses that the shared ADF validator accepts in some
//! document (issue rust-works/jiraiya#529): block marks, and an `annotation`
//! on an inline node other than text (rust-works/jiraiya#508).
//!
//! [`crate::atlassian::adf_mark_schema`] serves both products, so it takes a
//! mark that Confluence stores. Jira answers a document holding one of
//! the marks below with an HTTP 400 (`INVALID_INPUT`, or "not valid Atlassian
//! Document Format") that names neither the mark nor the node, so [`check_marks`]
//! refuses it first. It is the Jira counterpart of the Confluence-only
//! [`crate::atlassian::confluence_links::check_dates`].
//!
//! `fontSize` on a paragraph in a quote is refused by the shared validator too,
//! as Confluence drops it (issue rust-works/jiraiya#706). It stays listed here
//! for what the validator does not refuse: a document that a field holds
//! already, which a write may send back (issue rust-works/jiraiya#914), and the
//! field values the client functions send, which are checked for marks alone.
//!
//! It is run where a Jira body or rich-text value is read, so that a dry run
//! refuses it too, and again by the client functions that send one, so that no
//! path sends it.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_validated::for_each_document;

/// A mark Jira refuses.
struct Refused {
    /// The mark.
    mark: &'static str,
    /// The nodes it is refused on.
    nodes: &'static [&'static str],
    /// The parents it is refused under; `None` is every parent.
    parents: Option<&'static [&'static str]>,
    /// What to delete, in ADF or JFM, to remove it.
    remedy: &'static str,
}

/// Where a code block loses its `breakout` and a paragraph its `fontSize`.
const QUOTE_OR_PANEL: &[&str] = &["blockquote", "panel"];

/// The table cells, which take no marks in Jira.
const CELLS: &[&str] = &["tableCell", "tableHeader"];

/// The inline nodes other than text, on which Jira refuses an inline comment's
/// `annotation`. `mediaInline` is left to Jira, which was not probed with one.
const ANNOTATED_INLINE: &[&str] = &[
    "date",
    "emoji",
    "hardBreak",
    "inlineCard",
    "inlineExtension",
    "mention",
    "placeholder",
    "status",
];

const BREAKOUT_REMEDY: &str =
    "`breakout` (in JFM, `breakout` and `breakoutWidth` on the `{…}` line after the block)";

/// Each mark here was written to a Jira issue and refused, beside controls that
/// Jira stored: `breakout` on a code block, an expand and a layout section at
/// the top level, and `fontSize` on a paragraph at the top level, in a list item
/// (of a list in a panel or quote too), an expand, a nested expand, a layout
/// column, a table cell or header and a bodied macro. `annotation` was refused
/// on each of [`ANNOTATED_INLINE`], beside text that Jira stored with it.
const REFUSED: &[Refused] = &[
    Refused {
        mark: "annotation",
        nodes: ANNOTATED_INLINE,
        parents: None,
        remedy: "`annotation` (an inline comment's mark, which Jira keeps on text only; in JFM, \
                 the `[…]{annotation-id=…}` span around the node, or the `marks` of an \
                 `:adf-unsupported` node)",
    },
    Refused {
        mark: "breakout",
        nodes: &["panel", "rule"],
        parents: None,
        remedy: BREAKOUT_REMEDY,
    },
    Refused {
        mark: "breakout",
        nodes: &["codeBlock"],
        parents: Some(QUOTE_OR_PANEL),
        remedy: BREAKOUT_REMEDY,
    },
    Refused {
        mark: "fontSize",
        nodes: &["paragraph"],
        parents: Some(QUOTE_OR_PANEL),
        remedy: "`fontSize` (in JFM, on the `{…}` line after the paragraph)",
    },
    Refused {
        mark: "border",
        nodes: CELLS,
        parents: None,
        remedy: "`border` (in JFM, `border-color` and `border-size` on the table cell)",
    },
    Refused {
        mark: "backgroundColor",
        nodes: CELLS,
        parents: None,
        remedy:
            "`backgroundColor`, giving the cell's colour as its `background` attribute (`bg=` in \
                 JFM) instead",
    },
];

/// The refused marks found in a document: each once, as it is named in the
/// error, and what to delete.
#[derive(Default)]
struct Found {
    marks: Vec<String>,
    remedies: Vec<&'static str>,
}

impl Found {
    /// Adds the refused marks of `nodes`, children of `parent`, at any depth.
    fn visit(&mut self, parent: &str, nodes: &[AdfNode]) {
        for node in nodes {
            for mark in node.marks.iter().flatten() {
                let refused = REFUSED.iter().find(|refused| {
                    refused.mark == mark.mark_type
                        && refused.nodes.contains(&node.node_type.as_str())
                        && refused
                            .parents
                            .is_none_or(|parents| parents.contains(&parent))
                });
                let Some(refused) = refused else {
                    continue;
                };
                let mut name = format!("`{}` on a `{}`", refused.mark, node.node_type);
                if refused.parents.is_some() {
                    name.push_str(&format!(" in a `{parent}`"));
                }
                if !self.marks.contains(&name) {
                    self.marks.push(name);
                }
                if !self.remedies.contains(&refused.remedy) {
                    self.remedies.push(refused.remedy);
                }
            }
            if let Some(content) = &node.content {
                self.visit(&node.node_type, content);
            }
        }
    }
}

/// Refuses `doc`, a body to be sent to Jira, when it holds a mark Jira
/// refuses, naming each mark and the node it is on.
pub fn check_marks(doc: &AdfDocument) -> Result<()> {
    let mut found = Found::default();
    found.visit(&doc.doc_type, &doc.content);
    if found.marks.is_empty() {
        return Ok(());
    }
    bail!(
        "Jira refuses these marks, with an HTTP 400 that does not name them: {}. Delete \
         {}",
        found.marks.join(", "),
        found.remedies.join("; ")
    )
}

/// [`check_marks`] for each ADF document anywhere in `value`, such as a bulk
/// edit given as Jira's own `editedFieldsInput`. Anything else is left for Jira
/// to judge.
pub(crate) fn check_documents(value: &Value) -> Result<()> {
    for_each_document(value, &mut |_, document| {
        match AdfDocument::deserialize(document) {
            Ok(doc) => check_marks(&doc),
            // Left to `check_value_schema`, or to Jira.
            Err(_) => Ok(()),
        }
    })
}

/// [`check_documents`] for each of `fields`, Jira field values keyed by field
/// ID, naming the field that holds a refused mark.
pub(crate) fn check_field_marks(fields: &BTreeMap<String, Value>) -> Result<()> {
    for (id, value) in fields {
        check_documents(value).with_context(|| format!("The field `{id}` cannot be sent"))?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};

    /// A document of `content`.
    fn doc(content: Value) -> AdfDocument {
        serde_json::from_value(json!({"version": 1, "type": "doc", "content": content})).unwrap()
    }

    fn breakout() -> Value {
        json!([{"type": "breakout", "attrs": {"mode": "wide", "width": 760}}])
    }

    fn small() -> Value {
        json!([{"type": "fontSize", "attrs": {"fontSize": "small"}}])
    }

    fn paragraph(marks: Value) -> Value {
        json!({"type": "paragraph", "marks": marks, "content": [{"type": "text", "text": "a"}]})
    }

    fn code(marks: Value) -> Value {
        json!({"type": "codeBlock", "marks": marks, "content": [{"type": "text", "text": "c"}]})
    }

    fn panel(content: Value) -> Value {
        json!({"type": "panel", "attrs": {"panelType": "info"}, "content": content})
    }

    fn quote(content: Value) -> Value {
        json!({"type": "blockquote", "content": content})
    }

    fn expand(content: Value) -> Value {
        json!({"type": "expand", "attrs": {"title": "e"}, "content": content})
    }

    fn table(cell_type: &str, marks: Value, content: Value) -> Value {
        json!({"type": "table", "content": [{"type": "tableRow", "content": [
            {"type": cell_type, "marks": marks, "content": content}
        ]}]})
    }

    /// The message `content` is refused with, having passed the shared
    /// validator.
    fn refusal(content: Value) -> String {
        let doc = doc(content);
        ValidatedAdfDocument::try_new(doc.clone()).unwrap();
        check_marks(&doc).unwrap_err().to_string()
    }

    #[test]
    fn each_refused_mark_is_named_with_its_node() {
        let mut wide_panel = panel(json!([paragraph(json!([]))]));
        wide_panel["marks"] = breakout();
        let wide_rule = json!({"type": "rule", "marks": breakout()});
        let border = json!([{"type": "border", "attrs": {"color": "#ff0000", "size": 2}}]);
        let colour = json!([{"type": "backgroundColor", "attrs": {"color": "#ff0000"}}]);
        let plain = json!([paragraph(json!([]))]);
        for (content, named, remedy) in [
            (
                json!([wide_panel]),
                "`breakout` on a `panel`.",
                "`breakoutWidth`",
            ),
            (json!([wide_rule]), "`breakout` on a `rule`.", "`breakout`"),
            (
                json!([panel(json!([paragraph(json!([])), wide_rule]))]),
                "`breakout` on a `rule`.",
                "`breakout`",
            ),
            (
                json!([quote(json!([code(breakout())]))]),
                "`breakout` on a `codeBlock` in a `blockquote`.",
                "`breakout`",
            ),
            (
                json!([expand(json!([panel(json!([code(breakout())]))]))]),
                "`breakout` on a `codeBlock` in a `panel`.",
                "`breakout`",
            ),
            (
                json!([table(
                    "tableCell",
                    json!([]),
                    json!([panel(json!([paragraph(small())]))])
                )]),
                "`fontSize` on a `paragraph` in a `panel`.",
                "`fontSize` (in JFM",
            ),
            (
                json!([table("tableCell", border.clone(), plain.clone())]),
                "`border` on a `tableCell`.",
                "`border-color`",
            ),
            (
                json!([table("tableHeader", border, plain.clone())]),
                "`border` on a `tableHeader`.",
                "`border-size`",
            ),
            (
                json!([table("tableCell", colour.clone(), plain.clone())]),
                "`backgroundColor` on a `tableCell`.",
                "(`bg=` in JFM)",
            ),
            (
                json!([table("tableHeader", colour, plain)]),
                "`backgroundColor` on a `tableHeader`.",
                "(`bg=` in JFM)",
            ),
        ] {
            let message = refusal(content);
            assert!(message.starts_with("Jira refuses"), "{message}");
            assert!(message.contains(named), "{named}: {message}");
            assert!(message.contains(remedy), "{remedy}: {message}");
        }
    }

    #[test]
    fn an_annotation_is_refused_on_inline_nodes_other_than_text() {
        let annotation = json!([{"type": "annotation",
            "attrs": {"id": "a-1", "annotationType": "inlineComment"}}]);
        let line = |node: Value| json!([{"type": "paragraph", "content": [node]}]);
        for node in [
            json!({"type": "hardBreak"}),
            json!({"type": "status", "attrs": {"text": "OK", "color": "green"}}),
            json!({"type": "date", "attrs": {"timestamp": "0"}}),
            json!({"type": "emoji", "attrs": {"shortName": ":x:"}}),
            json!({"type": "inlineCard", "attrs": {"url": "https://example.com"}}),
            json!({"type": "mention", "attrs": {"id": "a1"}}),
            json!({"type": "placeholder", "attrs": {"text": "p"}}),
            json!({"type": "inlineExtension",
                "attrs": {"extensionType": "com.example", "extensionKey": "k"}}),
        ] {
            let named = format!("`annotation` on a `{}`.", node["type"].as_str().unwrap());
            let mut node = node;
            node["marks"] = annotation.clone();
            let message = refusal(line(node));
            assert!(message.contains(&named), "{named}: {message}");
            assert!(message.contains("annotation-id"), "{message}");
        }
        let text = json!({"type": "text", "text": "a", "marks": annotation});
        check_marks(&doc(line(text))).unwrap();
    }

    #[test]
    fn every_mark_is_listed_once() {
        let message = refusal(json!([
            quote(json!([code(breakout())])),
            panel(json!([paragraph(small())])),
            quote(json!([code(breakout())])),
            {"type": "rule", "marks": breakout()},
        ]));
        assert_eq!(
            message,
            "Jira refuses these marks, with an HTTP 400 that does not name them: \
             `breakout` on a `codeBlock` in a `blockquote`, `fontSize` on a `paragraph` in a \
             `panel`, `breakout` on a `rule`. Delete `breakout` (in JFM, `breakout` and \
             `breakoutWidth` on the `{…}` line after the block); `fontSize` (in JFM, on the \
             `{…}` line after the paragraph)"
        );
    }

    #[test]
    fn a_font_size_in_a_quote_is_refused_where_the_validator_does_not_read() {
        // The shared validator refuses it as well (issue #706), but a raw bulk
        // edit is not validated.
        let content = json!([quote(json!([paragraph(small())]))]);
        ValidatedAdfDocument::try_new(doc(content.clone())).unwrap_err();
        let raw = json!({"adfValue": {"version": 1, "type": "doc", "content": content}});
        let message = check_documents(&raw).unwrap_err().to_string();
        assert!(
            message.contains("`fontSize` on a `paragraph` in a `blockquote`."),
            "{message}"
        );
    }

    #[test]
    fn what_jira_stores_passes() {
        let mut wide_expand = expand(json!([paragraph(small())]));
        wide_expand["marks"] = breakout();
        let list = json!({"type": "bulletList", "content": [
            {"type": "listItem", "content": [paragraph(small())]}
        ]});
        let stored = doc(json!([
            paragraph(small()),
            code(breakout()),
            wide_expand,
            {"type": "layoutSection", "marks": breakout(), "content": [
                {"type": "layoutColumn", "attrs": {"width": 50}, "content": [paragraph(small())]},
                {"type": "layoutColumn", "attrs": {"width": 50}, "content": [paragraph(json!([]))]}
            ]},
            panel(json!([code(json!([])), list])),
            quote(json!([list])),
            table("tableHeader", json!([]), json!([paragraph(small())])),
            {"type": "rule"},
        ]));
        ValidatedAdfDocument::try_new(stored.clone()).unwrap();
        check_marks(&stored).unwrap();
    }

    #[test]
    fn jfm_attribute_lines_are_refused() {
        for jfm in [
            ":::panel{type=info}\nWide.\n:::\n{breakout=wide breakoutWidth=760}\n",
            "***\n{breakout=wide}\n",
            "> ```\n> code\n> ```\n> {breakout=wide}\n",
            ":::panel{type=info}\nSmall.\n{fontSize=small}\n:::\n",
        ] {
            let adf = body_to_validated_adf(jfm).unwrap();
            assert!(check_marks(&adf).is_err(), "{jfm}");
        }
    }

    #[test]
    fn field_values_that_are_documents_are_checked() {
        let refused = json!({"version": 1, "type": "doc", "content": [
            {"type": "rule", "marks": breakout()}
        ]});
        let mut fields = BTreeMap::from([
            ("customfield_1".to_string(), json!("{breakout=wide}")),
            ("customfield_2".to_string(), Value::Null),
            ("customfield_3".to_string(), json!({"type": "doc"})),
            ("labels".to_string(), json!(["a"])),
        ]);
        check_field_marks(&fields).unwrap();

        fields.insert("customfield_4".to_string(), refused);
        let message = format!("{:#}", check_field_marks(&fields).unwrap_err());
        assert!(
            message.starts_with("The field `customfield_4` cannot be sent: Jira refuses"),
            "{message}"
        );
        assert!(message.contains("`breakout` on a `rule`"), "{message}");
    }

    #[test]
    fn documents_anywhere_in_a_value_are_checked() {
        let edits = |marks: Value| {
            json!({"richTextFields": [{"fieldId": "environment", "richText": {"adfValue":
                {"version": 1, "type": "doc", "content": [{"type": "rule", "marks": marks}]}
            }}]})
        };
        check_documents(&edits(json!([]))).unwrap();
        let message = check_documents(&edits(breakout())).unwrap_err().to_string();
        assert!(message.contains("`breakout` on a `rule`"), "{message}");
    }
}
