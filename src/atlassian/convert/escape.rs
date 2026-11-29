//! Escaping that keeps document text from being read back as markup.
//!
//! Each text node is escaped on its own as it is rendered, which deals with the
//! characters that mean something wherever they are.  What a character means
//! can also depend on what surrounds it: the next text node, the syntax of the
//! node beside it, or its place at the start of a line.  Those cases are dealt
//! with here, once a block's inline content is complete, by asking the parser
//! itself whether it would read markup there.

use std::ops::Range;

use super::{
    escape_list_marker, extract_trailing_local_id, is_horizontal_rule, is_list_start,
    is_table_separator, try_dispatch_inline_directive, try_parse_bracketed_span,
    try_parse_emoji_shortcode, try_parse_link, MAX_NESTING_DEPTH,
};
use crate::atlassian::attrs::parse_attrs;
use crate::atlassian::directive::{
    is_container_close, try_parse_container_open, try_parse_leaf_directive,
};

/// The attribute keys that make a `{…}` line apply to the block above it.
const BLOCK_ATTR_KEYS: [&str; 7] = [
    "align",
    "indent",
    "breakout",
    "breakoutWidth",
    "localId",
    "order",
    "list",
];

/// Rendered inline content which remembers what is document text and what is
/// JFM syntax.
#[derive(Debug, Default)]
pub(super) struct InlineBuf {
    text: String,
    /// The byte ranges of `text` that hold document text.
    literals: Vec<Range<usize>>,
}

impl InlineBuf {
    /// Appends JFM syntax, which is never escaped.
    pub(super) fn syntax(&mut self, syntax: &str) {
        self.text.push_str(syntax);
    }

    /// Appends document text that has been escaped as far as it can be on its
    /// own.
    pub(super) fn literal(&mut self, literal: &str) {
        let start = self.text.len();
        self.text.push_str(literal);
        self.literals.push(start..self.text.len());
    }

    /// Returns the rendered content, with any text escaped that its
    /// surroundings would turn into markup.
    pub(super) fn finish(self) -> String {
        self.escape_in_context(false)
    }

    /// [`Self::finish`] for content that is itself written between brackets,
    /// where no bracket of the text can be left bare.
    pub(super) fn finish_in_brackets(self) -> String {
        self.escape_in_context(true)
    }

    fn escape_in_context(self, in_brackets: bool) -> String {
        let mut literal = vec![false; self.text.len()];
        for range in self.literals {
            literal[range].fill(true);
        }
        let mut text = self.text;
        // Whether a `](` or `]{` that could close a link or a span follows.
        let mut closer_follows = false;
        // Right to left, so that what follows a character is final when it is
        // considered, and inserting an escape moves nothing still to be seen.
        for i in (0..literal.len()).rev() {
            let byte = text.as_bytes()[i];
            let next = text.as_bytes().get(i + 1).copied();
            let closes = byte == b']' && matches!(next, Some(b'(' | b'{'));
            if literal[i] {
                let escape = match byte {
                    b':' => {
                        try_parse_emoji_shortcode(&text, i).is_some()
                            || try_dispatch_inline_directive(&text, i, MAX_NESTING_DEPTH).is_some()
                    }
                    b']' => in_brackets,
                    b'[' => {
                        in_brackets
                            || (closer_follows
                                && (try_parse_link(&text, i).is_some()
                                    || try_parse_bracketed_span(&text, i, MAX_NESTING_DEPTH)
                                        .is_some()))
                    }
                    // Read as the attributes of the syntax that ends just
                    // before: if they do not parse, neither does it.
                    b'{' => i > 0 && text.as_bytes()[i - 1] == b']' && !literal[i - 1],
                    // Two tildes start or end a strikethrough or a fence.
                    b'~' => {
                        let after = &text[i + 1..];
                        after.starts_with('~')
                            || after.starts_with("\\~")
                            || (i > 0 && text.as_bytes()[i - 1] == b'~')
                    }
                    b'h' => text[i..].starts_with("http://") || text[i..].starts_with("https://"),
                    // An underscore left bare inside a word, which an escape
                    // added after it has since put at the word's end.
                    b'_' => next == Some(b'\\'),
                    _ => false,
                };
                if escape && !is_escaped(&text, i) {
                    text.insert(i, '\\');
                }
            }
            closer_follows |= closes;
        }
        // Two spaces at the end of a line are a hardBreak.
        let ends_in_text = literal.last() == Some(&true);
        if ends_in_text && text.ends_with("  ") {
            text.insert(text.len() - 1, '\\');
        }
        text
    }
}

/// Whether the character at byte `i` follows an odd number of backslashes.
fn is_escaped(text: &str, i: usize) -> bool {
    let backslashes = text.as_bytes()[..i]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 1
}

/// Where a block's inline content is written, which decides what the parser
/// could take its lines for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// A paragraph on lines of its own.
    Paragraph,
    /// After the `#`s of a heading.
    Heading,
    /// After the marker of a list item.
    ListItem,
    /// Inside a pipe table cell.
    TableCell,
    /// Between the fences of a `:::caption`.
    Caption,
}

/// Escapes whatever at the start of a line of `content` would make the parser
/// read the line as something other than the text of `place`.
///
/// The lines are those separated by hardBreaks, before any indentation.
pub(super) fn guard_lines(content: &str, place: Place) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    let mut guarded: Vec<String> = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let first = idx == 0;
        let indent = line.len() - line.trim_start().len();
        let body = &line[indent..];
        let at_body = match place {
            Place::Paragraph if first => {
                guarded.push(guard_block_start(line, lines.get(1).copied()));
                continue;
            }
            Place::Paragraph => is_horizontal_rule(line) || is_directive_fence(line),
            Place::Heading => !first && (body.starts_with("![") || body.starts_with(":::")),
            // A marker line is not read as a block, except as an image.
            Place::ListItem => body.starts_with("![") || (!first && body.starts_with(":::")),
            // Leading space is dropped after the cell's own attributes, and
            // braces where those go are taken for them.
            Place::TableCell if indent > 0 => {
                guarded.push(insert_escape(line, 0));
                continue;
            }
            Place::TableCell => body.starts_with('{') && parse_attrs(body, 0).is_some(),
            Place::Caption => is_directive_fence(line),
        };
        guarded.push(if at_body {
            insert_escape(line, indent)
        } else {
            (*line).to_string()
        });
    }
    let mut guarded = guarded.join("\n");
    if place == Place::ListItem {
        guard_trailing_local_id(&mut guarded);
    }
    guarded
}

/// Escapes the first line of a paragraph, which the block parser reads from its
/// start.
fn guard_block_start(line: &str, next: Option<&str>) -> String {
    // Indentation would be dropped, or put the paragraph inside a list.
    if line.starts_with([' ', '\t']) {
        return insert_escape(line, 0);
    }
    let indent = line.len() - line.trim_start().len();
    let body = &line[indent..];
    if is_list_start(line) {
        // `* ` can only be the delimiter of emphasis whose text starts with a
        // space: text asterisks are escaped already.
        if body.starts_with("* ") {
            return insert_escape(line, indent + 1);
        }
        return format!("{}{}", &line[..indent], escape_list_marker(body));
    }
    let starts_block = is_heading(body)
        || is_horizontal_rule(line)
        || is_directive_fence(line)
        || try_parse_leaf_directive(line).is_some()
        || line.starts_with('>')
        || body.starts_with("![")
        || (body.starts_with('|') && next.is_some_and(is_table_separator))
        || is_block_attrs(body);
    if starts_block {
        insert_escape(line, indent)
    } else {
        line.to_string()
    }
}

fn insert_escape(line: &str, at: usize) -> String {
    format!("{}\\{}", &line[..at], &line[at..])
}

fn is_heading(body: &str) -> bool {
    let level = body.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&level) && body[level..].starts_with(' ')
}

/// Whether a line opens or closes a container directive.
fn is_directive_fence(line: &str) -> bool {
    try_parse_container_open(line).is_some() || is_container_close(line, 3)
}

fn is_block_attrs(body: &str) -> bool {
    body.starts_with('{')
        && parse_attrs(body, 0)
            .is_some_and(|(_, attrs)| BLOCK_ATTR_KEYS.iter().any(|key| attrs.get(key).is_some()))
}

/// Escapes text at the end of a list item that would be read as the item's
/// `localId`.
fn guard_trailing_local_id(content: &mut String) {
    let (_, local_id, para_local_id) = extract_trailing_local_id(content);
    if local_id.is_some() || para_local_id.is_some() {
        if let Some(brace) = content.rfind('{') {
            content.insert(brace, '\\');
        }
    }
}
