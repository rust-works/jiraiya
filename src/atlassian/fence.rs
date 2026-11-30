//! Fenced code blocks, as JFM reads and writes them.
//!
//! The rules are CommonMark's: a fence is three or more backticks or tildes,
//! it is closed by a run of the same character at least as long, and the info
//! string of a backtick fence cannot contain a backtick (which is what tells
//! ```` ```inline``` ```` apart from an opening fence).

/// The shortest run of backticks or tildes that makes a fence.
const MIN_FENCE_LEN: usize = 3;

/// The deepest indentation at which a fence outside a list is still a fence.
const MAX_FENCE_INDENT: usize = 3;

/// The opening line of a fenced code block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodeFence {
    marker: u8,
    len: usize,
    indent: usize,
}

impl CodeFence {
    /// Reads `line` as an opening fence, returning the fence and its trimmed
    /// info string.
    pub(crate) fn open(line: &str) -> Option<(Self, &str)> {
        let indent = leading_spaces(line);
        if indent > MAX_FENCE_INDENT {
            return None;
        }
        Self::open_at(line, indent)
    }

    /// [`Self::open`] for a fence that starts after `indent` bytes of
    /// indentation, however deep.
    fn open_at(line: &str, indent: usize) -> Option<(Self, &str)> {
        let rest = &line[indent..];
        let marker = *rest.as_bytes().first()?;
        if marker != b'`' && marker != b'~' {
            return None;
        }
        let len = run_length(rest, marker);
        let info = &rest[len..];
        if len < MIN_FENCE_LEN || (marker == b'`' && info.contains('`')) {
            return None;
        }
        Some((
            Self {
                marker,
                len,
                indent,
            },
            info.trim(),
        ))
    }

    /// Whether `line` closes this fence.
    pub(crate) fn is_closed_by(&self, line: &str) -> bool {
        let indent = leading_spaces(line);
        indent <= MAX_FENCE_INDENT && self.matches_closer(&line[indent..])
    }

    fn matches_closer(&self, unindented: &str) -> bool {
        let len = run_length(unindented, self.marker);
        len >= self.len && unindented[len..].trim().is_empty()
    }

    /// Removes the opening fence's own indentation from a content line.
    pub(crate) fn strip_indent<'a>(&self, line: &'a str) -> &'a str {
        &line[leading_spaces(line).min(self.indent)..]
    }

    /// Returns the fence string to write around `content` with the given info
    /// string: longer than any run of its own character inside the content, so
    /// that nothing in the content can close it.
    ///
    /// Backticks are used unless the info string contains one, which only a
    /// tilde fence allows.
    pub(crate) fn delimiter_for(content: &str, info: &str) -> String {
        let marker = if info.contains('`') { '~' } else { '`' };
        let longest = content
            .split(|c| c != marker)
            .map(str::len)
            .max()
            .unwrap_or(0);
        std::iter::repeat_n(marker, MIN_FENCE_LEN.max(longest + 1)).collect()
    }
}

/// What a line is, as far as fenced code is concerned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum FenceLine {
    /// Not part of a fenced code block.
    #[default]
    Text,
    /// The opening fence.
    Open,
    /// A line of code.
    Content,
    /// The closing fence.
    Close,
}

/// Follows fenced code blocks through a run of lines, for the scanners that
/// look for directive fences, list markers and section markers without parsing
/// the blocks in between: what they are looking for does not count when it is a
/// line of code.
///
/// Fences opened inside list items, at any depth, are followed too, as the
/// list parser reads them: an item's lines start two columns past the column
/// its marker starts at, whatever the marker's width, so a code block's lines
/// belong to the innermost item whose column they reach.  Lines that continue a
/// paragraph after a hard break are text, markers and all.  A fence that is
/// never closed is treated as plain text, so that a stray fence does not hide
/// the closing line of the container around it.
#[derive(Debug, Default)]
pub(crate) struct FenceScanner {
    /// The column each open list item's lines start at, innermost last.
    items: Vec<usize>,
    /// The paragraph the previous line ended with a hard break in, if it did.
    after_hard_break: Option<HardBreak>,
}

/// A paragraph whose last line ended with a hard break, which the next line
/// may continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardBreak {
    /// The text on a list item's marker line, whose lines start at `column`.
    /// A line that reaches the column continues it, list markers and all,
    /// unless it opens a fence.
    ItemText { column: usize },
    /// Any other paragraph, starting at `column`.  A line indented two more
    /// continues it, whatever it holds.
    Paragraph { column: usize },
}

impl HardBreak {
    /// Whether `line`, indented `indent` spaces, is more text of the paragraph.
    fn continued_by(self, line: &str, indent: usize) -> bool {
        match self {
            Self::ItemText { column } => {
                indent >= column && CodeFence::open_at(line, indent).is_none()
            }
            Self::Paragraph { column } => indent >= column + 2,
        }
    }
}

/// A fenced code block found by [`FenceScanner::skip_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FencedBlock {
    /// Index of the first line after the block.
    pub(crate) end: usize,
    /// Whether the block's last line is a closing fence, as opposed to its
    /// list item having ended.
    pub(crate) closed: bool,
}

impl FenceScanner {
    /// Returns the fenced code block starting at `lines[idx]`, if one does.
    ///
    /// Call this with each line that is not inside a returned block, in order:
    /// the scanner learns from them whether it is inside a list.
    pub(crate) fn skip_block<S: AsRef<str>>(
        &mut self,
        lines: &[S],
        idx: usize,
    ) -> Option<FencedBlock> {
        let line = lines[idx].as_ref();
        let indent = leading_spaces(line);
        let ends_in_hard_break =
            !line.trim().is_empty() && (line.ends_with('\\') || line.ends_with("  "));
        if let Some(paragraph) = self.after_hard_break.take() {
            if !line.trim().is_empty() && paragraph.continued_by(line, indent) {
                // More text: its markers and fences are text too.
                self.after_hard_break = ends_in_hard_break.then_some(paragraph);
                return None;
            }
        }

        let (marker_end, markers) = skip_list_markers(line);
        if !line.trim().is_empty() {
            // A line ends every item whose column it does not reach, and its
            // markers open an item each, two columns apart.
            while self.items.last().is_some_and(|&column| column > indent) {
                self.items.pop();
            }
            self.items
                .extend((1..=markers).map(|level| indent + 2 * level));
        }
        // The indentation the code must keep for the list item holding the
        // fence to continue.
        let content_indent = self.items.last().copied();
        let nested = markers > 0 || content_indent.is_some();
        if nested || indent <= MAX_FENCE_INDENT {
            if let Some((fence, _)) = CodeFence::open_at(line, marker_end) {
                let content_indent = content_indent.unwrap_or(0);
                if let Some(block) = fence.find_end(lines, idx + 1, content_indent) {
                    return Some(block);
                }
            }
        }
        let paragraph = match content_indent {
            Some(column) if markers > 0 => HardBreak::ItemText { column },
            _ => HardBreak::Paragraph { column: indent },
        };
        self.after_hard_break = ends_in_hard_break.then_some(paragraph);
        None
    }
}

impl CodeFence {
    /// Looks for the end of the block this fence opens, whose lines start at
    /// `start` and are indented at least `content_indent`.
    fn find_end<S: AsRef<str>>(
        &self,
        lines: &[S],
        start: usize,
        content_indent: usize,
    ) -> Option<FencedBlock> {
        for (idx, line) in lines.iter().enumerate().skip(start) {
            let line = line.as_ref();
            let indent = leading_spaces(line);
            if indent < content_indent && !line.trim().is_empty() {
                // The list item ended, which closes its code block too.
                return Some(FencedBlock {
                    end: idx,
                    closed: false,
                });
            }
            if indent <= content_indent + MAX_FENCE_INDENT
                && self.matches_closer(line.get(indent..).unwrap_or_default())
            {
                return Some(FencedBlock {
                    end: idx + 1,
                    closed: true,
                });
            }
        }
        None
    }
}

/// Classifies each of `lines` with a [`FenceScanner`].
pub(crate) fn classify_lines<S: AsRef<str>>(lines: &[S]) -> Vec<FenceLine> {
    let mut kinds = vec![FenceLine::Text; lines.len()];
    let mut scanner = FenceScanner::default();
    let mut idx = 0;
    while idx < lines.len() {
        let Some(block) = scanner.skip_block(lines, idx) else {
            idx += 1;
            continue;
        };
        kinds[idx..block.end].fill(FenceLine::Content);
        kinds[idx] = FenceLine::Open;
        if block.closed {
            kinds[block.end - 1] = FenceLine::Close;
        }
        idx = block.end;
    }
    kinds
}

/// Returns the byte offset of the text after a line's indentation and any
/// bullet or ordered list markers, and the number of markers skipped.
fn skip_list_markers(line: &str) -> (usize, usize) {
    let mut offset = leading_spaces(line);
    let mut markers = 0;
    loop {
        let rest = &line[offset..];
        // `- - -` is one item holding the text `- -`, not two.
        if markers > 0 && is_only_marks(rest) {
            return (offset, markers);
        }
        let marker_len =
            if rest.starts_with("- ") || rest.starts_with("* ") || rest.starts_with("+ ") {
                2
            } else {
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0 && rest[digits..].starts_with(". ") {
                    digits + 2
                } else {
                    return (offset, markers);
                }
            };
        offset += marker_len;
        offset += leading_spaces(&line[offset..]);
        markers += 1;
    }
}

/// Whether `text` is nothing but dashes or asterisks (more than one of either)
/// and spaces, which the list parser does not read as a list.
fn is_only_marks(text: &str) -> bool {
    b"-*".iter().any(|&mark| {
        text.bytes().filter(|&b| b == mark).count() > 1
            && text.bytes().all(|b| b == mark || b.is_ascii_whitespace())
    })
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn run_length(text: &str, marker: u8) -> usize {
    text.bytes().take_while(|&b| b == marker).count()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use FenceLine::{Close, Content, Open, Text};

    #[test]
    fn opens_backtick_and_tilde_fences_of_three_or_more() {
        for line in ["```", "````", "~~~", "~~~~~", "   ```rust", "~~~ a`b"] {
            assert!(CodeFence::open(line).is_some(), "{line:?}");
        }
        assert_eq!(CodeFence::open("```  rust  ").unwrap().1, "rust");
        assert_eq!(CodeFence::open("~~~ x ~~~").unwrap().1, "x ~~~");
    }

    #[test]
    fn rejects_lines_that_are_not_fences() {
        for line in [
            "``",
            "~~",
            "    ```",
            "```x `` y```",
            "```inline```",
            "\\```",
            "- ```",
            "text ```",
            "",
        ] {
            assert!(CodeFence::open(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn closer_needs_the_same_character_at_least_as_long() {
        let (fence, _) = CodeFence::open("````").unwrap();
        assert!(fence.is_closed_by("````"));
        assert!(fence.is_closed_by("`````  "));
        assert!(fence.is_closed_by("   ````"));
        assert!(!fence.is_closed_by("```"));
        assert!(!fence.is_closed_by("~~~~"));
        assert!(!fence.is_closed_by("````rust"));
        assert!(!fence.is_closed_by("    ````"));
    }

    #[test]
    fn strips_only_the_openers_indentation() {
        let (fence, _) = CodeFence::open("  ```").unwrap();
        assert_eq!(fence.strip_indent("    x"), "  x");
        assert_eq!(fence.strip_indent(" x"), "x");
        assert_eq!(fence.strip_indent("x"), "x");
    }

    #[test]
    fn delimiter_outruns_the_content() {
        assert_eq!(CodeFence::delimiter_for("plain", ""), "```");
        assert_eq!(CodeFence::delimiter_for("a `` b", ""), "```");
        assert_eq!(CodeFence::delimiter_for("```\nx\n```", ""), "````");
        assert_eq!(CodeFence::delimiter_for("x ````` y", "md"), "``````");
        assert_eq!(CodeFence::delimiter_for("~~~~", ""), "```");
        assert_eq!(CodeFence::delimiter_for("~~~~", "a`b"), "~~~~~");
        assert_eq!(CodeFence::delimiter_for("```", "a`b"), "~~~");
    }

    #[test]
    fn classifies_a_fence_and_its_content() {
        let lines = ["a", "````", "```", ":::", "````", "b"];
        assert_eq!(
            classify_lines(&lines),
            [Text, Open, Content, Content, Close, Text]
        );
    }

    #[test]
    fn classifies_fences_inside_list_items() {
        let lines = [
            "- ```",
            "  :::",
            "  ```",
            "- item",
            "  - 1. ~~~",
            "       :::",
            "       ~~~",
            "  ```",
            "  x",
            "  ```",
        ];
        assert_eq!(
            classify_lines(&lines),
            [Open, Content, Close, Text, Open, Content, Close, Open, Content, Close]
        );
    }

    /// Each marker indents the item's lines two more columns, so the code of a
    /// fence on a three-level marker line is closed at column 6 (issue #191).
    #[test]
    fn classifies_a_fence_on_a_line_of_several_markers() {
        let lines = [
            "- - - ```",
            "      x",
            "      ```",
            "  - b",
            "    ```",
            "    :::",
            "    ```",
            ":::",
        ];
        assert_eq!(
            classify_lines(&lines),
            [Open, Content, Close, Text, Open, Content, Close, Text]
        );
    }

    /// A fence on a later line of an item belongs to the innermost item whose
    /// column it reaches, and is closed relative to that column.
    #[test]
    fn classifies_fences_in_deeper_items_by_their_column() {
        let lines = [
            "- a",
            "  - b",
            "    - c",
            "      ```",
            "      ```x",
            "         ```",
            "  ```",
            "  :::",
            "  ```",
        ];
        assert_eq!(
            classify_lines(&lines),
            [Text, Text, Text, Open, Content, Close, Open, Content, Close]
        );
    }

    #[test]
    fn a_line_short_of_a_deep_items_column_ends_its_fence() {
        let lines = ["- - - ```", "      x", "    :::", "```", "y", "```"];
        assert_eq!(
            classify_lines(&lines),
            [Open, Content, Text, Open, Content, Close]
        );
    }

    /// `- - -` is an item holding `- -`, so the lines under it belong to the
    /// one item at column 2.
    #[test]
    fn a_line_of_dashes_opens_one_item() {
        let lines = ["- - -", "    ```", "    x", "     ```", "  :::"];
        assert_eq!(classify_lines(&lines), [Text, Open, Content, Close, Text]);
    }

    /// After a hard break on a marker line, a line at the item's column is
    /// more of its text, list marker and all, but a fence is still a fence.
    #[test]
    fn a_marker_after_a_hard_break_in_an_items_text_is_text() {
        let lines = ["- a\\", "  - b", "    ```", "  :::", "    ```"];
        assert_eq!(classify_lines(&lines), [Text, Text, Open, Content, Close]);
        let lines = ["- a  ", "  ```", "  :::", "  ```"];
        assert_eq!(classify_lines(&lines), [Text, Open, Content, Close]);
    }

    /// A hard break in a later paragraph of an item is continued by a line
    /// indented two more, whatever it holds.
    #[test]
    fn a_fence_after_a_hard_break_in_an_items_paragraph_is_text() {
        let lines = ["- a", "  p\\", "    ```", "  :::", "  ```"];
        assert_eq!(classify_lines(&lines), [Text, Text, Text, Text, Text]);
    }

    #[test]
    fn a_dedented_line_ends_a_list_items_fence() {
        let lines = ["- ```", "  code", ":::", "```", "x", "```"];
        assert_eq!(
            classify_lines(&lines),
            [Open, Content, Text, Open, Content, Close]
        );
    }

    #[test]
    fn an_unclosed_fence_is_plain_text() {
        let lines = ["```", ":::"];
        assert_eq!(classify_lines(&lines), [Text, Text]);
    }

    #[test]
    fn an_indented_line_after_a_hard_break_opens_nothing() {
        let lines = ["text\\", "  ```", ":::", "```"];
        let kinds = classify_lines(&lines);
        assert_eq!(kinds[1], Text);
        assert_eq!(kinds[2], Text);
    }
}
