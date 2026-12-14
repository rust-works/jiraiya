//! Systematic ADF → JFM → ADF round trips.
//!
//! An unchanged read followed by a write must store the document that was read.
//! These tests build documents out of every piece of syntax JFM gives a meaning
//! to, put them everywhere ADF allows, and require that rendering and parsing
//! them again gives back exactly what went in, but for the order of the marks
//! in [`in_one_order`].

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiraiya::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use jiraiya::atlassian::adf_schema::{validate_document, AdfSchemaViolation};
use jiraiya::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use jiraiya::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use jiraiya::atlassian::warnings;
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

/// `doc` with each run of neighbouring `strong`, `em` and `link` marks on text
/// in one order.  The order of these says nothing of the document, and the
/// writer chooses it (rust-works/jiraiya#567).  Every other mark stays in its
/// place.
fn in_one_order(doc: &AdfDocument) -> AdfDocument {
    fn visit(node: &mut AdfNode) {
        if let Some(marks) = node.marks.as_mut().filter(|_| node.text.is_some()) {
            let movable =
                |mark: &AdfMark| matches!(mark.mark_type.as_str(), "strong" | "em" | "link");
            for run in marks.split_mut(|mark| !movable(mark)) {
                run.sort_by(|a, b| a.mark_type.cmp(&b.mark_type));
            }
        }
        node.content.iter_mut().flatten().for_each(visit);
    }
    let mut doc = doc.clone();
    doc.content.iter_mut().for_each(visit);
    doc
}

/// Renders and re-parses `doc`, returning a description of any difference, or
/// of any warning: what the writer writes loses nothing, and none of it is a
/// delimiter left as text that looks meant as formatting (rust-works/jiraiya#564).
fn round_trip_difference(doc: &AdfDocument) -> Option<String> {
    let ((jfm, parsed), warned) = warnings::collect_sync(|| {
        let jfm = adf_to_markdown(doc).unwrap();
        let parsed = markdown_to_adf(&jfm);
        (jfm, parsed)
    });
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(err) => return Some(format!("JFM:\n{jfm}\nfailed to parse: {err}")),
    };
    if !warned.is_empty() {
        return Some(format!("JFM:\n{jfm}\nwarned: {warned:?}"));
    }
    (in_one_order(&parsed) != in_one_order(doc)).then(|| {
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

// ── Plain text ──────────────────────────────────────────────────────

/// Every piece of text that JFM can give a meaning to, at the start of a line,
/// within it, or at its end.
const TRIGGERS: &[&str] = &[
    "a",
    "word",
    "é",
    "h",
    "ttp://",
    "n",
    "r",
    // Whitespace
    " ",
    "  ",
    "    ",
    "\t",
    "\u{a0}",
    "\u{3000}",
    "\n",
    // Block markers
    "#",
    "# ",
    "## ",
    "###### ",
    "- ",
    "-",
    "* ",
    "+ ",
    "+",
    "1. ",
    "10. ",
    "2) ",
    "> ",
    ">",
    "---",
    "***",
    "___",
    "===",
    "```",
    "````",
    "~~~",
    ":::",
    "::::",
    "::",
    ":::panel{type=info}",
    ":::expand",
    ":::column",
    ":::tr",
    ":::td",
    ":::caption",
    ":::decisions",
    "- <> ",
    "<> ",
    "::card[https://example.com]",
    "::paragraph[x]",
    "::paragraph",
    "::embed[u]",
    "::extension{type=a key=b}",
    "|",
    "| a |",
    "|---|",
    "![a](b)",
    "![",
    "!",
    "[ ] ",
    "[x] ",
    "[ ]",
    // Attributes
    "{align=center}",
    "{localId=abc}",
    " {localId=abc}",
    " {paraLocalId=abc}",
    "{indent=1}",
    "{breakout=wide}",
    "{order=1}",
    "{list=separate}",
    "{underline}",
    "{color=red}",
    "{}",
    "{",
    "}",
    "{{",
    "=",
    // Inline markup
    "*",
    "**",
    "_",
    "__",
    "a_b",
    "~",
    "~~",
    "`",
    "``",
    "\\",
    "\\\\",
    "\\n",
    "\\a",
    "C:\\dir\\file",
    "\\ ",
    "\\。",
    "\\h",
    "\\ttp://",
    "[",
    "]",
    "(",
    ")",
    "[docs](below)",
    "](",
    "]{",
    "[x]{underline}",
    "[a]{annotation-id=\"1\"}",
    "[a][b]",
    "http://example.com/a_b*c",
    "a_http://x",
    "b__",
    "https://",
    "\\http://x",
    ":smile:",
    ":",
    "::a::",
    "10:30:45",
    ":status[x]{color=blue}",
    ":status",
    ":card[u]",
    ":date[2026-01-01]",
    ":mention[x]{id=1}",
    ":span[x]{color=red}",
    ":span[]{color=red}",
    ":placeholder[x]",
    ":placeholder",
    "[x]",
    ":media-inline[]{type=file}",
    ":extension[x]{type=a key=b}",
    ":adf-unsupported[]{json=\"{}\"}",
    "\"",
    "'",
    "<",
    "<!-- field: A (customfield_1) -->",
    ".",
    ",",
    "&amp;",
];

/// A small deterministic generator, so that a failure can be reproduced.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }

    /// A text made of up to `max` triggers.
    fn text(&mut self, max: usize) -> String {
        let count = 1 + self.below(max);
        (0..count).map(|_| *self.pick(TRIGGERS)).collect()
    }
}

/// Every trigger on its own and next to every other, then longer random runs.
fn plain_texts() -> Vec<String> {
    let mut texts: Vec<String> = TRIGGERS.iter().map(|t| (*t).to_string()).collect();
    for first in TRIGGERS {
        for second in TRIGGERS {
            texts.push(format!("{first}{second}"));
        }
        texts.push(format!("see {first} here"));
    }
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    texts.extend((0..20_000).map(|_| rng.text(6)));
    texts
}

/// A way of placing a run of inline nodes inside a document.
type InlinePlace = (&'static str, fn(Vec<AdfNode>) -> Vec<AdfNode>);

fn captioned_image(content: Vec<AdfNode>) -> AdfNode {
    let mut image = AdfNode::media_single("https://example.com/a.png", None);
    image
        .content
        .as_mut()
        .unwrap()
        .push(AdfNode::caption(content));
    image
}

fn pipe_table(content: Vec<AdfNode>) -> AdfNode {
    AdfNode::table(vec![
        AdfNode::table_row(vec![
            AdfNode::table_header(vec![AdfNode::paragraph(content.clone())]),
            AdfNode::table_header(vec![text_paragraph("b")]),
        ]),
        AdfNode::table_row(vec![
            AdfNode::table_cell(vec![AdfNode::paragraph(content.clone())]),
            AdfNode::table_cell(vec![AdfNode::paragraph(content.clone())]),
        ]),
        // Confluence gives every cell attributes, which JFM writes ahead of
        // the text.
        AdfNode::table_row(vec![
            AdfNode::table_cell_with_attrs(
                vec![AdfNode::paragraph(content.clone())],
                json!({"colspan": 1, "rowspan": 1}),
            ),
            AdfNode::table_cell_with_attrs(vec![AdfNode::paragraph(content)], json!({})),
        ]),
    ])
}

/// Places for inline content which, like a paragraph's, may break over lines.
fn line_places() -> Vec<InlinePlace> {
    vec![
        ("heading", |c| {
            vec![AdfNode::heading(2, c), text_paragraph("after")]
        }),
        ("bullet item", |c| {
            vec![
                AdfNode::bullet_list(vec![
                    AdfNode::list_item(vec![AdfNode::paragraph(c.clone())]),
                    AdfNode::list_item(vec![AdfNode::paragraph(c)]),
                ]),
                text_paragraph("after"),
            ]
        }),
        ("ordered item", |c| {
            vec![
                AdfNode::ordered_list(
                    vec![
                        AdfNode::list_item(vec![
                            AdfNode::paragraph(c.clone()),
                            AdfNode::paragraph(c),
                        ]),
                        AdfNode::list_item(vec![text_paragraph("next")]),
                    ],
                    None,
                ),
                text_paragraph("after"),
            ]
        }),
        ("task item", |c| {
            vec![
                AdfNode::task_list(vec![
                    AdfNode::task_item("TODO", c.clone()),
                    AdfNode::task_item("DONE", c),
                ]),
                text_paragraph("after"),
            ]
        }),
        ("caption", |c| {
            vec![captioned_image(c), text_paragraph("after")]
        }),
        ("caption in a table", |c| {
            vec![
                AdfNode::table(vec![
                    AdfNode::caption(c),
                    AdfNode::table_row(vec![AdfNode::table_cell(vec![text_paragraph("c")])]),
                ]),
                text_paragraph("after"),
            ]
        }),
    ]
}

/// Checks a paragraph of `content` in every block context.
fn check_paragraph(report: &mut Report, content: &[AdfNode]) {
    for (name, place) in block_contexts() {
        let doc = document(place(AdfNode::paragraph(content.to_vec())));
        report.check(name, &doc);
    }
}

/// Checks `content` everywhere inline content goes.
fn check_inline(report: &mut Report, content: &[AdfNode]) {
    check_paragraph(report, content);
    for (name, place) in line_places() {
        report.check(name, &document(place(content.to_vec())));
    }
}

#[test]
fn plain_text_survives_in_paragraphs() {
    let mut report = Report::default();
    for text in plain_texts() {
        let content = vec![AdfNode::text(&text)];
        report.check(
            "top level",
            &document(vec![AdfNode::paragraph(content.clone())]),
        );
        report.check(
            "after a list",
            &document(vec![
                AdfNode::bullet_list(vec![AdfNode::list_item(vec![text_paragraph("item")])]),
                AdfNode::paragraph(content),
            ]),
        );
    }
    report.assert_clean();
}

#[test]
fn plain_text_survives_everywhere() {
    let mut report = Report::default();
    for first in TRIGGERS {
        for rest in ["", " x", "x", ")"] {
            let content = vec![AdfNode::text(&format!("{first}{rest}"))];
            check_inline(&mut report, &content);
            report.check(
                "pipe table",
                &document(vec![pipe_table(content), text_paragraph("after")]),
            );
        }
    }
    report.assert_clean();
}

#[test]
fn plain_text_survives_after_a_hard_break() {
    let mut report = Report::default();
    for first in TRIGGERS {
        for rest in ["", " x", "x"] {
            let line = AdfNode::text(&format!("{first}{rest}"));
            let brk = AdfNode::hard_break;
            for content in [
                vec![AdfNode::text("a"), brk(), line.clone()],
                vec![line.clone(), brk(), AdfNode::text("b")],
                vec![line.clone(), brk(), line.clone(), brk(), line.clone()],
                vec![brk(), line.clone()],
                vec![line.clone(), brk(), brk(), line],
            ] {
                check_inline(&mut report, &content);
            }
        }
    }
    // A table separator on the line after a pipe, and similar pairs.
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for _ in 0..20_000 {
        let content = vec![
            AdfNode::text(&rng.text(4)),
            AdfNode::hard_break(),
            AdfNode::text(&rng.text(4)),
        ];
        report.check("top level", &document(vec![AdfNode::paragraph(content)]));
    }
    report.assert_clean();
}

/// Inline nodes whose syntax sits beside text.
fn neighbours() -> Vec<AdfNode> {
    let marked = |mark| AdfNode::text_with_marks("m", vec![mark]);
    vec![
        AdfNode::status("s", "blue"),
        AdfNode::date("1700000000000"),
        AdfNode::mention("id-1", "@someone"),
        AdfNode::placeholder("p"),
        AdfNode::inline_card("https://example.com/x"),
        AdfNode::emoji(":smile:"),
        AdfNode::hard_break(),
        marked(AdfMark::strong()),
        marked(AdfMark::code()),
        marked(AdfMark::strike()),
        marked(AdfMark::underline()),
        marked(AdfMark::link("https://example.com/x")),
        marked(AdfMark::text_color("#ff0000")),
    ]
}

#[test]
fn plain_text_survives_beside_other_nodes() {
    let mut report = Report::default();
    let neighbours = neighbours();
    for trigger in TRIGGERS {
        let text = AdfNode::text(trigger);
        for node in &neighbours {
            for content in [
                vec![text.clone(), node.clone()],
                vec![node.clone(), text.clone()],
                vec![text.clone(), node.clone(), text.clone()],
            ] {
                report.check("paragraph", &document(vec![AdfNode::paragraph(content)]));
            }
        }
    }
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    for _ in 0..30_000 {
        let content = vec![
            AdfNode::text(&rng.text(4)),
            rng.pick(&neighbours).clone(),
            AdfNode::text(&rng.text(4)),
            rng.pick(&neighbours).clone(),
            AdfNode::text(&rng.text(4)),
        ];
        report.check("paragraph", &document(vec![AdfNode::paragraph(content)]));
    }
    report.assert_clean();
}

#[test]
fn text_with_a_carriage_return_is_preserved_as_json() {
    let mut report = Report::default();
    for text in ["a\r\nb", "a\r", "\r", "- x\r"] {
        check_inline(&mut report, &[AdfNode::text(text)]);
    }
    report.check(
        "code with a line break",
        &document(vec![AdfNode::paragraph(vec![AdfNode::text_with_marks(
            "a\nb",
            vec![AdfMark::code()],
        )])]),
    );
    report.assert_clean();
}

#[test]
fn plain_text_survives_in_random_shapes() {
    let mut report = Report::default();
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    let blocks = block_contexts();
    let lines = line_places();
    for _ in 0..40_000 {
        let mut content = Vec::new();
        for line in 0..=rng.below(3) {
            if line > 0 {
                content.push(AdfNode::hard_break());
            }
            content.push(AdfNode::text(&rng.text(4)));
        }
        let choice = rng.below(blocks.len() + lines.len() + 1);
        if let Some((name, place)) = blocks.get(choice) {
            report.check(name, &document(place(AdfNode::paragraph(content))));
        } else if let Some((name, place)) = lines.get(choice - blocks.len()) {
            report.check(name, &document(place(content)));
        } else {
            content.retain(|n| n.node_type == "text");
            content.truncate(1);
            report.check(
                "pipe table",
                &document(vec![pipe_table(content), text_paragraph("after")]),
            );
        }
    }
    report.assert_clean();
}

/// Bold, italic and struck text goes through the same escaping.
#[test]
fn emphasised_text_survives_everywhere() {
    let mut report = Report::default();
    let marks = [AdfMark::strong, AdfMark::em, AdfMark::strike];
    for trigger in TRIGGERS {
        for rest in ["", " x", "x"] {
            for mark in marks {
                let marked = AdfNode::text_with_marks(&format!("{trigger}{rest}"), vec![mark()]);
                let content = vec![marked.clone()];
                check_inline(&mut report, &content);
                report.check("pipe table", &document(vec![pipe_table(content)]));
                let mixed = vec![AdfNode::text("a "), marked, AdfNode::text(trigger)];
                report.check("beside text", &document(vec![AdfNode::paragraph(mixed)]));
            }
        }
    }
    report.assert_clean();
}

/// Bold, italic and strikethrough starting and ending with no space between, in
/// any order, where the delimiters of one text run into those of the next
/// (rust-works/jiraiya#492, rust-works/jiraiya#565).
#[test]
fn emphasis_changing_inside_words_survives() {
    const ROUNDS: usize = if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
    // Letters and digits (which have no escape), spaces, punctuation,
    // backslashes and what reads as syntax beside a delimiter.
    const TEXTS: &[&str] = &[
        "a",
        "n",
        "h",
        "1",
        "\\",
        "\\a",
        "http://",
        "é",
        "Ⓐ",
        " ",
        ".",
        "(",
        ")",
        "。",
        "_",
        "*",
        "a_b",
        ":",
        ":b:",
        " :mention",
        "http://x.y/z",
        "\n",
        "~",
        "~~",
        "[",
    ];
    let mut report = Report::default();
    let mut rng = Rng(0x8546_cd91_0d23_5ab7);
    for _ in 0..ROUNDS {
        let count = 1 + rng.below(6);
        let content = (0..count)
            .map(|_| {
                let length = 1 + rng.below(3);
                let text: String = (0..length).map(|_| *rng.pick(TEXTS)).collect();
                let mut marks = match rng.below(5) {
                    0 => vec![],
                    1 => vec![AdfMark::strong()],
                    2 => vec![AdfMark::em()],
                    3 => vec![AdfMark::strong(), AdfMark::em()],
                    _ => vec![AdfMark::em(), AdfMark::strong()],
                };
                if rng.below(4) == 0 {
                    marks.insert(rng.below(marks.len() + 1), AdfMark::strike());
                }
                AdfNode::text_with_marks(&text, marks)
            })
            .collect();
        let content = join_runs(content);
        report.check(
            "paragraph",
            &document(vec![AdfNode::paragraph(content), text_paragraph("after")]),
        );
    }
    report.assert_clean();
}

/// Random runs of punctuation, for the triggers nobody listed.
#[test]
fn random_punctuation_survives() {
    const CHARS: &[&str] = &[
        " ",
        " ",
        "\t",
        "\n",
        "!",
        "\"",
        "#",
        "$",
        "%",
        "&",
        "'",
        "(",
        ")",
        "*",
        "+",
        ",",
        "-",
        ".",
        "/",
        ":",
        ";",
        "<",
        "=",
        ">",
        "?",
        "@",
        "[",
        "\\",
        "]",
        "^",
        "_",
        "`",
        "{",
        "|",
        "}",
        "~",
        "a",
        "b",
        "h",
        "n",
        "t",
        "p",
        "s",
        "0",
        "1",
        "é",
        "\u{a0}",
        "http://",
        "card",
        "status",
        "span",
        "paragraph",
        "localId",
        "align",
    ];
    const ROUNDS: usize = if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
    let mut report = Report::default();
    let mut rng = Rng(0x5851_f42d_4c95_7f2d);
    let places = line_places();
    for _ in 0..ROUNDS {
        let line = |rng: &mut Rng| {
            let count = 1 + rng.below(14);
            AdfNode::text(&(0..count).map(|_| *rng.pick(CHARS)).collect::<String>())
        };
        let mut content = vec![line(&mut rng)];
        if rng.below(3) == 0 {
            content.extend([AdfNode::hard_break(), line(&mut rng)]);
        }
        let choice = rng.below(places.len() + 3);
        if let Some((name, place)) = places.get(choice) {
            report.check(name, &document(place(content)));
        } else if choice == places.len() {
            content.truncate(1);
            report.check(
                "pipe table",
                &document(vec![pipe_table(content), text_paragraph("after")]),
            );
        } else {
            report.check(
                "paragraph",
                &document(vec![AdfNode::paragraph(content), text_paragraph("after")]),
            );
        }
    }
    report.assert_clean();
}

// ── Spans, links and directive text ─────────────────────────────────

/// Text that can end, or seem to be, the construct it is written inside.
const SPAN_TEXTS: &[&str] = &[
    "word",
    " ",
    " x ",
    "é",
    "[0, 1)",
    "item 12] in the list",
    "1] item",
    "A] B",
    "[",
    "]",
    "[]",
    "][",
    "[[",
    "]]",
    "[x]",
    "[a](b)",
    "](",
    "]{",
    "(",
    ")",
    "a)b",
    "{x}",
    "{",
    "}",
    "[x]{underline}",
    "`",
    "``",
    "a`b",
    "[`]`",
    "\\",
    "\\]",
    "\\[",
    "\\\\",
    "\\n",
    "\n",
    "*",
    "**",
    "_",
    "__",
    "a_b",
    "~",
    "~~",
    "|",
    "!",
    "![",
    "\"",
    "'",
    ":",
    ":x:",
    "::",
    ":::",
    ":status[x]",
    ":span[",
    "http://example.com/a_(b)",
    "https://x]y",
    "# x",
    "- x",
    "1. x",
    "> x",
    "---",
    "{localId=a}",
    " {localId=a}",
];

/// Link destinations with the characters a destination, or what surrounds it,
/// gives a meaning to.
const URLS: &[&str] = &[
    "https://example.com",
    "https://example.com/a_(b)",
    "https://example.com/a)b",
    "https://example.com/a(b",
    "https://example.com/)(",
    "a)",
    "(",
    "x*y",
    "x**y*",
    "a_b",
    "_a_",
    "x~~y",
    "a~",
    "x]y",
    "x[y",
    "http://x/[id]",
    "a](b",
    "a]{underline}",
    "a`b",
    "``",
    "a\\b",
    "a\\)b",
    "a\\",
    "a\\\\b",
    "a b",
    "<x>",
    "a|b",
    "q?a=1&b=[2]",
    "{x}",
    "x {localId=1}",
    "a\"b'c",
    "http://x/:y:",
    "#a",
    "!",
];

fn tricky_text(rng: &mut Rng) -> String {
    let count = 1 + rng.below(3);
    (0..count).map(|_| *rng.pick(SPAN_TEXTS)).collect()
}

/// A random set of marks that can share a text node, in a random order.
fn random_marks(rng: &mut Rng) -> Vec<AdfMark> {
    let mut available: Vec<AdfMark> = vec![
        AdfMark::strong(),
        AdfMark::em(),
        AdfMark::strike(),
        AdfMark::underline(),
        AdfMark::subsup(if rng.below(2) == 0 { "sub" } else { "sup" }),
        AdfMark::text_color("#ff5630"),
        AdfMark::background_color("#deebff"),
        AdfMark::link(rng.pick(URLS)),
        AdfMark::annotation("id-1", "inlineComment"),
        AdfMark::annotation("id-2", "inlineComment"),
    ];
    let count = rng.below(5);
    (0..count)
        .map(|_| {
            let at = rng.below(available.len());
            available.swap_remove(at)
        })
        .collect()
}

/// A text node with random marks.  Inline code goes with links and annotations
/// only, and JFM reads its mark as the innermost.
fn random_text_node(rng: &mut Rng) -> AdfNode {
    let text = tricky_text(rng);
    let mut marks = random_marks(rng);
    if rng.below(6) == 0 && !text.contains(['\n', '\r']) {
        marks.retain(|m| m.mark_type == "link" || m.mark_type == "annotation");
        marks.push(AdfMark::code());
    }
    AdfNode::text_with_marks(&text, marks)
}

/// A non-text inline node whose text or address is awkward, which may carry a
/// comment.
fn random_inline_node(rng: &mut Rng) -> AdfNode {
    let text = tricky_text(rng);
    let mut node = match rng.below(6) {
        0 => AdfNode::status(&text, "green"),
        1 => AdfNode::mention("id-1", &text),
        2 => AdfNode::placeholder(&text),
        3 => AdfNode::inline_card(rng.pick(URLS)),
        4 => AdfNode::date("1700000000000"),
        _ => AdfNode::emoji(":smile:"),
    };
    if rng.below(2) == 0 {
        node.marks = Some(vec![AdfMark::annotation("id-3", "inlineComment")]);
    }
    node
}

/// Up to five inline nodes.
fn random_run(rng: &mut Rng) -> Vec<AdfNode> {
    let count = 1 + rng.below(5);
    join_runs(
        (0..count)
            .map(|_| match rng.below(8) {
                0 => random_inline_node(rng),
                1 => AdfNode::hard_break(),
                _ => random_text_node(rng),
            })
            .collect(),
    )
}

/// Joins plain texts, and like code spans, that sit side by side: Atlassian
/// stores each pair as one.
fn join_runs(nodes: Vec<AdfNode>) -> Vec<AdfNode> {
    let mut run: Vec<AdfNode> = Vec::new();
    for node in nodes {
        let one_run = |a: &AdfNode, b: &AdfNode| {
            let is_code = |n: &AdfNode| n.marks.iter().flatten().any(|m| m.mark_type == "code");
            a.node_type == "text"
                && b.node_type == "text"
                && a.marks == b.marks
                && (a.marks.is_none() || is_code(a))
        };
        match run.last_mut() {
            Some(last) if one_run(last, &node) => {
                let more = node.text.unwrap();
                last.text.as_mut().unwrap().push_str(&more);
            }
            _ => run.push(node),
        }
    }
    run
}

#[test]
fn adjacent_and_overlapping_spans_survive() {
    const ROUNDS: usize = if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
    let mut report = Report::default();
    let mut rng = Rng(0x6c62_272e_07bb_0142);
    let places = line_places();
    for _ in 0..ROUNDS {
        let mut run = random_run(&mut rng);
        let choice = rng.below(places.len() + 4);
        match places.get(choice) {
            // Headings take no code, and captions and tasks are covered too.
            Some((name, place)) => {
                if *name == "heading" {
                    run.retain(|n| !n.marks.iter().flatten().any(|m| m.mark_type == "code"));
                    run = join_runs(run);
                }
                if !run.is_empty() {
                    report.check(name, &document(place(run)));
                }
            }
            None if choice == places.len() => {
                run.retain(|n| n.node_type != "hardBreak");
                run = join_runs(run);
                if !run.is_empty() {
                    report.check(
                        "pipe table",
                        &document(vec![pipe_table(run), text_paragraph("after")]),
                    );
                }
            }
            None => report.check(
                "paragraph",
                &document(vec![AdfNode::paragraph(run), text_paragraph("after")]),
            ),
        }
    }
    report.assert_clean();
}

/// Text that reads like an image a caption cannot hold, in every span and
/// directive of a caption: only what the conversion reads as an image there is
/// replaced by its alt text (rust-works/jiraiya#947).
#[test]
fn image_shaped_text_survives_in_captions() {
    let images = [
        "![a](b)",
        "![a](b.png)",
        "![a](attachment:b.png)",
        "![a](){type=file id=1}",
        "![](b)",
    ];
    let wrappers = [
        None,
        Some(AdfMark::underline()),
        Some(AdfMark::annotation("id-1", "inlineComment")),
        Some(AdfMark::text_color("#ff5630")),
        Some(AdfMark::background_color("#deebff")),
        Some(AdfMark::subsup("sup")),
        Some(AdfMark::link("https://example.com")),
        Some(AdfMark::strong()),
        Some(AdfMark::em()),
        Some(AdfMark::strike()),
    ];
    let places = line_places();
    let mut report = Report::default();
    for image in images {
        let texts = [
            image.to_string(),
            format!("see {image} here"),
            format!("``{image}"),
            format!("\\{image}"),
            format!("[{image}]"),
            format!("{image}]{{underline}}"),
        ];
        for text in &texts {
            let mut runs: Vec<Vec<AdfNode>> = wrappers
                .iter()
                .map(|mark| {
                    let marks = mark.iter().cloned().collect::<Vec<_>>();
                    if marks.is_empty() {
                        vec![AdfNode::text(text)]
                    } else {
                        vec![AdfNode::text_with_marks(text, marks)]
                    }
                })
                .collect();
            runs.push(vec![AdfNode::text_with_marks(text, vec![AdfMark::code()])]);
            for mut node in [
                AdfNode::mention("id-1", text),
                AdfNode::placeholder(text),
                AdfNode::status(text, "green"),
            ] {
                runs.push(vec![node.clone(), AdfNode::text(" x] ")]);
                node.marks = Some(vec![AdfMark::annotation("id-3", "inlineComment")]);
                runs.push(vec![AdfNode::text("[ "), node]);
            }
            for run in runs {
                for (name, place) in places.iter().filter(|(n, _)| n.starts_with("caption")) {
                    report.check(name, &document(place(run.clone())));
                }
            }
        }
    }
    report.assert_clean();
}

/// Every awkward text under every wrapper and in every directive.
#[test]
fn awkward_text_survives_in_every_span_and_directive() {
    let wrappers = [
        AdfMark::underline(),
        AdfMark::annotation("id-1", "inlineComment"),
        AdfMark::text_color("#ff5630"),
        AdfMark::background_color("#deebff"),
        AdfMark::subsup("sup"),
        AdfMark::link("https://example.com"),
        AdfMark::strong(),
        AdfMark::em(),
        AdfMark::strike(),
    ];
    let mut report = Report::default();
    for first in SPAN_TEXTS {
        for second in SPAN_TEXTS {
            let text = format!("{first}{second}");
            for mark in &wrappers {
                let node = AdfNode::text_with_marks(&text, vec![mark.clone()]);
                // With a neighbour of the same kind on both sides.
                let around = AdfNode::text_with_marks("n", vec![mark.clone()]);
                let content = vec![around.clone(), node, around];
                report.check("paragraph", &document(vec![AdfNode::paragraph(content)]));
            }
            for mut node in [
                AdfNode::status(&text, "green"),
                AdfNode::mention("id-1", &text),
                AdfNode::placeholder(&text),
            ] {
                let content = vec![node.clone(), AdfNode::text(" x] ")];
                report.check("directive", &document(vec![AdfNode::paragraph(content)]));
                node.marks = Some(vec![AdfMark::annotation("id-3", "inlineComment")]);
                let content = vec![AdfNode::text("[ "), node];
                report.check("commented", &document(vec![AdfNode::paragraph(content)]));
            }
        }
    }
    report.assert_clean();
}

/// Every awkward address wherever an address is written.
#[test]
fn awkward_urls_survive() {
    let mut report = Report::default();
    let outer = [
        None,
        Some(AdfMark::strong()),
        Some(AdfMark::em()),
        Some(AdfMark::strike()),
        Some(AdfMark::underline()),
        Some(AdfMark::annotation("id-1", "inlineComment")),
        Some(AdfMark::text_color("#ff5630")),
    ];
    for url in URLS {
        for first in &outer {
            for second in &outer {
                for text in ["a", "[", "a_*~"] {
                    let link = AdfMark::link(url);
                    let marks: Vec<AdfMark> = first
                        .iter()
                        .chain([&link])
                        .chain(second.iter().filter(|m| Some(*m) != first.as_ref()))
                        .cloned()
                        .collect();
                    let content = vec![
                        AdfNode::text("[x "),
                        AdfNode::text_with_marks(text, marks),
                        AdfNode::text(" y](z) `* _ ~~"),
                    ];
                    check_inline(&mut report, &content);
                }
            }
        }
        for node in [
            AdfNode::block_card(url),
            AdfNode::embed_card(url, Some("center"), None, None),
            AdfNode::media_single(url, None),
        ] {
            for (name, place) in block_contexts() {
                let doc = document(place(node.clone()));
                // Cards are not allowed everywhere, in list items for one.
                if validate_document(&doc).is_empty() {
                    report.check(name, &doc);
                }
            }
        }
        check_inline(&mut report, &[AdfNode::inline_card(url)]);
    }
    report.assert_clean();
}

// ── Blocks beside other blocks ──────────────────────────────────────

/// Blocks that can be a list item's, with what belongs to each (issue #62).
fn neighbouring_blocks() -> Vec<AdfNode> {
    let item = |text: &str| AdfNode::list_item(vec![text_paragraph(text)]);
    let mut identified = AdfNode::list_item(vec![text_paragraph("y")]);
    identified.attrs = Some(json!({"localId": "inner"}));
    let mut outer = AdfNode::list_item(vec![
        AdfNode::bullet_list(vec![identified.clone(), item("z")]),
        text_paragraph("then"),
    ]);
    outer.attrs = Some(json!({"localId": "outer"}));
    let mut unidentified_inner = AdfNode::list_item(vec![AdfNode::bullet_list(vec![item("y")])]);
    unidentified_inner.attrs = Some(json!({"localId": "outer"}));
    vec![
        captioned_image(vec![AdfNode::text("c")]),
        captioned_image(vec![
            AdfNode::text("- c"),
            AdfNode::hard_break(),
            AdfNode::text(":::"),
        ]),
        AdfNode::media_single("https://example.com/a.png", Some("alt")),
        AdfNode::extension("com.example", "macro", Some(json!({"a": "b {c}"}))),
        AdfNode::code_block(Some("text"), "- x\n:::"),
        AdfNode::bullet_list(vec![item("x"), item("- y")]),
        AdfNode::bullet_list(vec![identified.clone()]),
        AdfNode::bullet_list(vec![outer]),
        AdfNode::bullet_list(vec![unidentified_inner]),
        AdfNode::ordered_list(vec![item("x"), item("y")], Some(5)),
        AdfNode::ordered_list(vec![identified], Some(1)),
        AdfNode::task_list(vec![AdfNode::task_item("TODO", vec![AdfNode::text("t")])]),
    ]
}

#[test]
fn blocks_beside_other_blocks_survive_everywhere() {
    let mut report = Report::default();
    for block in neighbouring_blocks() {
        // Directly after a paragraph that ends in a hardBreak.
        let broken = AdfNode::paragraph(vec![AdfNode::text("broken"), AdfNode::hard_break()]);
        for content in [
            vec![block.clone()],
            vec![broken, block.clone()],
            vec![text_paragraph("p"), block, text_paragraph("q")],
        ] {
            for node in &content {
                for (name, place) in block_contexts() {
                    let doc = document(place(node.clone()));
                    if validate_nesting(&doc) {
                        report.check(name, &doc);
                    }
                }
            }
            for doc in [
                document(content.clone()),
                document(vec![AdfNode::blockquote(content.clone())]),
                document(vec![AdfNode::bullet_list(vec![AdfNode::list_item(
                    content,
                )])]),
            ] {
                if validate_nesting(&doc) {
                    report.check("together", &doc);
                }
            }
        }
    }
    report.assert_clean();
}

/// Text that would start a block on a list item's marker line stays text.
#[test]
fn block_shaped_text_on_a_marker_line_stays_text() {
    let texts = [
        "- x",
        "* x",
        "+ x",
        "1. x",
        " - x",
        "- - x",
        "- ",
        "-",
        "- -",
        "{localId=a} - x",
        "{paraLocalId=a} 1. x",
        "{localId=a}",
        "::extension{type=a key=b}",
        "::paragraph",
        "::paragraph[x]",
        "::embed[u]",
        "::card[https://example.com]",
        ":::panel{type=info}",
        ":::decisions",
        ":::",
        ":::caption",
        "![a](b)",
    ];
    let mut report = Report::default();
    for text in texts {
        for local_id in [None, Some("l-1")] {
            let mut item = AdfNode::list_item(vec![text_paragraph(text)]);
            item.attrs = local_id.map(|id| json!({"localId": id}));
            let broken = AdfNode::list_item(vec![AdfNode::paragraph(vec![
                AdfNode::text("a"),
                AdfNode::hard_break(),
                AdfNode::text(text),
            ])]);
            report.check(
                text,
                &document(vec![
                    AdfNode::bullet_list(vec![item.clone(), broken.clone()]),
                    AdfNode::ordered_list(vec![item, broken], None),
                ]),
            );
        }
    }
    report.assert_clean();
}

// ── Decision lists ──────────────────────────────────────────────────

fn decision(state: &str, local_id: &str, content: Vec<AdfNode>) -> AdfNode {
    let mut item = AdfNode::decision_item(state, content);
    item.attrs.as_mut().unwrap()["localId"] = json!(local_id);
    if item.content.as_ref().is_some_and(Vec::is_empty) {
        item.content = None;
    }
    item
}

/// Every awkward text in a decision item, with and without attributes of its
/// own, and after a hardBreak (issue #10).
#[test]
fn decision_items_survive() {
    let awkward = [
        "{localId=x}",
        " {state=UNDECIDED}",
        "x {localId=x}",
        "x {state=x}",
        "x{localId=x}",
        "{}",
        "{",
        "}",
        ":::",
        "::card[https://example.com]",
        "- <> x",
        "![a](b)",
        "```",
        "~~~",
        "trailing\\",
        "trailing  ",
        " leading",
        "[a](b)",
        "two\nlines",
    ];
    let mut report = Report::default();
    for first in awkward {
        for second in awkward {
            for (state, local_id) in [("DECIDED", ""), ("UNDECIDED", "d-1"), ("", "a b")] {
                let items = vec![
                    decision(state, local_id, vec![AdfNode::text(first)]),
                    decision(
                        state,
                        local_id,
                        vec![
                            AdfNode::text(first),
                            AdfNode::hard_break(),
                            AdfNode::text(second),
                        ],
                    ),
                    decision(
                        state,
                        local_id,
                        vec![AdfNode::text(second), AdfNode::hard_break()],
                    ),
                    decision(state, local_id, Vec::new()),
                ];
                let mut list = AdfNode::decision_list(items);
                list.attrs.as_mut().unwrap()["localId"] = json!(local_id);
                let doc = document(vec![list, text_paragraph("after")]);
                report.check(&format!("{state} {first:?} {second:?}"), &doc);
            }
        }
    }
    for (name, place) in block_contexts() {
        let list = AdfNode::decision_list(vec![decision(
            "UNDECIDED",
            "d-1",
            vec![
                AdfNode::text("a"),
                AdfNode::hard_break(),
                AdfNode::status("s", "green"),
            ],
        )]);
        let doc = document(place(list));
        if validate_nesting(&doc) {
            report.check(name, &doc);
        }
    }
    report.assert_clean();
}

// ── Attribute values ────────────────────────────────────────────────

/// Values with every character an attribute value, or the syntax around it,
/// gives a meaning to.
const VALUES: &[&str] = &[
    "plain",
    " ",
    "a b",
    " padded ",
    "\"",
    "'",
    "a\"b'c",
    "John's page",
    "What does \"done\" mean?",
    "\\",
    "a\\",
    "\\n",
    "C:\\new\\\"x",
    "\\'",
    "\n",
    "a\nb",
    "\r\n",
    "a\r",
    "\t",
    "{",
    "}",
    "{x}",
    "a}b",
    "a{b",
    "[",
    "]",
    "a]b[",
    "[x](y)",
    "](",
    "]{",
    "`",
    "``a",
    "*",
    "**",
    "_",
    "__",
    "~",
    "~~",
    "|",
    "a|b",
    "=",
    "a=b",
    "x=\"y\"",
    "key='value'",
    "{localId=x}",
    " {localId=x}",
    "'}",
    "\"}",
    "\" x=\"",
    "' params='",
    ":x:",
    "::",
    ":::",
    "<>",
    "&",
    "é漢",
    "\u{a0}",
    "#",
    "(",
    ")",
    "a)b",
    ",",
    "100%",
    "http://x/a_b",
    "---",
    "a  ",
];

/// Whether ADF allows each node where `doc` has it.
fn validate_nesting(doc: &AdfDocument) -> bool {
    !validate_document(doc)
        .iter()
        .any(|violation| matches!(violation, AdfSchemaViolation::DisallowedChild { .. }))
}

fn node(value: serde_json::Value) -> AdfNode {
    serde_json::from_value(value).unwrap()
}

fn mark(value: serde_json::Value) -> AdfMark {
    serde_json::from_value(value).unwrap()
}

/// Every awkward value, and every pair of the single-character ones.
fn attribute_values() -> Vec<String> {
    let mut values: Vec<String> = VALUES.iter().map(|v| (*v).to_string()).collect();
    let short: Vec<&&str> = VALUES.iter().filter(|v| v.chars().count() == 1).collect();
    for first in &short {
        for second in &short {
            values.push(format!("a{first}{second}b"));
        }
    }
    values
}

/// Blocks with `v` in each of their string attributes.
fn blocks_with(v: &str) -> Vec<AdfNode> {
    let p = || json!({"type": "paragraph", "content": [{"type": "text", "text": "p"}]});
    let params = json!({"macroParams": {"title": {"value": v}, v: v}, "list": [v]});
    let extension = json!({"extensionType": v, "extensionKey": v, "layout": v,
        "parameters": params, "localId": "l-1"});
    let mut blocks = vec![
        json!({"type": "panel", "attrs": {"panelType": v}, "content": [p()]}),
        json!({"type": "panel", "attrs": {"panelType": "custom", "panelIcon": v, "panelColor": v},
            "content": [p()]}),
        json!({"type": "expand", "attrs": {"title": v}, "content": [p()]}),
        json!({"type": "expand", "attrs": {"title": v, "localId": v}, "parameters": params,
            "content": [p()]}),
        json!({"type": "extension", "attrs": extension}),
        json!({"type": "bodiedExtension", "attrs": extension, "content": [p()]}),
        json!({"type": "blockCard", "attrs": {"url": v, "layout": v}}),
        json!({"type": "embedCard", "attrs": {"url": v, "layout": v}}),
        json!({"type": "blockCard", "attrs": {"url": v, "layout": v, "width": 100.0,
            "localId": v, "datasource": {"id": v, "parameters": {v: v, "jql": v},
            "views": [{"type": "table", "properties": {"columns": [{"key": v}]}}]}}}),
        json!({"type": "blockCard", "attrs": {"datasource": {"id": v}, "width": 66}}),
        json!({"type": "blockCard", "attrs": {"data": {"@type": v, "name": v}}}),
        json!({"type": "embedCard", "attrs": {"url": v, "layout": v, "width": 66.67,
            "originalWidth": 640, "originalHeight": 360.0, "localId": v}}),
        // Attributes and types no card directive can hold.
        json!({"type": "blockCard", "attrs": {"url": v, "future": v}}),
        json!({"type": "blockCard", "attrs": {"url": v, "width": v}}),
        json!({"type": "embedCard", "attrs": {"layout": v, "url": 1}}),
        json!({"type": "mediaSingle", "attrs": {"layout": v, "widthType": v, "mode": v},
        "content": [
            {"type": "media", "attrs": {"type": "file", "id": v, "collection": v,
                "occurrenceKey": v, "alt": v, "localId": v},
                "marks": [{"type": "border", "attrs": {"color": v, "size": 2}}]},
            {"type": "caption", "attrs": {"localId": v}, "content": [{"type": "text", "text": "c"}]}
        ]}),
        json!({"type": "mediaSingle", "attrs": {"layout": v}, "content": [
            {"type": "media", "attrs": {"type": "external", "url": "https://example.com/a.png",
                "alt": v, "localId": v}}]}),
        json!({"type": "table", "attrs": {"layout": v, "localId": v}, "content": [
            {"type": "tableRow", "attrs": {"localId": v}, "content": [
                {"type": "tableHeader", "attrs": {"background": v, "localId": v},
                    "marks": [{"type": "border", "attrs": {"color": v, "size": 1}}],
                    "content": [p()]}]}]}),
        json!({"type": "table", "attrs": {"layout": v, "localId": v}, "content": [
            {"type": "tableRow", "content": [
                {"type": "tableHeader", "attrs": {"background": v}, "content": [p()]}]}]}),
        json!({"type": "paragraph", "attrs": {"localId": v},
            "content": [{"type": "text", "text": "x"}]}),
        json!({"type": "heading", "attrs": {"level": 2, "localId": v},
            "content": [{"type": "text", "text": "x"}]}),
        json!({"type": "paragraph", "attrs": {"localId": v}}),
        json!({"type": "paragraph", "attrs": {"localId": v},
            "marks": [{"type": "alignment", "attrs": {"align": v}},
                {"type": "fontSize", "attrs": {"fontSize": v}}],
            "content": [{"type": "text", "text": "x"}]}),
        json!({"type": "paragraph", "marks": [{"type": "indentation", "attrs": {"level": 2}}],
            "content": [{"type": "text", "text": "x"}, {"type": "hardBreak"}]}),
        json!({"type": "paragraph", "marks": [{"type": "fontSize", "attrs": {"fontSize": v}}]}),
        // Marks and attributes that nothing but JSON can hold.
        json!({"type": "paragraph", "marks": [{"type": "future", "attrs": {"a": v}}],
            "content": [{"type": "text", "text": "x"}]}),
        json!({"type": "panel", "attrs": {"panelType": "custom", "future": v}, "content": [p()]}),
        json!({"type": "codeBlock", "attrs": {"future": v},
            "content": [{"type": "text", "text": "x"}]}),
        json!({"type": "extension", "attrs": {"extensionType": "a", "extensionKey": v},
            "marks": [{"type": "fragment", "attrs": {"localId": v}}]}),
        // Attributes and marks of media, tables, code, panels and layouts.
        json!({"type": "panel", "attrs": {"panelType": "custom", "panelIcon": v,
            "panelIconId": v, "panelIconText": v, "panelColor": v, "localId": v},
            "content": [p()]}),
        json!({"type": "codeBlock", "attrs": {"language": "rust", "wrap": true,
            "hideLineNumbers": false, "uniqueId": v, "localId": v},
            "marks": [{"type": "breakout", "attrs": {"mode": v, "width": 900.0}}],
            "content": [{"type": "text", "text": "{wrap=true}"}]}),
        json!({"type": "extension", "attrs": {"extensionType": v, "extensionKey": v, "text": v}}),
        json!({"type": "layoutSection", "attrs": {"localId": v},
            "marks": [{"type": "breakout", "attrs": {"mode": v}}], "content": [
            {"type": "layoutColumn", "attrs": {"width": 33.33, "valign": v, "localId": v},
                "content": [p()]},
            {"type": "layoutColumn", "attrs": {"width": 66, "valign": "bottom"},
                "content": [p()]}]}),
        json!({"type": "mediaSingle", "attrs": {"layout": v, "width": 200, "widthType": "pixel",
            "localId": v}, "marks": [{"type": "link", "attrs": {"href": v}}], "content": [
            {"type": "media", "attrs": {"type": "external", "url": "https://example.com/a.png",
                "width": 32, "height": 16.5, "alt": v, "localId": v},
                "marks": [{"type": "annotation", "attrs": {"id": v, "annotationType": v}},
                    {"type": "link", "attrs": {"href": v}},
                    {"type": "annotation", "attrs": {"id": "b", "annotationType": v}},
                    {"type": "border", "attrs": {"color": v, "size": 2.0}}]},
            {"type": "caption"}]}),
        json!({"type": "mediaSingle", "attrs": {"layout": v}, "content": [
            {"type": "media", "attrs": {"type": "file", "id": v, "collection": v,
                "width": 10.5, "height": 20},
                "marks": [{"type": "link", "attrs": {"href": v}},
                    {"type": "annotation", "attrs": {"id": v, "annotationType": v}}]}]}),
        json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
            {"type": "media", "attrs": {"type": "link", "id": v, "collection": v}}]}),
        json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
            {"type": "media", "attrs": {"type": "file", "id": v, "collection": v},
                "marks": [{"type": "link", "attrs": {"href": v, "title": v}}]}]}),
        json!({"type": "table", "attrs": {"displayMode": v, "width": 760.0, "localId": v},
            "marks": [{"type": "fragment", "attrs": {"localId": v, "name": v}}], "content": [
            {"type": "tableRow", "content": [
                {"type": "tableHeader", "attrs": {"valign": v}, "content": [p()]},
                {"type": "tableHeader", "content": [{"type": "paragraph",
                    "marks": [{"type": "alignment", "attrs": {"align": "end"}}],
                    "content": [{"type": "text", "text": "h"}]}]}]},
            {"type": "tableRow", "attrs": {"localId": v}, "content": [
                {"type": "tableCell", "attrs": {"valign": v, "localId": v, "colspan": 1.0},
                    "content": [{"type": "paragraph",
                        "marks": [{"type": "alignment", "attrs": {"align": "end"}}],
                        "content": [{"type": "text", "text": "r"}]}]},
                {"type": "tableCell", "content": [p()]}]}]}),
        json!({"type": "table", "attrs": {"displayMode": "fixed"},
            "marks": [{"type": "fragment", "attrs": {"localId": v}}], "content": [
            {"type": "tableRow", "content": [
                {"type": "tableHeader", "content": [p()]},
                {"type": "tableHeader", "attrs": {"localId": v}, "content": [p()]}]},
            {"type": "tableRow", "content": [
                {"type": "tableCell", "content": [p()]},
                {"type": "tableCell", "content": [{"type": "paragraph",
                    "marks": [{"type": "alignment", "attrs": {"align": "center"}}],
                    "content": [{"type": "text", "text": "c"}]}]}]}]}),
        // A first row that is not all headers.
        json!({"type": "table", "content": [
            {"type": "tableRow", "content": [
                {"type": "tableHeader", "content": [p()]},
                {"type": "tableCell", "attrs": {"background": v}, "content": [p()]}]},
            {"type": "tableRow", "content": [{"type": "tableCell", "content": [p()]}]}]}),
        // A list item whose first paragraph has marks.
        json!({"type": "bulletList", "content": [
            {"type": "listItem", "attrs": {"localId": v}, "content": [
                {"type": "paragraph", "attrs": {"localId": v},
                    "marks": [{"type": "fontSize", "attrs": {"fontSize": v}}],
                    "content": [{"type": "text", "text": "x"}, {"type": "hardBreak"}]},
                {"type": "bulletList", "content": [
                    {"type": "listItem", "content": [p()]}]}]},
            {"type": "listItem", "content": [
                {"type": "paragraph", "marks": [{"type": "alignment", "attrs": {"align": v}}],
                    "content": [{"type": "text", "text": "x"}, {"type": "hardBreak"}]},
                p()]}]}),
        json!({"type": "paragraph", "content": [{"type": "text", "text": "x"}],
            "marks": [{"type": "alignment", "attrs": {"align": v}}]}),
        json!({"type": "codeBlock", "attrs": {"localId": v},
            "content": [{"type": "text", "text": "x"}]}),
        json!({"type": "bulletList", "content": [
            {"type": "listItem", "attrs": {"localId": v}, "content": [
                {"type": "paragraph", "attrs": {"localId": v},
                    "content": [{"type": "text", "text": "x"}]}]},
            {"type": "listItem", "attrs": {"localId": v}, "content": [p()]}]}),
        json!({"type": "taskList", "attrs": {"localId": v}, "content": [
            {"type": "taskItem", "attrs": {"localId": v, "state": "TODO"},
                "content": [{"type": "text", "text": "x"}]}]}),
    ];
    if v.is_empty() {
        blocks.clear();
    }
    blocks.into_iter().map(node).collect()
}

/// Inline nodes with `v` in each of their string attributes.
fn inline_nodes_with(v: &str) -> Vec<AdfNode> {
    let comment = json!({"type": "annotation",
        "attrs": {"id": v, "annotationType": v}});
    let mut nodes: Vec<AdfNode> = [
        json!({"type": "status", "attrs": {"text": v, "color": v, "style": v, "localId": v}}),
        json!({"type": "mention", "attrs": {"id": v, "text": v, "userType": v, "accessLevel": v,
            "localId": v}}),
        json!({"type": "date", "attrs": {"timestamp": v, "localId": v}}),
        json!({"type": "placeholder", "attrs": {"text": v}}),
        json!({"type": "placeholder", "attrs": {"text": v, "localId": v}}),
        json!({"type": "status", "attrs": {"text": v, "color": v}}),
        json!({"type": "status", "attrs": {"text": v, "color": v},
            "marks": [{"type": "link", "attrs": {"href": v}}]}),
        json!({"type": "mediaInline", "attrs": {"type": v, "id": v, "collection": v,
            "occurrenceKey": v, "width": 10.5, "height": 20, "data": {"a": v}}}),
        json!({"type": "mediaInline", "attrs": {"type": "file", "id": v, "collection": v},
            "marks": [{"type": "link", "attrs": {"href": v}},
                {"type": "border", "attrs": {"color": v, "size": 1}}]}),
        json!({"type": "mediaInline", "attrs": {"id": v, "future": v}}),
        json!({"type": "hardBreak",
            "marks": [{"type": "annotation", "attrs": {"id": v, "annotationType": v}}]}),
        json!({"type": "emoji", "attrs": {"shortName": v, "id": v, "text": v, "localId": v}}),
        json!({"type": "emoji", "attrs": {"shortName": format!(":{v}:")}}),
        json!({"type": "inlineCard", "attrs": {"url": v, "localId": v}}),
        json!({"type": "inlineCard", "attrs": {"data": {"name": v, v: [v]}, "localId": v}}),
        json!({"type": "inlineCard", "attrs": {"url": v, "data": {"name": v}}}),
        json!({"type": "inlineCard", "attrs": {"url": v, "future": v}}),
        json!({"type": "mediaInline", "attrs": {"type": v, "id": v, "collection": v, "url": v,
            "alt": v, "localId": v}}),
    ]
    .into_iter()
    .map(node)
    .collect();
    nodes.push(AdfNode::inline_extension(v, v, Some(v)));
    nodes.push(node(
        json!({"type": "inlineExtension", "attrs": {"extensionType": v,
        "extensionKey": v, "text": v, "localId": v,
        "parameters": {"macroParams": {v: {"value": v}}, "list": [v]}}}),
    ));
    nodes.push(node(
        json!({"type": "inlineExtension", "attrs": {"extensionType": v,
        "extensionKey": v, "future": v}}),
    ));
    // The same, carrying a comment whose attributes are as awkward.
    let commented: Vec<AdfNode> = nodes
        .iter()
        .map(|n| {
            let mut n = n.clone();
            n.marks = Some(vec![mark(comment.clone())]);
            n
        })
        .collect();
    nodes.extend(commented);
    // Text under marks with attributes, alone and inside emphasis.
    let coloured = json!({"type": "textColor", "attrs": {"color": v}});
    let background = json!({"type": "backgroundColor", "attrs": {"color": v}});
    let outer = [
        None,
        Some(AdfMark::strong()),
        Some(AdfMark::em()),
        Some(AdfMark::strike()),
        Some(AdfMark::underline()),
        Some(AdfMark::link("https://example.com")),
    ];
    for marked in [&comment, &coloured, &background] {
        for around in &outer {
            let marks: Vec<AdfMark> = around
                .iter()
                .cloned()
                .chain([mark(marked.clone())])
                .collect();
            nodes.push(AdfNode::text_with_marks("m", marks));
        }
        // Between two kinds of emphasis, the second of which uses `_`.
        let marks = vec![
            AdfMark::em(),
            mark(marked.clone()),
            AdfMark::strong(),
            mark(background.clone()),
        ];
        nodes.push(AdfNode::text_with_marks("m", marks));
    }
    nodes
}

#[test]
fn block_attribute_values_survive() {
    let mut report = Report::default();
    for v in attribute_values() {
        for block in blocks_with(&v) {
            let label = format!("{} {v:?}", block.node_type);
            report.check(&label, &document(vec![block, text_paragraph("after")]));
        }
    }
    // Everywhere, for the values on their own.
    for v in VALUES {
        for block in blocks_with(v) {
            for (name, place) in block_contexts() {
                let doc = document(place(block.clone()));
                if validate_nesting(&doc) {
                    report.check(&format!("{name} {v:?}"), &doc);
                }
            }
        }
    }
    report.assert_clean();
}

#[test]
fn inline_attribute_values_survive() {
    let mut report = Report::default();
    for v in attribute_values() {
        for inline in inline_nodes_with(&v) {
            for content in [
                vec![inline.clone()],
                vec![
                    AdfNode::text("[a `"),
                    inline.clone(),
                    AdfNode::text("* ]{x}"),
                ],
                // Written between brackets, for its leading space.
                vec![AdfNode::text(" "), inline.clone()],
                vec![inline.clone(), inline.clone()],
            ] {
                report.check(
                    &format!("{} {v:?}", inline.node_type),
                    &document(vec![AdfNode::paragraph(content)]),
                );
            }
        }
    }
    for v in VALUES {
        for inline in inline_nodes_with(v) {
            let content = vec![AdfNode::text("a "), inline];
            for (name, place) in line_places() {
                report.check(&format!("{name} {v:?}"), &document(place(content.clone())));
            }
            report.check(
                &format!("pipe table {v:?}"),
                &document(vec![pipe_table(content), text_paragraph("after")]),
            );
        }
    }
    report.assert_clean();
}

/// Random values, in random blocks and inline nodes.
#[test]
fn random_attribute_values_survive() {
    const ROUNDS: usize = if cfg!(debug_assertions) {
        1_000
    } else {
        20_000
    };
    let mut report = Report::default();
    let mut rng = Rng(0x8f3d_91c2_5a6b_e407);
    for _ in 0..ROUNDS {
        let count = 1 + rng.below(4);
        let value: String = (0..count).map(|_| *rng.pick(VALUES)).collect();
        let block = rng.pick(&blocks_with(&value)).clone();
        report.check(
            &format!("{} {value:?}", block.node_type),
            &document(vec![block, text_paragraph("after")]),
        );
        let inline = inline_nodes_with(&value);
        let content = vec![
            AdfNode::text(if rng.below(2) == 0 { "a " } else { " " }),
            rng.pick(&inline).clone(),
            rng.pick(&inline).clone(),
        ];
        let content = join_runs(content);
        report.check(
            &format!("inline {value:?}"),
            &document(vec![AdfNode::paragraph(content)]),
        );
    }
    report.assert_clean();
}

#[test]
fn empty_attribute_values_survive() {
    let blocks = [
        json!({"type": "expand", "attrs": {"title": ""},
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "p"}]}]}),
        json!({"type": "panel", "attrs": {"panelType": "custom", "panelIcon": "", "panelColor": ""},
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "p"}]}]}),
        json!({"type": "extension", "attrs": {"extensionType": "", "extensionKey": "",
            "parameters": {"": ""}}}),
    ];
    let mut report = Report::default();
    for block in blocks {
        report.check("block", &document(vec![node(block)]));
    }
    let inline = [
        json!({"type": "status", "attrs": {"text": "", "color": ""}}),
        json!({"type": "mention", "attrs": {"id": "", "text": "", "userType": "",
            "accessLevel": ""}}),
    ];
    for inline in inline {
        let content = vec![node(inline), AdfNode::text(" x")];
        report.check("inline", &document(vec![AdfNode::paragraph(content)]));
    }
    report.assert_clean();
}

// ── Lists beside lists, and leading rules ───────────────────────────

/// `first` followed by `second` twice.
fn three(first: &AdfNode, second: &AdfNode) -> [AdfNode; 3] {
    [first.clone(), second.clone(), second.clone()]
}

/// Two lists side by side stay two, whether or not a blank line comes between
/// them where they are written (issue #74).
#[test]
fn adjacent_lists_stay_apart_everywhere() {
    let item = |text: &str| AdfNode::list_item(vec![text_paragraph(text)]);
    let lists = || {
        let mut lists = vec![
            AdfNode::bullet_list(vec![item("b")]),
            AdfNode::task_list(vec![AdfNode::task_item("TODO", vec![AdfNode::text("t")])]),
        ];
        for order in [None, Some(0), Some(1), Some(2), Some(5)] {
            lists.push(AdfNode::ordered_list(vec![item("o")], order));
        }
        lists
    };
    let mut report = Report::default();
    for first in lists() {
        for second in lists() {
            let pair = three(&first, &second);
            for (name, place) in block_contexts() {
                // A context holds one block, so the pair goes in a blockquote
                // and in a list item here.
                let quoted = AdfNode::blockquote(pair.to_vec());
                let listed = AdfNode::bullet_list(vec![AdfNode::list_item(pair.to_vec())]);
                let mut after_text = vec![text_paragraph("p")];
                after_text.extend(pair.clone());
                let listed_after = AdfNode::bullet_list(vec![AdfNode::list_item(after_text)]);
                for node in [quoted, listed, listed_after] {
                    let doc = document(place(node));
                    if validate_nesting(&doc) {
                        report.check(name, &doc);
                    }
                }
            }
            report.check("top level", &document(pair.to_vec()));
        }
    }
    report.assert_clean();
}

#[test]
fn adjacent_nested_task_lists_stay_apart() {
    let task = |text: &str| AdfNode::task_item("TODO", vec![AdfNode::text(text)]);
    let nested = |text: &str| AdfNode::task_list(vec![task(text)]);
    let mut report = Report::default();
    for content in [
        vec![task("top"), nested("a"), nested("b")],
        vec![
            task("top"),
            nested("a"),
            nested("b"),
            task("next"),
            nested("c"),
        ],
        vec![
            task("top"),
            AdfNode::task_list(vec![task("a"), nested("deeper"), nested("deeper too")]),
            nested("b"),
        ],
    ] {
        report.check("task list", &document(vec![AdfNode::task_list(content)]));
    }
    report.assert_clean();
}

/// A table directly under a paragraph stays a table (issue #74).
#[test]
fn a_table_under_a_paragraph_survives_everywhere() {
    let table = pipe_table(vec![AdfNode::text("x")]);
    let content = vec![text_paragraph("p"), table.clone(), text_paragraph("q")];
    let mut report = Report::default();
    for doc in [
        document(vec![AdfNode::blockquote(content.clone())]),
        document(vec![AdfNode::bullet_list(vec![AdfNode::list_item(
            content,
        )])]),
        document(vec![AdfNode::paragraph(vec![
            AdfNode::text("a"),
            AdfNode::hard_break(),
            AdfNode::text("| b |"),
            AdfNode::hard_break(),
            AdfNode::text("|---|"),
        ])]),
    ] {
        report.check("document", &doc);
    }
    for (name, place) in block_contexts() {
        let doc = document(place(table.clone()));
        // Tables are not allowed everywhere, in list items for one.
        if validate_nesting(&doc) {
            report.check(name, &doc);
        }
    }
    report.assert_clean();
}

/// Blocks that look like frontmatter when written with `---` are not lost
/// (issue #74).
#[test]
fn a_document_starting_with_a_rule_is_not_frontmatter() {
    let line = |text: &str| {
        // What a paragraph of this text is written as has to stay a paragraph.
        AdfNode::paragraph(vec![AdfNode::text(text)])
    };
    let empty_list = AdfNode::bullet_list(Vec::new());
    let mut identified = AdfNode::rule();
    identified.attrs = Some(json!({"localId": "r-1"}));
    for text in [
        "type: jira",
        "type: confluence",
        "type: 'jira'",
        "instance: https://example.atlassian.net",
        "summary: x",
    ] {
        for doc in [
            document(vec![
                AdfNode::rule(),
                line(text),
                AdfNode::rule(),
                line("body"),
            ]),
            document(vec![AdfNode::rule(), line(text)]),
            document(vec![identified.clone(), line(text), AdfNode::rule()]),
        ] {
            assert_eq!(round_trip_difference(&doc), None);
            let jfm = adf_to_markdown(&doc).unwrap();
            // What a surface that takes a body alone would send.
            let sent = body_to_validated_adf(&jfm).unwrap();
            assert_eq!(sent.content, doc.content, "{jfm:?}");
        }
        // Blank lines ahead of the rule do not count.
        let doc = document(vec![empty_list.clone(), AdfNode::rule(), line(text)]);
        let jfm = adf_to_markdown(&doc).unwrap();
        assert_eq!(jfm.trim_start().lines().next(), Some("***"), "{jfm:?}");
    }
}

// ── What JFM has no syntax for ──────────────────────────────────────

/// A link keeps what Jira stores beside its destination, and text keeps marks
/// JFM does not write (issue #74).
#[test]
fn text_marks_without_syntax_survive_everywhere() {
    let link = |attrs: serde_json::Value| mark(json!({"type": "link", "attrs": attrs}));
    let marks = [
        link(json!({"href": "https://example.com", "title": "a ] [ title"})),
        link(json!({"href": "https://example.com", "title": ""})),
        link(
            json!({"href": "https://example.com", "id": "i", "collection": "c",
            "occurrenceKey": "k"}),
        ),
        mark(json!({"type": "dataConsumer", "attrs": {"sources": ["a[", "{b}"]}})),
        mark(json!({"type": "fragment", "attrs": {"localId": "f", "name": "`n` | *x*"}})),
        mark(json!({"type": "unsupportedMark", "attrs": {"originalValue": {"type": "x"}}})),
    ];
    let mut report = Report::default();
    for unwritable in marks {
        for extra in [None, Some(AdfMark::strong()), Some(AdfMark::underline())] {
            let marks: Vec<AdfMark> = extra.into_iter().chain([unwritable.clone()]).collect();
            let node = AdfNode::text_with_marks("a|b ] `c` *d* http://x", marks);
            let around = AdfNode::text_with_marks("n", vec![AdfMark::em()]);
            check_inline(&mut report, &[around.clone(), node.clone(), around]);
            check_inline(&mut report, &[AdfNode::text(":"), node.clone()]);
            report.check(
                "pipe table",
                &document(vec![pipe_table(vec![node.clone()])]),
            );
            // A paragraph written between brackets.
            let spaced = vec![AdfNode::text(" "), node];
            report.check("spaced", &document(vec![AdfNode::paragraph(spaced)]));
        }
    }
    report.assert_clean();
}

/// A `hardBreak`'s id and a mention without text come back as they were
/// (issue #74).
#[test]
fn line_break_ids_and_mentions_without_text_survive_everywhere() {
    let nodes = [
        json!({"type": "hardBreak", "attrs": {"localId": "hb-1"}}),
        json!({"type": "hardBreak", "attrs": {"localId": "hb-1", "text": "\n"}}),
        json!({"type": "mention", "attrs": {"id": "abc"}}),
        json!({"type": "mention", "attrs": {"id": "abc", "text": ""}}),
        json!({"type": "mention", "attrs": {"id": "abc", "localId": "m-1",
            "accessLevel": ""}}),
    ];
    let mut report = Report::default();
    for value in nodes {
        let inline = node(value);
        let content = [AdfNode::text("a"), inline.clone(), AdfNode::text("b")];
        check_inline(&mut report, &content);
        check_inline(&mut report, &[AdfNode::text("a"), inline]);
    }
    report.assert_clean();
}

/// Text ending `!` before a link keeps its `!`, which would otherwise make an
/// image of the link (issue #74).
#[test]
fn an_exclamation_mark_before_a_link_survives_everywhere() {
    let url = "https://example.com";
    let link = |text: &str| AdfNode::text_with_marks(text, vec![AdfMark::link(url)]);
    let bold = |text: &str| AdfNode::text_with_marks(text, vec![AdfMark::strong()]);
    let mut report = Report::default();
    for text in [
        "!",
        "wow!",
        "!!",
        "\\!",
        "![",
        "![a](b)",
        "x ![a](https://example.com)",
    ] {
        for next in [link("a"), link(url), link("!"), bold("[a](b)")] {
            let content = [AdfNode::text(text), next.clone()];
            check_inline(&mut report, &content);
            check_inline(&mut report, &[bold(text), next.clone()]);
            report.check("pipe table", &document(vec![pipe_table(content.to_vec())]));
            let spaced = vec![AdfNode::text(" "), AdfNode::text(text), next];
            report.check(
                "spaced",
                &document(vec![AdfNode::paragraph(join_runs(spaced))]),
            );
        }
    }
    report.assert_clean();
}

// ── Hand-written JFM ────────────────────────────────────────────────

/// The ADF that `jfm` stands for.
fn read(jfm: &str) -> serde_json::Value {
    serde_json::to_value(markdown_to_adf(jfm).unwrap().content).unwrap()
}

/// A line in a layout, table or row that no child holds is not dropped
/// (issue #74).
#[test]
fn stray_lines_in_layouts_and_tables_are_errors() {
    let column = ":::column{width=50}\na\n:::\n";
    let row = ":::tr\n:::td\na\n:::\n:::\n";
    for (jfm, container) in [
        (
            format!("::::layout\nstray\n{column}{column}::::\n"),
            "layout",
        ),
        (
            format!("::::layout\n{column}stray\n{column}::::\n"),
            "layout",
        ),
        (
            format!("::::layout\n{column}{column}stray\n::::\n"),
            "layout",
        ),
        (
            format!("::::layout\n```\nstray\n```\n{column}{column}::::\n"),
            "layout",
        ),
        (
            format!("::::layout\n:::panel{{type=info}}\nstray\n:::\n{column}::::\n"),
            "layout",
        ),
        (
            format!("::::layout\n{column}{{align=center}}\n::::\n"),
            "layout",
        ),
        (format!("::::table\nstray\n{row}::::\n"), "table"),
        (format!("::::table\n{row}stray\n::::\n"), "table"),
        (format!("::::table\n{row}| a |\n::::\n"), "table"),
        (format!("::::table\n```\nstray\n```\n{row}::::\n"), "table"),
        ("::::table\n:::td\nstray\n:::\n::::\n".to_string(), "table"),
        (
            "::::table\n:::tr\nstray\n:::td\na\n:::\n:::\n::::\n".to_string(),
            "tr",
        ),
        (
            "::::table\n:::tr\n:::td\na\n:::\nstray\n:::\n::::\n".to_string(),
            "tr",
        ),
        (
            "::::table\n:::tr\n```\nstray\n```\n:::\n::::\n".to_string(),
            "tr",
        ),
        (
            "::::table\n:::tr\n:::panel\nstray\n:::\n:::\n::::\n".to_string(),
            "tr",
        ),
        // A row that was never closed.
        (
            format!("::::table\n:::tr\n:::td\na\n:::\n{row}::::\n"),
            "tr",
        ),
        // Inside another container.
        ("- ::::layout\n  stray\n  ::::\n".to_string(), "layout"),
    ] {
        let err = markdown_to_adf(&jfm).unwrap_err().to_string();
        assert!(
            err.starts_with(&format!("`:::{container}` holds only ")),
            "{jfm:?}: {err}"
        );
    }
    // Blank lines, indentation and closing fences with nothing to close hold
    // nothing to lose.
    let loose = format!("::::layout\n\n  \n{column}:::\n\n{column}\n::::\n");
    assert_eq!(
        read(&loose),
        read(&format!("::::layout\n{column}{column}::::\n"))
    );
    let loose = format!("::::table\n\n{row}:::\n\n:::tr\n\n:::td\nb\n:::\n\n:::\n::::\n");
    assert_eq!(read(&loose)[0]["content"].as_array().unwrap().len(), 2);
}

/// A column that was never closed, and holds nothing, is still a column.
#[test]
fn an_empty_unclosed_column_is_kept() {
    let jfm = "::::layout\n:::column{width=33}\n:::column{width=66}\nb\n:::\n::::\n";
    let doc = markdown_to_adf(jfm).unwrap();
    assert_eq!(doc.content[0].content.as_ref().unwrap().len(), 2);
}

#[test]
fn an_image_among_text_is_a_link() {
    let url = "https://example.com/a.png";
    let link = |text: &str| {
        json!({"type": "text", "text": text,
        "marks": [{"type": "link", "attrs": {"href": url}}]})
    };
    let text = |text: &str| json!({"type": "text", "text": text});
    for (jfm, content) in [
        (
            format!("see ![a]({url}) there"),
            json!([text("see "), link("a"), text(" there")]),
        ),
        (
            format!("![a]({url}) there"),
            json!([link("a"), text(" there")]),
        ),
        (format!("see ![]({url})"), json!([text("see "), link(url)])),
        (format!("!![a]({url})"), json!([text("!"), link("a")])),
        (format!("\\![a]({url})"), json!([text("!"), link("a")])),
        (
            format!("see ! [a]({url})"),
            json!([text("see ! "), link("a")]),
        ),
        (
            "see ![a] there".to_string(),
            json!([text("see ![a] there")]),
        ),
        ("hello!".to_string(), json!([text("hello!")])),
    ] {
        assert_eq!(read(&jfm)[0]["content"], content, "{jfm:?}");
    }
    // A file image cannot be a link: it is inline media
    // (rust-works/jiraiya#947).
    assert_eq!(
        read("see ![a](){type=file id=x collection=}")[0]["content"],
        json!([
            text("see "),
            {"type": "mediaInline",
             "attrs": {"type": "image", "id": "x", "collection": "", "alt": "a"}},
        ])
    );
}

#[test]
fn a_table_ends_a_paragraph() {
    let blocks = read("intro\n| a |\n|---|\n| 1 |\nafter\n");
    assert_eq!(
        blocks[0]["content"],
        json!([{"type": "text", "text": "intro"}])
    );
    assert_eq!(blocks[1]["type"], "table");
    assert_eq!(blocks[1]["content"].as_array().unwrap().len(), 2);
    // Without a separator row that has dashes, the lines are text.
    for jfm in [
        "intro\n| a |\n| b |\n",
        "intro\n| a |\n|   |\n",
        "intro\n|---|\n",
    ] {
        let blocks = read(jfm);
        assert_eq!(blocks.as_array().unwrap().len(), 1, "{jfm:?}: {blocks}");
        assert_eq!(blocks[0]["type"], "paragraph", "{jfm:?}");
    }
    // A line indented after a hard break is still the paragraph's.
    let blocks = read("intro\\\n  | a |\n  |---|\n");
    assert_eq!(blocks[0]["type"], "paragraph");
}

#[test]
fn a_mention_has_the_text_it_is_given() {
    for (jfm, attrs) in [
        (":mention[]{id=a}", json!({"id": "a"})),
        (":mention[]{id=a text=\"\"}", json!({"id": "a", "text": ""})),
        (":mention[]{id=a text=Al}", json!({"id": "a", "text": "Al"})),
        (":mention[Al]{id=a}", json!({"id": "a", "text": "Al"})),
        (
            ":mention[Al]{id=a text=Bo}",
            json!({"id": "a", "text": "Al"}),
        ),
    ] {
        assert_eq!(read(jfm)[0]["content"][0]["attrs"], attrs, "{jfm:?}");
    }
}

fn linked(text: &str, attrs: serde_json::Value) -> serde_json::Value {
    json!({"type": "text", "text": text, "marks": [{"type": "link", "attrs": attrs}]})
}

fn plain(text: &str) -> serde_json::Value {
    json!({"type": "text", "text": text})
}

/// A linked image on a line of its own is the image with its link (issue #74).
#[test]
fn a_linked_image_is_an_image_with_a_link() {
    let image = "https://example.com/i.png";
    let page = "https://example.com/p";
    let expected = read(&format!("![a]({image}){{link={page}}}"));
    assert_eq!(expected[0]["content"][0]["marks"][0]["attrs"]["href"], page);
    for jfm in [
        format!("[![a]({image})]({page})"),
        format!("[![a]({image})]({page})\\"),
    ] {
        assert_eq!(read(&jfm), expected, "{jfm:?}");
    }
    // Attributes may follow the image or the link.
    let sized = read(&format!("![a]({image}){{width=50 link={page}}}"));
    for jfm in [
        format!("[![a]({image}){{width=50}}]({page})"),
        format!("[![a]({image})]({page}){{width=50}}"),
    ] {
        assert_eq!(read(&jfm), sized, "{jfm:?}");
    }
    // It ends a paragraph, and can be a list item's block, as an image does.
    let blocks = read(&format!("text\n[![a]({image})]({page})\n"));
    assert_eq!(blocks[1], expected[0]);
    let list = read(&format!("- [![a]({image})]({page})"));
    assert_eq!(list[0]["content"][0]["content"][0], expected[0]);
    // The result is written and read back unchanged.
    let doc = markdown_to_adf(&format!("[![a]({image})]({page})")).unwrap();
    assert_eq!(round_trip_difference(&doc), None);
}

/// Among other text, a linked image is the link around its alt text, with one
/// link mark and no `!` (issue #74).
#[test]
fn a_linked_image_among_text_has_one_link() {
    let image = "https://example.com/i.png";
    let page = "https://example.com/p";
    let href = || json!({"href": page});
    for (jfm, content) in [
        (
            format!("x [![a]({image})]({page}) y"),
            json!([plain("x "), linked("a", href()), plain(" y")]),
        ),
        // Without alt text, the image's URL is the text.
        (
            format!("x [![]({image})]({page})"),
            json!([plain("x "), linked(image, href())]),
        ),
        (
            format!("x [see ![a]({image}) here]({page})"),
            json!([plain("x "), linked("see a here", href())]),
        ),
        // In a code span it is text, not an image.
        (
            format!("x [`![a](u)`]({page})"),
            json!([plain("x "), {"type": "text", "text": "![a](u)", "marks": [
                {"type": "link", "attrs": href()}, {"type": "code"}
            ]}]),
        ),
        // More than an image in the outer brackets is a paragraph.
        (
            format!("[![a]({image}) b]({page})"),
            json!([linked("a b", href())]),
        ),
    ] {
        assert_eq!(read(&jfm)[0]["content"], content, "{jfm:?}");
    }
}

/// A link without text shows its URL instead of vanishing (issue #74).
#[test]
fn a_link_without_text_shows_its_url() {
    let page = "https://example.com/p";
    assert_eq!(
        read(&format!("x []({page}) y"))[0]["content"],
        json!([
            plain("x "),
            linked(page, json!({"href": page})),
            plain(" y")
        ])
    );
    assert_eq!(
        read(&format!("[]({page} \"T\")"))[0]["content"],
        json!([linked(page, json!({"href": page, "title": "T"}))])
    );
    // With nothing to show or to name, the brackets are text.
    for jfm in ["[]()", "a [] b ()"] {
        assert_eq!(read(jfm)[0]["content"], json!([plain(jfm)]), "{jfm:?}");
    }
}

/// A title is the link's title, not part of its URL (issue #74).
#[test]
fn a_link_title_is_not_part_of_the_url() {
    let page = "https://example.com/a_(b)";
    for (written, title) in [
        (r#" "T""#, "T"),
        (" 'T'", "T"),
        (r#"  "Two words"  "#, "Two words"),
        (r#" "a) b ((""#, "a) b (("),
        (r#" "say \"hi\"""#, r#"say "hi""#),
        (r#" 'say "hi"'"#, r#"say "hi""#),
        (r#" "C:\\temp""#, r"C:\temp"),
    ] {
        let jfm = format!("[x]({page}{written}) y");
        assert_eq!(
            read(&jfm)[0]["content"],
            json!([
                linked("x", json!({"href": page, "title": title})),
                plain(" y")
            ]),
            "{jfm:?}"
        );
    }
    // An empty title is none.
    assert_eq!(
        read(&format!("[x]({page} \"\")"))[0]["content"],
        json!([linked("x", json!({"href": page}))])
    );
    // An image among text is a link, which takes the title.
    assert_eq!(
        read(&format!("see ![a]({page} \"T\")"))[0]["content"][1],
        linked("a", json!({"href": page, "title": "T"}))
    );
    // ADF has no title for an image, so a block image keeps only its URL.
    let media = &read(&format!("![a]({page} \"T\")"))[0]["content"][0]["attrs"];
    assert_eq!(*media, json!({"type": "external", "url": page, "alt": "a"}));
    // On a linked image, the outer title is the link's.
    let marks = &read(&format!("[![a]({page} \"I\")]({page} \"L\")"))[0]["content"][0]["marks"];
    assert_eq!(marks[0]["attrs"], json!({"href": page, "title": "L"}));
}

/// A URL that looks as if it ends in a title is written so that it is read back
/// whole.
#[test]
fn a_url_resembling_a_title_survives() {
    for href in [
        r#"https://example.com/a "b""#,
        "https://example.com/a 'b'",
        r#"https://example.com/a "(")"#,
        r#"https://example.com/ " b"#,
        r#"https://example.com/"b""#,
    ] {
        let mut text = AdfDocument::new();
        text.content = vec![AdfNode::paragraph(vec![AdfNode::text_with_marks(
            "x",
            vec![AdfMark::link(href)],
        )])];
        assert_eq!(round_trip_difference(&text), None, "{href:?}");

        let image: AdfNode = serde_json::from_value(json!({
            "type": "mediaSingle", "attrs": {"layout": "center"},
            "content": [{
                "type": "media", "attrs": {"type": "external", "url": href},
                "marks": [{"type": "link", "attrs": {"href": href}}]
            }]
        }))
        .unwrap();
        let mut doc = AdfDocument::new();
        doc.content = vec![image];
        assert_eq!(round_trip_difference(&doc), None, "{href:?}");
    }
    // Text that only looks like a titled link stays text.
    for text in [
        r#"[x](u "a) b")"#,
        r#"![x](u "t")"#,
        "[](u)",
        "[![a](b)](c)",
    ] {
        let mut doc = AdfDocument::new();
        doc.content = vec![text_paragraph(text)];
        assert_eq!(round_trip_difference(&doc), None, "{text:?}");
    }
}

// ── Code blocks in nested lists ─────────────────────────────────────

/// The document of issue #191: a panel holding a list whose first item opens
/// a code block three list levels down, and whose second item ends with a code
/// block holding `:::`.  That `:::` closed the panel.
#[test]
fn a_code_block_in_a_nested_list_keeps_its_container_open() {
    let code = |text: &str| code_block(None, text);
    let list = |items: Vec<Vec<AdfNode>>| {
        AdfNode::bullet_list(items.into_iter().map(AdfNode::list_item).collect())
    };
    let inner = list(vec![
        vec![list(vec![vec![code("x")]])],
        vec![text_paragraph("b"), code(":::")],
    ]);
    let mut report = Report::default();
    for (name, place) in block_contexts() {
        report.check(name, &document(place(list(vec![vec![inner.clone()]]))));
    }
    report.assert_clean();
}

/// A list marker that continues an item's text after a hard break opens no
/// item, so the code under it keeps the item's column and its `:::`.
#[test]
fn a_marker_continuing_an_items_text_opens_no_item() {
    let jfm = ":::panel{type=info}\n- a\\\n  - b\n    ```\n  :::\n    ```\n:::\n";
    assert_eq!(
        read(jfm),
        json!([{"type": "panel", "attrs": {"panelType": "info"}, "content": [
            {"type": "bulletList", "content": [{"type": "listItem", "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "a"},
                    {"type": "hardBreak"},
                    {"type": "text", "text": "- b"}
                ]},
                {"type": "codeBlock", "content": [{"type": "text", "text": ":::"}]}
            ]}]}
        ]}])
    );
}

/// Lines of code that close, open or end something when they are read as
/// anything but code.
const NESTED_CODE_LINES: &[&str] = &[
    "x",
    ":::",
    "::::",
    ":::panel{type=info}",
    "```",
    "````",
    "~~~",
    "  ```",
    "    ```",
    "- bullet",
    "1. ordered",
    "",
];

/// Text after a hard break that is a list marker, a fence or a directive fence
/// when it is not read as text.
const AFTER_HARD_BREAK: &[&str] = &["- b", "1. c", "```", "```x", ":::", "x"];

/// A list of up to three items, each holding up to three blocks: paragraphs
/// (some with a hard break before a line of code's text), code blocks, and
/// lists down to `depth` more levels.
fn random_list(rng: &mut Rng, depth: usize) -> AdfNode {
    let items = (0..=rng.below(3))
        .map(|_| {
            let blocks = (0..=rng.below(3))
                .map(|_| match rng.below(if depth > 0 { 5 } else { 3 }) {
                    0 => text_paragraph("p"),
                    1 => AdfNode::paragraph(vec![
                        AdfNode::text("p"),
                        AdfNode::hard_break(),
                        AdfNode::text(rng.pick(AFTER_HARD_BREAK)),
                    ]),
                    2 => {
                        let lines = (0..=rng.below(3))
                            .map(|_| *rng.pick(NESTED_CODE_LINES))
                            .collect::<Vec<_>>();
                        code_block(None, &lines.join("\n"))
                    }
                    _ => random_list(rng, depth - 1),
                })
                .collect();
            AdfNode::list_item(blocks)
        })
        .collect();
    if rng.below(3) == 0 {
        AdfNode::ordered_list(items, None)
    } else {
        AdfNode::bullet_list(items)
    }
}

/// Code blocks at any depth of nested lists, in every container, keep their
/// lines and leave the container open (issue #191).
#[test]
fn code_blocks_in_random_nested_lists_survive_everywhere() {
    let mut report = Report::default();
    let mut rng = Rng(0x0191_5eed_0191_5eed);
    let contexts = block_contexts();
    for _ in 0..5_000 {
        let (name, place) = rng.pick(&contexts);
        let list = random_list(&mut rng, 3);
        let doc = document(place(list));
        if validate_nesting(&doc) {
            report.check(name, &doc);
        }
    }
    report.assert_clean();
}

// ── Pages made in the Confluence editor ─────────────────────────────

/// A panel inserted in the Confluence editor carries a `breakout` mark, which
/// `full.json` does not allow on a panel. Confluence stores it, so a page
/// holding one reads and writes back unchanged, in JFM and in ADF
/// (issue rust-works/jiraiya#484).
#[test]
fn an_editor_made_panel_writes_back() {
    // The panel as Confluence returns it.
    let stored: AdfDocument = serde_json::from_value(json!({
        "type": "doc", "version": 1, "content": [{
            "type": "panel", "attrs": {"panelType": "info"},
            "marks": [{"type": "breakout", "attrs": {"mode": "wide", "width": 760}}],
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "editor panel"}]}]
        }]
    }))
    .unwrap();
    assert_eq!(validate_document(&stored), vec![]);
    assert_eq!(round_trip_difference(&stored), None);

    let jfm = adf_to_markdown(&stored).unwrap();
    assert_eq!(
        jfm,
        ":::panel{type=info}\neditor panel\n:::\n{breakout=wide breakoutWidth=760}\n"
    );
    // A JFM write (CLI and MCP) and an ADF write each send the mark.
    assert_eq!(body_to_validated_adf(&jfm).unwrap().content, stored.content);
    let adf = ValidatedAdfDocument::try_new(stored.clone()).unwrap();
    assert_eq!(adf.content, stored.content);
}

/// A divider inserted in the Confluence editor carries a `breakout` mark too,
/// kept at the top level, in a panel and in a bodied macro
/// (issue rust-works/jiraiya#678).
#[test]
fn an_editor_made_divider_writes_back() {
    let rule = json!({
        "type": "rule",
        "marks": [{"type": "breakout", "attrs": {"mode": "wide", "width": 760}}]
    });
    let stored: AdfDocument = serde_json::from_value(json!({
        "type": "doc", "version": 1, "content": [
            rule,
            {"type": "panel", "attrs": {"panelType": "info"}, "content": [rule]},
            {
                "type": "bodiedExtension",
                "attrs": {"extensionType": "com.atlassian.confluence.macro.core",
                          "extensionKey": "details"},
                "content": [rule]
            }
        ]
    }))
    .unwrap();
    assert_eq!(validate_document(&stored), vec![]);
    assert_eq!(round_trip_difference(&stored), None);

    let jfm = adf_to_markdown(&stored).unwrap();
    // A rule that starts a document is written `***`.
    assert!(
        jfm.starts_with("***\n{breakout=wide breakoutWidth=760}\n"),
        "{jfm}"
    );
    assert_eq!(body_to_validated_adf(&jfm).unwrap().content, stored.content);
    let adf = ValidatedAdfDocument::try_new(stored.clone()).unwrap();
    assert_eq!(adf.content, stored.content);
}
