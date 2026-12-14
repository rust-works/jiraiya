//! Turns the rendered HTML of a Confluence page or blog post (its
//! `export_view` body) into readable markdown (rust-works/jiraiya#448).
//!
//! The HTML is remote, untrusted content, so the conversion is a pure function:
//! nothing in it is executed, fetched or followed.
//!
//! - Scripts, styles and other elements that are not page text are dropped
//!   with everything inside them ([`DROPPED_ELEMENTS`]).
//! - An image is named, never loaded, and its address is not kept (an address
//!   of Atlassian's media service carries an access token).
//! - A link is kept only when it is an `http`, `https` or `mailto` one.
//! - Control and bidirectional-override characters are removed.
//! - Text is escaped so that none of it reads as HTML, a link, an image or a
//!   code fence if the markdown is rendered later.
//! - The input, the number of nodes, the nesting depth and the output are all
//!   limited ([`Limits`]), and the output says when it was cut short.
//!
//! The result is for reading. It is not JFM and does not convert back.
//!
//! [`export`] writes the same HTML as a page to open in a browser instead.

pub(crate) mod export;

use std::collections::{BTreeMap, HashMap};

use html5gum::{DefaultEmitter, Token, Tokenizer};
use url::Url;

use crate::atlassian::fence::CodeFence;
use crate::utils::terminal;

/// How much of a page is converted.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Bytes of HTML read.
    pub(crate) html_bytes: usize,
    /// Elements and runs of text kept.
    pub(crate) nodes: usize,
    /// Elements open at once. Deeper ones keep their text only.
    pub(crate) depth: usize,
    /// Bytes of markdown written.
    pub(crate) output_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            html_bytes: 8 * 1024 * 1024,
            nodes: 400_000,
            depth: 64,
            output_bytes: 2 * 1024 * 1024,
        }
    }
}

/// Elements whose content is not page text: they are dropped with everything
/// inside them.
const DROPPED_ELEMENTS: [&str; 16] = [
    "applet",
    "canvas",
    "frameset",
    "math",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "plaintext",
    "script",
    "select",
    "style",
    "svg",
    "template",
    "textarea",
    "title",
];

/// Elements whose content the tokenizer reads as text up to their end tag,
/// whether or not the start tag closes itself.
const RAW_TEXT_ELEMENTS: [&str; 8] = [
    "iframe",
    "noembed",
    "noscript",
    "plaintext",
    "script",
    "style",
    "textarea",
    "title",
];

/// Elements that have no content or end tag.
const VOID_ELEMENTS: [&str; 15] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "meta", "param",
    "source", "track", "wbr",
];

/// Elements that start and end a block of text.
const BLOCK_ELEMENTS: [&str; 38] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "body",
    "caption",
    "center",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "tr",
    "ul",
    "html",
];

/// The attributes the conversion reads; the rest are not kept.
const KEPT_ATTRIBUTES: [&str; 12] = [
    "alt",
    "class",
    "colspan",
    "data-emoji-fallback",
    "data-image-src",
    "data-linked-resource-default-alias",
    "data-syntaxhighlighter-params",
    "datetime",
    "href",
    "rowspan",
    "src",
    "start",
];

/// Images that decorate a macro's controls and say nothing of the page: an
/// expand's arrow and a loading spinner.
const DECORATIVE_IMAGES: [&str; 2] = ["expand-control-image", "waiting-image"];

/// The most columns a table is laid out in. A wider one is written cell by
/// cell.
const MAX_COLUMNS: usize = 64;

/// The highest number markdown takes for an ordered list's item.
const MAX_ITEM_NUMBER: u64 = 999_999_999;

/// The longest link address kept.
const MAX_URL_BYTES: usize = 2048;

/// The host of Atlassian's media service, whose addresses carry an access
/// token in their query.
const MEDIA_HOST: &str = "api.media.atlassian.com";

/// An element of the page.
#[derive(Debug, Default)]
struct Element {
    name: String,
    attributes: BTreeMap<&'static str, String>,
    children: Vec<Node>,
}

#[derive(Debug)]
enum Node {
    Element(Element),
    Text(String),
}

impl Element {
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }

    fn has_class(&self, class: &str) -> bool {
        self.attribute("class")
            .is_some_and(|classes| classes.split_ascii_whitespace().any(|c| c == class))
    }

    /// The elements directly inside this one.
    fn child_elements(&self) -> impl Iterator<Item = &Self> {
        self.children.iter().filter_map(|child| match child {
            Node::Element(element) => Some(element),
            Node::Text(_) => None,
        })
    }

    /// The first element inside this one, at any depth, that `wanted` accepts.
    fn find(&self, wanted: &dyn Fn(&Self) -> bool) -> Option<&Self> {
        self.child_elements().find_map(|child| {
            if wanted(child) {
                Some(child)
            } else {
                child.find(wanted)
            }
        })
    }

    /// All the text inside this element, as it is.
    fn text(&self) -> String {
        let mut text = String::new();
        self.push_text(&mut text);
        text
    }

    fn push_text(&self, text: &mut String) {
        for child in &self.children {
            match child {
                Node::Text(run) => text.push_str(run),
                Node::Element(element) if element.name == "br" => text.push('\n'),
                Node::Element(element) => element.push_text(text),
            }
        }
    }
}

/// Whether `c` is removed from the page's text: what is removed from any text
/// shown ([`terminal::block`]), and the byte order mark.
fn is_removed(c: char) -> bool {
    terminal::is_removed_from_block(c) || c == '\u{feff}'
}

/// `text` without control and bidirectional-override characters, its line
/// breaks written as `\n`.
pub(crate) fn sanitize(text: &str) -> String {
    terminal::block(text).replace('\u{feff}', "")
}

/// The tree being built from the tokens.
struct TreeBuilder {
    root: Element,
    /// The elements open under the root, the outermost first.
    open: Vec<Element>,
    /// How many elements of each name are open beyond the depth limit.
    overflow: HashMap<String, usize>,
    /// The dropped element being skipped, and how deeply it is nested in
    /// itself.
    dropping: Option<(String, usize)>,
    nodes: usize,
    limits: Limits,
}

impl TreeBuilder {
    fn new(limits: Limits) -> Self {
        Self {
            root: Element::default(),
            open: Vec::new(),
            overflow: HashMap::new(),
            dropping: None,
            nodes: 0,
            limits,
        }
    }

    /// Whether the node limit has been reached.
    fn is_full(&self) -> bool {
        self.nodes >= self.limits.nodes
    }

    /// The innermost open element.
    fn current(&mut self) -> &mut Element {
        self.open.last_mut().unwrap_or(&mut self.root)
    }

    fn append(&mut self, node: Node) {
        self.nodes += 1;
        self.current().children.push(node);
    }

    fn text(&mut self, text: &str) {
        if self.dropping.is_some() {
            return;
        }
        if let Some(Node::Text(run)) = self.current().children.last_mut() {
            run.push_str(text);
            return;
        }
        self.append(Node::Text(text.to_string()));
    }

    fn start(&mut self, element: Element, self_closing: bool) {
        let name = element.name.as_str();
        if let Some((dropped, nesting)) = &mut self.dropping {
            if dropped == name && !self_closing {
                *nesting += 1;
            }
            return;
        }
        if DROPPED_ELEMENTS.contains(&name) {
            if !self_closing || RAW_TEXT_ELEMENTS.contains(&name) {
                self.dropping = Some((element.name, 1));
            }
            return;
        }
        if name == "iframe" {
            // The frame is kept, to say where it points; what is between its
            // tags is not page text.
            self.dropping = Some((element.name.clone(), 1));
            self.append(Node::Element(element));
            return;
        }
        self.close_implied(name);
        if VOID_ELEMENTS.contains(&name) || self_closing {
            self.append(Node::Element(element));
        } else if self.open.len() >= self.limits.depth {
            if BLOCK_ELEMENTS.contains(&name) {
                self.text(" ");
            }
            *self.overflow.entry(element.name).or_default() += 1;
        } else {
            self.nodes += 1;
            self.open.push(element);
        }
    }

    /// Closes the elements that the start of a `name` element ends without an
    /// end tag, such as the list item before the next one.
    fn close_implied(&mut self, name: &str) {
        let (ended, within): (&[&str], &[&str]) = match name {
            "li" => (&["li"], &["ol", "ul"]),
            "dt" | "dd" => (&["dd", "dt"], &["dl"]),
            "td" | "th" => (&["td", "th"], &["table", "tr"]),
            "tr" => (&["tr"], &["table", "tbody", "tfoot", "thead"]),
            "tbody" | "tfoot" | "thead" => (&["tbody", "tfoot", "thead"], &["table"]),
            _ => return,
        };
        for index in (0..self.open.len()).rev() {
            let open = self.open[index].name.as_str();
            if ended.contains(&open) {
                self.close_to(index);
                return;
            }
            if within.contains(&open) {
                return;
            }
        }
    }

    /// Closes the open element at `index` and every one inside it.
    fn close_to(&mut self, index: usize) {
        let closed = self
            .open
            .split_off(index)
            .into_iter()
            .rev()
            .reduce(|inner, mut outer| {
                outer.children.push(Node::Element(inner));
                outer
            });
        if let Some(element) = closed {
            self.current().children.push(Node::Element(element));
        }
    }

    fn end(&mut self, name: &str) {
        if let Some((dropped, nesting)) = &mut self.dropping {
            if dropped == name {
                *nesting -= 1;
                if *nesting == 0 {
                    self.dropping = None;
                }
            }
            return;
        }
        if let Some(count) = self.overflow.get_mut(name).filter(|count| **count > 0) {
            *count -= 1;
            if BLOCK_ELEMENTS.contains(&name) {
                self.text(" ");
            }
            return;
        }
        if let Some(index) = self.open.iter().rposition(|e| e.name == name) {
            self.close_to(index);
        }
    }

    fn finish(mut self) -> Element {
        self.close_to(0);
        self.root
    }
}

/// Reads `html` into a tree that keeps the attributes of `kept`, saying whether
/// the node limit cut it short.
fn parse(html: &str, limits: Limits, kept: &[&'static str]) -> (Element, bool) {
    // Reads the content of `script`, `style` and the like as text, so that
    // what looks like a tag inside it is not one.
    let mut emitter = DefaultEmitter::default();
    emitter.naively_switch_states(true);
    let tokenizer = Tokenizer::new_with_emitter(html, emitter);

    let mut builder = TreeBuilder::new(limits);
    let mut cut = false;
    for Ok(token) in tokenizer {
        if builder.is_full() {
            cut = true;
            break;
        }
        match token {
            Token::StartTag(tag) => {
                let element = Element {
                    name: String::from_utf8_lossy(&tag.name).into_owned(),
                    attributes: kept
                        .iter()
                        .filter_map(|kept| {
                            let value = tag.attributes.get(kept.as_bytes())?;
                            Some((*kept, sanitize(&String::from_utf8_lossy(value))))
                        })
                        .collect(),
                    children: Vec::new(),
                };
                builder.start(element, tag.self_closing);
            }
            Token::EndTag(tag) => builder.end(&String::from_utf8_lossy(&tag.name)),
            Token::String(text) => builder.text(&String::from_utf8_lossy(&text)),
            Token::Comment(_)
            | Token::Doctype(_)
            | Token::ProcessingInstruction(_)
            | Token::Error(_) => {}
        }
    }
    (builder.finish(), cut)
}

/// `text` with the characters that would make it HTML, a link, an image, a
/// code span or a fence escaped.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let needed = match c {
            // A `|` could make a table of the lines around it.
            '\\' | '`' | '[' | ']' | '~' | '|' => true,
            // A `<` that may open a tag or an autolink. One at the end of the
            // text may be followed by more.
            '<' => !chars
                .peek()
                .is_some_and(|next| next.is_ascii_digit() || matches!(next, '=' | '-')),
            _ => false,
        };
        if needed {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// `word`, escaped as the first of its line: so that it does not start a
/// heading, a quote or a list, or underline the line before it.
fn escape_line_start(word: &str) -> String {
    let all = |c: char| !word.is_empty() && word.chars().all(|w| w == c);
    // A line of `-` and `:` makes a table of the line before it.
    let delimiter = word.contains('-') && word.chars().all(|c| matches!(c, '-' | ':'));
    // A marker is one only on its own, as a space or the line's end follows it.
    if word.starts_with('>')
        || delimiter
        || matches!(word, "+" | "*")
        || all('#')
        || all('=')
        || (word.len() > 1 && (all('*') || all('_')))
    {
        return format!("\\{word}");
    }
    // `1.` and `1)` number a list.
    let number = word.len() - word.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    match &word[number..] {
        "." | ")" if number > 0 => format!("{}\\{}", &word[..number], &word[number..]),
        _ => word.to_string(),
    }
}

/// A markdown code span holding `code`.
fn code_span(code: &str) -> String {
    let longest = code
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let ticks = "`".repeat(longest + 1);
    let pad = if code.starts_with('`') || code.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{code}{pad}{ticks}")
}

/// Where a [`Writer`] stood, to take back what led to nothing.
#[derive(Clone, Copy)]
struct Position {
    length: usize,
    breaks: u8,
    blank_prefix: usize,
    space: bool,
    line_start: bool,
    item_start: bool,
}

/// Writes markdown, keeping the line prefixes of the blocks it is inside and
/// stopping at its limit.
struct Writer {
    out: String,
    /// What starts each line: quote markers and list indentation.
    prefix: String,
    /// Line breaks owed before the next text.
    breaks: u8,
    /// The length of the shortest prefix since the breaks were asked for, which
    /// a blank line between two blocks takes.
    blank_prefix: usize,
    /// Whether a space is owed before the next text.
    space: bool,
    /// Whether the current line holds its prefix and list marker only.
    line_start: bool,
    /// Whether a list marker has just been written, so that what the item
    /// starts with stays on its line.
    item_start: bool,
    /// Opening markers waiting for text to open on.
    opening: Vec<&'static str>,
    /// How many lists the text is inside; their blocks are not set apart by
    /// blank lines.
    lists: usize,
    limit: usize,
    full: bool,
}

impl Writer {
    fn new(limit: usize) -> Self {
        Self {
            out: String::new(),
            prefix: String::new(),
            breaks: 0,
            blank_prefix: 0,
            space: false,
            line_start: true,
            item_start: false,
            opening: Vec::new(),
            lists: 0,
            limit,
            full: false,
        }
    }

    fn position(&self) -> Position {
        Position {
            length: self.out.len(),
            breaks: self.breaks,
            blank_prefix: self.blank_prefix,
            space: self.space,
            line_start: self.line_start,
            item_start: self.item_start,
        }
    }

    /// Takes back everything written since `position`.
    fn rewind(&mut self, position: Position) {
        self.out.truncate(position.length);
        self.breaks = position.breaks;
        self.blank_prefix = position.blank_prefix;
        self.space = position.space;
        self.line_start = position.line_start;
        self.item_start = position.item_start;
    }

    fn request(&mut self, breaks: u8) {
        if self.item_start {
            return;
        }
        if self.breaks == 0 {
            self.blank_prefix = self.prefix.len();
        }
        self.breaks = self.breaks.max(breaks);
        self.space = false;
    }

    /// Starts a new line.
    fn line(&mut self) {
        self.request(1);
    }

    /// Sets what follows apart as a block.
    fn block(&mut self) {
        self.request(if self.lists > 0 { 1 } else { 2 });
    }

    fn push_prefix(&mut self, prefix: &str) -> usize {
        let length = self.prefix.len();
        self.prefix.push_str(prefix);
        length
    }

    fn pop_prefix(&mut self, length: usize) {
        self.prefix.truncate(length);
        self.blank_prefix = self.blank_prefix.min(length);
    }

    /// Writes the line breaks owed.
    fn flush(&mut self) {
        if self.out.is_empty() {
            self.out.push_str(&self.prefix);
            self.breaks = 0;
            return;
        }
        if self.breaks == 0 {
            return;
        }
        if self.breaks > 1 {
            self.out.push('\n');
            let blank = self.prefix[..self.blank_prefix.min(self.prefix.len())].trim_end();
            self.out.push_str(blank);
        }
        self.out.push('\n');
        self.out.push_str(&self.prefix);
        self.breaks = 0;
        self.line_start = true;
        self.space = false;
    }

    /// Whether `length` more bytes fit, with the line breaks, space and
    /// opening markers owed before them. Markdown is written whole or not at
    /// all, so that nothing is cut where it would change meaning; once something
    /// does not fit, nothing more is written.
    fn fits(&mut self, length: usize) -> bool {
        let lines = if self.out.is_empty() {
            self.prefix.len()
        } else {
            usize::from(self.breaks) * (self.prefix.len() + 1)
        };
        let space = usize::from(self.space && self.breaks == 0 && !self.line_start);
        let opening: usize = self.opening.iter().map(|marker| marker.len()).sum();
        self.full |= self.out.len() + lines + space + opening + length > self.limit;
        !self.full
    }

    /// Writes markdown that holds no line break, after any space, line breaks
    /// and opening markers owed.
    fn word(&mut self, word: &str) {
        if word.is_empty() || !self.fits(word.len()) {
            return;
        }
        self.flush();
        if self.space && !self.line_start {
            self.out.push(' ');
        }
        self.space = false;
        // `!` right before a link would make it an image.
        let first = self.opening.first().copied().unwrap_or(word);
        if first.starts_with('[') && self.out.ends_with('!') {
            self.out.insert(self.out.len() - 1, '\\');
        }
        for marker in self.opening.drain(..) {
            self.out.push_str(marker);
        }
        self.out.push_str(word);
        self.line_start = false;
        self.item_start = false;
    }

    /// Writes a closing marker right after the text it closes on, ahead of any
    /// space or line breaks owed.
    fn close(&mut self, marker: &str) {
        self.full |= self.out.len() + marker.len() > self.limit;
        if !self.full {
            self.out.push_str(marker);
        }
    }

    /// Writes page text, its runs of white space as single spaces.
    fn text(&mut self, text: &str) {
        let mut rest = text;
        while !self.full && !rest.is_empty() {
            let trimmed = rest.trim_start();
            if trimmed.len() < rest.len() {
                self.space = true;
            }
            let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
            let mut word = escape(&trimmed[..end]);
            let first = self.opening.is_empty() && (self.breaks > 0 || self.line_start);
            if first {
                word = escape_line_start(&word);
            }
            self.word(&word);
            rest = &trimmed[end..];
        }
    }

    /// Writes a whole line as it is, as in a code block or a table.
    fn raw_line(&mut self, line: &str) {
        if self.fits(line.len()) {
            self.put_line(line);
        }
    }

    /// [`Self::raw_line`] whatever the limit, for the line that ends what is
    /// already open.
    fn put_line(&mut self, line: &str) {
        self.own_line();
        if !self.line_start {
            self.line();
        }
        self.flush();
        self.out.push_str(line);
        // Even a blank line takes up its line.
        self.line_start = false;
        self.item_start = false;
    }

    /// Ends a task's line before a block: after its box, a fence or a quote
    /// marker would be text, and what it holds live markdown.
    fn own_line(&mut self) {
        if self.item_start && self.out.ends_with("] ") {
            self.item_start = false;
            self.line_start = false;
            self.line();
        }
    }

    /// Writes a list item's marker and returns the prefix length to restore
    /// when the item ends.
    fn item(&mut self, marker: &str) -> usize {
        self.own_line();
        // An item that starts with a list has the list on its marker's line: a
        // marker alone cannot always start a list, and what it holds would then
        // be indented too far to be read as what it is.
        if !self.item_start {
            self.line();
        }
        self.word(marker);
        // A task's box is part of its text, which starts two columns in.
        let indent = if marker.starts_with('-') {
            2
        } else {
            marker.len() + 1
        };
        let length = self.push_prefix(&" ".repeat(indent));
        self.out.push(' ');
        self.line_start = true;
        self.item_start = true;
        length
    }

    /// Ends the list item that [`Self::item`] started.
    fn end_item(&mut self, length: usize) {
        self.item_start = false;
        self.pop_prefix(length);
        self.line();
    }
}

/// Converts the elements of a page.
struct Renderer<'a> {
    base: Option<&'a Url>,
    writer: Writer,
}

impl Renderer<'_> {
    fn children(&mut self, element: &Element) {
        for child in &element.children {
            if self.writer.full {
                return;
            }
            match child {
                Node::Text(text) => self.writer.text(&sanitize(text)),
                Node::Element(element) => self.element(element),
            }
        }
    }

    fn element(&mut self, element: &Element) {
        let name = element.name.as_str();
        // A table of issues is written as it is, whatever it holds.
        if element.has_class("confluence-jim-macro")
            && element.find(&|e| e.name == "table").is_none()
            && element
                .find(&|e| e.has_class("issue-placeholder"))
                .is_some()
        {
            self.unrendered_jira(element);
            return;
        }
        if element.has_class("plugin_pagetree")
            && element
                .find(&|e| shows_a_tree(&e.name, e.attribute("href"), e.attribute("class")))
                .is_none()
        {
            self.writer.block();
            self.writer
                .word("(page tree macro: not rendered by Confluence)");
            self.writer.block();
            return;
        }
        if element.has_class("expand-control-text") {
            self.writer.block();
            self.inline(element, "**", "**");
            self.writer.block();
            return;
        }
        if let Some(label) = panel_label(element) {
            self.quote(element, Some(label));
            return;
        }
        match name {
            "a" => self.link(element),
            "b" | "strong" => self.inline(element, "**", "**"),
            "em" | "i" => self.inline(element, "*", "*"),
            "del" | "s" | "strike" => self.inline(element, "~~", "~~"),
            "code" | "kbd" | "samp" | "tt" => self.code(element),
            "br" => self.writer.line(),
            "hr" => {
                // Always a blank line before: `---` right under text would make
                // a heading of it.
                self.writer.request(2);
                self.writer.word("---");
                self.writer.request(2);
            }
            "h1" => self.heading(element, "# "),
            "h2" => self.heading(element, "## "),
            "h3" => self.heading(element, "### "),
            "h4" => self.heading(element, "#### "),
            "h5" => self.heading(element, "##### "),
            "h6" => self.heading(element, "###### "),
            "ul" | "ol" => self.list(element),
            "blockquote" => self.quote(element, None),
            "pre" => self.code_block(element),
            "table" => self.table(element),
            "img" => self.image(element),
            "iframe" => self.frame(element),
            "time" if element.text().trim().is_empty() => {
                self.writer
                    .text(element.attribute("datetime").unwrap_or_default());
            }
            _ if BLOCK_ELEMENTS.contains(&name) => {
                self.writer.block();
                self.children(element);
                self.writer.block();
            }
            _ => self.children(element),
        }
    }

    /// Writes an element's content between `open` and `close`, or on its own
    /// when it holds blocks, which markers cannot span.
    fn inline(&mut self, element: &Element, open: &'static str, close: &'static str) {
        if holds_blocks(element) {
            self.children(element);
            return;
        }
        let waiting = self.writer.opening.len();
        self.writer.opening.push(open);
        self.children(element);
        if self.writer.opening.len() > waiting {
            // Nothing was written, so nothing is opened.
            self.writer.opening.truncate(waiting);
        } else {
            self.writer.close(close);
        }
    }

    fn heading(&mut self, element: &Element, marker: &'static str) {
        self.writer.block();
        // A heading is one line, so one that holds blocks is not marked.
        if holds_blocks(element) {
            self.children(element);
        } else {
            let waiting = self.writer.opening.len();
            self.writer.opening.push(marker);
            self.children(element);
            self.writer.opening.truncate(waiting);
        }
        self.writer.block();
    }

    /// A link's address, when it is one that is kept.
    fn address(&self, href: &str) -> Option<String> {
        let href = href.trim();
        // An anchor within the page leads nowhere in the markdown.
        if href.is_empty() || href.starts_with('#') {
            return None;
        }
        let mut url = match Url::parse(href) {
            Ok(url) => url,
            Err(url::ParseError::RelativeUrlWithoutBase) => self.base?.join(href).ok()?,
            Err(_) => return None,
        };
        if !matches!(url.scheme(), "http" | "https" | "mailto") {
            return None;
        }
        if url.host_str() == Some(MEDIA_HOST) {
            url.set_query(None);
        }
        let mut address = String::new();
        for c in url.as_str().chars() {
            match c {
                ' ' => address.push_str("%20"),
                '"' => address.push_str("%22"),
                '(' => address.push_str("%28"),
                ')' => address.push_str("%29"),
                '<' => address.push_str("%3C"),
                '>' => address.push_str("%3E"),
                '\\' => address.push_str("%5C"),
                '`' => address.push_str("%60"),
                '|' => address.push_str("%7C"),
                c => address.push(c),
            }
        }
        (address.len() <= MAX_URL_BYTES).then_some(address)
    }

    fn link(&mut self, element: &Element) {
        // A mention is a name; its address only holds the account ID.
        let address = element
            .attribute("href")
            .filter(|_| !element.has_class("confluence-userlink"))
            .and_then(|href| Some((href, self.address(href)?)));
        let Some((href, address)) = address else {
            self.children(element);
            return;
        };
        let text = element.text();
        let text = text.trim();
        if text == href || text == address {
            self.writer.word(&format!("<{address}>"));
            return;
        }
        if holds_blocks(element) {
            self.children(element);
            self.writer.space = true;
            self.writer.word(&format!("(<{address}>)"));
            return;
        }
        let waiting = self.writer.opening.len();
        self.writer.opening.push("[");
        self.children(element);
        if self.writer.opening.len() > waiting {
            self.writer.opening.truncate(waiting);
        } else {
            self.writer.close(&format!("]({address})"));
        }
    }

    fn code(&mut self, element: &Element) {
        let code = sanitize(&element.text()).replace(['\n', '\t'], " ");
        if code.trim().is_empty() {
            self.writer.space = true;
            return;
        }
        // Two runs of backticks that touch would read as one.
        if self.writer.out.ends_with('`') {
            self.writer.space = true;
        }
        self.writer.word(&code_span(&code));
    }

    fn code_block(&mut self, element: &Element) {
        let code = sanitize(&element.text());
        // A line break right after `<pre>` is layout.
        let code = code.strip_prefix('\n').unwrap_or(&code).trim_end();
        let language: String = element
            .attribute("data-syntaxhighlighter-params")
            .and_then(|params| {
                params
                    .split(';')
                    .find_map(|param| param.trim().strip_prefix("brush:"))
            })
            .unwrap_or_default()
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '#' | '.' | '_'))
            .take(32)
            .collect();
        let fence = CodeFence::delimiter_for(code, &language);
        // A blank line before the fence: should it ever be indented too far to
        // open a code block of its own, it and its lines are indented code,
        // never text of a paragraph above.
        self.writer.request(2);
        let opener = format!("{fence}{language}");
        if !self.writer.fits(opener.len()) {
            return;
        }
        self.writer.put_line(&opener);
        for line in code.split('\n') {
            if self.writer.full {
                break;
            }
            self.writer.raw_line(line);
        }
        // Written even past the limit, so that what follows is not code.
        self.writer.put_line(&fence);
        self.writer.block();
    }

    fn list(&mut self, list: &Element) {
        let ordered = list.name == "ol";
        let tasks = list.has_class("inline-task-list");
        let mut number: u64 = list
            .attribute("start")
            .and_then(|start| start.trim().parse().ok())
            .unwrap_or(1);
        self.writer.block();
        self.writer.lists += 1;
        // Whether the last thing written was an item of this list.
        let mut after_item = false;
        // What is directly in the list after an item belongs to that item, at
        // the column its text starts at.
        let mut indent = 0;
        for child in &list.children {
            if self.writer.full {
                break;
            }
            match child {
                Node::Element(item) if item.name == "li" => {
                    let marker = if tasks {
                        let done = if item.has_class("checked") { "x" } else { " " };
                        format!("- [{done}]")
                    } else if ordered {
                        format!("{}.", number.min(MAX_ITEM_NUMBER))
                    } else {
                        "-".to_string()
                    };
                    self.writer.own_line();
                    let before = self.writer.position();
                    // Right under a line of text, a list numbered from other
                    // than one would be more of the text.
                    if !after_item && ordered && number != 1 {
                        self.writer.request(2);
                    }
                    number = number.saturating_add(1);
                    let length = self.writer.item(&marker);
                    let marked = self.writer.out.len();
                    self.children(item);
                    // A marker alone is not always read as one, so an item
                    // with nothing in it is left out. A task has its box.
                    if !tasks && self.writer.out.len() == marked {
                        self.writer.pop_prefix(length);
                        self.writer.rewind(before);
                    } else {
                        after_item = true;
                        indent = self.writer.prefix.len() - length;
                        self.writer.end_item(length);
                    }
                }
                // A list directly inside a list, or stray text.
                Node::Element(element) => {
                    after_item = false;
                    let length = self.writer.push_prefix(&" ".repeat(indent));
                    self.element(element);
                    self.writer.pop_prefix(length);
                }
                Node::Text(text) if text.trim().is_empty() => {}
                Node::Text(text) => {
                    after_item = false;
                    indent = 0;
                    self.writer.text(&sanitize(text));
                }
            }
        }
        self.writer.lists -= 1;
        self.writer.block();
    }

    fn quote(&mut self, element: &Element, label: Option<&str>) {
        self.writer.own_line();
        self.writer.block();
        let length = self.writer.push_prefix("> ");
        // A quote that starts a list item starts on the marker's line.
        let marked = self.writer.item_start.then(|| {
            let before = self.writer.position();
            self.writer.out.push_str("> ");
            (before, self.writer.out.len())
        });
        if let Some(label) = label {
            self.writer.word(label);
            self.writer.line();
        }
        self.children(element);
        self.writer.pop_prefix(length);
        if let Some((before, end)) = marked {
            if self.writer.out.len() == end {
                // It held nothing.
                self.writer.rewind(before);
            }
        }
        self.writer.block();
    }

    fn image(&mut self, image: &Element) {
        if DECORATIVE_IMAGES.iter().any(|class| image.has_class(class)) {
            return;
        }
        if let Some(emoji) = image.attribute("data-emoji-fallback") {
            self.writer.text(emoji);
            return;
        }
        let alt = image.attribute("alt").unwrap_or_default().trim();
        if image.has_class("emoticon") && !alt.is_empty() {
            self.writer.text(alt);
            return;
        }
        if image.has_class("wysiwyg-unknown-macro") {
            let name = image
                .attribute("src")
                .and_then(|src| self.macro_name(src))
                .unwrap_or_default();
            self.placeholder("unrendered macro", &name);
            return;
        }
        let name = if alt.is_empty() {
            image
                .attribute("data-linked-resource-default-alias")
                .map(str::to_string)
                .or_else(|| {
                    file_name(
                        image
                            .attribute("data-image-src")
                            .or_else(|| image.attribute("src"))?,
                    )
                })
                .unwrap_or_default()
        } else {
            alt.to_string()
        };
        self.placeholder("image", &name);
    }

    /// The macro a placeholder image's address names.
    fn macro_name(&self, src: &str) -> Option<String> {
        let url = Url::options().base_url(self.base).parse(src).ok()?;
        url.query_pairs()
            .find(|(key, _)| key == "name")
            .map(|(_, name)| sanitize(&name))
    }

    /// Writes `(what)`, or `(what: name)`, for content that is not text.
    fn placeholder(&mut self, what: &str, name: &str) {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() {
            self.writer.word(&format!("({what})"));
        } else {
            self.writer.word(&format!("({what}: {})", escape(&name)));
        }
    }

    fn frame(&mut self, frame: &Element) {
        self.writer.block();
        match frame.attribute("src").and_then(|src| self.address(src)) {
            Some(address) => self
                .writer
                .word(&format!("(embedded content: <{address}>)")),
            None => self.writer.word("(embedded content)"),
        }
        self.writer.block();
    }

    /// A Jira macro that Confluence left for the browser to fill in: the
    /// issue it links to, without the placeholder text.
    fn unrendered_jira(&mut self, element: &Element) {
        const NOTE: &str = "(issue details not rendered by Confluence)";
        match element.find(&|e| e.name == "a" && e.attribute("href").is_some()) {
            Some(link) => {
                self.link(link);
                self.writer.space = true;
                self.writer.word(NOTE);
            }
            None => self.writer.word("(Jira macro not rendered by Confluence)"),
        }
    }

    /// The markdown of `element`'s content on its own, with `limit` bytes to
    /// spend.
    fn fragment(&self, element: &Element, limit: usize) -> (String, bool) {
        let mut renderer = Renderer {
            base: self.base,
            writer: Writer::new(limit),
        };
        renderer.children(element);
        (renderer.writer.out, renderer.writer.full)
    }

    fn table(&mut self, table: &Element) {
        let mut rows: Vec<Vec<&Element>> = Vec::new();
        let mut captions = Vec::new();
        collect_rows(table, &mut rows, &mut captions);
        // A row without a cell says something only under a cell that spans it.
        let leading = rows.iter().take_while(|row| row.is_empty()).count();
        rows.drain(..leading);
        self.writer.block();
        for caption in captions {
            self.inline(caption, "**", "**");
            self.writer.block();
        }
        let width = rows
            .iter()
            .map(|row| row.iter().map(|cell| span(cell, "colspan")).sum::<usize>())
            .max()
            .unwrap_or_default();
        // A markdown table's cell is one line, which a code block or a table
        // inside it cannot be.
        let blocks = width > MAX_COLUMNS
            || rows.iter().flatten().any(|cell| {
                cell.find(&|e| matches!(e.name.as_str(), "pre" | "table"))
                    .is_some()
            });
        if blocks {
            self.table_as_blocks(&rows);
        } else if width > 0 {
            self.pipe_table(&rows, width);
            self.writer.request(2);
        }
        self.writer.block();
    }

    fn table_as_blocks(&mut self, rows: &[Vec<&Element>]) {
        for (index, row) in rows.iter().filter(|row| !row.is_empty()).enumerate() {
            if self.writer.full {
                return;
            }
            self.writer.block();
            self.writer.word(&format!("(table row {})", index + 1));
            self.writer.lists += 1;
            for cell in row {
                let length = self.writer.item("-");
                let marked = self.writer.out.len();
                self.children(cell);
                // Each cell keeps its place.
                if self.writer.out.len() == marked {
                    self.writer.word("(empty)");
                }
                self.writer.end_item(length);
            }
            self.writer.lists -= 1;
        }
    }

    fn pipe_table(&mut self, rows: &[Vec<&Element>], width: usize) {
        // Set apart even in a list: a line right after a table is another row
        // of it, which a `|` in a code span would split.
        self.writer.request(2);
        let header_first = rows
            .first()
            .is_some_and(|row| row.iter().all(|cell| cell.name == "th"));
        if !header_first {
            self.writer.raw_line(&pipe_row(&vec![String::new(); width]));
            self.writer
                .raw_line(&pipe_row(&vec!["---".to_string(); width]));
        }
        // The rows below that each column's cell still covers.
        let mut covered = vec![0usize; width];
        for (index, row) in rows.iter().enumerate() {
            if row.is_empty() && covered.iter().all(|rows| *rows == 0) {
                continue;
            }
            let mut cells: Vec<String> = Vec::new();
            for cell in row {
                while covered.get(cells.len()).is_some_and(|rows| *rows > 0) {
                    covered[cells.len()] -= 1;
                    cells.push(String::new());
                }
                let remaining = self.writer.limit.saturating_sub(self.writer.out.len());
                let (markdown, full) = self.fragment(cell, remaining);
                let below = span(cell, "rowspan") - 1;
                for column in 0..span(cell, "colspan") {
                    if let Some(rows) = covered.get_mut(cells.len()) {
                        *rows = below;
                    }
                    cells.push(if column == 0 {
                        one_line(&markdown)
                    } else {
                        String::new()
                    });
                }
                if full {
                    self.writer.raw_line(&pipe_row(&cells));
                    self.writer.full = true;
                    return;
                }
            }
            let reached = cells.len();
            for (column, rows) in covered.iter_mut().enumerate().skip(reached) {
                if *rows > 0 {
                    *rows -= 1;
                    cells.resize(column + 1, String::new());
                }
            }
            let header = index == 0 && header_first;
            if header {
                cells.resize(width.max(cells.len()), String::new());
            }
            self.writer.raw_line(&pipe_row(&cells));
            if header {
                self.writer
                    .raw_line(&pipe_row(&vec!["---".to_string(); cells.len()]));
            }
            if self.writer.full {
                return;
            }
        }
    }
}

/// Whether an element inside a page tree says that Confluence showed the tree,
/// or why it could not: an entry, a link somewhere, or an error. The controls
/// that expand a tree and search it, which it renders around an empty one, are
/// none of these.
pub(crate) fn shows_a_tree(name: &str, href: Option<&str>, class: Option<&str>) -> bool {
    name == "li"
        || (name == "a" && href.is_some_and(|href| !href.starts_with('#')))
        || class.is_some_and(|classes| {
            classes
                .split_ascii_whitespace()
                .any(|class| class == "errorMessage")
        })
}

/// Whether there is a block anywhere inside `element`.
fn holds_blocks(element: &Element) -> bool {
    element
        .find(&|e| BLOCK_ELEMENTS.contains(&e.name.as_str()))
        .is_some()
}

/// The label of a Confluence information panel.
fn panel_label(element: &Element) -> Option<&'static str> {
    [
        ("confluence-information-macro-information", "**Info:**"),
        ("confluence-information-macro-note", "**Note:**"),
        ("confluence-information-macro-tip", "**Tip:**"),
        ("confluence-information-macro-warning", "**Warning:**"),
    ]
    .into_iter()
    .find_map(|(class, label)| element.has_class(class).then_some(label))
}

/// The rows of a table, each as its cells, and its captions.
fn collect_rows<'a>(
    element: &'a Element,
    rows: &mut Vec<Vec<&'a Element>>,
    captions: &mut Vec<&'a Element>,
) {
    for child in element.child_elements() {
        match child.name.as_str() {
            "tr" => {
                let cells: Vec<&Element> = child
                    .child_elements()
                    .filter(|cell| matches!(cell.name.as_str(), "td" | "th"))
                    .collect();
                rows.push(cells);
            }
            "caption" => captions.push(child),
            "tbody" | "tfoot" | "thead" => collect_rows(child, rows, captions),
            _ => {}
        }
    }
}

/// The columns or rows a cell covers, `1` to one more than [`MAX_COLUMNS`].
fn span(cell: &Element, attribute: &str) -> usize {
    cell.attribute(attribute)
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_COLUMNS + 1)
}

/// A table cell's markdown on one line.
fn one_line(markdown: &str) -> String {
    markdown
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("<br>")
        .chars()
        .fold((String::new(), false), |(mut line, escaped), c| {
            // A code span's pipes are not escaped yet, and would end the cell.
            if c == '|' && !escaped {
                line.push('\\');
            }
            line.push(c);
            (line, c == '\\' && !escaped)
        })
        .0
}

fn pipe_row(cells: &[String]) -> String {
    let mut row = String::from("|");
    for cell in cells {
        row.push(' ');
        row.push_str(cell);
        if !cell.is_empty() {
            row.push(' ');
        }
        row.push('|');
    }
    row
}

/// The file name at the end of an address, when it looks like one.
fn file_name(address: &str) -> Option<String> {
    let path = address.split(['?', '#']).next()?;
    let name = path.rsplit('/').next()?;
    (name.contains('.')).then(|| {
        percent_encoding::percent_decode_str(name)
            .decode_utf8_lossy()
            .chars()
            .filter(|c| !is_removed(*c))
            .collect()
    })
}

/// Converts the rendered HTML of a page or blog post to markdown. Relative
/// links resolve against `instance_url`.
pub(crate) fn html_to_markdown(html: &str, instance_url: &str) -> String {
    html_to_markdown_within(html, instance_url, Limits::default())
}

/// [`html_to_markdown`] under `limits`.
pub(crate) fn html_to_markdown_within(html: &str, instance_url: &str, limits: Limits) -> String {
    let mut end = html.len().min(limits.html_bytes);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let (root, nodes_cut) = parse(&html[..end], limits, &KEPT_ATTRIBUTES);
    let base = Url::parse(instance_url).ok();
    let mut renderer = Renderer {
        base: base.as_ref(),
        writer: Writer::new(limits.output_bytes),
    };
    renderer.children(&root);

    let Writer { out, full, .. } = renderer.writer;
    let mut markdown = out.trim_end().to_string();
    if full || nodes_cut || end < html.len() {
        if !markdown.is_empty() {
            markdown.push_str("\n\n");
        }
        markdown.push_str(TRUNCATED_NOTICE);
    }
    if !markdown.is_empty() {
        markdown.push('\n');
    }
    markdown
}

/// What ends the markdown of a page too large to convert in full.
pub(crate) const TRUNCATED_NOTICE: &str =
    "(rendered output truncated: the page is too large to convert in full)";

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://example.atlassian.net";

    fn markdown(html: &str) -> String {
        html_to_markdown(html, SITE)
    }

    fn within(html: &str, limits: Limits) -> String {
        html_to_markdown_within(html, SITE, limits)
    }

    #[track_caller]
    fn assert_markdown(html: &str, expected: &str) {
        assert_eq!(markdown(html), format!("{expected}\n"), "{html}");
    }

    #[track_caller]
    fn assert_empty(html: &str) {
        assert_eq!(markdown(html), "", "{html}");
    }

    #[test]
    fn paragraphs_headings_and_breaks() {
        assert_markdown(
            "<h1>One</h1>\n<p>a  b\n c</p><h2>Two</h2><h3>3</h3><h4>4</h4><h5>5</h5><h6>6</h6>\
             <p>x<br/>y</p><hr/><div>z</div>",
            "# One\n\na b c\n\n## Two\n\n### 3\n\n#### 4\n\n##### 5\n\n###### 6\n\nx\ny\n\n---\
             \n\nz",
        );
        assert_empty("");
        assert_empty("<h2> </h2><p></p><div>  </div>");
        // An empty heading leaves no marker for the next text.
        assert_markdown("<h2></h2><p>after</p>", "after");
    }

    #[test]
    fn emphasis_marks_hug_their_text() {
        assert_markdown(
            "<p>a<strong> bold </strong>b <em>it</em> <b>b</b> <i>i</i> <del>d</del> <s>s</s> \
             <strike>k</strike> <u>u</u></p>",
            "a **bold** b *it* **b** *i* ~~d~~ ~~s~~ ~~k~~ u",
        );
        assert_markdown("<p>a <strong> </strong><em></em> b</p>", "a b");
        assert_markdown("<p><strong><em>both</em></strong></p>", "***both***");
        // Markers cannot span blocks.
        assert_markdown("<strong><p>one</p><p>two</p></strong>", "one\n\ntwo");
    }

    #[test]
    fn lists_nest_number_and_tick() {
        assert_markdown(
            "<p>before</p><ul><li><p>outer</p><ul><li><p>inner</p></li></ul></li><li>last</li>\
             </ul><ol start=\"9\"><li>nine</li><li><p>ten</p><p>more</p></li></ol><p>after</p>",
            "before\n\n- outer\n  - inner\n- last\n\n9. nine\n10. ten\n    more\n\nafter",
        );
        assert_markdown(
            "<ul class=\"inline-task-list\"><li class=\"checked\">done</li><li>open</li></ul>",
            "- [x] done\n- [ ] open",
        );
        // An empty item, an item that starts with a list, a list directly in a
        // list and text between items.
        assert_markdown(
            "<ul><li></li><li><ul><li>deep</li></ul></li><ul><li>direct</li></ul>stray</ul>",
            "- - deep\n  - direct\nstray",
        );
        assert_markdown("<ol start=\"x\"><li>one</li></ol>", "1. one");
        // Items with no end tag end at the next one.
        assert_markdown("<ul><li>a<li>b</ul>", "- a\n- b");
        assert_markdown("<dl><dt>term<dd>meaning</dl>", "term\n\nmeaning");
    }

    #[test]
    fn quotes_and_panels() {
        assert_markdown(
            "<p>a</p><blockquote><p>one</p><p>two</p></blockquote><blockquote>three</blockquote>",
            "a\n\n> one\n>\n> two\n\n> three",
        );
        for (class, label) in [
            ("information", "Info"),
            ("note", "Note"),
            ("tip", "Tip"),
            ("warning", "Warning"),
        ] {
            assert_markdown(
                &format!(
                    "<div class=\"confluence-information-macro \
                     confluence-information-macro-{class}\"><p class=\"title\">T</p><span \
                     class=\"aui-icon\"></span><div><p>body</p></div></div>"
                ),
                &format!("> **{label}:**\n>\n> T\n>\n> body"),
            );
        }
        assert_markdown(
            "<div class=\"expand-container\"><div class=\"expand-control\"><span \
             class=\"expand-control-icon\"><img class=\"expand-control-image\" \
             src=\"/images/grey_arrow_down.png\"></span><span class=\"expand-control-text\">More\
             </span></div><div class=\"expand-content\"><p>hidden text</p></div></div>",
            "**More**\n\nhidden text",
        );
    }

    #[test]
    fn code_blocks_keep_their_lines_under_a_fence_they_cannot_close() {
        assert_markdown(
            "<p>a</p><pre data-syntaxhighlighter-params=\"brush: java; gutter: false\">\nclass A \
             {\n\n  &lt;b&gt; [x](y)\n}\n</pre><p>b</p>",
            "a\n\n```java\nclass A {\n\n  <b> [x](y)\n}\n```\n\nb",
        );
        assert_markdown(
            "<pre>```\nnot the end\n````</pre>",
            "`````\n```\nnot the end\n````\n`````",
        );
        // A language is a word, so it cannot add to the fence line.
        assert_markdown(
            "<pre data-syntaxhighlighter-params=\"brush: c++ ```evil; x\">y</pre>",
            "```c++\ny\n```",
        );
        assert_markdown(
            "<ul><li><pre><span>one</span><br/><span>two</span></pre></li></ul>\
             <blockquote><pre>q\n\nr</pre></blockquote>",
            "- ```\n  one\n  two\n  ```\n\n> ```\n> q\n> \n> r\n> ```",
        );
        assert_markdown("<p>a</p><pre></pre>", "a\n\n```\n\n```");
    }

    #[test]
    fn code_spans_are_wider_than_the_backticks_inside() {
        assert_markdown(
            "<p><code>a_b</code> <kbd>k</kbd> <samp>s</samp> <tt>t</tt> <code>a`b</code> \
             <code>`x``</code></p>",
            "`a_b` `k` `s` `t` ``a`b`` ``` `x`` ```",
        );
        assert_markdown("<p><code>a</code><code>b</code></p>", "`a` `b`");
        assert_markdown("<p>x<code> </code>y<code></code></p>", "x y");
        assert_markdown("<p><code>two\nlines</code></p>", "`two lines`");
    }

    #[test]
    fn links_are_kept_only_to_the_web_and_mail() {
        assert_markdown(
            "<p><a href=\"https://example.com/a(b) c\">one</a> <a \
             href=\"/wiki/spaces/SPACE/overview\">two</a> <a \
             href=\"mailto:a@example.com\">mail</a></p>",
            "[one](https://example.com/a%28b%29%20c) \
             [two](https://example.atlassian.net/wiki/spaces/SPACE/overview) \
             [mail](mailto:a@example.com)",
        );
        for href in [
            "javascript:alert(1)",
            " JavaScript:alert(1)",
            "java&#10;script:alert(1)",
            "data:text/html,x",
            "vbscript:x",
            "file:///etc/passwd",
            "ftp://example.com/f",
            "#anchor",
            "",
            "https://[bad",
        ] {
            assert_markdown(&format!("<p><a href=\"{href}\">text</a></p>"), "text");
        }
        assert_markdown("<p><a name=\"x\">no address</a></p>", "no address");
        // A link with nothing to show is left out.
        assert_markdown("<p>a<a href=\"https://example.com\"> </a>b</p>", "a b");
        // An address shown as its own text is written once.
        assert_markdown(
            "<p><a href=\"https://example.com/x\">https://example.com/x</a></p>",
            "<https://example.com/x>",
        );
        // A mention is a name: its address only holds the account ID.
        assert_markdown(
            "<p><a class=\"confluence-userlink\" href=\"https://example.com/people/1\">A \
             User</a></p>",
            "A User",
        );
        assert_markdown(
            "<a href=\"https://example.com\"><div>card</div></a>",
            "card\n\n(<https://example.com/>)",
        );
        // Nothing a page writes in an address leaves the link.
        assert_markdown(
            "<p><a href=\"https://example.com/?q=&lt;`|&quot;\\>)\">x</a></p>",
            "[x](https://example.com/?q=%3C%60%7C%22%5C%3E%29)",
        );
        assert_markdown(
            "<p><a href=\"mailto:a@example.com?subject=a (b)\u{202e}\">x</a></p>",
            "[x](mailto:a@example.com?subject=a%20%28b%29)",
        );
        // A mail address is not encoded as a web address is.
        assert_markdown(
            "<p><a href=\"mailto:&quot;a b&quot; &lt;c&gt;@example.com\">x</a></p>",
            "[x](mailto:%22a%20b%22%20%3Cc%3E@example.com)",
        );
        let long = format!(
            "<p><a href=\"https://example.com/{}\">x</a></p>",
            "a".repeat(3000)
        );
        assert_markdown(&long, "x");
    }

    #[test]
    fn a_media_address_loses_its_access_token() {
        assert_markdown(
            "<p><a href=\"https://api.media.atlassian.com/file/1/binary?token=secret\">f</a></p>",
            "[f](https://api.media.atlassian.com/file/1/binary)",
        );
        let image = markdown(
            "<img src=\"https://api.media.atlassian.com/file/1/binary?token=secret&amp;name=\">",
        );
        assert_eq!(image, "(image)\n");
    }

    #[test]
    fn a_relative_link_needs_a_site() {
        assert_eq!(
            html_to_markdown("<a href=\"/wiki\">x</a>", "not a url"),
            "x\n"
        );
    }

    #[test]
    fn images_are_named_and_their_addresses_dropped() {
        let html = "<p><img class=\"emoticon\" data-emoji-fallback=\"\u{1f642}\" alt=\"(smile)\" \
                    src=\"https://t.example/s.png\"> <img class=\"emoticon\" alt=\"(sad)\" \
                    src=\"https://t.example/s.png\"> <img alt=\"A [chart]\" \
                    src=\"https://t.example/c.png\"> <img \
                    data-linked-resource-default-alias=\"alias.png\" src=\"https://t.example/x\"> \
                    <img data-image-src=\"https://t.example/dl/my%20photo.png?token=secret\" \
                    src=\"https://t.example/thumb\"> <img src=\"https://t.example/plain\"> <img>\
                    <img class=\"waiting-image\" alt=\"Please wait\" src=\"/wait.gif\"></p>";
        let text = markdown(html);
        assert_eq!(
            text,
            "\u{1f642} (sad) (image: A \\[chart\\]) (image: alias.png) (image: my photo.png) \
             (image) (image)\n"
        );
        assert!(!text.contains("t.example"), "{text}");
    }

    #[test]
    fn an_unrendered_macro_is_named() {
        assert_markdown(
            "<img class=\"wysiwyg-unknown-macro\" \
             src=\"https://example.atlassian.net/placeholder/unknown-macro?name=my-macro&amp;v=2\">",
            "(unrendered macro: my-macro)",
        );
        assert_markdown(
            "<img class=\"wysiwyg-unknown-macro\" src=\"/placeholder/unknown-macro?name=rel\">",
            "(unrendered macro: rel)",
        );
        assert_markdown(
            "<img class=\"wysiwyg-unknown-macro\">",
            "(unrendered macro)",
        );
    }

    #[test]
    fn a_frame_is_named_by_its_address_and_never_read() {
        assert_markdown(
            "<p>a</p><iframe src=\"https://video.example/v\"><script>x()</script>inside</iframe>\
             <p>b</p>",
            "a\n\n(embedded content: <https://video.example/v>)\n\nb",
        );
        assert_markdown(
            "<iframe src=\"javascript:alert(1)\"></iframe>",
            "(embedded content)",
        );
        // A frame closed in its own tag still has no text of its own.
        assert_markdown(
            "<iframe src=\"https://video.example/v\" />hidden</iframe>shown",
            "(embedded content: <https://video.example/v>)\n\nshown",
        );
    }

    #[test]
    fn what_is_not_page_text_is_dropped() {
        let html = "<!DOCTYPE html><?pi x?><title>T</title><p>a</p>\
                    <style type='text/css'>/*<![CDATA[*/div {x: 1}/*]]>*/</style>\
                    <script type=\"text/javascript\">alert(\"<p>no</p>\")</script>\
                    <noscript><p>no</p></noscript><noembed>no</noembed><noframes>no</noframes>\
                    <svg><svg><text>no</text></svg><text>no</text></svg><svg/><math><mi>no</mi>\
                    </math><template><template>no</template>no</template><object><p>no</p>\
                    </object><applet>no</applet><canvas>no</canvas><select><option>no</option>\
                    </select><textarea>no</textarea>\
                    <frameset>no</frameset><!-- no --><input value=\"no\"><embed src=\"x\">\
                    <p onclick=\"alert(1)\" style=\"x\">b</p>";
        assert_eq!(markdown(html), "a\n\nb\n");
        // A player's own text says what to do without it, so it is kept, and
        // what it would load is not.
        assert_markdown(
            "<video src=\"/v.mp4\"><source src=\"/v.webm\">no player</video>",
            "no player",
        );
        // A script that closes itself is still a script, and one never closed
        // hides the rest.
        assert_markdown("<p>a</p><script />b()</script><p>c</p>", "a\n\nc");
        assert_markdown("<p>a</p><script>b()<p>c</p>", "a");
        assert_markdown("<p>a</p><plaintext>rest</plaintext><p>c</p>", "a");
    }

    #[test]
    fn control_and_reordering_characters_are_removed() {
        assert_markdown(
            "<p>a\u{0}\u{7}\u{1b}[31mb&#27;\u{9b}\u{85}c\u{202e}\u{2066}\u{200f}\u{61c}\u{feff}d\
             </p><pre>e\u{1b}]0;title\u{7}\r\nf\rg\th</pre><p><code>i\u{1b}</code> <img \
             alt=\"j\u{1b}\nk\"> <a href=\"https://example.com/\u{1b}\">l\u{8}</a></p>",
            "a\\[31mbcd\n\n```\ne\\]0;title\nf\ng\th\n```\n\n`i` (image: j k) \
             [l](https://example.com/)"
                .replace("e\\]0;title", "e]0;title")
                .as_str(),
        );
        assert_eq!(sanitize("a\u{1b}b\r\nc\u{9f}"), "ab\nc");
    }

    #[test]
    fn text_cannot_become_markup() {
        assert_markdown(
            "<p>&lt;img src=x onerror=alert(1)&gt; &lt;/p&gt; &lt;!-- c --&gt; ![i](https://x.y) \
             [l](javascript:1) `tick ~~~ a\\[b</p>",
            "\\<img src=x onerror=alert(1)> \\</p> \\<!-- c --> !\\[i\\](https://x.y) \
             \\[l\\](javascript:1) \\`tick \\~\\~\\~ a\\\\\\[b",
        );
        // Comparisons need no escape.
        assert_markdown("<p>a &lt;= b &lt;5 c&lt;-d</p>", "a <= b <5 c<-d");
        // A `<` at the end of a run may be followed by a tag name.
        assert_markdown("<p><span>&lt;</span><span>img&gt;</span></p>", "\\<img>");
    }

    #[test]
    fn a_single_jira_issue_left_to_the_browser_shows_its_link_only() {
        let html = "<p>Issue: <span class=\"confluence-jim-macro jira-issue\" \
                    data-jira-key=\"PROJ-1\"><a \
                    href=\"https://example.atlassian.net/browse/PROJ-1\" \
                    class=\"jira-issue-key\"><span class=\"aui-icon issue-placeholder\"></span>\
                    PROJ-1</a> - <span class=\"summary\">Getting issue details...</span> <span \
                    class=\"aui-lozenge issue-placeholder\">STATUS</span></span> end.</p>";
        assert_markdown(
            html,
            "Issue: [PROJ-1](https://example.atlassian.net/browse/PROJ-1) (issue details not \
             rendered by Confluence) end.",
        );
        assert_markdown(
            "<span class=\"confluence-jim-macro\"><span class=\"issue-placeholder\"></span>\
             Getting issues...</span>",
            "(Jira macro not rendered by Confluence)",
        );
        assert_markdown(
            "<div class=\"confluence-jim-macro\"><table><tr><td>PROJ-1</td><td><span \
             class=\"issue-placeholder\"></span>x</td></tr></table></div>",
            "| | |\n| --- | --- |\n| PROJ-1 | x |",
        );
    }

    #[test]
    fn a_page_tree_left_to_the_browser_is_named() {
        assert_markdown(
            "<div class=\"plugin_pagetree\"><ul></ul><fieldset><input value=\"x\"></fieldset>\
             </div>",
            "(page tree macro: not rendered by Confluence)",
        );
        assert_markdown(
            "<div class=\"plugin_pagetree\"><ul><li><a href=\"/wiki/p\">Child</a></li></ul></div>",
            "- [Child](https://example.atlassian.net/wiki/p)",
        );
        // The controls Confluence renders around an empty tree are not a tree.
        assert_markdown(
            "<div class=\"plugin_pagetree\"><form><input></form><a href=\"#\">Expand all</a>\
             <ul></ul></div>",
            "(page tree macro: not rendered by Confluence)",
        );
        // An error Confluence reports for the macro is shown.
        assert_markdown(
            "<div class=\"plugin_pagetree\"><span class=\"errorMessage\">No such root.</span></div>",
            "No such root.",
        );
    }

    #[test]
    fn an_empty_date_shows_its_value() {
        assert_markdown(
            "<p><time datetime=\"2026-01-02\"></time> <time datetime=\"x\">2 Jan</time> <time>\
             </time></p>",
            "2026-01-02 2 Jan",
        );
    }

    #[test]
    fn a_table_is_a_pipe_table() {
        assert_markdown(
            "<p>a</p><table><caption>Cap</caption><colgroup><col></colgroup><thead><tr><th><p>H1\
             </p></th><th>H2</th></tr></thead><tbody><tr></tr><tr><td><p>x|y</p><p>z</p></td>\
             <td><ul><li>i</li><li>j</li></ul></td></tr></tbody></table><p>b</p>",
            "a\n\n**Cap**\n\n| H1 | H2 |\n| --- | --- |\n| x\\|y<br>z | - i<br>- j |\n\nb",
        );
        // Without a header row the header is blank.
        assert_markdown(
            "<table><tr><th>k</th><td>v</td></tr></table>",
            "| | |\n| --- | --- |\n| k | v |",
        );
        assert_empty("<table></table><table><tr></tr></table>");
        // Rows and cells without end tags.
        assert_markdown(
            "<table><thead><tr><th>a<th>b<tbody><tr><td>1<td>2<tr><td>3</table>",
            "| a | b |\n| --- | --- |\n| 1 | 2 |\n| 3 |",
        );
    }

    #[test]
    fn spanned_cells_keep_their_columns() {
        assert_markdown(
            "<table><tr><th colspan=\"2\">wide</th><th>c</th></tr><tr><td rowspan=\"3\">tall</td>\
             <td>1</td><td rowspan=\"2\">r</td></tr><tr><td>2</td></tr><tr><td>3</td><td>4</td>\
             </tr></table>",
            "| wide | | c |\n| --- | --- | --- |\n| tall | 1 | r |\n| | 2 | |\n| | 3 | 4 |",
        );
        // A short header row is widened to the table.
        assert_markdown(
            "<table><tr><th>a</th></tr><tr><td colspan=\"junk\">1</td><td \
             colspan=\"0\">2</td></tr></table>",
            "| a | |\n| --- | --- |\n| 1 | 2 |",
        );
    }

    #[test]
    fn a_table_a_cell_cannot_hold_is_written_cell_by_cell() {
        assert_markdown(
            "<table><tr><th>H</th></tr><tr><td><pre>code</pre></td></tr></table>",
            "(table row 1)\n- H\n(table row 2)\n- ```\n  code\n  ```"
                .replace("- H\n(", "- H\n\n(")
                .as_str(),
        );
        let nested = markdown(
            "<table><tr><td>outer<table><tr><td>inner</td></tr></table></td></tr></table>",
        );
        assert!(nested.contains("(table row 1)"), "{nested}");
        assert!(nested.contains("outer"), "{nested}");
        assert!(nested.contains("| inner |"), "{nested}");

        let wide = format!("<table><tr>{}</tr></table>", "<td>c</td>".repeat(65));
        assert_eq!(markdown(&wide).matches("- c").count(), 65);
        let spanned = "<table><tr><td colspan=\"999999999\">c</td></tr></table>";
        assert_markdown(spanned, "(table row 1)\n- c");
    }

    #[test]
    fn unknown_elements_and_stray_end_tags_keep_the_text() {
        assert_markdown(
            "</div></p><ac:thing><custom>a</custom></ac:thing></span></br><p>b</p></nothing>",
            "a\n\nb",
        );
        assert_markdown("<div><p>unclosed <em>mark", "unclosed *mark*");
    }

    #[test]
    fn nesting_beyond_the_limit_keeps_the_text() {
        let limits = Limits {
            depth: 3,
            ..Limits::default()
        };
        assert_eq!(
            within(
                "<div><div><div><div><div>a</div><div>b</div></div><span>c</span></div></div>\
                 </div></div><p>d</p>",
                limits
            ),
            "a b c\n\nd\n"
        );
        // Scripts past the limit are still dropped.
        assert_eq!(
            within("<i><i><i><i><i><script>no</script>ok", limits),
            "***ok***\n"
        );
        // Far deeper than any stack would take.
        let deep = format!(
            "{}text{}",
            "<div>".repeat(100_000),
            "</div>".repeat(100_000)
        );
        assert_eq!(markdown(&deep), "text\n");
        let quotes = format!("{}q", "<blockquote><ul><li>".repeat(10_000));
        assert!(markdown(&quotes).ends_with("q\n"));
    }

    #[test]
    fn a_page_too_large_is_cut_short_and_says_so() {
        let paragraphs = "<p>abcdefgh</p>".repeat(100);
        for limits in [
            Limits {
                html_bytes: 100,
                ..Limits::default()
            },
            Limits {
                nodes: 10,
                ..Limits::default()
            },
            Limits {
                output_bytes: 50,
                ..Limits::default()
            },
        ] {
            let text = within(&paragraphs, limits);
            assert!(text.starts_with("abcdefgh\n"), "{limits:?}: {text}");
            assert!(
                text.ends_with(&format!("\n\n{TRUNCATED_NOTICE}\n")),
                "{limits:?}: {text}"
            );
            assert!(text.len() < 200, "{limits:?}: {text}");
        }
        // The input is cut between characters.
        let limits = Limits {
            html_bytes: 6,
            ..Limits::default()
        };
        assert_eq!(
            within("<p>\u{e9}\u{e9}</p>", limits),
            format!("\u{e9}\n\n{TRUNCATED_NOTICE}\n")
        );
        // The output is cut between words.
        let limits = Limits {
            output_bytes: 5,
            ..Limits::default()
        };
        assert_eq!(
            within("<p>\u{e9} \u{e9} \u{e9}\u{e9}</p>", limits),
            format!("\u{e9} \u{e9}\n\n{TRUNCATED_NOTICE}\n")
        );
        // Nothing converted still says that something was left out.
        let limits = Limits {
            html_bytes: 0,
            ..Limits::default()
        };
        assert_eq!(within("<p>a</p>", limits), format!("{TRUNCATED_NOTICE}\n"));
    }

    #[test]
    fn the_output_limit_stops_every_kind_of_block() {
        let limits = Limits {
            output_bytes: 40,
            ..Limits::default()
        };
        let long = "word ".repeat(50);
        for html in [
            format!("<ul>{}</ul>", format!("<li>{long}</li>").repeat(20)),
            format!("<pre>{}</pre>", "line\n".repeat(50)),
            format!("<table>{}</table>", "<tr><td>cell</td></tr>".repeat(50)),
            format!("<table><tr><td>{long}</td><td>b</td></tr></table>"),
            format!(
                "<table>{}</table>",
                "<tr><td><pre>c</pre></td></tr>".repeat(50)
            ),
            format!("<p><strong><a href=\"https://example.com\">{long}</a></strong></p>"),
            // Cells that fit one by one, in a row that does not.
            format!(
                "<table><tr>{}</tr><tr><td>b</td></tr></table>",
                "<th>fifteen letters</th>".repeat(4)
            ),
        ] {
            let text = within(&html, limits);
            assert!(
                text.ends_with(&format!("{TRUNCATED_NOTICE}\n")),
                "{html}: {text}"
            );
            // Only the fence that ends a code block goes past the limit.
            assert!(
                text.len() <= limits.output_bytes + TRUNCATED_NOTICE.len() + 7,
                "{html}: {text}"
            );
        }
    }

    /// What the output limit cuts is left out whole: a code block keeps its
    /// closing fence, and a code span or a link its end.
    #[test]
    fn a_cut_leaves_nothing_open() {
        let limits = Limits {
            output_bytes: 30,
            ..Limits::default()
        };
        assert_eq!(
            within(&format!("<pre>{}</pre>", "line\n".repeat(20)), limits),
            format!("```\nline\nline\nline\nline\nline\n```\n\n{TRUNCATED_NOTICE}\n")
        );
        assert_eq!(
            within("<p>a</p><pre data-syntaxhighlighter-params=\"brush: abcdefghijklmnopqrstuvwxyz0123\">x</pre>", limits),
            format!("a\n\n{TRUNCATED_NOTICE}\n")
        );
        assert_eq!(
            within(
                "<p>text <code>&lt;img src=x onerror=alert(1)&gt;</code></p>",
                limits
            ),
            format!("text\n\n{TRUNCATED_NOTICE}\n")
        );
        assert_eq!(
            within(
                "<p><strong><a href=\"https://example.com/long/address\">text</a></strong></p>",
                limits
            ),
            format!("**[text\n\n{TRUNCATED_NOTICE}\n")
        );
    }

    #[test]
    fn a_bang_before_a_link_does_not_make_an_image() {
        assert_markdown(
            "<p>Wow!<a href=\"https://example.com/t.png\">x</a> and \
             <span>!</span><strong><a href=\"https://example.com\">y</a></strong> \
             Hi! <a href=\"https://example.com\">z</a></p>",
            "Wow\\![x](https://example.com/t.png) and !**[y](https://example.com/)** Hi! \
             [z](https://example.com/)",
        );
        assert_markdown(
            "<p><strong>!<a href=\"https://example.com\">y</a></strong></p>",
            "**\\![y](https://example.com/)**",
        );
    }

    #[test]
    fn a_block_in_a_task_starts_its_own_line() {
        assert_markdown(
            "<ul class=\"inline-task-list\"><li><pre>a\n\n&lt;img src=x&gt;</pre></li>\
             <li><blockquote>q</blockquote></li><li><table><tr><th>h</th></tr></table></li>\
             <li>text<pre>b</pre></li></ul>",
            "- [ ] \n  ```\n  a\n  \n  <img src=x>\n  ```\n- [ ] \n  > q\n- [ ] \n  | h |\n  \
             | --- |\n\n- [ ] text\n\n  ```\n  b\n  ```",
        );
    }

    #[test]
    fn a_quote_that_starts_an_item_keeps_its_marker() {
        assert_markdown(
            "<ul><li><blockquote>only</blockquote></li><li><div \
             class=\"confluence-information-macro-warning\"><p>Do not</p><p>delete</p></div></li>\
             <li><blockquote><blockquote>two</blockquote></blockquote></li><li><blockquote>\
             </blockquote><p>after</p></li></ul>",
            "- > only\n- > **Warning:**\n  > Do not\n  > delete\n- > > two\n- after",
        );
    }

    #[test]
    fn a_row_a_span_covers_keeps_later_cells_in_place() {
        assert_markdown(
            "<table><tr></tr><tr><th>x</th><th>y</th></tr><tr><td rowspan=\"2\">a</td><td \
             rowspan=\"2\">b</td></tr><tr></tr><tr></tr><tr><td>c</td><td>d</td></tr></table>",
            "| x | y |\n| --- | --- |\n| a | b |\n| | |\n| c | d |",
        );
        // A span in a later column than the row's cells reach.
        assert_markdown(
            "<table><tr><th>x</th><th>y</th><th>z</th></tr><tr><td>1</td><td>2</td><td \
             rowspan=\"2\">s</td></tr><tr><td>3</td></tr><tr><td>4</td><td>5</td><td>6</td></tr>\
             </table>",
            "| x | y | z |\n| --- | --- | --- |\n| 1 | 2 | s |\n| 3 | | |\n| 4 | 5 | 6 |",
        );
        // Written cell by cell, a row with none is left out.
        assert_markdown(
            "<table><tr><td><pre>c</pre></td></tr><tr></tr></table>",
            "(table row 1)\n- ```\n  c\n  ```",
        );
    }

    #[test]
    fn text_at_the_start_of_a_line_stays_text() {
        assert_markdown(
            "<p># a<br/>1. b<br/>2) c<br/>- d<br/>&gt; e<br/>+ f<br/>* g<br/>===<br/>---<br/>\
             ___<br/>###</p><p>#tag -5 1.5 a - b # c</p><ul><li># h</li></ul>",
            "\\# a\n1\\. b\n2\\) c\n\\- d\n\\> e\n\\+ f\n\\* g\n\\===\n\\---\n\\___\n\\###\n\n\
             #tag -5 1.5 a - b # c\n\n- \\# h",
        );
    }

    /// A code block stays one however its lists nest: no line before it can
    /// leave it indented into the text of a paragraph.
    #[test]
    fn a_nested_code_block_is_indented_as_its_items_are() {
        assert_markdown(
            "<ul><li>p<ol><li><ol><li><ol><li><pre>&lt;img&gt;</pre></li></ol></li></ol></li>\
             </ol></li></ul>",
            "- p\n  1. 1. 1. ```\n           <img>\n           ```",
        );
        assert_markdown(
            "<ul><li>p<ol start=\"2\"><li>a<ol start=\"3\"><li><pre>c</pre></li></ol></li></ol>\
             </li></ul>",
            "- p\n\n  2. a\n\n     3. ```\n        c\n        ```",
        );
        assert_markdown(
            "<ul><li>p<ul><li></li><li><del> </del></li><li>q</li></ul></li></ul>",
            "- p\n  - q",
        );
        assert_markdown(
            "<p>a</p><ol start=\"3\"><li></li><li><blockquote></blockquote></li><li>c</li></ol>",
            "a\n\n5. c",
        );
        assert_markdown(
            "<h2><ol><li><pre>c</pre></li></ol></h2>",
            "1. ```\n   c\n   ```",
        );
        assert_markdown(
            "<table><tr><td></td><td><pre>c</pre></td></tr></table>",
            "(table row 1)\n- (empty)\n- ```\n  c\n  ```",
        );
        // A list directly in a list is under the item before it, if any.
        assert_markdown(
            "<ul>text<ul><ul><ul><li><pre>c</pre></li></ul></ul></ul></ul>",
            "text\n- ```\n  c\n  ```",
        );
        assert_markdown(
            "<ol start=\"10\"><li>a</li><ol><li><pre>c</pre></li></ol></ol>",
            "10. a\n    1. ```\n       c\n       ```",
        );
        assert_markdown(
            "<ol start=\"99999999999999999999\"><li>a</li></ol>\
             <ol start=\"9999999999\"><li><pre>c</pre></li></ol>",
            "1. a\n\n999999999. ```\n           c\n           ```",
        );
        assert_markdown(
            "<ul class=\"inline-task-list\"><li><ul><li>sub</li></ul></li></ul>",
            "- [ ] \n  - sub",
        );
    }

    /// A table is made of the lines around it only where one was written:
    /// text cannot make one, and nothing after one can add to it, which would
    /// split a code span at its pipes.
    #[test]
    fn only_a_table_of_the_page_is_a_table() {
        assert_markdown(
            "<p>a|b<br>|-<br>:-<br>-:<br>--<br>:x</p>",
            "a\\|b\n\\|-\n\\:-\n\\-:\n\\--\n:x",
        );
        assert_markdown(
            "<ul><li><table><tr><th>h</th></tr></table><code>|&lt;img&gt;</code></li></ul>",
            "- | h |\n  | --- |\n\n  `|<img>`",
        );
        // A cell's pipes are escaped once each, in code or not.
        assert_markdown(
            "<table><tr><th>a|b</th><th><code>c|d</code></th><th><code>e\\|f\\\\|</code></th></tr>\
             </table>",
            "| a\\|b | `c\\|d` | `e\\|f\\\\\\|` |\n| --- | --- | --- |",
        );
    }

    /// Large hostile inputs convert in bounded time and memory.
    #[test]
    fn hostile_input_is_converted_within_its_limits() {
        let inputs = [
            "<".repeat(100_000),
            "&amp".repeat(100_000),
            "<a href=".repeat(50_000),
            format!("<p {}>x</p>", "a".repeat(200_000)),
            "<table><tr>".repeat(20_000),
            "</x>".repeat(100_000),
            format!(
                "<table>{}</table>",
                "<tr><td rowspan=\"9999\">".repeat(20_000)
            ),
            "<ul><li>".repeat(20_000),
        ];
        let limits = Limits::default();
        for input in inputs {
            let text = markdown(&input);
            assert!(text.len() <= limits.output_bytes + 200);
        }
    }
}
