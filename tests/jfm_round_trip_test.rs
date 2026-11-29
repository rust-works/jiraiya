//! Systematic ADF → JFM → ADF round trips.
//!
//! An unchanged read followed by a write must store the document that was read.
//! These tests build documents out of every piece of syntax JFM gives a meaning
//! to, put them everywhere ADF allows, and require that rendering and parsing
//! them again gives back exactly what went in.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiraiya::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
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
                vec![line.clone(), brk(), brk(), line.clone()],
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
