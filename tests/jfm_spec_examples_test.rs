//! The JFM specification's examples convert and validate, with no warnings.
//!
//! `docs/specs/jfm.md` is served to MCP clients as `jiraiya://specs/jfm`, and
//! an agent copies its examples. Every `markdown` or `jfm` code block in it is
//! run through what `jiraiya convert to-adf` runs: the frontmatter of a whole
//! document is dropped and the body converted and validated against the ADF
//! schema. A block whose frontmatter has a `type` is a whole document, and
//! that frontmatter must also parse. The block must also convert without a
//! conversion warning, the kind `convert to-adf` prints when it drops or
//! changes something the author wrote, so that an example cannot silently
//! lose part of itself.
//!
//! An example that is deliberately invalid, such as one that shows an error,
//! says so with the word `invalid` after its language (```` ```markdown invalid
//! ````), and one that deliberately shows a warning says `warns` (```` ```markdown
//! warns ````). A block marked `invalid` must fail, and one marked `warns` must
//! convert and validate with at least one warning, so that neither marker can
//! outlive the reason for it. A block cannot carry both: a conversion that
//! fails has no warnings to show. The markers mean nothing to a reader of the
//! specification, so the text around such an example has to say that it fails
//! or what it warns of.
//!
//! The blocks are found by CommonMark's fence rules, for fences at the top
//! level. A JFM fence that the scanner cannot read, such as one in a list item
//! or a blockquote, fails the test rather than going unchecked.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiraiya::atlassian::document::JfmDocument;
use jiraiya::atlassian::warnings;
use jiraiya::cli::atlassian::convert::jfm_to_adf_json;
use jiraiya::resources::SPEC_JFM;

/// The languages whose blocks are JFM.
const JFM_LANGUAGES: [&str; 2] = ["markdown", "jfm"];

/// The info-string word that marks an example as deliberately invalid.
const INVALID_MARKER: &str = "invalid";

/// The info-string word that marks an example as deliberately raising a
/// conversion warning.
const WARNS_MARKER: &str = "warns";

/// A fenced code block of a Markdown file.
#[derive(Debug, PartialEq, Eq)]
struct CodeBlock {
    /// The 1-based line number of the opening fence.
    line: usize,
    /// The words of the info string: the language and anything after it.
    info: Vec<String>,
    /// The block's content, each line ending in `\n`.
    content: String,
}

impl CodeBlock {
    fn language(&self) -> Option<&str> {
        self.info.first().map(String::as_str)
    }

    fn is_jfm(&self) -> bool {
        self.language().is_some_and(is_jfm_language)
    }

    /// Whether the block is a whole JFM document: it opens with frontmatter
    /// that has a `type`, which every JFM document's frontmatter has.
    fn is_document(&self) -> bool {
        self.content.strip_prefix("---\n").is_some_and(|rest| {
            rest.lines()
                .take_while(|line| *line != "---")
                .any(|line| line.starts_with("type:"))
        })
    }

    /// Whether `marker` is one of the info string's words after the language.
    fn is_marked(&self, marker: &str) -> bool {
        self.info.iter().skip(1).any(|word| word == marker)
    }

    fn is_marked_invalid(&self) -> bool {
        self.is_marked(INVALID_MARKER)
    }

    fn is_marked_warns(&self) -> bool {
        self.is_marked(WARNS_MARKER)
    }
}

fn is_jfm_language(language: &str) -> bool {
    JFM_LANGUAGES.contains(&language)
}

/// The fenced code blocks of a Markdown file that are not inside another one,
/// and the lines outside them that hold a JFM fence the scan cannot read.
#[derive(Debug, Default)]
struct Scan {
    blocks: Vec<CodeBlock>,
    /// The 1-based numbers of the lines that hold an unread JFM fence.
    unread: Vec<usize>,
}

/// Splits an opening fence line into its fence (the run of backticks or
/// tildes) and its info string, by CommonMark's rules: at most three spaces of
/// indentation, a run of three or more, and no backtick in a backtick fence's
/// info string.
fn opening_fence(line: &str) -> Option<(&str, &str)> {
    let unindented = line.trim_start_matches(' ');
    if line.len() - unindented.len() > 3 {
        return None;
    }
    let marker = unindented
        .chars()
        .next()
        .filter(|c| matches!(c, '`' | '~'))?;
    let run = unindented.len() - unindented.trim_start_matches(marker).len();
    if run < 3 {
        return None;
    }
    let (fence, info) = unindented.split_at(run);
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((fence, info.trim()))
}

/// Whether `line` closes a block opened by `fence`: the same character, at
/// least as many, at most three spaces of indentation and nothing after it.
fn closes(fence: &str, line: &str) -> bool {
    let unindented = line.trim_start_matches(' ');
    let marker = fence.chars().next().unwrap_or('`');
    let rest = unindented.trim_start_matches(marker);
    line.len() - unindented.len() <= 3
        && unindented.len() - rest.len() >= fence.len()
        && rest.trim().is_empty()
}

/// Whether `line`, which opens no block where it stands, holds a JFM fence
/// after indentation or a blockquote or list marker: an example the scan would
/// otherwise skip.
fn hides_a_jfm_fence(line: &str) -> bool {
    let rest = line.trim_start_matches(|c: char| {
        c.is_whitespace() || c.is_ascii_digit() || matches!(c, '>' | '-' | '*' | '+' | '.' | ')')
    });
    rest.len() < line.len()
        && opening_fence(rest)
            .and_then(|(_, info)| info.split_whitespace().next())
            .is_some_and(is_jfm_language)
}

/// Scans `markdown` for its fenced code blocks. A block that is never closed
/// runs to the end of the text, and the opening fence's indentation is removed
/// from each line of its content.
fn scan(markdown: &str) -> Scan {
    let mut scan = Scan::default();
    let mut lines = markdown.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        let Some((fence, info)) = opening_fence(line) else {
            if hides_a_jfm_fence(line) {
                scan.unread.push(index + 1);
            }
            continue;
        };
        let indent = line.len() - line.trim_start_matches(' ').len();
        let mut content = String::new();
        for (_, inner) in lines.by_ref() {
            if closes(fence, inner) {
                break;
            }
            let spaces = inner.len() - inner.trim_start_matches(' ').len();
            content.push_str(&inner[spaces.min(indent)..]);
            content.push('\n');
        }
        scan.blocks.push(CodeBlock {
            line: index + 1,
            info: info.split_whitespace().map(str::to_string).collect(),
            content,
        });
    }
    scan
}

/// The fenced code blocks of `markdown`.
fn code_blocks(markdown: &str) -> Vec<CodeBlock> {
    scan(markdown).blocks
}

/// Converts and validates `block` as `convert to-adf` does, and parses a whole
/// document's frontmatter, returning the conversion warnings it raised.
fn check(block: &CodeBlock) -> anyhow::Result<Vec<String>> {
    let (result, warnings) = warnings::collect_sync(|| {
        if block.is_document() {
            JfmDocument::parse(&block.content)?;
        }
        jfm_to_adf_json(&block.content, true, true)
    });
    result.map(|_| warnings)
}

/// What is wrong with `block`, given what [`check`] returned for it, or
/// `None` if the result is what its markers say it should be.
fn problem(block: &CodeBlock, result: anyhow::Result<Vec<String>>) -> Option<String> {
    let at = format!("docs/specs/jfm.md:{}", block.line);
    let content = &block.content;
    if block.is_marked_invalid() && block.is_marked_warns() {
        return Some(format!(
            "{at}: example marked both `{INVALID_MARKER}` and `{WARNS_MARKER}`, but an \
             example that fails has no warnings to show; keep one marker\n{content}"
        ));
    }
    match result {
        Err(_) if block.is_marked_invalid() => None,
        Ok(_) if block.is_marked_invalid() => Some(format!(
            "{at}: example marked `{INVALID_MARKER}` converts and validates; remove the \
             marker\n{content}"
        )),
        Err(error) => Some(format!("{at}: example fails: {error:#}\n{content}")),
        Ok(warnings) => match (warnings.is_empty(), block.is_marked_warns()) {
            (true, false) | (false, true) => None,
            (false, false) => Some(format!(
                "{at}: example raises conversion warnings; fix it, or mark it \
                 `{WARNS_MARKER}` and say what it warns of:\n{}\n{content}",
                warnings
                    .iter()
                    .map(|warning| format!("  warning: {warning}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )),
            (true, true) => Some(format!(
                "{at}: example marked `{WARNS_MARKER}` raises no warning; remove the \
                 marker\n{content}"
            )),
        },
    }
}

#[test]
fn every_spec_example_converts_and_validates_without_warnings() {
    let scan = scan(SPEC_JFM);
    assert!(
        scan.unread.is_empty(),
        "docs/specs/jfm.md has JFM examples this test cannot read, on lines {:?}: \
         put each fence at the top level",
        scan.unread
    );
    let examples: Vec<CodeBlock> = scan.blocks.into_iter().filter(CodeBlock::is_jfm).collect();
    // A parser that finds nothing would pass every check.
    assert!(
        examples.len() >= 30,
        "found only {} JFM examples in docs/specs/jfm.md",
        examples.len()
    );

    let failures: Vec<String> = examples
        .iter()
        .filter_map(|block| problem(block, check(block)))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn finds_blocks_with_their_line_language_and_content() {
    let markdown = "text\n\n```markdown\n**bold**\n```\n\n~~~ jfm invalid\n:::nope\n~~~\n";
    assert_eq!(
        code_blocks(markdown),
        vec![
            CodeBlock {
                line: 3,
                info: vec!["markdown".into()],
                content: "**bold**\n".into(),
            },
            CodeBlock {
                line: 7,
                info: vec!["jfm".into(), "invalid".into()],
                content: ":::nope\n".into(),
            },
        ]
    );
}

#[test]
fn a_longer_fence_holds_shorter_ones() {
    let markdown = "````markdown\n```rust\nfn main() {}\n```\n````\n```yaml\nk: v\n```\n";
    let blocks = code_blocks(markdown);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].content, "```rust\nfn main() {}\n```\n");
    assert_eq!(blocks[1].language(), Some("yaml"));
}

#[test]
fn a_fence_closes_only_on_its_own_character_with_nothing_after_it() {
    let markdown = "```markdown\n~~~\n``` not a closer\n``\n   ```\nafter\n";
    let blocks = code_blocks(markdown);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].content, "~~~\n``` not a closer\n``\n");
}

#[test]
fn an_unclosed_fence_runs_to_the_end() {
    let blocks = code_blocks("```markdown\na\nb\n");
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].content, "a\nb\n");
}

#[test]
fn lines_that_are_not_fences_open_nothing() {
    let markdown = "``two``\n    ```indented four\n```inline``` span\n~~~~\nx\n~~~~\n";
    let blocks = code_blocks(markdown);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].line, 4);
    assert_eq!(blocks[0].language(), None);
    assert!(!blocks[0].is_jfm());
}

#[test]
fn only_markdown_and_jfm_blocks_are_examples() {
    let blocks = code_blocks("```markdown\n```\n```jfm\n```\n```json\n```\n```\n```\n");
    let jfm: Vec<bool> = blocks.iter().map(CodeBlock::is_jfm).collect();
    assert_eq!(jfm, [true, true, false, false]);
}

#[test]
fn the_marker_follows_the_language() {
    let marked = |info: &str| code_blocks(&format!("```{info}\n```\n"))[0].is_marked_invalid();
    assert!(marked("markdown invalid"));
    assert!(marked("markdown title=x invalid"));
    assert!(!marked("markdown"));
    assert!(!marked("invalid"));

    let warns = |info: &str| code_blocks(&format!("```{info}\n```\n"))[0].is_marked_warns();
    assert!(warns("markdown warns"));
    assert!(warns("jfm invalid warns"));
    assert!(!warns("markdown invalid"));
    assert!(!warns("warns"));
}

/// The problem [`problem`] finds with the one block of `markdown`.
fn problem_with(markdown: &str) -> Option<String> {
    let blocks = code_blocks(markdown);
    assert_eq!(blocks.len(), 1, "{markdown}");
    problem(&blocks[0], check(&blocks[0]))
}

/// A block image whose title ADF has no place for, which the conversion drops
/// with a warning.
const WARNING_EXAMPLE: &str = "![a](https://example.com/a.png \"t\")\n";

#[test]
fn check_returns_the_warnings_a_conversion_raises() {
    let blocks = code_blocks(&format!(
        "```markdown\n{WARNING_EXAMPLE}```\n```markdown\nx\n```\n"
    ));
    let warnings = check(&blocks[0]).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("title"), "{warnings:?}");
    assert!(check(&blocks[1]).unwrap().is_empty());
}

#[test]
fn an_unmarked_example_that_warns_fails_and_names_the_warning() {
    let problem = problem_with(&format!("text\n```markdown\n{WARNING_EXAMPLE}```\n")).unwrap();
    assert!(problem.starts_with("docs/specs/jfm.md:2: "), "{problem}");
    assert!(problem.contains("raises conversion warnings"), "{problem}");
    assert!(problem.contains("\n  warning: "), "{problem}");
    assert!(problem.contains("title"), "{problem}");
    assert!(problem.ends_with(WARNING_EXAMPLE), "{problem}");
}

#[test]
fn an_example_marked_warns_must_warn() {
    assert_eq!(
        problem_with(&format!("```markdown warns\n{WARNING_EXAMPLE}```\n")),
        None
    );
    let problem = problem_with("```markdown warns\n**bold**\n```\n").unwrap();
    assert!(
        problem.contains("marked `warns` raises no warning; remove the marker"),
        "{problem}"
    );
}

#[test]
fn an_example_marked_invalid_must_fail() {
    assert_eq!(
        problem_with("```markdown invalid\n:::panel{type=info}\n:::expand\nx\n:::\n:::\n```\n"),
        None
    );
    let problem = problem_with("```markdown invalid\n**bold**\n```\n").unwrap();
    assert!(
        problem.contains("marked `invalid` converts and validates; remove the marker"),
        "{problem}"
    );
}

#[test]
fn an_unmarked_example_that_fails_names_the_error() {
    let problem =
        problem_with("```markdown\n:::panel{type=info}\n:::expand\nx\n:::\n:::\n```\n").unwrap();
    assert!(problem.contains(": example fails: "), "{problem}");
}

#[test]
fn an_unmarked_example_without_warnings_passes() {
    assert_eq!(problem_with("```markdown\n**bold**\n```\n"), None);
}

#[test]
fn an_example_cannot_be_marked_both_invalid_and_warns() {
    for content in [
        WARNING_EXAMPLE,
        "**bold**\n",
        ":::panel{type=info}\n:::expand\nx\n:::\n:::\n",
    ] {
        let problem = problem_with(&format!("```markdown invalid warns\n{content}```\n")).unwrap();
        assert!(
            problem.contains("marked both `invalid` and `warns`"),
            "{problem}"
        );
    }
}

#[test]
fn a_valid_example_passes_and_an_invalid_one_fails() {
    let blocks = code_blocks(concat!(
        "```markdown\n---\ntype: jira\ninstance: https://example.atlassian.net\n",
        "key: PROJ-1\nsummary: s\n---\n\n**bold**\n```\n",
        "```markdown invalid\n:::panel{type=info}\n:::expand\nx\n:::\n:::\n```\n",
        "```markdown invalid\n---\ntype: jira\n---\n\ntext\n```\n",
    ));
    assert!(check(&blocks[0]).is_ok());
    assert!(check(&blocks[1]).is_err(), "an expand cannot be in a panel");
    assert!(
        check(&blocks[2]).is_err(),
        "Jira frontmatter needs its fields"
    );
}

#[test]
fn an_indented_fence_loses_its_indentation() {
    let blocks = code_blocks("  ```markdown\n    a\n b\n  ```\n");
    assert_eq!(blocks[0].content, "  a\nb\n");
}

#[test]
fn a_jfm_fence_the_scan_cannot_read_is_reported() {
    let markdown = concat!(
        "> ```markdown\n",
        "- ```jfm\n",
        "1. ~~~markdown\n",
        "    ```markdown\n",
        "- ```rust\n",
        "```` ```markdown ```` in prose\n",
        "````markdown\n",
        "- ```markdown\n",
        "````\n",
    );
    let scan = scan(markdown);
    assert_eq!(scan.unread, [1, 2, 3, 4]);
    assert_eq!(
        scan.blocks.len(),
        1,
        "the fence in the block is its content"
    );
}

#[test]
fn a_document_is_a_block_whose_frontmatter_has_a_type() {
    let is_document =
        |text: &str| code_blocks(&format!("```markdown\n{text}```\n"))[0].is_document();
    assert!(is_document("---\ntype: confluence\n---\nbody\n"));
    assert!(!is_document("---\n\ntext after a rule\n"));
    assert!(!is_document("---\ntitle: t\n---\n"));
    assert!(!is_document("text\n---\ntype: jira\n---\n"));
}
