//! Systematic ADF → JFM → ADF round trips.
//!
//! An unchanged read followed by a write must store the document that was read.
//! These tests build documents out of every piece of syntax JFM gives a meaning
//! to, put them everywhere ADF allows, and require that rendering and parsing
//! them again gives back exactly what went in.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiraiya::atlassian::adf::{AdfDocument, AdfNode};
use jiraiya::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use serde_json::json;

/// A way of placing a block inside a document.
type Context = (&'static str, fn(AdfNode) -> Vec<AdfNode>);

fn text_paragraph(text: &str) -> AdfNode {
    AdfNode::paragraph(vec![AdfNode::text(text)])
}

fn column(content: Vec<AdfNode>) -> AdfNode {
    AdfNode::layout_column(json!(50), content)
}

fn directive_table(content: Vec<AdfNode>) -> AdfNode {
    AdfNode::table(vec![
        AdfNode::table_row(vec![
            AdfNode::table_header(content),
            AdfNode::table_header(vec![text_paragraph("b")]),
        ]),
        AdfNode::table_row(vec![AdfNode::table_cell(vec![text_paragraph("c")])]),
    ])
}

/// Every container a block can sit in, with siblings after it so that a block
/// that swallows what follows is caught.
fn block_contexts() -> Vec<Context> {
    vec![
        ("top level", |n| vec![n]),
        ("between paragraphs", |n| {
            vec![text_paragraph("before"), n, text_paragraph("after")]
        }),
        ("twice", |n| vec![n.clone(), n]),
        ("blockquote", |n| {
            vec![
                AdfNode::blockquote(vec![n, text_paragraph("after")]),
                text_paragraph("outside"),
            ]
        }),
        ("panel", |n| {
            vec![
                AdfNode::panel("info", vec![n, text_paragraph("after")]),
                text_paragraph("outside"),
            ]
        }),
        ("expand", |n| {
            vec![
                AdfNode::expand(Some("t"), vec![n, text_paragraph("after")]),
                text_paragraph("outside"),
            ]
        }),
        ("layout columns", |n| {
            vec![
                AdfNode::layout_section(vec![
                    column(vec![n.clone(), text_paragraph("after")]),
                    column(vec![n]),
                ]),
                text_paragraph("outside"),
            ]
        }),
        ("table cell", |n| {
            vec![directive_table(vec![n]), text_paragraph("outside")]
        }),
        ("bodied extension", |n| {
            vec![
                AdfNode::bodied_extension("com.example", "macro", vec![n]),
                text_paragraph("outside"),
            ]
        }),
        ("panel in a column", |n| {
            vec![AdfNode::layout_section(vec![
                column(vec![AdfNode::panel("note", vec![n])]),
                column(vec![text_paragraph("after")]),
            ])]
        }),
        ("list item, first", |n| {
            vec![
                AdfNode::bullet_list(vec![
                    AdfNode::list_item(vec![n]),
                    AdfNode::list_item(vec![text_paragraph("next")]),
                ]),
                text_paragraph("outside"),
            ]
        }),
        ("list item, first, then more", |n| {
            vec![AdfNode::bullet_list(vec![AdfNode::list_item(vec![
                n.clone(),
                text_paragraph("after"),
                n,
            ])])]
        }),
        ("list item, after a paragraph", |n| {
            vec![
                AdfNode::bullet_list(vec![
                    AdfNode::list_item(vec![text_paragraph("item"), n]),
                    AdfNode::list_item(vec![text_paragraph("next")]),
                ]),
                text_paragraph("outside"),
            ]
        }),
        ("ordered list item", |n| {
            vec![AdfNode::ordered_list(
                vec![
                    AdfNode::list_item(vec![n.clone()]),
                    AdfNode::list_item(vec![text_paragraph("item"), n]),
                ],
                Some(10),
            )]
        }),
        ("nested list item", |n| {
            vec![AdfNode::bullet_list(vec![
                AdfNode::list_item(vec![
                    text_paragraph("outer"),
                    AdfNode::bullet_list(vec![
                        AdfNode::list_item(vec![n.clone()]),
                        AdfNode::list_item(vec![text_paragraph("inner"), n]),
                    ]),
                ]),
                AdfNode::list_item(vec![text_paragraph("next")]),
            ])]
        }),
        ("list item in a panel", |n| {
            vec![
                AdfNode::panel(
                    "info",
                    vec![AdfNode::bullet_list(vec![
                        AdfNode::list_item(vec![n.clone()]),
                        AdfNode::list_item(vec![text_paragraph("item"), n]),
                    ])],
                ),
                text_paragraph("outside"),
            ]
        }),
    ]
}

fn document(content: Vec<AdfNode>) -> AdfDocument {
    let mut doc = AdfDocument::new();
    doc.content = content;
    doc
}

/// Renders and re-parses `doc`, returning a description of any difference.
fn round_trip_difference(doc: &AdfDocument) -> Option<String> {
    let jfm = adf_to_markdown(doc).unwrap();
    let parsed = match markdown_to_adf(&jfm) {
        Ok(parsed) => parsed,
        Err(err) => return Some(format!("JFM:\n{jfm}\nfailed to parse: {err}")),
    };
    (parsed != *doc).then(|| {
        format!(
            "JFM:\n{jfm}\nexpected: {}\n     got: {}",
            serde_json::to_string(doc).unwrap(),
            serde_json::to_string(&parsed).unwrap()
        )
    })
}

/// Collects failures across many documents so that a run reports all the
/// distinct shapes that fail, not just the first.
#[derive(Default)]
struct Report {
    checked: usize,
    failed: usize,
    examples: Vec<String>,
}

impl Report {
    fn check(&mut self, label: &str, doc: &AdfDocument) {
        self.checked += 1;
        if let Some(difference) = round_trip_difference(doc) {
            self.failed += 1;
            if self.examples.len() < 5 {
                self.examples.push(format!("[{label}]\n{difference}"));
            }
        }
    }

    fn assert_clean(&self) {
        assert!(
            self.failed == 0,
            "{} of {} round trips changed the document:\n\n{}",
            self.failed,
            self.checked,
            self.examples.join("\n\n")
        );
    }
}

// ── Code blocks ─────────────────────────────────────────────────────

/// Lines that are fences, close something, or start a block when they are not
/// inside a code block.
const CODE_LINES: &[&str] = &[
    "",
    " ",
    "x",
    "    indented",
    "\ttabbed",
    "```",
    "````",
    "``````````",
    "```rust",
    "  ```",
    "    ```",
    "~~~",
    "~~~~ x",
    "` `` ```",
    "a ``` b",
    ":::",
    "::::",
    ":::panel{type=info}",
    ":::column{width=50}",
    ":::tr",
    ":::td",
    ":::caption",
    "::card[https://example.com]",
    "---",
    "# heading",
    "- bullet",
    "  - nested",
    "1. ordered",
    "> quote",
    "| a |",
    "|---|",
    "![alt](url)",
    "{align=center}",
    "{localId=abc}",
    "trailing backslash\\",
    "trailing spaces  ",
    "<!-- field: Name (customfield_1) -->",
    "{\"type\":\"rule\"}",
];

fn code_texts() -> Vec<String> {
    let mut texts = Vec::new();
    for first in CODE_LINES {
        texts.push((*first).to_string());
        texts.push(format!("{first}\n"));
        texts.push(format!("\n{first}"));
        for second in CODE_LINES {
            texts.push(format!("{first}\n{second}"));
        }
    }
    // Longer blocks with a fence of each kind around other markup.
    for fence in ["```", "````", "~~~", "~~~~~"] {
        texts.push(format!("{fence}\ncode\n{fence}"));
        texts.push(format!("{fence}markdown\n:::\n- x\n\n{fence}\nafter"));
        texts.push(format!("    first\n- second\n  {fence}\n:::"));
    }
    texts
}

fn code_block(language: Option<&str>, text: &str) -> AdfNode {
    let mut node = AdfNode::code_block(language, text);
    if text.is_empty() {
        node.content = None;
    }
    node
}

#[test]
fn code_block_text_survives_everywhere() {
    let mut report = Report::default();
    let texts = code_texts();
    for (name, place) in block_contexts() {
        for text in &texts {
            for language in [None, Some("text")] {
                report.check(name, &document(place(code_block(language, text))));
            }
        }
    }
    report.assert_clean();
}

#[test]
fn code_block_language_survives_everywhere() {
    let languages = [
        "",
        "rust",
        "c++",
        "objective c",
        "a`b",
        "```",
        "`x",
        "x~",
        "~x",
        "~`",
        "{x}",
        "x\\",
        "x  y",
        " padded ",
        "two\nlines",
        "\"\"",
        "adf-unsupported",
    ];
    let mut report = Report::default();
    for (name, place) in block_contexts() {
        for language in languages {
            for text in ["", "x", "```\n~~~\n:::"] {
                report.check(name, &document(place(code_block(Some(language), text))));
            }
        }
    }
    report.assert_clean();
}

#[test]
fn code_block_a_fence_cannot_hold_is_preserved_as_json() {
    let mut report = Report::default();
    for (name, place) in block_contexts() {
        for text in ["a\r\nb", "a\r", "\r"] {
            let doc = document(place(code_block(Some("text"), text)));
            assert!(adf_to_markdown(&doc).unwrap().contains("adf-unsupported"));
            report.check(name, &doc);
        }
    }
    report.assert_clean();
}
