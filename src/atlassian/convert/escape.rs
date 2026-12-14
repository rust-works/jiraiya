//! Escaping that keeps document text from being read back as markup.
//!
//! Each text node is escaped on its own as it is rendered, which deals with the
//! characters that mean something wherever they are.  What a character means
//! can also depend on what surrounds it: the next text node, the syntax of the
//! node beside it, or its place at the start of a line.  Those cases are dealt
//! with here, once a block's inline content is complete, by asking the parser
//! itself whether it would read markup there.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use super::delimiters::{Delimiter, Rendered};
use super::media::InlineImage;
use super::{
    escape_list_marker, is_directive_block, is_horizontal_rule, is_leaf_block, is_list_start,
    is_table_separator, names_emoji, shortcode_reads_as_emoji, split_leading_item_ids,
    starts_nested_list, trailing_attrs, try_dispatch_inline_directive, try_parse_bracketed_span,
    try_parse_emoji_shortcode, try_parse_inline_image, try_parse_link, INLINE_ERROR,
    MAX_NESTING_DEPTH,
};
use crate::atlassian::attrs::parse_attrs;
use crate::atlassian::confluence_rendered::MARKER_START as RENDERED_MARKER;
use crate::atlassian::directive::{
    find_closing_bracket, is_container_close, try_parse_container_open, try_parse_leaf_directive,
};
use crate::atlassian::section_view::MARKER_START as SECTION_MARKER;
use crate::atlassian::warnings;

/// The attribute keys that make a `{…}` line apply to the block above it.
const BLOCK_ATTR_KEYS: [&str; 11] = [
    "align",
    "indent",
    "breakout",
    "breakoutWidth",
    "fontSize",
    "localId",
    "order",
    "list",
    "wrap",
    "hideLineNumbers",
    "uniqueId",
];

/// Rendered inline content which remembers what is document text and what is
/// JFM syntax.
#[derive(Debug, Default)]
pub(super) struct InlineBuf {
    text: String,
    /// The byte ranges of `text` that hold document text.
    literals: Vec<Range<usize>>,
    /// The emphasis delimiters written.
    emphasis: Vec<Delimiter>,
    /// The place in the content of the node being written.
    node: usize,
    /// The byte ranges of `text` that the parser reads on their own, such as
    /// the text of a link, apart from the whole.
    scopes: Vec<Range<usize>>,
    /// The indices in `scopes` of those still open, innermost last.
    open_scopes: Vec<usize>,
    /// Whether the content is itself written between brackets.
    in_brackets: bool,
    /// Whether the content is that of a pipe table cell.
    in_cell: bool,
}

impl InlineBuf {
    /// A buffer for content that is written between brackets, where no bracket
    /// of the text can be left bare and none in a destination can be unmatched.
    pub(super) fn bracketed() -> Self {
        Self {
            in_brackets: true,
            ..Self::default()
        }
    }

    /// A buffer for the content of a pipe table cell, whose white space at the
    /// end would be read as padding.
    pub(super) fn table_cell() -> Self {
        Self {
            in_cell: true,
            ..Self::default()
        }
    }

    /// Whether this buffer is for content written between brackets.
    pub(super) fn is_bracketed(&self) -> bool {
        self.in_brackets
    }

    /// Appends JFM syntax, which is never escaped.
    pub(super) fn syntax(&mut self, syntax: &str) {
        self.text.push_str(syntax);
    }

    /// Notes that what follows is written for the node at place `node` in the
    /// content.
    pub(super) fn writing(&mut self, node: usize) {
        self.node = node;
    }

    /// Appends an emphasis delimiter, such as `*` or `~~`, that opens emphasis
    /// when `opens` and closes it otherwise.
    pub(super) fn emphasis(&mut self, delimiter: &str, opens: bool) {
        let start = self.text.len();
        self.text.push_str(delimiter);
        let scope = self.open_scopes.last().copied();
        let range = start..self.text.len();
        self.emphasis
            .push(Delimiter::new(range, opens, scope, self.node));
    }

    /// The character of the delimiter that closed bold or italic at the very
    /// end of what has been written, if one did.
    pub(super) fn just_closed(&self) -> Option<u8> {
        self.emphasis
            .last()
            .and_then(|d| d.closes_at(self.text.len()))
            .map(|start| self.text.as_bytes()[start])
            .filter(|&ch| ch != b'~')
    }

    /// Whether what has been written ends in a letter or digit of the text.
    pub(super) fn ends_in_a_word(&self) -> bool {
        self.literals
            .last()
            .is_some_and(|l| l.end == self.text.len())
            && self.text.ends_with(char::is_alphanumeric)
    }

    /// Starts content that the parser reads on its own, such as the text of a
    /// link: emphasis inside cannot pair with emphasis outside.
    pub(super) fn open_scope(&mut self) {
        self.open_scopes.push(self.scopes.len());
        self.scopes.push(self.text.len()..usize::MAX);
    }

    /// Ends the content started by the last [`Self::open_scope`].
    pub(super) fn close_scope(&mut self) {
        let end = self.text.len();
        let innermost = self.open_scopes.pop().into_iter();
        innermost.for_each(|scope| self.scopes[scope].end = end);
    }

    /// Appends document text that has been escaped as far as it can be on its
    /// own.
    pub(super) fn literal(&mut self, literal: &str) {
        let start = self.text.len();
        self.text.push_str(literal);
        self.literals.push(start..self.text.len());
    }

    /// Returns the rendered content, with any text escaped that its
    /// surroundings would turn into markup, and the places of the nodes beside
    /// emphasis delimiters which would still be misread: none, unless no
    /// choice of delimiters could be found.
    pub(super) fn finish(self) -> (String, Vec<usize>) {
        let (in_brackets, in_cell) = (self.in_brackets, self.in_cell);
        let mut literal = vec![false; self.text.len()];
        for range in self.literals {
            literal[range].fill(true);
        }
        let mut rendered = Rendered::new(self.text, literal, self.emphasis, self.scopes);
        // Whether a `](` or `]{` that could close a link or a span follows.
        let mut closer_follows = false;
        let mut runs = ShortcodeRuns::default();
        // Right to left, so that what follows a character is final when it is
        // considered, and inserting an escape moves nothing still to be seen.
        for i in (0..rendered.literal().len()).rev() {
            let (text, literal) = (rendered.text(), rendered.literal());
            let byte = text.as_bytes()[i];
            let next = text.as_bytes().get(i + 1).copied();
            let closes = byte == b']' && matches!(next, Some(b'(' | b'{'));
            let run = if byte == b':' { runs.at(text, i) } else { None };
            if literal[i] {
                // The parsers below only probe whether document text would
                // read as syntax, so a warning they give is dropped.
                let escape = match byte {
                    b':' => {
                        run.is_some_and(|(run_end, named)| {
                            shortcode_reads_as_emoji(text, i, run_end, named)
                        }) || reads_as_directive(text, i)
                    }
                    b']' => in_brackets,
                    b'[' => in_brackets || (closer_follows && opens_link_or_span(text, i)),
                    // Read as the attributes of the syntax that ends just
                    // before: if they do not parse, neither does it.
                    b'{' => i > 0 && text.as_bytes()[i - 1] == b']' && !literal[i - 1],
                    // Would make an image of the link after it, and be lost.
                    b'!' => {
                        try_parse_inline_image(text, i).is_some()
                            || InlineImage::read(&text[i..]).is_some()
                    }
                    // Two tildes start or end a strikethrough or a fence.
                    b'~' => {
                        let after = &text[i + 1..];
                        after.starts_with('~')
                            || after.starts_with("\\~")
                            || (i > 0 && text.as_bytes()[i - 1] == b'~')
                    }
                    b'h' => text[i..].starts_with("http://") || text[i..].starts_with("https://"),
                    // An underscore left bare inside a word, which an escape
                    // beside it has since put at the word's end: one added
                    // after it, or the escaped character before it, as in
                    // `\n_`.
                    b'_' => next == Some(b'\\') || follows_escape(text, i),
                    _ => false,
                };
                if escape && !is_escaped(text, i) {
                    rendered.escape_at(i);
                }
            }
            closer_follows |= closes;
        }
        // Two spaces at the end of a line are a hardBreak, and any space or
        // tab at the end of a table cell is padding.
        let ends_in_text = rendered.literal().last() == Some(&true);
        let text = rendered.text();
        let lost = text.ends_with("  ") || (in_cell && text.ends_with([' ', '\t']));
        if ends_in_text && lost && !is_escaped(text, text.len() - 1) {
            rendered.escape_at(text.len() - 1);
        }
        // Last, as whether a delimiter opens or closes emphasis depends on
        // the escapes beside it.
        rendered.settle()
    }
}

/// Whether the reader takes the `:` at byte `i` of rendered text for an
/// inline directive, or refuses the document over it: a `:date` naming no day
/// is an error rather than text.
pub(super) fn reads_as_directive(text: &str, i: usize) -> bool {
    let earlier = INLINE_ERROR.with(|slot| slot.borrow_mut().take());
    let read =
        warnings::discard(|| try_dispatch_inline_directive(text, i, MAX_NESTING_DEPTH).is_some());
    let refused = INLINE_ERROR.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), earlier));
    read || refused.is_some()
}

/// Whether the `[` at byte `i` of rendered text starts a link or a bracketed
/// span.
pub(super) fn opens_link_or_span(text: &str, i: usize) -> bool {
    try_parse_link(text, i).is_some()
        || warnings::discard(|| try_parse_bracketed_span(text, i, MAX_NESTING_DEPTH).is_some())
}

/// Whether the character before byte `i` is an escaped one.
fn follows_escape(text: &str, i: usize) -> bool {
    text[..i]
        .char_indices()
        .next_back()
        .is_some_and(|(at, _)| is_escaped(text, at))
}

/// The runs of back-to-back `:name:` shortcodes met so far by a right-to-left
/// pass over a text, so that each run is walked once however many shortcodes
/// it holds.
///
/// Each is keyed by the distance of its first colon from the end of the text,
/// and holds the distance of its own end from there, and whether attributes
/// naming an emoji follow it.  Escapes inserted at or before a run's start
/// leave those distances as they are.
#[derive(Default)]
pub(super) struct ShortcodeRuns(HashMap<usize, (usize, bool)>);

impl ShortcodeRuns {
    /// The end of the shortcode run starting at byte `i` of `text`, and
    /// whether attributes naming an emoji follow it, or `None` when no
    /// shortcode starts there.  Every colon after `i` must have been passed
    /// here first.
    pub(super) fn at(&mut self, text: &str, i: usize) -> Option<(usize, bool)> {
        let (end, _) = try_parse_emoji_shortcode(text, i)?;
        let len = text.len();
        // A shortcode starting where this one ends carries the run on.
        let (run_end, named) = match self.0.get(&(len - end)) {
            Some(&(from_end, named)) => (len - from_end, named),
            None => (end, names_emoji(text, end)),
        };
        self.0.insert(len - i, (len - run_end, named));
        Some((run_end, named))
    }
}

/// Whether the character at byte `i` follows an odd number of backslashes.
pub(super) fn is_escaped(text: &str, i: usize) -> bool {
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
    /// After the `- <>` of a decision item.
    Decision,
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
            Place::Heading => {
                !first && (body.starts_with("![") || body.starts_with(":::") || is_leaf_block(body))
            }
            // A marker line is read as a block if it is an image, a block
            // directive or a list (with or without ids ahead of it); later
            // lines end the item's text at any directive.
            // The item's ids may yet follow the text, which makes a lone
            // marker the start of a list too.
            Place::ListItem if first && starts_nested_list(&format!("{body} x")) => {
                guarded.push(escape_list_start(line));
                continue;
            }
            Place::ListItem => {
                body.starts_with("![")
                    || is_directive_block(body)
                    || (first && split_leading_item_ids(body).is_some())
                    || (!first && (body.starts_with(":::") || is_leaf_block(body)))
            }
            // Leading white space is padding, and braces where the cell's own
            // attributes go are taken for them.
            Place::TableCell if indent > 0 => {
                guarded.push(insert_escape(line, 0));
                continue;
            }
            Place::TableCell => body.starts_with('{') && parse_attrs(body, 0).is_some(),
            Place::Caption => is_directive_fence(line),
            // The marker line is only text.
            Place::Decision => !first && is_directive_fence(line),
        };
        guarded.push(if at_body {
            insert_escape(line, indent)
        } else {
            (*line).to_string()
        });
    }
    for line in &mut guarded {
        // A line of text that starts as the marker of a rendered view or of a
        // section read would make a write refuse the whole document.
        let indent = line.len() - line.trim_start().len();
        if [RENDERED_MARKER, SECTION_MARKER]
            .iter()
            .any(|marker| line[indent..].starts_with(marker))
        {
            *line = insert_escape(line, indent);
        }
    }
    guarded.join("\n")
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
        return escape_list_start(line);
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

/// Escapes a line that would be read as the first line of a list item, or would
/// be once something followed it.
fn escape_list_start(line: &str) -> String {
    let indent = line.len() - line.trim_start().len();
    let body = &line[indent..];
    // A marker with nothing after it.
    if matches!(body, "-" | "+" | "*") {
        return insert_escape(line, indent);
    }
    if let Some(number) = body.strip_suffix('.') {
        if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
            return insert_escape(line, indent + number.len());
        }
    }
    format!("{}{}", &line[..indent], escape_list_marker(body))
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

/// Appends an item's `attrs`, whose keys are among `keys`, to its content,
/// escaping any braces of the content that the parser would take for the start
/// of them, or for attributes when the item has none.
pub(super) fn append_item_attrs(mut content: String, attrs: &str, keys: &[&str]) -> String {
    loop {
        let line = format!("{content}{attrs}");
        match trailing_attrs(line.trim_end(), keys) {
            Some((brace, _)) if brace < content.len() => content.insert(brace, '\\'),
            _ => return line,
        }
    }
}

// ── Brackets and destinations ───────────────────────────────────────

/// Whether every `[` of `text` is closed by a `]` after it, and every `]`
/// closes one.
fn brackets_balance(text: &str) -> bool {
    pairs_balance(text, '[', ']')
}

fn pairs_balance(text: &str, open: char, close: char) -> bool {
    let mut depth: usize = 0;
    for ch in text.chars() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            let Some(less) = depth.checked_sub(1) else {
                return false;
            };
            depth = less;
        }
    }
    depth == 0
}

/// Whether the brackets of text written inside a `[…]` wrapper have to be
/// escaped: they would end the wrapper early, or make a link or span of their
/// own inside it.
pub(super) fn brackets_need_escape(text: &str) -> bool {
    !brackets_balance(text) || text.contains("](") || text.contains("]{")
}

/// Whether `url` can be written as the content of `:card[…]` or `::embed[…]`
/// and read back as it is.  When not, it goes in a `url` attribute.
pub(super) fn url_safe_in_bracket_content(url: &str) -> bool {
    !url.contains(['\n', '\r', '\\', '`'])
        && brackets_balance(url)
        && find_closing_bracket(&format!("[{url}]")) == Some(url.len() + 1)
}

/// The characters that, inside a quoted attribute value, could be taken for the
/// end of a surrounding `[…]` wrapper or the start of a code span.
pub(super) const BRACKET_CHARS: &[char] = &['[', ']', '`'];

/// The characters that, inside a quoted attribute value, could be taken for the
/// end of surrounding emphasis or strikethrough.
pub(super) const EMPHASIS_CHARS: &[char] = &['*', '_', '~'];

/// Escapes `chars` wherever they appear inside the quoted attribute values of
/// `jfm`, a directive or the attributes closing a wrapper, which is written
/// inside syntax that those characters could end.  The content of the directive
/// is left as it is.
pub(super) fn shield_quoted_values<'a>(jfm: &'a str, chars: &[char]) -> Cow<'a, str> {
    let attrs = attrs_start(jfm);
    if !jfm[attrs..].contains("=\"") || !jfm[attrs..].contains(chars) {
        return Cow::Borrowed(jfm);
    }
    let mut out = String::with_capacity(jfm.len());
    out.push_str(&jfm[..attrs]);
    // The quote that opened the value being copied, if any.
    let mut quoted = None;
    let mut rest = jfm[attrs..].chars();
    let mut previous = ' ';
    while let Some(ch) = rest.next() {
        if let Some(quote) = quoted {
            match ch {
                '\\' => {
                    out.push(ch);
                    out.extend(rest.next());
                    continue;
                }
                c if c == quote => quoted = None,
                // A single-quoted value has no escape for these, and is
                // written only where it needs none.
                c if quote == '"' && chars.contains(&c) => out.push('\\'),
                _ => {}
            }
        } else if matches!(ch, '"' | '\'') && previous == '=' {
            quoted = Some(ch);
        }
        out.push(ch);
        previous = ch;
    }
    Cow::Owned(out)
}

/// Returns where the attributes of `jfm` start: after the content of a
/// directive that has one.  A closing `]` of a wrapper counts as no content.
fn attrs_start(jfm: &str) -> usize {
    let brace = jfm.find('{').unwrap_or(jfm.len());
    match jfm.find('[') {
        Some(open) if open < brace => {
            find_closing_bracket(&jfm[open..]).map_or(jfm.len(), |close| open + close + 1)
        }
        _ => 0,
    }
}

/// Escapes the content of a directive which takes it as text, such as
/// `:status[…]`, so that [`unescape_directive_text`] gives `text` back.
///
/// Brackets that pair up are left as they are.
pub(super) fn escape_directive_text(text: &str) -> String {
    let escape_brackets = !brackets_balance(text);
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\\' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            '[' | ']' if escape_brackets => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Resolves the escapes of [`escape_directive_text`].  A backslash before any
/// other character is text, as it always has been.
pub(super) fn unescape_directive_text(content: &str) -> Cow<'_, str> {
    unescape(content, |ch| match ch {
        '\\' | '`' | '[' | ']' => Some(ch),
        'n' => Some('\n'),
        'r' => Some('\r'),
        _ => None,
    })
}

/// Writes the destination of a link or image so that
/// [`split_destination`] and [`unescape_destination`] give `url` back.
///
/// `wrappers` are those already open around the link, and `in_brackets` says
/// whether the whole line's content is between brackets: a character that would
/// close one of them from inside the destination is escaped.  Anything else is
/// written as it is.
pub(super) fn link_destination(
    url: &str,
    wrappers: &[(String, String)],
    in_brackets: bool,
) -> String {
    let inside = |open: &str| wrappers.iter().any(|(o, _)| o == open);
    // `url (b)` would be read as a title, so its parentheses are all escaped.
    let parens = !pairs_balance(url, '(', ')')
        || url
            .char_indices()
            .any(|(at, ch)| ch == '(' && url[..at].ends_with(char::is_whitespace));
    let asterisks = inside("*") || (inside("**") && url.contains("**"));
    let underscores = inside("_");
    let tildes = inside("~~") && url.contains("~~");
    let brackets = (in_brackets || inside("[") || inside(":span["))
        && (url.contains('`') || !brackets_balance(url));
    let mut out = String::with_capacity(url.len());
    let mut after_space = false;
    for (at, ch) in url.chars().enumerate() {
        let escape = match ch {
            '\\' => true,
            // `<url>` would be read as the URL inside the brackets.
            '<' => at == 0,
            '(' | ')' => parens,
            '*' => asterisks,
            '_' => underscores,
            '~' => tildes,
            '[' | ']' | '`' => brackets,
            // A quote after a space would open a title.
            '"' | '\'' => after_space,
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(ch);
        after_space = ch.is_whitespace();
    }
    out
}

/// Splits what is between the parentheses of a link or image, as written, into
/// the destination and the title of `url "title"`, `url 'title'` or
/// `url (title)`.  Without a title all of it is the destination.  A
/// destination written in angle brackets, `<url>`, is returned without them,
/// as in CommonMark.
pub(super) fn split_destination(written: &str) -> (&str, Option<&str>) {
    let (destination, title) = split_title(written);
    (strip_angle_brackets(destination), title)
}

/// The URL inside `<url>`, or `destination` itself when it is not so written.
fn strip_angle_brackets(destination: &str) -> &str {
    let trimmed = destination.trim();
    trimmed
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .filter(|inner| {
            !inner.contains(['<', '>', '\n']) && !is_escaped(trimmed, trimmed.len() - 1)
        })
        .unwrap_or(destination)
}

/// [`split_destination`] before angle brackets are removed.
fn split_title(written: &str) -> (&str, Option<&str>) {
    let whole = (written, None);
    let trimmed = written.trim_end();
    let Some(last) = trimmed.chars().last() else {
        return whole;
    };
    let opener = match last {
        '"' | '\'' => last,
        ')' => '(',
        _ => return whole,
    };
    let close = trimmed.len() - 1;
    if is_escaped(trimmed, close) {
        return whole;
    }
    // A title holds its own quote, or a parenthesis, only escaped, so it opens
    // at the last bare one.
    let Some(open) = trimmed[..close]
        .rmatch_indices(opener)
        .map(|(at, _)| at)
        .find(|&at| !is_escaped(trimmed, at))
    else {
        return whole;
    };
    if opener == '(' && has_unescaped(&trimmed[open + 1..close], ')') {
        return whole;
    }
    let before = &trimmed[..open];
    let destination = before.trim();
    if destination.is_empty() || !before.ends_with(char::is_whitespace) {
        return whole;
    }
    // A link has one title at most, so one before this is none.
    if !destination.starts_with('<') && opens_title(destination) {
        return whole;
    }
    (destination, Some(&trimmed[open + 1..close]))
}

/// Whether `destination` holds a quote or `(` after a space, which would open a
/// title.
fn opens_title(destination: &str) -> bool {
    destination.char_indices().any(|(at, ch)| {
        matches!(ch, '"' | '\'' | '(')
            && !is_escaped(destination, at)
            && destination[..at].ends_with(char::is_whitespace)
    })
}

/// Whether `text` holds `ch` other than escaped.
fn has_unescaped(text: &str, ch: char) -> bool {
    text.match_indices(ch).any(|(at, _)| !is_escaped(text, at))
}

/// Resolves the backslash escapes of a link destination: as in CommonMark, a
/// backslash before ASCII punctuation stands for that character.
pub(super) fn unescape_destination(destination: &str) -> Cow<'_, str> {
    unescape(destination, |ch| ch.is_ascii_punctuation().then_some(ch))
}

/// Replaces each backslash and following character that `resolve` knows.
fn unescape(text: &str, resolve: impl Fn(char) -> Option<char>) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let resolved = (ch == '\\')
            .then(|| chars.peek().copied().and_then(&resolve))
            .flatten();
        match resolved {
            Some(resolved) => {
                out.push(resolved);
                chars.next();
            }
            None => out.push(ch),
        }
    }
    Cow::Owned(out)
}
