//! Where the text of a parsed document sits in its JFM source.
//!
//! The parser cuts blocks apart and joins them again as it reads, so it does not
//! keep positions. This finds them afterwards: each text node is matched against
//! the source of its block, and every match is then checked by putting a marker
//! character at that place, parsing the block again and seeing where the marker
//! lands. A match that does not hold up is not reported, so what is reported can
//! be relied on.

use std::collections::HashMap;
use std::ops::Range;

use serde::Serialize;
use similar::{capture_diff_slices, Algorithm, DiffOp};

use crate::atlassian::adf::AdfNode;
use crate::atlassian::convert::markdown_to_adf;

/// A stretch of one text node that stands character for character on one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct TextRun {
    /// The `content` indices that lead from the document to the text node.
    pub(crate) path: Vec<usize>,
    /// Where the run starts in the node's text, in UTF-16 code units.
    pub(crate) offset: usize,
    /// The source line, counted from 1.
    pub(crate) line: usize,
    /// The column on that line, counted from 1 in UTF-16 code units.
    pub(crate) column: usize,
    /// How long the run is, in UTF-16 code units.
    pub(crate) length: usize,
}

/// The first of the private-use characters that serve as markers.
const FIRST_MARKER: u32 = 0xF_0000;
const LAST_MARKER: u32 = 0xF_FFFD;

fn is_marker(c: char) -> bool {
    (FIRST_MARKER..=LAST_MARKER).contains(&u32::from(c))
}

/// One character of a block's source.
struct Source {
    c: char,
    line: usize,
    column: usize,
    /// Byte position in the block's source.
    byte: usize,
    /// Part of the syntax, so never text.
    syntax: bool,
}

/// A run, in positions within its block, before it is checked.
struct Candidate {
    node: usize,
    /// Characters into the node's text.
    start: usize,
    /// Index into the block's source.
    at: usize,
    len: usize,
}

struct Text<'a> {
    path: Vec<usize>,
    chars: Vec<char>,
    text: &'a str,
}

/// The runs of `content`, whose top-level blocks were read from the lines
/// `spans` of `markdown`.
pub(crate) fn text_runs(
    markdown: &str,
    content: &[AdfNode],
    spans: &[Range<usize>],
) -> Vec<TextRun> {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut runs = Vec::new();
    for (index, (node, span)) in content.iter().zip(spans).enumerate() {
        let block = lines[span.clone()].join("\n");
        if block.chars().any(is_marker) {
            continue;
        }
        let mut texts = Vec::new();
        collect(node, &mut vec![index], &mut texts);
        block_runs(&block, span.start, &texts, &mut runs);
    }
    runs
}

fn collect<'a>(node: &'a AdfNode, path: &mut Vec<usize>, texts: &mut Vec<Text<'a>>) {
    if let Some(text) = node.text.as_deref().filter(|_| node.node_type == "text") {
        texts.push(Text {
            path: path.clone(),
            chars: text.chars().collect(),
            text,
        });
    }
    for (index, child) in node.content.iter().flatten().enumerate() {
        path.push(index);
        collect(child, path, texts);
        path.pop();
    }
}

fn block_runs(block: &str, first_line: usize, texts: &[Text<'_>], runs: &mut Vec<TextRun>) {
    let source = read_source(block, first_line);
    let candidates = align(&source, texts);
    for run in verified(block, &source, texts, candidates) {
        let text = &texts[run.node];
        let units = |chars: &[char]| chars.iter().map(|c| c.len_utf16()).sum();
        runs.push(TextRun {
            path: text.path.clone(),
            offset: units(&text.chars[..run.start]),
            line: source[run.at].line,
            column: source[run.at].column,
            length: units(&text.chars[run.start..run.start + run.len]),
        });
    }
}

/// The candidates that hold. A marker that upsets the parse can take others
/// down with it, so those that fail together are tried again in halves.
fn verified(
    block: &str,
    source: &[Source],
    texts: &[Text<'_>],
    candidates: Vec<Candidate>,
) -> Vec<Candidate> {
    let alone = candidates.len() <= 1;
    let (mut good, mut bad) = check(block, source, texts, candidates);
    if !alone && !bad.is_empty() {
        let rest = bad.split_off(bad.len() / 2);
        good.extend(verified(block, source, texts, bad));
        good.extend(verified(block, source, texts, rest));
        good.sort_by_key(|c| (c.node, c.start));
    }
    good
}

fn read_source(block: &str, first_line: usize) -> Vec<Source> {
    let mut source = Vec::new();
    let mut byte = 0;
    let mut fenced = false;
    for (number, line) in block.split('\n').enumerate() {
        let trimmed = line.trim_start_matches([' ', '>']);
        let fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
        let syntax = syntax_of(line, fenced && !fence);
        fenced ^= fence;
        let mut column = 1;
        for (at, c) in line.char_indices() {
            source.push(Source {
                c,
                line: first_line + number + 1,
                column,
                byte: byte + at,
                syntax: syntax.iter().any(|range| range.contains(&at)),
            });
            column += c.len_utf16();
        }
        source.push(Source {
            c: '\n',
            line: first_line + number + 1,
            column,
            byte: byte + line.len(),
            syntax: true,
        });
        byte += line.len() + 1;
    }
    source
}

/// The byte ranges of `line` that are plainly syntax. This only has to steer the
/// search away from likely false matches: [`check`] decides.
fn syntax_of(line: &str, code: bool) -> Vec<Range<usize>> {
    if code {
        return Vec::new();
    }
    let trimmed = line.trim_start_matches([' ', '>']);
    if trimmed.starts_with(":::")
        || trimmed.starts_with("```")
        || trimmed.starts_with("~~~")
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
        // The line under a table's header.
        || (trimmed.starts_with('|') && trimmed.chars().all(|c| "|-: ".contains(c)))
    {
        return std::iter::once(0..line.len()).collect();
    }
    let mut ranges = Vec::new();
    let bytes = line.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &line[at..];
        // A link's target, attributes after what they belong to, and the name of
        // an inline directive.
        let end = if rest.starts_with("](") {
            closing(rest, 1, b'(', b')')
        } else if rest.starts_with('{') && at > 0 && matches!(bytes[at - 1], b']' | b'}' | b')') {
            closing(rest, 0, b'{', b'}')
        } else if let Some(after) = rest.strip_prefix(':') {
            let name = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .unwrap_or(0);
            match rest.as_bytes().get(1 + name) {
                Some(b'[') if name > 0 => Some(1 + name + 1),
                Some(b'{') if name > 0 => closing(rest, 1 + name, b'{', b'}'),
                _ => None,
            }
        } else {
            None
        };
        match end {
            Some(end) => {
                ranges.push(at..at + end);
                at += end;
            }
            None => at += rest.chars().next().map_or(1, char::len_utf8),
        }
    }
    ranges
}

/// The length of `text` up to the bracket that closes the one at `open`.
fn closing(text: &str, open: usize, opens: u8, closes: u8) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, &byte) in text.as_bytes().iter().enumerate().skip(open) {
        if byte == opens {
            depth += 1;
        } else if byte == closes {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(at + 1);
            }
        }
    }
    None
}

/// Lines the texts up with the source, as a diff of the two.
fn align(source: &[Source], texts: &[Text<'_>]) -> Vec<Candidate> {
    // Newlines are left out on both sides: a run never crosses one.
    let (from, written): (Vec<usize>, Vec<char>) = source
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.syntax)
        .map(|(at, s)| (at, s.c))
        .unzip();
    let (owners, read): (Vec<(usize, usize)>, Vec<char>) = texts
        .iter()
        .enumerate()
        .flat_map(|(node, text)| {
            text.chars
                .iter()
                .enumerate()
                .map(move |(at, &c)| ((node, at), c))
        })
        .filter(|&(_, c)| c != '\n')
        .unzip();

    let mut candidates: Vec<Candidate> = Vec::new();
    for op in capture_diff_slices(Algorithm::Myers, &written, &read) {
        let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        else {
            continue;
        };
        for i in 0..len {
            let at = from[old_index + i];
            let (node, start) = owners[new_index + i];
            match candidates.last_mut() {
                Some(c) if c.node == node && c.start + c.len == start && c.at + c.len == at => {
                    c.len += 1;
                }
                _ => candidates.push(Candidate {
                    node,
                    start,
                    at,
                    len: 1,
                }),
            }
        }
    }
    candidates
}

/// Splits `candidates` into those whose markers land where they should and those
/// whose markers do not.
fn check(
    block: &str,
    source: &[Source],
    texts: &[Text<'_>],
    candidates: Vec<Candidate>,
) -> (Vec<Candidate>, Vec<Candidate>) {
    // Inside the run where it has room, so that no delimiter is touched.
    let lead = |c: &Candidate| usize::from(c.len > 1);
    let mut marked = String::with_capacity(block.len() + candidates.len() * 4);
    let mut copied = 0;
    for (number, candidate) in (FIRST_MARKER..=LAST_MARKER).zip(&candidates) {
        let byte = source[candidate.at + lead(candidate)].byte;
        marked.push_str(&block[copied..byte]);
        marked.extend(char::from_u32(number));
        copied = byte;
    }
    marked.push_str(&block[copied..]);

    let Ok(document) = markdown_to_adf(&marked) else {
        return (Vec::new(), candidates);
    };
    let mut reread = Vec::new();
    if let Some(node) = document.content.first() {
        // The block alone is the first of its document; the path says where it
        // was in the whole.
        let index = texts.first().map_or(0, |t| t.path[0]);
        collect(node, &mut vec![index], &mut reread);
    }
    let mut landed = HashMap::new();
    for text in &reread {
        let plain: String = text.text.chars().filter(|&c| !is_marker(c)).collect();
        let mut before = 0;
        for &c in &text.chars {
            if is_marker(c) {
                landed.insert(u32::from(c), (text.path.clone(), plain.clone(), before));
            } else {
                before += 1;
            }
        }
    }

    let mut good = Vec::new();
    let mut bad = Vec::new();
    for (number, candidate) in (FIRST_MARKER..).zip(candidates) {
        let text = &texts[candidate.node];
        let holds = landed.get(&number).is_some_and(|(path, plain, before)| {
            *path == text.path
                && plain == text.text
                && *before == candidate.start + lead(&candidate)
        });
        if holds {
            good.push(candidate);
        } else {
            bad.push(candidate);
        }
    }
    (good, bad)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::atlassian::convert::markdown_to_adf_spanned;

    fn runs(markdown: &str) -> (Vec<AdfNode>, Vec<TextRun>) {
        let (doc, spans) = markdown_to_adf_spanned(markdown).unwrap();
        let runs = text_runs(markdown, &doc.content, &spans);
        (doc.content, runs)
    }

    /// Every run reads the same in the source and in the document, and returns
    /// how much of the document's text the runs cover.
    fn covered(markdown: &str) -> (usize, usize) {
        let (content, runs) = runs(markdown);
        let lines: Vec<Vec<u16>> = markdown
            .lines()
            .map(|l| l.encode_utf16().collect())
            .collect();
        for run in &runs {
            let mut node = &content[run.path[0]];
            for &index in &run.path[1..] {
                node = &node.content.as_ref().unwrap()[index];
            }
            let text: Vec<u16> = node.text.as_ref().unwrap().encode_utf16().collect();
            assert_eq!(
                text[run.offset..run.offset + run.length],
                lines[run.line - 1][run.column - 1..run.column - 1 + run.length],
                "{markdown:?} {run:?}"
            );
        }
        let mut texts = Vec::new();
        for (index, node) in content.iter().enumerate() {
            collect(node, &mut vec![index], &mut texts);
        }
        let total = texts
            .iter()
            .flat_map(|t| t.text.encode_utf16())
            .filter(|&u| u != u16::from(b'\n'))
            .count();
        (runs.iter().map(|r| r.length).sum(), total)
    }

    #[test]
    fn all_the_text_of_common_syntax_is_found() {
        for markdown in [
            "# Title\n\nSome **bold**, *slanted*, `code` and ~~struck~~ words.\n",
            "A [link](https://example.com/link) and a [second](https://example.com).\n",
            "- one\n- two\n  - nested one\n\n1. first\n2. second\n",
            "- [ ] open\n- [x] done\n",
            "> quoted\n> > twice\n",
            "| a | b |\n|---|---|\n| a | b |\n",
            ":::panel{type=info}\ninfo about the panel\n\ntype\n:::\n",
            ":::expand{title=\"More\"}\nMore of it.\n:::\n",
            "```rust\nfn main() {\n    let x = 1;\n}\n```\n",
            "- item\n\n  ```\n  code in an item\n  ```\n",
            "A :span[red red]{color=#ff0000} word, red.\n",
            "Escaped \\*stars\\* and a\\_b.\n",
            "wrapped onto\ntwo lines\\\nand a third\n",
            "Status :status[Done]{color=green} Done.\n",
            "Emoji \u{1F600} then text \u{1F600}.\n",
            "## Head {nothing}\n",
        ] {
            let (found, total) = covered(markdown);
            assert_eq!(found, total, "{markdown:?}");
        }
    }

    #[test]
    fn a_column_counts_utf16_units() {
        let (_, runs) = runs("\u{1F600} **x**\n");
        let x = runs.iter().find(|r| r.path == [0, 1]).unwrap();
        assert_eq!((x.line, x.column, x.length), (1, 6, 1));
    }

    #[test]
    fn a_repeated_word_is_found_where_it_stands() {
        let (_, runs) = runs("- same\n- same\n");
        let lines: Vec<(Vec<usize>, usize)> =
            runs.iter().map(|r| (r.path.clone(), r.line)).collect();
        assert_eq!(lines, [(vec![0, 0, 0, 0], 1), (vec![0, 1, 0, 0], 2)]);
    }

    #[test]
    fn the_specification_is_mapped_without_a_false_run() {
        let spec = include_str!("../../docs/specs/jfm.md");
        // Its examples are in fences, so all of it parses.
        if let Ok((doc, spans)) = markdown_to_adf_spanned(spec) {
            assert!(!text_runs(spec, &doc.content, &spans).is_empty());
            let (found, total) = covered(spec);
            assert!(found * 100 >= total * 95, "{found} of {total}");
        }
    }

    #[test]
    fn a_marker_character_in_the_source_leaves_its_block_unmapped() {
        let (_, runs) = runs("a\u{F0000}b\n\nplain\n");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].path, [1, 0]);
    }
}
