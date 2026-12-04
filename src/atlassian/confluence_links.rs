//! What Confluence changes in a body's links, table cells and media when it
//! stores them, and what in a body's attributes it refuses.
//!
//! The ADF schema types a link's `href` as any string and gives it a `title`,
//! and jiraiya sends both as written. Confluence keeps neither as sent:
//!
//! - it discards every link's `title` (rust-works/jiraiya#124);
//! - it replaces an `href` it will not store with `#`, so the link goes
//!   nowhere (rust-works/jiraiya#204);
//! - it changes a link to a bare fragment (`#…`) in a way that depends on the
//!   request ([`LinkWrite`]): on a create it treats one like any relative
//!   address, on an update it keeps one but drops U+FFFE and U+FFFF from it,
//!   and in a comment it replaces one with the comment's own address
//!   (rust-works/jiraiya#292);
//! - it replaces a relative `href` that names a space, page or blog post on
//!   the site, if that exists, with its full address
//!   (rust-works/jiraiya#503).
//!
//! It also drops the `border` and `backgroundColor` marks of a table cell or
//! header cell, which [`cell_mark_warnings`] reports (rust-works/jiraiya#502),
//! and the `border` mark of an inline file in a page or blog post, or in a
//! list, task or decision item of a comment, which
//! [`inline_file_border_warning`] reports (rust-works/jiraiya#697).
//!
//! And it rewrites some media (rust-works/jiraiya#724): it moves an inline file
//! elsewhere in a comment out of its text ([`moved_inline_file_warning`]),
//! replaces an `external` inline node with a macro
//! ([`external_inline_media_warning`]), and stores a `mediaSingle` of a file
//! that is not an image or video as a file card ([`file_media_single_warning`]).
//! It drops the `link` of media in a `mediaGroup`, which
//! [`media_group_link_warning`] reports (rust-works/jiraiya#738), so nothing is
//! said of what it would do to such a link.
//!
//! None of this is refused, because a page as Confluence stored it must still
//! write back, and a body that is changed so is otherwise stored. Instead
//! [`body_warnings`] says what will be lost or changed, for page writes
//! (through their plan), creates and comments.
//!
//! `href_change` encodes what Confluence Cloud was observed to do with some
//! 200 forms of `href` written to a test page and read back
//! (rust-works/jiraiya#204), with every format character, every noncharacter
//! and a sample of every other category of character outside ASCII
//! (rust-works/jiraiya#278), with some 400 bare fragments sent through every
//! kind of request (rust-works/jiraiya#292), with some 330 schemes and every
//! ASCII character right after a scheme or as the first of a host
//! (rust-works/jiraiya#303), with whitespace and control characters at
//! either end of an address (rust-works/jiraiya#314), and with some 150
//! relative addresses of existing and missing content (rust-works/jiraiya#503).
//! An `href` it does not recognise is taken to be kept, so a form it misses
//! goes unreported rather than being reported wrongly. Whether the content a
//! relative address names exists is not looked up, so that warning says what
//! happens if it does.
//!
//! Examples of each form probed are rows of the tables in
//! `confluence_link_tables`, and the unit tests check this module against
//! every row. A live probe (`tests/live_link_probe.rs`, with the `live-probe`
//! feature) replays the rows against a test site, to tell when Confluence
//! changes what it stores (rust-works/jiraiya#304).
//!
//! A control character that XML 1.0 forbids is different: in an `href`, a
//! link's `title` or another attribute, Confluence refuses the whole body with
//! an HTTP 400 that names nothing (rust-works/jiraiya#253), so
//! [`check_control_characters`] refuses it first. Such a body cannot have been
//! read from Confluence, which never stores one. In a text node Confluence
//! drops these characters instead, so text is not checked.
//!
//! A date whose `timestamp` is not a whole number of milliseconds is refused
//! the same way, by [`check_dates`]: Confluence answers it with an HTTP 400
//! `NumberFormatException` (rust-works/jiraiya#184). Jira stores any non-empty
//! string there, so the shared ADF validator does not check the digits.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::LazyLock;

use anyhow::{bail, Result};
use regex::Regex;

use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use crate::atlassian::adf_attr_schema::media_names_a_file;
use crate::atlassian::warnings;

/// The warning for a document whose links have titles.
const LINK_TITLE_WARNING: &str =
    "Confluence discards a link's title, so the document's link titles will not be stored";

/// The schemes Confluence keeps, in lowercase. Any other scheme becomes `#`.
const KEPT_SCHEMES: [&str; 24] = [
    "callto", "cvs", "facetime", "feed", "file", "ftp", "ftps", "git", "http", "https", "irc",
    "irc6", "itms", "mailto", "mvn", "news", "nntp", "notes", "skype", "smb", "ssh", "svn", "tel",
    "urn",
];

/// The schemes whose `href` Confluence keeps only with `//` and a host after
/// the colon, in lowercase.
const HOST_SCHEMES: [&str; 4] = ["ftp", "ftps", "http", "https"];

/// The kind of request a body is sent to Confluence with. Confluence changes a
/// link to a bare fragment (`#…`) differently on each (rust-works/jiraiya#292).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkWrite {
    /// Creating a page or blog post.
    Create,
    /// Updating a page or blog post.
    Update,
    /// Adding, replying to or editing a comment, footer or inline.
    Comment,
}

/// The warnings for what Confluence will drop or change in `doc` when it is
/// sent with `write`.
///
/// These are [`link_warnings`], then [`cell_mark_warnings`],
/// [`inline_file_border_warning`], [`moved_inline_file_warning`],
/// [`external_inline_media_warning`], [`file_media_single_warning`] and
/// [`media_group_link_warning`].
pub fn body_warnings(doc: &AdfDocument, write: LinkWrite) -> Vec<String> {
    let mut warnings = link_warnings(doc, write);
    warnings.extend(cell_and_media_warnings(doc, write));
    warnings
}

/// The [`body_warnings`] for what will not be in the content as `doc` asks.
///
/// These are all but those of a relative address Confluence stores as a full
/// one that goes where it did. One that names another host
/// (`//example.com/spaces/…`), or a space with a query, does not.
pub fn body_losses(doc: &AdfDocument, write: LinkWrite) -> Vec<String> {
    let mut warnings = find_link_warnings(doc, write, false);
    warnings.extend(cell_and_media_warnings(doc, write));
    warnings
}

/// The warnings for what Confluence will drop or change in `doc`'s table cells
/// and media when it is sent with `write`.
fn cell_and_media_warnings(doc: &AdfDocument, write: LinkWrite) -> Vec<String> {
    let mut warnings = cell_mark_warnings(doc);
    warnings.extend(inline_file_border_warning(doc, write));
    warnings.extend(moved_inline_file_warning(doc, write));
    warnings.extend(external_inline_media_warning(doc));
    warnings.extend(file_media_single_warning(doc, write));
    warnings.extend(media_group_link_warning(doc));
    warnings
}

/// The warnings for what Confluence will change in `doc`'s links when it is
/// sent with `write`.
///
/// There is one for link titles, if any link has one, then one for each link
/// whose `href` it changes, in document order. A link it drops whole, from
/// media in a `mediaGroup`, is left to [`media_group_link_warning`].
pub fn link_warnings(doc: &AdfDocument, write: LinkWrite) -> Vec<String> {
    find_link_warnings(doc, write, true)
}

/// [`link_warnings`], with those of relative addresses Confluence stores as
/// full ones only if `site_addresses`.
fn find_link_warnings(doc: &AdfDocument, write: LinkWrite, site_addresses: bool) -> Vec<String> {
    let mut found = Found {
        write,
        site_addresses,
        titled: false,
        changed: Vec::new(),
    };
    found.visit(&doc.content, "doc");
    let mut warnings = Vec::new();
    if found.titled {
        warnings.push(LINK_TITLE_WARNING.to_string());
    }
    for warning in found.changed {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    warnings
}

/// Checks a body sent to Confluence with `write` without a write plan (a
/// create or a comment): refuses one [`check_attributes`] refuses, then
/// reports [`body_warnings`] through [`warnings::report`].
pub fn check_body(doc: &AdfDocument, write: LinkWrite) -> Result<()> {
    check_attributes(doc)?;
    for warning in body_warnings(doc, write) {
        warnings::report(warning);
    }
    Ok(())
}

/// A block mark Confluence drops from a table cell or header cell.
struct DroppedCellMark {
    /// The mark's type.
    mark: &'static str,
    /// What is lost, as the start of a warning.
    lost: &'static str,
    /// What to do instead.
    advice: &'static str,
}

/// The marks Confluence drops from a table cell and a header cell, on every
/// request, saying the write succeeded (rust-works/jiraiya#502). They are
/// the only marks the shared ADF validator lets a cell carry, and Jira refuses
/// a document holding either with an HTTP 400.
const DROPPED_CELL_MARKS: [DroppedCellMark; 2] = [
    DroppedCellMark {
        mark: "border",
        lost: "Confluence keeps no border on a table cell, so the `border` mark \
               (`border-color`, `border-size`)",
        advice: "; remove it",
    },
    DroppedCellMark {
        mark: "backgroundColor",
        lost: "Confluence keeps no `backgroundColor` mark on a table cell, so that mark",
        advice: "; set the cell's `background` attribute instead (`bg=` in JFM)",
    },
];

/// The warnings for the marks Confluence will drop from `doc`'s table cells.
///
/// There is one for each type of mark, `border` and `backgroundColor`, saying
/// how many cells carry it and quoting the first of them that has text.
pub fn cell_mark_warnings(doc: &AdfDocument) -> Vec<String> {
    DROPPED_CELL_MARKS
        .iter()
        .filter_map(|dropped| {
            let mut cells = Vec::new();
            marked_cells(&doc.content, dropped.mark, &mut cells);
            if cells.is_empty() {
                return None;
            }
            let count = match cells.len() {
                1 => "1 table cell".to_string(),
                n => format!("{n} table cells"),
            };
            let first = cells
                .iter()
                .map(|cell| cell_text(cell))
                .find(|text| !text.is_empty())
                .map(|text| {
                    let which = if cells.len() == 1 { "" } else { "the first " };
                    format!(" ({which}holding {text:?})")
                })
                .unwrap_or_default();
            Some(format!(
                "{} of {count}{first} will not be stored{}",
                dropped.lost, dropped.advice
            ))
        })
        .collect()
}

/// Adds to `found` each table cell and header cell in `nodes`, at any depth,
/// that carries a mark of type `mark`, in document order.
fn marked_cells<'a>(nodes: &'a [AdfNode], mark: &str, found: &mut Vec<&'a AdfNode>) {
    for node in nodes {
        if matches!(node.node_type.as_str(), "tableCell" | "tableHeader")
            && node.marks.iter().flatten().any(|m| m.mark_type == mark)
        {
            found.push(node);
        }
        if let Some(content) = &node.content {
            marked_cells(content, mark, found);
        }
    }
}

/// The start of the text of `cell`, with each run of whitespace made one
/// space, or nothing when it has none.
fn cell_text(cell: &AdfNode) -> String {
    fn collect(node: &AdfNode, out: &mut String) {
        if let Some(text) = &node.text {
            out.push_str(text);
        }
        for child in node.content.iter().flatten() {
            collect(child, out);
        }
        // Blocks and lines are apart.
        if node.content.is_some() || node.node_type == "hardBreak" {
            out.push(' ');
        }
    }
    let mut text = String::new();
    collect(cell, &mut text);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(CONTEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// A `mediaInline` of a body that names a file and is not an inline image: one
/// whose `type` is neither `image` nor `external`.
struct InlineFile<'a> {
    node: &'a AdfNode,
    /// Whether a list, task or decision item holds it, at any depth.
    in_item: bool,
}

/// The [`InlineFile`]s of `doc`, at any depth, in document order.
fn inline_files(doc: &AdfDocument) -> Vec<InlineFile<'_>> {
    fn collect<'a>(nodes: &'a [AdfNode], in_item: bool, found: &mut Vec<InlineFile<'a>>) {
        for node in nodes {
            if node.node_type == "mediaInline"
                && !matches!(media_attr(node, "type"), Some("image" | "external"))
            {
                found.push(InlineFile { node, in_item });
            }
            if let Some(content) = &node.content {
                let in_item = in_item
                    || matches!(
                        node.node_type.as_str(),
                        "listItem" | "taskItem" | "blockTaskItem" | "decisionItem"
                    );
                collect(content, in_item, found);
            }
        }
    }
    let mut found = Vec::new();
    collect(&doc.content, false, &mut found);
    found
}

/// Whether `node` carries a mark of type `mark`.
fn has_mark(node: &AdfNode, mark: &str) -> bool {
    node.marks.iter().flatten().any(|m| m.mark_type == mark)
}

/// How many of `nodes` there are, each a `noun`, and the attribute `name` of
/// the first, called `label`: `2 inline files (the first with file ID "f-1")`.
/// Nothing for no nodes.
fn counted(nodes: &[&AdfNode], noun: &str, label: &str, name: &str) -> Option<String> {
    let first = nodes.first()?;
    let (count, which) = match nodes.len() {
        1 => (format!("1 {noun}"), ""),
        n => (format!("{n} {noun}s"), "the first "),
    };
    let named = media_attr(first, name)
        .map(|value| format!(" ({which}with {label} {value:?})"))
        .unwrap_or_default();
    Some(format!("{count}{named}"))
}

/// The warning for the `border` marks Confluence will drop from `doc`'s inline
/// files when it is sent with `write`, saying how many carry one and giving the
/// file ID of the first.
///
/// An inline file is a `mediaInline` of any `type` but `image` and `external`.
/// A page or blog post, created or updated, loses the border of every one,
/// saying the write succeeded (rust-works/jiraiya#697). A comment loses it from
/// one in a list, task or decision item, and keeps it on any other, which it
/// moves ([`moved_inline_file_warning`]; rust-works/jiraiya#724). One of `type`
/// `image` loses it too when the file it names is not an image, which the
/// document does not say, so that is not reported. An `external` one names no
/// file, and Confluence replaces the whole node
/// ([`external_inline_media_warning`]).
pub fn inline_file_border_warning(doc: &AdfDocument, write: LinkWrite) -> Option<String> {
    let comment = write == LinkWrite::Comment;
    let files: Vec<&AdfNode> = inline_files(doc)
        .into_iter()
        .filter(|file| (!comment || file.in_item) && has_mark(file.node, "border"))
        .map(|file| file.node)
        .collect();
    let files = counted(&files, "inline file", "file ID", "id")?;
    let place = if comment {
        "a list, task or decision item of a comment"
    } else {
        "a page or blog post"
    };
    Some(format!(
        "Confluence keeps no border on an inline file in {place}, so the `border` mark of {files} \
         will not be stored; remove it, or, if the file is an image, give its `mediaInline` the \
         `type` `image`"
    ))
}

/// The warning for the inline files of `doc` Confluence will move when it is
/// sent with `write`, saying how many it moves, how many of those lose a
/// `link`, and giving the file ID of the first.
///
/// A comment, added, replied with or edited, footer or inline, loses the place
/// of every `mediaInline` of any `type` but `image` and `external` that no
/// list, task or decision item holds: Confluence splits its paragraph or
/// heading around a `mediaGroup` holding the file, and drops its `link`
/// (rust-works/jiraiya#724). One of `type` `image` that names a file other
/// than an image is moved too, which the document does not say, so that is not
/// reported. A page or blog post keeps such a node and its link where they are.
pub fn moved_inline_file_warning(doc: &AdfDocument, write: LinkWrite) -> Option<String> {
    if write != LinkWrite::Comment {
        return None;
    }
    let files: Vec<&AdfNode> = inline_files(doc)
        .into_iter()
        .filter(|file| !file.in_item)
        .map(|file| file.node)
        .collect();
    let counted = counted(&files, "inline file", "file ID", "id")?;
    let links = files.iter().filter(|file| has_mark(file, "link")).count();
    let lost = match (links, files.len()) {
        (0, _) => String::new(),
        (_, 1) => ", and its `link` mark will not be stored".to_string(),
        (1, _) => ", and the `link` mark of 1 of them will not be stored".to_string(),
        (n, _) => format!(", and the `link` marks of {n} of them will not be stored"),
    };
    let instead = if links == 0 {
        ""
    } else {
        "put a link in the text instead, and "
    };
    Some(format!(
        "Confluence moves a file in a comment out of its text, into a `mediaGroup` of its own, \
         unless it is an inline image or in a list, task or decision item, so {counted} will not \
         stay where written{lost}; {instead}give the `mediaInline` of an image the `type` `image`"
    ))
}

/// The warning for the `external` `mediaInline` nodes of `doc`, saying how many
/// there are and giving the URL of the first.
///
/// Confluence replaces each, on every request, with an `inlineExtension`, the
/// legacy `inline-external-image` macro of `com.atlassian.confluence.migration`,
/// which keeps the URL and `alt`, and nothing else, and shows the URL as an
/// image (rust-works/jiraiya#724). The pinned ADF schema has no such node, and
/// Jira refuses it, but the shared validator takes it and Confluence stores
/// that much of it, so it is sent.
pub fn external_inline_media_warning(doc: &AdfDocument) -> Option<String> {
    fn collect<'a>(nodes: &'a [AdfNode], found: &mut Vec<&'a AdfNode>) {
        for node in nodes {
            if node.node_type == "mediaInline" && media_attr(node, "type") == Some("external") {
                found.push(node);
            }
            if let Some(content) = &node.content {
                collect(content, found);
            }
        }
    }
    let mut found = Vec::new();
    collect(&doc.content, &mut found);
    let counted = counted(&found, "external `mediaInline` node", "URL", "url")?;
    Some(format!(
        "Confluence replaces an external `mediaInline` with a legacy `inline-external-image` \
         macro, which shows its URL as an image, so {counted} will not be stored as written: the \
         URL and `alt` are kept, a border, link, width or height is not; link to a file from the \
         text instead, or put an image on a line of its own (`![alt](url)`)"
    ))
}

/// The warning for `doc`'s `mediaSingle` nodes of other files, sent with
/// `write`.
///
/// It is for those holding a file which is not an image or a video, as far as
/// the document says, and says how many there are, with the file ID of the
/// first.
///
/// Confluence keeps a `mediaSingle` for an image or a video. One holding any
/// other file it stores as a file card, saying the write succeeded: a
/// `mediaGroup`, without its layout, width or caption, or, on a page whose
/// node has a link, a `mediaInline` with that link and no border; a comment
/// drops the link (rust-works/jiraiya#724). Only a `__fileMimeType`, which
/// Confluence adds to the ADF of some of the media it returns and JFM does not
/// carry, says what a file is, so one without it is not reported. The file is
/// not looked up: that would list the attachments of each content a
/// `collection` names, on nearly every write that shows an uploaded image, for
/// a node that is still stored, as a card (rust-works/jiraiya#738).
pub fn file_media_single_warning(doc: &AdfDocument, write: LinkWrite) -> Option<String> {
    fn is_other_file(media: &AdfNode) -> bool {
        media.node_type == "media"
            && media_names_a_file(&media.node_type, media_attr(media, "type"))
            && media_attr(media, "__fileMimeType").is_some_and(|mime| {
                !mime.is_empty() && !mime.starts_with("image/") && !mime.starts_with("video/")
            })
    }
    fn collect<'a>(nodes: &'a [AdfNode], found: &mut Vec<&'a AdfNode>) {
        for node in nodes {
            let content = node.content.as_deref().unwrap_or_default();
            if node.node_type == "mediaSingle" {
                found.extend(content.iter().filter(|media| is_other_file(media)));
            }
            collect(content, found);
        }
    }
    let mut found = Vec::new();
    collect(&doc.content, &mut found);
    let counted = counted(&found, "`mediaSingle` node", "file ID", "id")?;
    let lost = if write == LinkWrite::Comment {
        "layout, width, caption or link"
    } else {
        "layout, width or caption, nor, if it has a link, a border"
    };
    Some(format!(
        "Confluence keeps a `mediaSingle` only for an image or a video, so {counted} holding \
         another file will not be stored as written: the file is shown as a card, with no \
         {lost}; write such a file as a `mediaGroup`, which keeps no link, so put any link in \
         the text"
    ))
}

/// The warning for the `link` marks Confluence will drop from the media of
/// `doc`'s `mediaGroup` nodes, saying how many carry one and giving the file ID
/// of the first.
///
/// Confluence drops each on every request, page, blog post and comment, of an
/// image, any other file and external media alike, saying the write succeeded
/// (rust-works/jiraiya#738). It keeps the media's `border`, and the link of an
/// image in a `mediaSingle`.
pub fn media_group_link_warning(doc: &AdfDocument) -> Option<String> {
    fn collect<'a>(nodes: &'a [AdfNode], parent: &str, found: &mut Vec<&'a AdfNode>) {
        for node in nodes {
            if is_grouped_media(parent, node) && has_mark(node, "link") {
                found.push(node);
            }
            if let Some(content) = &node.content {
                collect(content, &node.node_type, found);
            }
        }
    }
    let mut found = Vec::new();
    collect(&doc.content, "doc", &mut found);
    let counted = counted(&found, "`media` node", "file ID", "id")?;
    Some(format!(
        "Confluence keeps no link on media in a `mediaGroup`, so the `link` mark of {counted} will \
         not be stored; put a link in the text instead, or put an image in a `mediaSingle`, which \
         keeps its link (`link=` in the `{{…}}` after an image in JFM)"
    ))
}

/// Whether `node`, held by a node of type `parent`, is media in a `mediaGroup`.
fn is_grouped_media(parent: &str, node: &AdfNode) -> bool {
    parent == "mediaGroup" && node.node_type == "media"
}

/// The string attribute `name` of the media node `node`.
fn media_attr<'a>(node: &'a AdfNode, name: &str) -> Option<&'a str> {
    node.attrs.as_ref()?.get(name)?.as_str()
}

/// Refuses a body whose attributes Confluence refuses: one that
/// [`check_control_characters`] or [`check_dates`] refuses.
pub fn check_attributes(doc: &AdfDocument) -> Result<()> {
    check_control_characters(doc)?;
    check_dates(doc)
}

/// Refuses `doc` when a date's `timestamp`, at any depth, is not a whole
/// number of milliseconds that fits in 64 bits, naming each one.
///
/// Confluence reads the timestamp with Java's `Long.parseLong`, which takes an
/// optional sign and digits, and answers anything else, such as
/// `2026-01-15`, `1.5` or a leading space, with an HTTP 400
/// `NumberFormatException` (rust-works/jiraiya#184). Rust's `i64` parser
/// takes the same forms. An absent or empty timestamp is left to the ADF
/// validator.
pub fn check_dates(doc: &AdfDocument) -> Result<()> {
    let mut found = Vec::new();
    bad_dates_in(&doc.content, &mut found);
    if found.is_empty() {
        return Ok(());
    }
    let dates: Vec<String> = found.iter().map(|t| format!("{t:?}")).collect();
    bail!(
        "Confluence refuses a date whose timestamp is not a whole number of milliseconds \
         since 1970: {}. Write the date as `:date[YYYY-MM-DD]`, or give its milliseconds as \
         `{{timestamp=…}}`",
        dates.join(", ")
    )
}

/// Adds to `found` the timestamp of each date in `nodes`, at any depth, that
/// Confluence cannot read as a number.
fn bad_dates_in<'a>(nodes: &'a [AdfNode], found: &mut Vec<&'a str>) {
    for node in nodes {
        if node.node_type == "date" {
            let timestamp = node
                .attrs
                .as_ref()
                .and_then(|a| a.get("timestamp"))
                .and_then(serde_json::Value::as_str);
            if let Some(t) = timestamp.filter(|t| !t.is_empty() && t.parse::<i64>().is_err()) {
                found.push(t);
            }
        }
        if let Some(content) = &node.content {
            bad_dates_in(content, found);
        }
    }
}

/// Whether Confluence refuses a body that holds `c` in an attribute: the
/// control characters XML 1.0 forbids, which are U+0000 to U+001F except a
/// tab, a line feed and a carriage return.
fn is_refused(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}')
}

/// Refuses `doc` when any attribute of its nodes or marks, at any depth, holds
/// a control character Confluence refuses (U+0000 to U+001F except a tab, a
/// line feed and a carriage return), naming each one.
///
/// Text is not checked: Confluence drops these characters from it.
pub fn check_control_characters(doc: &AdfDocument) -> Result<()> {
    let mut found = Vec::new();
    refused_in(&doc.content, &mut found);
    if found.is_empty() {
        return Ok(());
    }
    let places: Vec<&str> = found.iter().map(|refused| refused.place.as_str()).collect();
    let hint = match found.iter().find(|refused| refused.in_address) {
        Some(refused) => format!(
            "; in an address, percent-encode it instead ({} is `%{:02X}`)",
            code_point(refused.c),
            u32::from(refused.c)
        ),
        None => String::new(),
    };
    bail!(
        "Confluence refuses a body with a control character other than a tab or a line break in \
         an attribute: {}. Remove the character{hint}",
        places.join("; ")
    )
}

/// The attributes that hold an address, which may percent-encode a character.
const ADDRESS_ATTRS: [&str; 2] = ["href", "url"];

/// At most this many characters either side of a refused one are quoted.
const CONTEXT_CHARS: usize = 30;

/// An attribute holding a character Confluence refuses.
struct Refused {
    /// What holds it, the attribute and the character, for the message.
    place: String,
    /// The character.
    c: char,
    /// Whether the attribute holds an address.
    in_address: bool,
}

/// `c` as `U+XXXX`.
fn code_point(c: char) -> String {
    format!("U+{:04X}", u32::from(c))
}

/// The first refused character in `text`, with `text`.
fn refused_in_str(text: &str) -> Option<(char, &str)> {
    text.chars().find(|&c| is_refused(c)).map(|c| (c, text))
}

/// The first refused character in a string anywhere in `value`, an object's
/// keys included, with that string.
fn refused_char(value: &serde_json::Value) -> Option<(char, &str)> {
    match value {
        serde_json::Value::String(text) => refused_in_str(text),
        serde_json::Value::Array(items) => items.iter().find_map(refused_char),
        serde_json::Value::Object(map) => map
            .iter()
            .find_map(|(key, value)| refused_in_str(key).or_else(|| refused_char(value))),
        _ => None,
    }
}

/// The attributes of `attrs` that hold a refused character, in their name or
/// value, in order, each with the character and the string holding it.
fn refused_attrs(attrs: Option<&serde_json::Value>) -> Vec<(&str, char, &str)> {
    let Some(serde_json::Value::Object(map)) = attrs else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, value)| {
            refused_in_str(name)
                .or_else(|| refused_char(value))
                .map(|(c, text)| (name.as_str(), c, text))
        })
        .collect()
}

/// One attribute holding a refused character.
fn refused_place(owner: &str, name: &str, c: char, text: &str) -> Refused {
    Refused {
        place: format!(
            "{owner} holds {} in its `{}` ({})",
            code_point(c),
            name.escape_debug(),
            excerpt(text, c)
        ),
        c,
        in_address: ADDRESS_ATTRS.contains(&name),
    }
}

/// `text` quoted and escaped, cut to [`CONTEXT_CHARS`] either side of the
/// first `c`.
fn excerpt(text: &str, c: char) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = chars.iter().position(|&x| x == c).unwrap_or(0);
    let start = at.saturating_sub(CONTEXT_CHARS);
    let end = (at + CONTEXT_CHARS + 1).min(chars.len());
    let window: String = chars[start..end].iter().collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if end < chars.len() { "…" } else { "" };
    format!("{before}{window:?}{after}")
}

/// Walks `nodes` and everything under them, adding to `found` each attribute
/// that holds a refused character, with that character. Neighbouring nodes
/// that carry the same link, such as `[**a** b](x)`, are one link.
fn refused_in(nodes: &[AdfNode], found: &mut Vec<Refused>) {
    let mut previous_link: Option<&AdfMark> = None;
    for (index, node) in nodes.iter().enumerate() {
        let owner = format!("{} `{}`", article(&node.node_type), node.node_type);
        let mut own = refused_attrs(node.attrs.as_ref());
        if let Some(local_id) = &node.local_id {
            if let Some(c) = local_id.chars().find(|&c| is_refused(c)) {
                own.push(("localId", c, local_id));
            }
        }
        if let Some((c, text)) = node.parameters.as_ref().and_then(refused_char) {
            own.push(("parameters", c, text));
        }
        for (name, c, text) in own {
            found.push(refused_place(&owner, name, c, text));
        }

        let link = node.marks.iter().flatten().find(|m| m.mark_type == "link");
        for mark in node.marks.iter().flatten() {
            let refused = refused_attrs(mark.attrs.as_ref());
            if refused.is_empty() {
                continue;
            }
            let owner = if mark.mark_type != "link" {
                format!("the `{}` mark of {owner}", mark.mark_type)
            } else if previous_link == Some(mark) {
                // Named with the start of its link.
                continue;
            } else {
                let rest = nodes[index + 1..].iter().take_while(|n| same_link(n, mark));
                let text: String = std::iter::once(node).chain(rest).map(node_label).collect();
                if text.trim().is_empty() {
                    "a link".to_string()
                } else {
                    format!("the link {:?}", text.trim())
                }
            };
            for (name, c, text) in refused {
                found.push(refused_place(&owner, name, c, text));
            }
        }
        previous_link = link;

        if let Some(children) = &node.content {
            refused_in(children, found);
        }
    }
}

/// The indefinite article for `word`.
fn article(word: &str) -> &'static str {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

/// Whether `node` carries a link mark equal to `link`.
fn same_link(node: &AdfNode, link: &AdfMark) -> bool {
    node.marks.iter().flatten().any(|mark| mark == link)
}

/// What Confluence does to an `href` it does not store as written.
#[derive(Debug, PartialEq, Eq)]
enum HrefChange {
    /// It stores the `href` as `#`, so the link points nowhere, for this
    /// reason.
    Hash(Cow<'static, str>),
    /// On an update, it drops these characters (U+FFFE, U+FFFF) from a bare
    /// fragment and stores what is left.
    Dropped {
        /// Each distinct character dropped, in order.
        chars: Vec<char>,
        /// The `href` without them.
        stored: String,
    },
    /// In a comment, it replaces a bare fragment with the comment's own
    /// address.
    CommentAddress,
    /// It replaces a relative address with the full address of the content
    /// it names, if that exists on the site.
    SiteAddress(SiteTarget),
}

/// Content on the site that a relative address can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SiteTarget {
    /// A space, by its key.
    Space,
    /// A page, by its ID.
    Page,
    /// A blog post, by its ID.
    BlogPost,
}

/// What Confluence does to `href` in a body sent with `write`, or `None` when
/// it keeps it.
///
/// Confluence takes an `href` to be a bare fragment when it starts with `#`
/// and holds no other `#`; it treats any other `href` the same on every
/// request. A bare `#` is not reported: Confluence keeps it, or on a create replaces
/// it with the page's own address, which is where it pointed.
fn href_change(href: &str, write: LinkWrite) -> Option<HrefChange> {
    if href == "#" {
        return None;
    }
    let fragment = href.strip_prefix('#').filter(|rest| !rest.contains('#'));
    if let (Some(fragment), LinkWrite::Update | LinkWrite::Comment) = (fragment, write) {
        if fragment.chars().all(is_trimmed) {
            return Some(HrefChange::Hash(Cow::Borrowed(
                "its fragment is only whitespace",
            )));
        }
        if write == LinkWrite::Comment {
            return Some(HrefChange::CommentAddress);
        }
        return dropped_characters(href);
    }
    known_reason(href)
        .or_else(|| unkept_character(href))
        .map(HrefChange::Hash)
        .or_else(|| site_target(href).map(HrefChange::SiteAddress))
}

/// The content that a relative `href` Confluence otherwise keeps names, when
/// it is in a form Confluence replaces with that content's full address if it
/// exists on the site (rust-works/jiraiya#503), or `None`.
///
/// Whatever comes before the first `/spaces/` in the path makes no difference
/// (`/wiki`, `wiki`, `..`, even `//example.com`), though an address must have
/// a `/` there: `spaces/KEY` is kept. After it:
///
/// - a space is `KEY`, `KEY/` or `KEY/overview/` with no query or fragment, or
///   `KEY/overview` with either no query and no fragment, an empty query and no
///   fragment, or a query without a `/`;
/// - a page is `ANY/pages/ID`, followed by anything, with no query or an
///   empty one;
/// - a blog post is `ANY/blog/ID` or `ANY/blog/Y/M/D/ID`, with no query or an
///   empty one, and with a fragment only when a `/` follows the ID.
///
/// The space key of a page or blog post's address makes no difference, since
/// Confluence writes the one it is in. The forms with a query or fragment
/// that it keeps are rows of the `KEPT` link table.
fn site_target(href: &str) -> Option<SiteTarget> {
    if split_scheme(href).is_some() {
        return None;
    }
    let (address, fragment) = match href.split_once('#') {
        Some((address, fragment)) => (address, Some(fragment)),
        None => (href, None),
    };
    let (path, query) = match address.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (address, None),
    };
    let (_, after) = path.split_once("/spaces/")?;
    let no_query = query.is_none_or(str::is_empty);
    // A `?` in a fragment keeps an address that goes on past the ID.
    let plain_fragment = !fragment.is_some_and(|f| f.contains('?'));
    match after.split('/').collect::<Vec<_>>().as_slice() {
        [_, "pages", id, tail @ ..] => {
            (is_content_id(id) && no_query && (tail.is_empty() || plain_fragment))
                .then_some(SiteTarget::Page)
        }
        [_, "blog", rest @ ..] => {
            let (id, tail) = match rest {
                [year, month, day, id, tail @ ..]
                    if [year, month, day].iter().all(|part| is_number(part)) =>
                {
                    (id, tail)
                }
                // Part of a date, not an ID and what follows it.
                [first, second, ..] if is_number(first) && is_number(second) => return None,
                [id, tail @ ..] => (id, tail),
                [] => return None,
            };
            let kept_fragment = fragment.is_some() && tail.is_empty();
            (is_content_id(id) && no_query && !kept_fragment && plain_fragment)
                .then_some(SiteTarget::BlogPost)
        }
        [key, rest @ ..] if !key.is_empty() && !key.contains('%') => {
            let bare = query.is_none() && fragment.is_none();
            let named = match rest {
                ["overview"] => match query {
                    Some(query) if !query.is_empty() => !query.contains('/'),
                    _ => fragment.is_none(),
                },
                ["overview", ""] => bare,
                _ => bare && rest.iter().all(|part| part.is_empty()),
            };
            named.then_some(SiteTarget::Space)
        }
        _ => None,
    }
}

/// Whether the full address Confluence stores for `href`, which names
/// `target`, leaves out part of where `href` points: the host of an address
/// that starts `//`, or the query (with any fragment) of a space's.
fn site_address_loses(href: &str, target: SiteTarget) -> bool {
    let query = href
        .split('#')
        .next()
        .and_then(|address| address.split_once('?'));
    href.starts_with("//")
        || (target == SiteTarget::Space && query.is_some_and(|(_, q)| !q.is_empty()))
}

/// Whether `text` is a number: one or more ASCII digits.
fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `text` is an ID as Confluence reads one in an address: a number
/// with no leading zero.
fn is_content_id(text: &str) -> bool {
    is_number(text) && !text.starts_with('0')
}

/// Whether Confluence trims `c` from a fragment: Java's
/// `Character.isWhitespace`, which unlike [`char::is_whitespace`] leaves out
/// U+0085 and the no-break spaces U+00A0, U+2007 and U+202F. Java also counts
/// U+001C to U+001F, left out here since Confluence refuses them in any
/// attribute.
fn is_trimmed(c: char) -> bool {
    c.is_whitespace() && !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}')
}

/// The characters Confluence drops from a bare fragment on an update, U+FFFE
/// and U+FFFF, if `href` holds any; it keeps every other noncharacter.
fn dropped_characters(href: &str) -> Option<HrefChange> {
    let dropped = |c: &char| matches!(c, '\u{fffe}' | '\u{ffff}');
    let mut chars: Vec<char> = Vec::new();
    for c in href.chars().filter(dropped) {
        if !chars.contains(&c) {
            chars.push(c);
        }
    }
    if chars.is_empty() {
        return None;
    }
    let stored = href.chars().filter(|c| !dropped(c)).collect();
    Some(HrefChange::Dropped { chars, stored })
}

/// A character outside ASCII that is not a letter, a number or a space.
#[allow(clippy::unwrap_used)] // Compile-time constant regex pattern
static UNKEPT_CHARACTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\x00-\x7F\p{L}\p{N}\p{Zs}]").unwrap());

/// Why Confluence replaces `href` with `#` for a character it holds, or `None`
/// when it holds none Confluence drops the address for.
///
/// Outside ASCII, Confluence keeps only letters and numbers in an address
/// (and spaces in an absolute one), so an invisible format character such as
/// U+200B, a noncharacter, a combining mark, a dash, a curly quote or an emoji
/// makes it store the address as `#` (rust-works/jiraiya#278). This holds for
/// a bare fragment only on a create; [`href_change`] handles one sent
/// otherwise. Confluence's Unicode tables are older than [`regex`]'s: a letter
/// or number added in Unicode 15.1 or 16.0 goes unreported, although
/// Confluence drops the address for it too.
fn unkept_character(href: &str) -> Option<Cow<'static, str>> {
    let mut found: Vec<char> = Vec::new();
    let mut in_host = false;
    let host = host_range(href);
    for m in UNKEPT_CHARACTER.find_iter(href) {
        in_host |= host.as_ref().is_some_and(|host| host.contains(&m.start()));
        let c = m.as_str().chars().next()?;
        if !found.contains(&c) {
            found.push(c);
        }
    }
    if found.is_empty() {
        return None;
    }
    let names: Vec<String> = found.iter().map(|&c| code_point(c)).collect();
    let pronoun = if found.len() == 1 { "it" } else { "them" };
    let advice = if in_host {
        format!("remove {pronoun}, since a host cannot be percent-encoded")
    } else {
        let encoded: Vec<String> = found.iter().map(|&c| percent_encoded(c)).collect();
        format!(
            "percent-encode {pronoun} as {} or remove {pronoun}",
            and_list(&encoded)
        )
    };
    Some(Cow::Owned(format!(
        "it holds {}, and outside ASCII Confluence keeps only a letter, a number or a space in \
         an address; {advice}",
        and_list(&names)
    )))
}

/// The byte range of an absolute `href`'s host (with any user and port), or
/// `None` when it has no `//` after its scheme.
fn host_range(href: &str) -> Option<std::ops::Range<usize>> {
    let lead = href.len() - href.trim_start_matches(is_trimmed_from_address).len();
    let (scheme, rest) = split_scheme(&href[lead..])?;
    rest.strip_prefix("//")?;
    let start = lead + scheme.len() + "://".len();
    let end = href[start..]
        .find(['/', '?', '#'])
        .map_or(href.len(), |at| start + at);
    Some(start..end)
}

/// `c` percent-encoded as UTF-8, in backticks: `` `%E2%80%8B` `` for U+200B.
fn percent_encoded(c: char) -> String {
    let mut utf8 = [0; 4];
    let mut encoded = String::from("`");
    for byte in c.encode_utf8(&mut utf8).bytes() {
        let _ = write!(encoded, "%{byte:02X}");
    }
    encoded.push('`');
    encoded
}

/// `items` joined as prose: `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// Why Confluence replaces `href` with `#` for its form, or `None` when its
/// form is one Confluence keeps.
fn known_reason(href: &str) -> Option<Cow<'static, str>> {
    let trimmed = href.trim_matches(is_trimmed_from_address);
    if trimmed.is_empty() {
        return Some(Cow::Borrowed("it is empty"));
    }
    let absolute = split_scheme(trimmed);
    if absolute.is_none() {
        if let Some(reason) = untrimmed_lead_reason(trimmed) {
            return Some(reason);
        }
    }
    // Confluence trims an absolute address before checking it, so only its
    // ends may hold a tab or a line break.
    let checked = if absolute.is_some() { trimmed } else { href };
    if checked
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Some(Cow::Borrowed(
            "it holds a tab, a line break or another control character",
        ));
    }
    if href.contains(['<', '>', '|', '`']) {
        return Some(Cow::Borrowed("it holds `<`, `>`, `|` or a backtick"));
    }
    let Some((scheme, rest)) = absolute else {
        return relative_reason(href);
    };
    let scheme = scheme.to_ascii_lowercase();
    if !KEPT_SCHEMES.contains(&scheme.as_str()) {
        return Some(Cow::Borrowed("Confluence keeps no link of that scheme"));
    }
    if rest.is_empty() {
        return Some(Cow::Borrowed("it has nothing after the scheme"));
    }
    if HOST_SCHEMES.contains(&scheme.as_str()) {
        match rest.strip_prefix("//").map(|after| after.chars().next()) {
            None => return Some(Cow::Borrowed("it needs `//` after the scheme")),
            Some(None) => return Some(Cow::Borrowed("it has no host")),
            Some(Some('[')) => {
                return Some(Cow::Borrowed("its host is an IP address in brackets"));
            }
            Some(Some(c)) if !starts_kept(c) => {
                return Some(Cow::Owned(format!(
                    "its host starts with {}, and Confluence keeps only a host that starts \
                     with a letter, a number or `/`; remove it",
                    char_name(c)
                )));
            }
            Some(Some(_)) => {}
        }
    } else if let Some(c) = rest.chars().next().filter(|&c| !starts_kept(c)) {
        return Some(Cow::Owned(format!(
            "it has {} right after the scheme, and Confluence keeps only an address that has \
             a letter, a number or `/` there; remove it, since percent-encoding it does not \
             help",
            char_name(c)
        )));
    }
    if rest.contains('\\') {
        return Some(Cow::Borrowed("it holds a backslash"));
    }
    None
}

/// Whether Confluence trims `c` from either end of an `href` before reading
/// it as an absolute address: a space, a tab, a line feed or a carriage
/// return (rust-works/jiraiya#314). It keeps the `href` as written, so
/// `\thttps://example.com/\n` is kept, but stores a carriage return, alone
/// or before a line feed, as a line feed. Java's `trim` also removes the other characters up to U+0020, but
/// Confluence refuses a body that holds one ([`check_control_characters`]).
/// It does not trim a space outside ASCII, such as U+00A0, and a relative
/// `href` is not trimmed: `\t/wiki/x` and `\u{a0}https://example.com/`
/// become `#`.
fn is_trimmed_from_address(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Why Confluence replaces `trimmed`, an `href` without the characters
/// Confluence trims from its ends, with `#` when it is an absolute address but
/// for characters before its scheme that Confluence keeps in no address, such
/// as U+00A0, U+200B or U+007F, or `None` when it is not one. Confluence trims
/// none of them (rust-works/jiraiya#314), so it reads the `href` as a relative
/// address, which cannot hold `:`. The reason names them, and adds why
/// Confluence would still replace the address without them.
fn untrimmed_lead_reason(trimmed: &str) -> Option<Cow<'static, str>> {
    let rest = trimmed.trim_start_matches(|c: char| {
        c.is_whitespace() || c.is_control() || UNKEPT_CHARACTER.is_match(c.encode_utf8(&mut [0; 4]))
    });
    split_scheme(rest)?;
    let mut found: Vec<char> = Vec::new();
    for c in trimmed[..trimmed.len() - rest.len()].chars() {
        if !is_trimmed_from_address(c) && !found.contains(&c) {
            found.push(c);
        }
    }
    let names: Vec<String> = found.iter().map(|&c| code_point(c)).collect();
    let pronoun = if found.len() == 1 { "it" } else { "them" };
    let mut reason = format!(
        "it starts with {}, which Confluence does not trim before a scheme; remove {pronoun}",
        and_list(&names)
    );
    if let Some(more) = known_reason(rest).or_else(|| unkept_character(rest)) {
        let _ = write!(reason, "; even without {pronoun}, {more}");
    }
    Some(Cow::Owned(reason))
}

/// Whether Confluence keeps an absolute `href` whose part after the scheme
/// (or, for a scheme in [`HOST_SCHEMES`], whose host) starts with `c`: a
/// letter or a number of any script, or `/` (rust-works/jiraiya#303). So
/// `tel:123` and `tel:/+1` are kept but `tel:+1` is not. Any other scheme
/// keeps whatever follows a `/`, so `ssh://+h/x` is kept too.
fn starts_kept(c: char) -> bool {
    c == '/' || KEPT_START.is_match(c.encode_utf8(&mut [0; 4]))
}

/// A letter or a number.
#[allow(clippy::unwrap_used)] // Compile-time constant regex pattern
static KEPT_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}]$").unwrap());

/// `c` for a message: in backticks when it is printable ASCII, else as
/// `U+XXXX`.
fn char_name(c: char) -> String {
    if c.is_ascii_graphic() {
        format!("`{c}`")
    } else {
        code_point(c)
    }
}

/// Why Confluence replaces a relative `href` (a path, query or fragment, or
/// on a create a bare fragment) with `#`, or `None` when it keeps it.
fn relative_reason(href: &str) -> Option<Cow<'static, str>> {
    match href.chars().find(|c| c.is_whitespace()) {
        Some(' ') => {
            return Some(Cow::Borrowed(
                "a relative address cannot hold a space; write one as `%20`",
            ));
        }
        Some(c) => {
            return Some(Cow::Owned(format!(
                "a relative address cannot hold a space ({}); write it as {}",
                code_point(c),
                percent_encoded(c)
            )));
        }
        None => {}
    }
    if href.contains(['(', ')']) {
        return Some(Cow::Borrowed(
            "a relative address cannot hold `(` or `)`; write them as `%28` and `%29`",
        ));
    }
    if href.contains(':') {
        return Some(Cow::Borrowed(
            "a relative address cannot hold `:`; write it as `%3A`",
        ));
    }
    None
}

/// Splits an absolute `href` into its scheme and what follows the colon, or
/// `None` when it has no scheme (RFC 3986: a letter, then letters, digits, `+`,
/// `-` or `.`).
fn split_scheme(href: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = href.split_once(':')?;
    let mut chars = scheme.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let valid = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    (starts_with_letter && valid).then_some((scheme, rest))
}

/// What [`link_warnings`] finds in a document.
struct Found {
    /// The request the document is sent with.
    write: LinkWrite,
    /// Whether to warn of a relative address stored as a full one.
    site_addresses: bool,
    /// Whether any link has a title.
    titled: bool,
    /// A warning for each link whose `href` Confluence changes.
    changed: Vec<String>,
}

impl Found {
    /// Walks `nodes`, held by a node of type `parent`, and everything under
    /// them. Neighbouring nodes that carry the same link, such as
    /// `[**a** b](x)`, are one link. The link of media in a `mediaGroup`,
    /// which is not stored at all ([`media_group_link_warning`]), is skipped.
    fn visit(&mut self, nodes: &[AdfNode], parent: &str) {
        let mut run: Option<(&str, String)> = None;
        for node in nodes {
            let link = node
                .marks
                .iter()
                .flatten()
                .find(|m| m.mark_type == "link" && !is_grouped_media(parent, node));
            if let Some(mark) = link {
                self.titled |= mark_attr(mark, "title").is_some_and(|t| !t.is_null());
            }
            let href = link
                .and_then(|mark| mark_attr(mark, "href"))
                .and_then(serde_json::Value::as_str);
            match (&mut run, href) {
                (Some((current, text)), Some(href)) if *current == href => {
                    text.push_str(&node_label(node));
                }
                _ => {
                    self.close(run.take());
                    run = href.map(|href| (href, node_label(node)));
                }
            }
            if let Some(children) = &node.content {
                self.visit(children, &node.node_type);
            }
        }
        self.close(run);
    }

    /// Records the warning for a finished link, if Confluence changes it.
    fn close(&mut self, run: Option<(&str, String)>) {
        let Some((href, text)) = run else { return };
        if let Some(change) = href_change(href, self.write) {
            if let HrefChange::SiteAddress(target) = change {
                if !self.site_addresses && !site_address_loses(href, target) {
                    return;
                }
            }
            let text = if text.trim().is_empty() {
                "a link".to_string()
            } else {
                format!("the link \"{}\"", text.trim())
            };
            self.changed.push(change_warning(&change, &text, href));
        }
    }
}

/// The warning that Confluence will make `change` to `href`, the address of
/// the link described by `text`.
fn change_warning(change: &HrefChange, text: &str, href: &str) -> String {
    match change {
        HrefChange::Hash(reason) => format!(
            "Confluence will store the address of {text} as `#`, so it will point nowhere: \
             {reason} ({href:?})"
        ),
        HrefChange::Dropped { chars, stored } => {
            let names: Vec<String> = chars.iter().map(|&c| code_point(c)).collect();
            let encoded: Vec<String> = chars.iter().map(|&c| percent_encoded(c)).collect();
            let pronoun = if chars.len() == 1 { "it" } else { "them" };
            let target = if stored[1..].chars().all(is_trimmed) {
                "the page itself".to_string()
            } else {
                format!("{stored:?}")
            };
            format!(
                "Confluence will drop {} from the address of {text}, so it will point to \
                 {target}: it keeps neither U+FFFE nor U+FFFF in a fragment; percent-encode \
                 {pronoun} as {} or remove {pronoun} ({href:?})",
                and_list(&names),
                and_list(&encoded)
            )
        }
        HrefChange::CommentAddress => format!(
            "Confluence will replace the address of {text} with the comment's own address, so \
             it will not point to the fragment: a comment keeps no link to a bare fragment; \
             write the page's full address before the `#`, such as \
             `https://example.atlassian.net/wiki/spaces/SPACE/pages/123{}` ({href:?})",
            href.escape_debug()
        ),
        HrefChange::SiteAddress(target) => {
            let (named, stored) = match target {
                SiteTarget::Space => ("space", "without `/overview`, a query or a fragment"),
                SiteTarget::Page => (
                    "page",
                    "under the key of its own space, with nothing after the ID but a fragment",
                ),
                SiteTarget::BlogPost => (
                    "blog post",
                    "under its own space key and date, with nothing after the ID but a fragment",
                ),
            };
            let host = if href.starts_with("//") {
                ", in place of the host it names"
            } else {
                ""
            };
            format!(
                "Confluence will store the address of {text} as the full address of the \
                 {named} it names{host}, {stored}, if the site has that {named}, so it will not \
                 read back as written ({href:?})"
            )
        }
    }
}

/// An attribute of a mark.
fn mark_attr<'a>(mark: &'a AdfMark, name: &str) -> Option<&'a serde_json::Value> {
    mark.attrs.as_ref().and_then(|attrs| attrs.get(name))
}

/// The text a linked node shows: its own text, or nothing for a node without
/// any (an image, a mention).
fn node_label(node: &AdfNode) -> String {
    node.text.clone().unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_link_tables::Stored::{
        CommentAddress, Dropped, Hash, Kept, PageAddress,
    };
    use crate::atlassian::confluence_link_tables::{
        Stored, FRAGMENTS, KEPT, REWRITTEN, SITE_ADDRESSES,
    };
    use crate::atlassian::convert::markdown_to_adf;

    /// The kinds of request, each of which Confluence Cloud was probed with.
    const WRITES: [LinkWrite; 3] = [LinkWrite::Create, LinkWrite::Update, LinkWrite::Comment];

    /// Whether `change` is what jiraiya should report for `stored`.
    fn reports(change: Option<&HrefChange>, stored: Stored) -> bool {
        match (stored, change) {
            (Kept | PageAddress, None)
            | (Hash, Some(HrefChange::Hash(_)))
            | (CommentAddress, Some(HrefChange::CommentAddress)) => true,
            (Dropped(want), Some(HrefChange::Dropped { stored, .. })) => stored == want,
            _ => false,
        }
    }

    /// The reason Confluence stores `href` as `#` when sent with `write`.
    fn hash_reason(href: &str, write: LinkWrite) -> Option<String> {
        match href_change(href, write) {
            Some(HrefChange::Hash(reason)) => Some(reason.into_owned()),
            _ => None,
        }
    }

    #[test]
    fn the_table_helpers_tell_a_mismatch() {
        // A row whose stored form differs from what is reported fails.
        assert!(!reports(None, Hash));
        assert!(!reports(Some(&HrefChange::CommentAddress), Kept));
        // Only `Hash` has a reason.
        assert_eq!(hash_reason("#a\u{fffe}b", LinkWrite::Update), None);
        assert_eq!(hash_reason("#top", LinkWrite::Comment), None);
    }

    #[test]
    fn hrefs_confluence_keeps_are_not_reported() {
        for write in WRITES {
            for href in KEPT {
                assert_eq!(href_change(href, write), None, "{write:?} {href:?}");
            }
        }
    }

    #[test]
    fn hrefs_confluence_replaces_are_reported() {
        for write in WRITES {
            for href in REWRITTEN {
                assert!(hash_reason(href, write).is_some(), "{write:?} {href:?}");
            }
        }
    }

    #[test]
    fn each_bare_fragment_is_reported_as_each_request_stores_it() {
        for &(href, create, update, comment) in FRAGMENTS {
            for (write, stored) in [
                (LinkWrite::Create, create),
                (LinkWrite::Update, update),
                (LinkWrite::Comment, comment),
            ] {
                let change = href_change(href, write);
                assert!(
                    reports(change.as_ref(), stored),
                    "{write:?} {href:?}: {change:?}, stored {stored:?}"
                );
            }
        }
    }

    #[test]
    fn relative_addresses_of_site_content_are_reported_on_every_request() {
        for write in WRITES {
            for href in SITE_ADDRESSES {
                let change = href_change(href, write);
                assert!(
                    matches!(change, Some(HrefChange::SiteAddress(_))),
                    "{write:?} {href:?}: {change:?}"
                );
            }
        }
    }

    #[test]
    fn a_relative_address_names_a_space_a_page_or_a_blog_post() {
        for (href, target) in [
            ("/wiki/spaces/ENG/overview", Some(SiteTarget::Space)),
            ("/wiki/spaces/~abc", Some(SiteTarget::Space)),
            ("/wiki/spaces/ENG/pages/123/Title", Some(SiteTarget::Page)),
            ("/wiki/spaces/ENG/blog/123", Some(SiteTarget::BlogPost)),
            (
                "/wiki/spaces/ENG/blog/2026/01/02/123",
                Some(SiteTarget::BlogPost),
            ),
            // An absolute address goes unreported.
            ("https://example.com/wiki/spaces/ENG/overview", None),
            ("/wiki/spaces/", None),
            ("/wiki/spaces//overview", None),
            ("/wiki/spaces/ENG/pages/0", None),
            ("/wiki/spaces/ENG/pages/x", None),
            ("/wiki/spaces/ENG/blog/x", None),
        ] {
            assert_eq!(site_target(href), target, "{href:?}");
        }
    }

    #[test]
    fn a_site_address_warning_says_what_is_stored_if_the_content_exists() {
        for (href, expected) in [
            (
                "/wiki/spaces/ENG/overview",
                "Confluence will store the address of the link \"docs\" as the full address of \
                 the space it names, without `/overview`, a query or a fragment, if the site has that \
                 space, so it will not read back as written (\"/wiki/spaces/ENG/overview\")",
            ),
            (
                "/wiki/spaces/ENG/pages/123",
                "Confluence will store the address of the link \"docs\" as the full address of \
                 the page it names, under the key of its own space, with nothing after the ID \
                 but a fragment, if the site has that page, so it will not read back as written \
                 (\"/wiki/spaces/ENG/pages/123\")",
            ),
            (
                "/wiki/spaces/ENG/blog/123",
                "Confluence will store the address of the link \"docs\" as the full address of \
                 the blog post it names, under its own space key and date, with nothing after \
                 the ID but a fragment, if the site has that blog post, so it will not read back \
                 as written (\"/wiki/spaces/ENG/blog/123\")",
            ),
        ] {
            for write in WRITES {
                assert_eq!(link_warnings(&linked(href), write), [expected], "{write:?}");
            }
        }
    }

    #[test]
    fn the_losses_of_a_body_leave_out_only_site_addresses() {
        let doc = markdown_to_adf(
            "[a](/wiki/spaces/ENG/overview) [b](javascript:x) [c](#d \"t\")\n\n\
             ::::table\n:::tr\n:::td{border-size=2}\ncell\n:::\n:::\n::::\n",
        )
        .unwrap();
        let all = body_warnings(&doc, LinkWrite::Update);
        assert_eq!(all.len(), 4, "{all:?}");
        assert!(all[0].contains("titles"), "{all:?}");
        assert!(all[1].contains("the space it names"), "{all:?}");
        assert!(all[2].contains("as `#`"), "{all:?}");
        assert!(all[3].contains("no border on a table cell"), "{all:?}");
        assert_eq!(
            body_losses(&doc, LinkWrite::Update),
            [all[0].clone(), all[2].clone(), all[3].clone()]
        );
    }

    #[test]
    fn a_site_address_that_would_go_elsewhere_is_a_loss() {
        for (href, lost) in [
            ("//example.com/wiki/spaces/ENG/pages/123", true),
            ("/wiki/spaces/ENG/overview?x=1", true),
            ("/wiki/spaces/ENG/overview?x=1#top", true),
            ("/wiki/spaces/ENG/overview?", false),
            ("/wiki/spaces/ENG/overview", false),
            ("/wiki/spaces/ENG/pages/123/Title?#top", false),
            ("/wiki/spaces/ENG/blog/123", false),
        ] {
            let losses = body_losses(&linked(href), LinkWrite::Update);
            assert_eq!(!losses.is_empty(), lost, "{href:?}: {losses:?}");
        }
        let warnings = link_warnings(&linked("//example.com/spaces/ENG"), LinkWrite::Update);
        assert!(
            warnings[0].contains("the space it names, in place of the host it names, without"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_table_cell_border_is_reported_as_dropped() {
        let doc = markdown_to_adf(
            "::::table\n:::tr\n:::th{border-color=#091e42}\n:::\n:::\n:::tr\n\
             :::td{border-size=2}\nsecond **cell**\n:::\n:::\n::::\n",
        )
        .unwrap();
        for write in WRITES {
            assert_eq!(
                body_warnings(&doc, write),
                [
                    "Confluence keeps no border on a table cell, so the `border` mark \
                  (`border-color`, `border-size`) of 2 table cells (the first holding \
                  \"second cell\") will not be stored; remove it"
                ]
            );
        }
    }

    #[test]
    fn each_dropped_cell_mark_is_reported_apart_at_any_depth() {
        let border =
            serde_json::json!({"type": "border", "attrs": {"color": "#000000", "size": 1}});
        let colour = serde_json::json!({"type": "backgroundColor", "attrs": {"color": "#ffeecc"}});
        let long = "x".repeat(CONTEXT_CHARS + 1);
        let table = |marks: serde_json::Value, text: &str| {
            serde_json::json!({"type": "table", "content": [{"type": "tableRow", "content": [{
                "type": "tableCell",
                "marks": marks,
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}],
            }]}]})
        };
        let doc = doc_of(serde_json::json!([
            {"type": "expand", "content": [table(serde_json::json!([border, colour]), &long)]},
        ]));
        let warnings = cell_mark_warnings(&doc);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        let cut = format!(
            "of 1 table cell (holding \"{}…\") will not be stored",
            &long[1..]
        );
        assert!(warnings[0].contains("`border` mark"), "{warnings:?}");
        assert!(warnings[0].contains(&cut), "{warnings:?}");
        assert!(
            warnings[1].starts_with("Confluence keeps no `backgroundColor` mark on a table cell"),
            "{warnings:?}"
        );
        assert!(warnings[1].ends_with("(`bg=` in JFM)"), "{warnings:?}");
    }

    #[test]
    fn a_border_on_an_image_and_a_cell_background_are_not_reported() {
        let doc = markdown_to_adf(
            "![a](){type=file id=abc collection=c border-size=2}\n\n\
             ::::table\n:::tr\n:::td{bg=#ff0000}\ncell\n:::\n:::\n::::\n",
        )
        .unwrap();
        assert_eq!(cell_mark_warnings(&doc), Vec::<String>::new());
    }

    /// A document of one paragraph holding a bordered `mediaInline` for each
    /// of `attrs`.
    fn bordered_media(attrs: &[serde_json::Value]) -> AdfDocument {
        let files: Vec<_> = attrs
            .iter()
            .map(|attrs| {
                serde_json::json!({"type": "mediaInline", "attrs": attrs, "marks": [
                    {"type": "border", "attrs": {"color": "#ff0000", "size": 2}}
                ]})
            })
            .collect();
        doc_of(serde_json::json!([
            {"type": "expand", "content": [{"type": "paragraph", "content": files}]},
        ]))
    }

    #[test]
    fn an_inline_file_border_is_reported_as_dropped_from_a_page() {
        for attrs in [
            serde_json::json!({"id": "f-1", "collection": "c"}),
            serde_json::json!({"id": "f-1", "collection": "c", "type": "file"}),
            serde_json::json!({"id": "f-1", "collection": "c", "type": "link"}),
        ] {
            let doc = bordered_media(std::slice::from_ref(&attrs));
            for write in [LinkWrite::Create, LinkWrite::Update] {
                let expected = [
                    "Confluence keeps no border on an inline file in a page or blog post, so the \
                     `border` mark of 1 inline file (with file ID \"f-1\") will not be stored; \
                     remove it, or, if the file is an image, give its `mediaInline` the `type` \
                     `image`",
                ];
                assert_eq!(body_warnings(&doc, write), expected, "{attrs} {write:?}");
                assert_eq!(body_losses(&doc, write), expected, "{attrs} {write:?}");
            }
            // A comment keeps the border of one outside an item, and moves it.
            assert_eq!(
                inline_file_border_warning(&doc, LinkWrite::Comment),
                None,
                "{attrs}"
            );
        }
    }

    #[test]
    fn inline_file_borders_are_counted_and_images_left_out() {
        let doc = bordered_media(&[
            serde_json::json!({"id": "image", "collection": "c", "type": "image"}),
            serde_json::json!({"type": "external", "url": "https://example.com/a.pdf"}),
            serde_json::json!({"id": "f-1", "collection": "c"}),
            serde_json::json!({"id": "f-2", "collection": "c", "type": "file"}),
        ]);
        let warning = inline_file_border_warning(&doc, LinkWrite::Update).unwrap();
        assert!(
            warning.contains("of 2 inline files (the first with file ID \"f-1\") will not"),
            "{warning}"
        );
        // One without an ID, which the validator refuses, is still counted.
        let unnamed = bordered_media(&[serde_json::json!({"collection": "c"})]);
        let warning = inline_file_border_warning(&unnamed, LinkWrite::Update).unwrap();
        assert!(warning.contains("of 1 inline file will not"), "{warning}");
    }

    #[test]
    fn an_inline_file_without_a_border_and_a_bordered_media_are_not_reported() {
        let doc = doc_of(serde_json::json!([
            {"type": "paragraph", "content": [{"type": "mediaInline",
                "attrs": {"id": "f-1", "collection": "c"},
                "marks": [{"type": "link", "attrs": {"href": "https://example.com"}}]}]},
            {"type": "mediaGroup", "content": [{"type": "media",
                "attrs": {"type": "file", "id": "f-1", "collection": "c"},
                "marks": [{"type": "border", "attrs": {"color": "#ff0000", "size": 2}}]}]},
        ]));
        assert_eq!(inline_file_border_warning(&doc, LinkWrite::Update), None);
    }

    /// An inline file of file ID `id` with a `link`.
    fn linked_file(id: &str) -> serde_json::Value {
        serde_json::json!({"type": "mediaInline", "attrs": {"id": id, "collection": "c"},
            "marks": [{"type": "link", "attrs": {"href": "https://example.com"}}]})
    }

    fn paragraph_of(inline: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({"type": "paragraph", "content": [inline]})
    }

    #[test]
    fn an_inline_file_a_comment_moves_is_reported() {
        let plain = serde_json::json!({"type": "mediaInline",
            "attrs": {"id": "f-1", "collection": "c", "type": "file"}});
        let doc = doc_of(serde_json::json!([paragraph_of(&plain)]));
        let expected = "Confluence moves a file in a comment out of its text, into a `mediaGroup` \
             of its own, unless it is an inline image or in a list, task or decision item, so \
             1 inline file (with file ID \"f-1\") will not stay where written; give the \
             `mediaInline` of an image the `type` `image`";
        assert_eq!(body_warnings(&doc, LinkWrite::Comment), [expected]);
        assert_eq!(body_losses(&doc, LinkWrite::Comment), [expected]);
        for write in [LinkWrite::Create, LinkWrite::Update] {
            assert_eq!(
                body_warnings(&doc, write),
                Vec::<String>::new(),
                "{write:?}"
            );
        }
    }

    #[test]
    fn a_comment_says_which_links_of_moved_files_are_lost() {
        let bare = serde_json::json!({"type": "mediaInline",
            "attrs": {"id": "f-0", "collection": "c"}});
        for (files, lost) in [
            (
                vec![linked_file("f-1")],
                "1 inline file (with file ID \"f-1\") will not stay where written, and its \
                 `link` mark will not be stored; put a link in the text instead, and give",
            ),
            (
                vec![bare.clone(), linked_file("f-1")],
                "2 inline files (the first with file ID \"f-0\") will not stay where written, \
                 and the `link` mark of 1 of them will not be stored; put a link",
            ),
            (
                vec![linked_file("f-1"), linked_file("f-2"), bare],
                "3 inline files (the first with file ID \"f-1\") will not stay where written, \
                 and the `link` marks of 2 of them will not be stored; put a link",
            ),
        ] {
            let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": files}]));
            let warning = moved_inline_file_warning(&doc, LinkWrite::Comment).unwrap();
            assert!(warning.contains(lost), "{warning}");
        }
    }

    #[test]
    fn a_comment_moves_a_file_from_any_place_but_an_item() {
        let file = || paragraph_of(&linked_file("f-1"));
        for node in [
            serde_json::json!({"type": "heading", "attrs": {"level": 2},
                "content": [linked_file("f-1")]}),
            serde_json::json!({"type": "blockquote", "content": [file()]}),
            serde_json::json!({"type": "panel", "attrs": {"panelType": "info"},
                "content": [file()]}),
            serde_json::json!({"type": "table", "content": [{"type": "tableRow", "content": [
                {"type": "tableCell", "content": [file()]}]}]}),
        ] {
            let doc = doc_of(serde_json::json!([node]));
            assert!(
                moved_inline_file_warning(&doc, LinkWrite::Comment).is_some(),
                "{node}"
            );
        }
        for node in [
            serde_json::json!({"type": "bulletList", "content": [
                {"type": "listItem", "content": [file()]}]}),
            serde_json::json!({"type": "orderedList", "content": [{"type": "listItem",
                "content": [{"type": "bulletList", "content": [
                    {"type": "listItem", "content": [file()]}]}]}]}),
            serde_json::json!({"type": "taskList", "content": [
                {"type": "taskItem", "content": [linked_file("f-1")]}]}),
            serde_json::json!({"type": "taskList", "content": [
                {"type": "blockTaskItem", "content": [file()]}]}),
            serde_json::json!({"type": "decisionList", "content": [
                {"type": "decisionItem", "content": [linked_file("f-1")]}]}),
        ] {
            let doc = doc_of(serde_json::json!([node]));
            assert_eq!(
                body_warnings(&doc, LinkWrite::Comment),
                Vec::<String>::new(),
                "{node}"
            );
        }
    }

    #[test]
    fn a_comment_keeps_an_inline_image_and_external_inline_media_is_not_a_file() {
        let doc = doc_of(serde_json::json!([paragraph_of(&serde_json::json!(
            {"type": "mediaInline", "attrs": {"id": "i", "collection": "c", "type": "image"},
             "marks": [{"type": "link", "attrs": {"href": "https://example.com"}}]}
        ))]));
        assert_eq!(
            body_warnings(&doc, LinkWrite::Comment),
            Vec::<String>::new()
        );
        let external = doc_of(serde_json::json!([paragraph_of(&serde_json::json!(
            {"type": "mediaInline", "attrs": {"type": "external", "url": "https://example.com/a"}}
        ))]));
        assert_eq!(
            moved_inline_file_warning(&external, LinkWrite::Comment),
            None
        );
    }

    #[test]
    fn a_comment_loses_the_border_of_an_inline_file_in_an_item_only() {
        let bordered = |id: &str| {
            serde_json::json!({"type": "mediaInline", "attrs": {"id": id, "collection": "c"},
                "marks": [{"type": "border", "attrs": {"color": "#ff0000", "size": 2}}]})
        };
        let doc = doc_of(serde_json::json!([
            paragraph_of(&bordered("moved")),
            {"type": "bulletList", "content": [
                {"type": "listItem", "content": [paragraph_of(&bordered("listed"))]}]},
        ]));
        let warnings = body_warnings(&doc, LinkWrite::Comment);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(
            warnings[0],
            "Confluence keeps no border on an inline file in a list, task or decision item of a \
             comment, so the `border` mark of 1 inline file (with file ID \"listed\") will not be \
             stored; remove it, or, if the file is an image, give its `mediaInline` the `type` \
             `image`"
        );
        assert!(
            warnings[1].contains("1 inline file (with file ID \"moved\") will not stay"),
            "{warnings:?}"
        );
    }

    #[test]
    fn external_inline_media_is_reported_as_replaced_on_every_request() {
        let doc = markdown_to_adf(
            "a :media-inline[]{type=external url=https://example.com/a.png} b\n\n\
             - :media-inline[]{type=external url=https://example.com/b.png alt=b}\n",
        )
        .unwrap();
        let expected = [
            "Confluence replaces an external `mediaInline` with a legacy `inline-external-image` \
             macro, which shows its URL as an image, so 2 external `mediaInline` nodes (the first \
             with URL \"https://example.com/a.png\") will not be stored as written: the URL and \
             `alt` are kept, a border, link, width or height is not; link to a file from the \
             text instead, or put an image on a line of its own (`![alt](url)`)",
        ];
        for write in WRITES {
            assert_eq!(body_warnings(&doc, write), expected, "{write:?}");
            assert_eq!(body_losses(&doc, write), expected, "{write:?}");
        }
    }

    #[test]
    fn external_media_on_a_line_of_its_own_is_not_reported() {
        let doc = markdown_to_adf("![a](https://example.com/a.png)\n").unwrap();
        for write in WRITES {
            assert_eq!(
                body_warnings(&doc, write),
                Vec::<String>::new(),
                "{write:?}"
            );
        }
    }

    /// A document holding, in an expand, a `mediaSingle` for each of `media`.
    fn singles(media: &[serde_json::Value]) -> AdfDocument {
        let singles: Vec<_> = media
            .iter()
            .map(|attrs| {
                serde_json::json!({"type": "mediaSingle", "attrs": {"layout": "center"},
                    "content": [{"type": "media", "attrs": attrs}]})
            })
            .collect();
        doc_of(serde_json::json!([{"type": "expand", "content": singles}]))
    }

    #[test]
    fn a_single_media_holding_another_file_is_reported() {
        let doc = singles(&[
            serde_json::json!({"type": "file", "id": "f-1", "collection": "c",
                "__fileMimeType": "text/plain"}),
            serde_json::json!({"type": "file", "id": "f-2", "collection": "c",
                "__fileMimeType": "application/pdf"}),
        ]);
        let warning = |lost: &str| {
            format!(
                "Confluence keeps a `mediaSingle` only for an image or a video, so 2 \
                 `mediaSingle` nodes (the first with file ID \"f-1\") holding another file will \
                 not be stored as written: the file is shown as a card, with no {lost}; write \
                 such a file as a `mediaGroup`, which keeps no link, so put any link in the text"
            )
        };
        for write in [LinkWrite::Create, LinkWrite::Update] {
            assert_eq!(
                body_warnings(&doc, write),
                [warning(
                    "layout, width or caption, nor, if it has a link, a border"
                )],
                "{write:?}"
            );
        }
        assert_eq!(
            body_warnings(&doc, LinkWrite::Comment),
            [warning("layout, width, caption or link")]
        );
    }

    #[test]
    fn a_single_media_of_an_image_a_video_or_an_unsaid_file_is_not_reported() {
        let file = |mime: &str| {
            serde_json::json!({"type": "file", "id": "f", "collection": "c",
                "__fileMimeType": mime})
        };
        let doc = singles(&[
            file("image/png"),
            file("video/mp4"),
            file(""),
            serde_json::json!({"type": "file", "id": "f", "collection": "c"}),
            serde_json::json!({"type": "external", "url": "https://example.com/a",
                "__fileMimeType": "text/plain"}),
        ]);
        assert_eq!(file_media_single_warning(&doc, LinkWrite::Update), None);
        // A file card is what a `mediaGroup` asks for.
        let group = doc_of(serde_json::json!([{"type": "mediaGroup", "content": [
            {"type": "media", "attrs": file("text/plain")}]}]));
        assert_eq!(file_media_single_warning(&group, LinkWrite::Update), None);
    }

    /// A `media` node of `attrs` with a link to `href`.
    fn linked_media(attrs: &serde_json::Value, href: &str) -> serde_json::Value {
        serde_json::json!({"type": "media", "attrs": attrs,
            "marks": [{"type": "link", "attrs": {"href": href}}]})
    }

    fn group_of(media: &[serde_json::Value]) -> serde_json::Value {
        serde_json::json!({"type": "mediaGroup", "content": media})
    }

    #[test]
    fn a_link_on_media_in_a_group_is_reported_as_dropped_on_every_request() {
        let image = serde_json::json!({"type": "file", "id": "f-1", "collection": "c",
            "__fileMimeType": "image/png"});
        let text = serde_json::json!({"type": "file", "id": "f-2", "collection": "c"});
        for media in [&image, &text] {
            let doc = doc_of(serde_json::json!([group_of(&[linked_media(
                media,
                "https://example.com"
            )])]));
            let id = media["id"].as_str().unwrap();
            let expected = [format!(
                "Confluence keeps no link on media in a `mediaGroup`, so the `link` mark of 1 \
                 `media` node (with file ID \"{id}\") will not be stored; put a link in the text \
                 instead, or put an image in a `mediaSingle`, which keeps its link (`link=` in \
                 the `{{…}}` after an image in JFM)"
            )];
            for write in WRITES {
                assert_eq!(body_warnings(&doc, write), expected, "{media} {write:?}");
                assert_eq!(body_losses(&doc, write), expected, "{media} {write:?}");
            }
        }
    }

    #[test]
    fn linked_media_in_groups_are_counted_at_any_depth() {
        let external = serde_json::json!({"type": "external", "url": "https://example.com/a.png"});
        let file = |id: &str| serde_json::json!({"type": "file", "id": id, "collection": "c"});
        let doc = doc_of(serde_json::json!([
            {"type": "expand", "content": [group_of(&[
                linked_media(&file("f-1"), "https://example.com/1"),
                serde_json::json!({"type": "media", "attrs": file("unlinked")}),
            ])]},
            {"type": "table", "content": [{"type": "tableRow", "content": [{"type": "tableCell",
                "content": [group_of(&[linked_media(&external, "https://example.com/2")])]}]}]},
        ]));
        let warning = media_group_link_warning(&doc).unwrap();
        assert!(
            warning.contains("the `link` mark of 2 `media` nodes (the first with file ID \"f-1\")"),
            "{warning}"
        );
        // External media has no file ID to give.
        let unnamed = doc_of(serde_json::json!([group_of(&[linked_media(
            &external,
            "https://example.com"
        )])]));
        let warning = media_group_link_warning(&unnamed).unwrap();
        assert!(warning.contains("of 1 `media` node will not"), "{warning}");
    }

    #[test]
    fn nothing_is_said_of_the_address_or_title_of_a_dropped_media_link() {
        let media = serde_json::json!({"type": "media",
            "attrs": {"type": "file", "id": "f-1", "collection": "c"},
            "marks": [{"type": "link",
                "attrs": {"href": "/wiki/spaces/SPACE", "title": "t"}}]});
        let grouped = doc_of(serde_json::json!([group_of(std::slice::from_ref(&media))]));
        let single = doc_of(serde_json::json!([
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [media]},
        ]));
        for write in WRITES {
            assert_eq!(
                link_warnings(&grouped, write),
                Vec::<String>::new(),
                "{write:?}"
            );
            assert_eq!(body_warnings(&grouped, write).len(), 1, "{write:?}");
            // The same link on a `mediaSingle` is sent, and checked.
            let warnings = body_warnings(&single, write);
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert_eq!(warnings[0], LINK_TITLE_WARNING);
            assert!(
                warnings[1].contains("full address of the space"),
                "{warnings:?}"
            );
            assert_eq!(media_group_link_warning(&single), None);
        }
    }

    #[test]
    fn a_media_group_without_a_link_is_not_reported() {
        let doc = doc_of(serde_json::json!([group_of(&[serde_json::json!(
            {"type": "media", "attrs": {"type": "file", "id": "f-1", "collection": "c"},
             "marks": [{"type": "border", "attrs": {"color": "#ff0000", "size": 2}}]}
        )])]));
        for write in WRITES {
            assert_eq!(
                body_warnings(&doc, write),
                Vec::<String>::new(),
                "{write:?}"
            );
        }
    }

    #[test]
    fn a_media_group_in_jfm_json_with_a_link_is_reported() {
        let doc = markdown_to_adf(
            "```adf-unsupported\n{\"type\":\"mediaGroup\",\"content\":[{\"type\":\"media\",\
             \"attrs\":{\"type\":\"file\",\"id\":\"f-1\",\"collection\":\"c\"},\
             \"marks\":[{\"type\":\"link\",\"attrs\":{\"href\":\"https://example.com\"}}]}]}\n```\n",
        )
        .unwrap();
        assert!(media_group_link_warning(&doc).is_some(), "{doc:?}");
    }

    #[test]
    fn a_cell_is_quoted_with_its_blocks_and_lines_apart() {
        let doc = markdown_to_adf(
            "::::table\n:::tr\n:::td{border-size=1}\nTotal\\\nof\n\n42\n:::\n:::\n::::\n",
        )
        .unwrap();
        let warnings = cell_mark_warnings(&doc);
        assert!(
            warnings[0].contains("(holding \"Total of 42\")"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_bare_fragment_on_a_create_has_the_reasons_of_a_relative_address() {
        for (href, reason) in [
            ("#a b", "`%20`"),
            ("#a(b)", "`%28`"),
            ("#a:b", "`%3A`"),
            ("#a|b", "`|`"),
            ("#a\tb", "control character"),
            ("#a\u{200b}b", "U+200B"),
            ("#a\u{fffe}b", "U+FFFE"),
        ] {
            let got = hash_reason(href, LinkWrite::Create).unwrap();
            assert!(got.contains(reason), "{href:?}: {got}");
        }
        assert_eq!(
            hash_reason("# ", LinkWrite::Update).unwrap(),
            "its fragment is only whitespace"
        );
    }

    #[test]
    fn dropped_characters_are_named_once_each_in_order() {
        assert_eq!(
            href_change("#\u{ffff}a\u{fffe}\u{ffff}", LinkWrite::Update),
            Some(HrefChange::Dropped {
                chars: vec!['\u{ffff}', '\u{fffe}'],
                stored: "#a".to_string(),
            })
        );
    }

    #[test]
    fn a_dropped_character_warning_names_the_characters_and_what_is_left() {
        let doc = linked("#a\u{fffe}b");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will drop U+FFFE from the address of the link \"docs\", so it will \
                 point to \"#ab\": it keeps neither U+FFFE nor U+FFFF in a fragment; \
                 percent-encode it as `%EF%BF%BE` or remove it (\"#a\\u{fffe}b\")"
            ]
        );
        let doc = linked("# \u{ffff}\u{fffe}");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will drop U+FFFF and U+FFFE from the address of the link \"docs\", \
                 so it will point to the page itself: it keeps neither U+FFFE nor U+FFFF in a \
                 fragment; percent-encode them as `%EF%BF%BF` and `%EF%BF%BE` or remove them \
                 (\"# \\u{ffff}\\u{fffe}\")"
            ]
        );
    }

    #[test]
    fn a_comment_s_fragment_warning_says_to_write_the_page_s_address() {
        let doc = linked("#top");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Comment),
            [
                "Confluence will replace the address of the link \"docs\" with the comment's \
                 own address, so it will not point to the fragment: a comment keeps no link to a \
                 bare fragment; write the page's full address before the `#`, such as \
                 `https://example.atlassian.net/wiki/spaces/SPACE/pages/123#top` (\"#top\")"
            ]
        );
        assert!(link_warnings(&doc, LinkWrite::Create).is_empty());
        assert!(link_warnings(&doc, LinkWrite::Update).is_empty());

        let warnings = link_warnings(&linked("#a\tb"), LinkWrite::Comment);
        assert!(
            warnings[0]
                .contains("`https://example.atlassian.net/wiki/spaces/SPACE/pages/123#a\\tb`"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_fragment_only_of_trimmed_whitespace_is_stored_as_a_hash() {
        // On an update and in a comment, Confluence trims what Java's
        // `Character.isWhitespace` counts; a create stores any whitespace
        // in a fragment as `#`.
        let mut whitespace = 0;
        for c in ('\t'..='\u{3000}').filter(|c| c.is_whitespace()) {
            whitespace += 1;
            let href = format!("#{c}");
            let trimmed = !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}');
            assert!(hash_reason(&href, LinkWrite::Create).is_some(), "{href:?}");
            for (write, untrimmed) in [
                (LinkWrite::Update, None),
                (LinkWrite::Comment, Some(HrefChange::CommentAddress)),
            ] {
                let change = href_change(&href, write);
                if trimmed {
                    assert_eq!(
                        change,
                        Some(HrefChange::Hash(Cow::Borrowed(
                            "its fragment is only whitespace"
                        ))),
                        "{write:?} {href:?}"
                    );
                } else {
                    assert_eq!(change, untrimmed, "{write:?} {href:?}");
                }
            }
        }
        assert_eq!(whitespace, 25);
    }

    /// The format characters (Unicode 17's category Cf) and noncharacters
    /// written to a test page, each of which Confluence Cloud stored as `#` in
    /// an absolute URL, a relative path and a query, and in a bare fragment on
    /// a create. An update kept each in a bare fragment, except that it
    /// dropped U+FFFE and U+FFFF from one. A sample of every other
    /// category outside ASCII was stored as `#` the same way, except letters,
    /// numbers and, in an absolute URL, spaces; `KEPT` and `REWRITTEN` hold
    /// examples of each.
    fn probed_format_and_noncharacters() -> Vec<char> {
        let format = [
            (0xad, 0xad),
            (0x600, 0x605),
            (0x61c, 0x61c),
            (0x6dd, 0x6dd),
            (0x70f, 0x70f),
            (0x890, 0x891),
            (0x8e2, 0x8e2),
            (0x180e, 0x180e),
            (0x200b, 0x200f),
            (0x202a, 0x202e),
            (0x2060, 0x2064),
            (0x2066, 0x206f),
            (0xfeff, 0xfeff),
            (0xfff9, 0xfffb),
            (0x110bd, 0x110bd),
            (0x110cd, 0x110cd),
            (0x13430, 0x1343f),
            (0x1bca0, 0x1bca3),
            (0x1d173, 0x1d17a),
            (0xe0001, 0xe0001),
            (0xe0020, 0xe007f),
        ];
        let planes =
            (0..=0x10).flat_map(|plane| [plane * 0x10000 + 0xfffe, plane * 0x10000 + 0xffff]);
        format
            .into_iter()
            .flat_map(|(first, last)| first..=last)
            .chain(0xfdd0..=0xfdef)
            .chain(planes)
            .map(|cp| char::from_u32(cp).unwrap())
            .collect()
    }

    #[test]
    fn each_probed_format_character_and_noncharacter_is_reported() {
        let probed = probed_format_and_noncharacters();
        assert_eq!(probed.len(), 170 + 66);
        for c in probed {
            let fragment = format!("#a{c}b");
            for href in [
                format!("https://example.com/a{c}b"),
                format!("a{c}b"),
                format!("?q=a{c}b"),
                fragment.clone(),
            ] {
                let reason = hash_reason(&href, LinkWrite::Create).unwrap_or_default();
                assert!(reason.contains(&code_point(c)), "{href:?}: {reason}");
            }
            let dropped = matches!(c, '\u{fffe}' | '\u{ffff}');
            assert_eq!(
                href_change(&fragment, LinkWrite::Update).is_some(),
                dropped,
                "{c:?}"
            );
            assert_eq!(
                href_change(&fragment, LinkWrite::Comment),
                Some(HrefChange::CommentAddress),
                "{c:?}"
            );
        }
    }

    #[test]
    fn letters_newer_than_confluence_s_unicode_go_unreported() {
        // Confluence Cloud stored both as `#`: its Unicode tables are 15.0's,
        // so a letter from Unicode 15.1 (U+2EBF0) or a digit from 16.0
        // (U+10D45) is not one there. The `regex` crate's tables are 16.0's,
        // so jiraiya takes them to be kept; a form the rules miss goes
        // unreported rather than being reported wrongly.
        for href in [
            "https://example.com/a\u{2ebf0}b",
            "https://example.com/a\u{10d45}b",
        ] {
            assert_eq!(href_change(href, LinkWrite::Create), None, "{href:?}");
        }
    }

    #[test]
    fn and_list_joins_items_as_prose() {
        let items = |n: usize| -> Vec<String> {
            ["a", "b", "c"][..n]
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(and_list(&items(0)), "");
        assert_eq!(and_list(&items(1)), "a");
        assert_eq!(and_list(&items(2)), "a and b");
        assert_eq!(and_list(&items(3)), "a, b and c");
    }

    #[test]
    fn a_format_character_warning_names_the_link_and_escapes_the_character() {
        let doc = linked("https://example.com/a\u{200b}b");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will store the address of the link \"docs\" as `#`, so it will \
                 point nowhere: it holds U+200B, and outside ASCII Confluence keeps only a \
                 letter, a number or a space in an address; percent-encode it as `%E2%80%8B` or \
                 remove it (\"https://example.com/a\\u{200b}b\")"
            ]
        );
    }

    #[test]
    fn each_reason_says_what_to_change() {
        for (href, reason) in [
            ("", "it is empty"),
            ("a\nb", "control character"),
            ("\thttps://example.com/a\tb", "control character"),
            (
                "\u{a0}https://example.com/",
                "it starts with U+00A0, which Confluence does not trim before a scheme; remove \
                 it",
            ),
            ("\u{3000}tel:1", "it starts with U+3000,"),
            ("\t\u{a0}https://example.com/\t", "it starts with U+00A0,"),
            ("\u{200b}https://example.com/", "it starts with U+200B,"),
            ("\u{7f}tel:1", "it starts with U+007F,"),
            (
                "\u{a0}\u{200b}\t\u{a0}foo:1",
                "it starts with U+00A0 and U+200B, which Confluence does not trim before a \
                 scheme; remove them; even without them, Confluence keeps no link of that \
                 scheme",
            ),
            (
                "\u{a0}https://example.com/a\u{2014}b",
                "remove it; even without it, it holds U+2014,",
            ),
            (
                "\u{a0}/wiki/x",
                "a relative address cannot hold a space (U+00A0); write it as `%C2%A0`",
            ),
            ("\u{3000}", "a space (U+3000); write it as `%E3%80%80`"),
            ("a|b", "`|`"),
            ("foo:1", "no link of that scheme"),
            (
                "tel:+1",
                "it has `+` right after the scheme, and Confluence keeps only an address that has \
                 a letter, a number or `/` there; remove it, since percent-encoding it does not \
                 help",
            ),
            ("mailto:\u{a0}a@example.com", "it has U+00A0 right after"),
            ("mailto:", "nothing after the scheme"),
            ("https:x", "needs `//`"),
            ("https://", "no host"),
            ("http://[::1]/", "in brackets"),
            ("http://-/", "starts with `-`"),
            (
                "https://+a.com/",
                "its host starts with `+`, and Confluence keeps only a host that starts with a \
                 letter, a number or `/`; remove it",
            ),
            ("https://\u{2014}a.com/", "its host starts with U+2014,"),
            ("smb://h\\x", "backslash"),
            ("a b", "`%20`"),
            ("a(b)", "`%28`"),
            ("/a:b", "`%3A`"),
            ("a\u{200b}b", "U+200B"),
            ("https://example.com/a\u{2014}b", "`%E2%80%94`"),
            ("a\u{1f600}b", "`%F0%9F%98%80`"),
            (
                "https://example.com/it\u{2019}s\u{2014}x\u{2019}",
                "it holds U+2019 and U+2014, and outside ASCII Confluence keeps only a letter, a \
                 number or a space in an address; percent-encode them as `%E2%80%99` and \
                 `%E2%80%94` or remove them",
            ),
            ("a\u{ad}\u{200b}\u{fffe}b", "U+00AD, U+200B and U+FFFE,"),
            (
                "https://user@ex\u{ad}ample.com:8080/a\u{2014}b",
                "it holds U+00AD and U+2014, and outside ASCII Confluence keeps only a letter, a \
                 number or a space in an address; remove them, since a host cannot be \
                 percent-encoded",
            ),
            ("https://ex\u{ad}ample.com", "remove it, since a host"),
            ("\t https://ex\u{ad}ample.com/\n", "remove it, since a host"),
            ("https://ex\u{ad}ample.com?q", "remove it, since a host"),
            (
                "https://example.com?q=\u{ad}",
                "percent-encode it as `%C2%AD`",
            ),
            (
                "mailto:a\u{ad}b@example.com",
                "percent-encode it as `%C2%AD`",
            ),
        ] {
            let got = hash_reason(href, LinkWrite::Create).unwrap();
            assert!(got.contains(reason), "{href:?}: {got}");
        }
    }

    #[test]
    fn a_link_names_its_text_and_address() {
        let doc = markdown_to_adf("Call [**our** desk](tel:+1555) now").unwrap();
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will store the address of the link \"our desk\" as `#`, so it will \
                 point nowhere: it has `+` right after the scheme, and Confluence keeps only an \
                 address that has a letter, a number or `/` there; remove it, since \
                 percent-encoding it does not help (\"tel:+1555\")"
            ]
        );
    }

    #[test]
    fn links_are_found_at_any_depth_and_reported_once() {
        let doc = markdown_to_adf(
            "- [a](https://example.com \"t\")\n\n> [x](tel:+1) and [x](tel:+1)\n\n| [y](a b) |\n|---|\n| [z](https://example.com) |",
        )
        .unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Update);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(warnings[0], LINK_TITLE_WARNING);
        assert!(warnings[1].contains("\"x\""), "{warnings:?}");
        assert!(warnings[2].contains("\"y\""), "{warnings:?}");
    }

    #[test]
    fn a_link_without_text_is_named_as_a_link() {
        let doc: AdfDocument = serde_json::from_value(serde_json::json!({
            "version": 1, "type": "doc", "content": [{"type": "paragraph", "content": [
                {"type": "mention", "attrs": {"id": "a"},
                 "marks": [{"type": "link", "attrs": {"href": "tel:+1"}}]},
                {"type": "text", "text": " ",
                 "marks": [{"type": "link", "attrs": {"href": "https://example.com", "title": null}}]}
            ]}]
        }))
        .unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Update);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("address of a link as"), "{warnings:?}");
    }

    #[test]
    fn a_title_in_parentheses_and_an_autolink_are_checked_like_any_link() {
        // rust-works/jiraiya#123: both are read as links.
        let doc = markdown_to_adf("[a](https://example.com (t)) and <tel:+1555>").unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Update);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(warnings[0], LINK_TITLE_WARNING);
        assert!(warnings[1].contains("\"tel:+1555\""), "{warnings:?}");
    }

    #[test]
    fn a_plain_document_has_no_link_warnings() {
        let doc = markdown_to_adf("[a](https://example.com) and [b](#top) and text").unwrap();
        assert!(link_warnings(&doc, LinkWrite::Update).is_empty());
    }

    #[test]
    fn a_phone_link_confluence_keeps_is_not_reported() {
        // rust-works/jiraiya#303: Confluence keeps `tel:` without a leading
        // `+`, and rewrites it with one.
        let doc = markdown_to_adf("[desk](tel:5551234567) or [mobile](tel:+15551234567)").unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Create);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("\"mobile\""), "{warnings:?}");
    }

    #[test]
    fn check_body_reports_each_warning() {
        let doc = markdown_to_adf("[a](https://example.com \"t\") [b](tel:+1)").unwrap();
        let (checked, reported) = warnings::collect_sync(|| check_body(&doc, LinkWrite::Update));
        checked.unwrap();
        assert_eq!(reported, link_warnings(&doc, LinkWrite::Update));
        assert_eq!(reported.len(), 2);
    }

    #[test]
    fn check_body_refuses_before_reporting() {
        let doc = linked("tel:+1\u{1}");
        let (checked, reported) = warnings::collect_sync(|| check_body(&doc, LinkWrite::Update));
        assert!(checked.is_err());
        assert!(reported.is_empty(), "{reported:?}");
    }

    /// A paragraph holding the text `docs` linked to `href`.
    fn linked(href: &str) -> AdfDocument {
        doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "docs", "marks": [{"type": "link", "attrs": {"href": href}}]}
        ]}]))
    }

    /// A document whose content is `content`.
    fn doc_of(content: serde_json::Value) -> AdfDocument {
        serde_json::from_value(serde_json::json!({"version": 1, "type": "doc", "content": content}))
            .unwrap()
    }

    /// The message [`check_control_characters`] refuses `doc` with.
    fn refusal(doc: &AdfDocument) -> String {
        check_control_characters(doc).unwrap_err().to_string()
    }

    /// The control characters Confluence Cloud refused in an `href`, written to
    /// a test page one at a time.
    fn refused_chars() -> impl Iterator<Item = char> {
        ('\u{0}'..='\u{1f}').filter(|c| !matches!(c, '\t' | '\n' | '\r'))
    }

    #[test]
    fn each_character_confluence_refuses_in_an_href_is_refused() {
        let refused: Vec<char> = refused_chars().collect();
        assert_eq!(refused.len(), 29);
        for c in refused {
            let doc = linked(&format!("https://example.com/a{c}b"));
            let message = refusal(&doc);
            assert!(message.contains(&code_point(c)), "{message}");
        }
    }

    #[test]
    fn characters_confluence_accepts_in_an_href_are_not_refused() {
        for c in [
            '\t', '\n', '\r', '\u{7f}', '\u{80}', '\u{85}', '\u{9f}', '\u{2028}', '\u{fffe}',
        ] {
            let doc = linked(&format!("https://example.com/a{c}b"));
            assert!(check_control_characters(&doc).is_ok(), "{c:?}");
        }
    }

    #[test]
    fn the_refusal_names_the_link_attribute_and_character() {
        assert_eq!(
            refusal(&linked("https://example.com/a\u{1}b")),
            "Confluence refuses a body with a control character other than a tab or a line break \
             in an attribute: the link \"docs\" holds U+0001 in its `href` \
             (\"https://example.com/a\\u{1}b\"). Remove the character; in an address, \
             percent-encode it instead (U+0001 is `%01`)"
        );
        assert!(refusal(&linked("a\u{1b}")).ends_with("(U+001B is `%1B`)"));
    }

    #[test]
    fn a_link_split_across_marks_is_named_once_with_all_its_text() {
        let doc = markdown_to_adf("Call [**our** desk](tel:+1) now").unwrap();
        let mut doc = doc;
        let paragraph = doc.content[0].content.as_mut().unwrap();
        for node in paragraph.iter_mut() {
            for mark in node.marks.iter_mut().flatten() {
                if mark.mark_type == "link" {
                    mark.attrs = Some(serde_json::json!({"href": "tel:\u{b}1"}));
                }
            }
        }
        let message = refusal(&doc);
        assert_eq!(message.matches("holds").count(), 1, "{message}");
        assert!(
            message.contains("the link \"our desk\" holds U+000B"),
            "{message}"
        );
    }

    #[test]
    fn two_neighbouring_links_are_named_apart() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "a", "marks": [{"type": "link", "attrs": {"href": "x\u{1}"}}]},
            {"type": "text", "text": "b", "marks": [{"type": "link", "attrs": {"href": "y\u{2}"}}]}
        ]}]));
        let message = refusal(&doc);
        assert!(
            message.contains("the link \"a\" holds U+0001 in its `href` (\"x\\u{1}\"); the link \"b\" holds U+0002"),
            "{message}"
        );
        assert!(message.ends_with("(U+0001 is `%01`)"), "{message}");
    }

    #[test]
    fn a_link_title_and_a_link_without_text_are_refused() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "t", "marks": [
                {"type": "link", "attrs": {"href": "https://example.com/", "title": "a\u{1}"}}
            ]},
            {"type": "mention", "attrs": {"id": "a"},
             "marks": [{"type": "link", "attrs": {"href": "x\u{1}"}}]}
        ]}]));
        let message = refusal(&doc);
        assert!(
            message.contains("the link \"t\" holds U+0001 in its `title`"),
            "{message}"
        );
        assert!(
            message.contains("; a link holds U+0001 in its `href`"),
            "{message}"
        );
    }

    #[test]
    fn a_node_attribute_at_any_depth_is_refused() {
        let doc = doc_of(serde_json::json!([
            {"type": "codeBlock", "attrs": {"language": "py\u{1}"},
             "content": [{"type": "text", "text": "x"}]},
            {"type": "blockquote", "content": [{"type": "paragraph", "content": [
                {"type": "inlineCard", "attrs": {"url": "https://example.com/\u{c}"}}
            ]}]},
            {"type": "extension", "attrs": {"extensionKey": "k", "extensionType": "t",
             "parameters": {"macroParams": {"a": {"value": "v\u{1f}"}}, "z": ["\u{e}"]}}},
            {"type": "expand", "localId": "id\u{8}", "parameters": {"p": ["\u{0}"]},
             "content": [{"type": "paragraph"}]}
        ]));
        let message = refusal(&doc);
        for place in [
            "a `codeBlock` holds U+0001 in its `language` (\"py\\u{1}\")",
            "an `inlineCard` holds U+000C in its `url`",
            "an `extension` holds U+001F in its `parameters` (\"v\\u{1f}\")",
            "an `expand` holds U+0008 in its `localId`",
            "an `expand` holds U+0000 in its `parameters`",
        ] {
            assert!(message.contains(place), "{place}: {message}");
        }
    }

    #[test]
    fn a_mark_other_than_a_link_is_named_by_its_type() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "x", "marks": [{"type": "annotation",
             "attrs": {"id": "\u{1}", "annotationType": "inlineComment"}}]}
        ]}]));
        assert!(
            refusal(&doc).contains("the `annotation` mark of a `text` holds U+0001 in its `id`"),
            "{}",
            refusal(&doc)
        );
    }

    #[test]
    fn a_key_holding_a_control_character_is_refused() {
        let doc = doc_of(serde_json::json!([
            {"type": "extension", "attrs": {"extensionKey": "k", "extensionType": "t",
             "parameters": {"macroParams": {"a\u{1}": {"value": "v"}}}}},
            {"type": "paragraph", "attrs": {"x\u{2}": "y"}}
        ]));
        let message = refusal(&doc);
        assert!(
            message.contains("an `extension` holds U+0001 in its `parameters` (\"a\\u{1}\")"),
            "{message}"
        );
        assert!(
            message.contains("a `paragraph` holds U+0002 in its `x\\u{2}` (\"x\\u{2}\")"),
            "{message}"
        );
    }

    #[test]
    fn the_percent_encoding_hint_is_for_the_first_address() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "t", "marks": [
                {"type": "link", "attrs": {"href": "x\u{1b}", "title": "a\u{1}"}}
            ]}
        ]}]));
        assert!(
            refusal(&doc).ends_with("(U+001B is `%1B`)"),
            "{}",
            refusal(&doc)
        );

        let doc = doc_of(serde_json::json!([
            {"type": "codeBlock", "attrs": {"language": "py\u{1}"}}
        ]));
        assert!(
            refusal(&doc).ends_with("Remove the character"),
            "{}",
            refusal(&doc)
        );
    }

    #[test]
    fn link_text_is_escaped_and_a_long_value_cut_short() {
        let long = format!("{}\u{1}{}", "a".repeat(100), "b".repeat(100));
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "\u{1b}[2J\"x\"", "marks": [{"type": "link", "attrs": {"href": long}}]}
        ]}]));
        let message = refusal(&doc);
        assert!(
            message.contains("the link \"\\u{1b}[2J\\\"x\\\"\" holds"),
            "{message}"
        );
        let window = format!("…\"{}\\u{{1}}{}\"…", "a".repeat(30), "b".repeat(30));
        assert!(message.contains(&window), "{message}");
        assert!(!message.contains(&"a".repeat(31)), "{message}");
    }

    #[test]
    fn control_characters_in_text_are_not_refused() {
        let text: String = refused_chars().collect();
        let doc = doc_of(serde_json::json!([
            {"type": "paragraph", "content": [{"type": "text", "text": text}]},
            {"type": "codeBlock", "attrs": {"language": "rust"},
             "content": [{"type": "text", "text": text}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "x",
             "marks": [{"type": "link", "attrs": {"href": "https://example.com/", "count": 1}}]}]},
            {"type": "expand", "localId": "abc", "parameters": {"p": ["q"]},
             "content": [{"type": "paragraph"}]}
        ]));
        check_control_characters(&doc).unwrap();
    }

    // ---- Dates (rust-works/jiraiya#184) -----------------------------------

    /// A table cell holding a paragraph with a date whose timestamp is each of
    /// `timestamps`, and an empty one.
    fn dated(timestamps: &[&str]) -> AdfDocument {
        let dates: Vec<serde_json::Value> = timestamps
            .iter()
            .map(|t| serde_json::json!({"type": "date", "attrs": {"timestamp": t}}))
            .chain([serde_json::json!({"type": "date", "attrs": {}})])
            .collect();
        doc_of(
            serde_json::json!([{"type": "table", "content": [{"type": "tableRow", "content": [
                {"type": "tableCell", "content": [{"type": "paragraph", "content": dates}]}
            ]}]}]),
        )
    }

    #[test]
    fn dates_confluence_reads_pass() {
        // Each was stored as sent (`+` is dropped); an empty one is left to
        // the ADF validator.
        let doc = dated(&["1767225600000", "-86400000", "0", "+1767225600000", ""]);
        assert!(check_dates(&doc).is_ok());
        assert!(check_attributes(&doc).is_ok());
    }

    #[test]
    fn dates_confluence_cannot_read_are_named() {
        let doc = dated(&["1", "2026-01-15", " 1", "1.5", "99999999999999999999"]);
        let message = check_attributes(&doc).unwrap_err().to_string();
        assert_eq!(
            message,
            "Confluence refuses a date whose timestamp is not a whole number of milliseconds \
             since 1970: \"2026-01-15\", \" 1\", \"1.5\", \"99999999999999999999\". Write the \
             date as `:date[YYYY-MM-DD]`, or give its milliseconds as `{timestamp=…}`"
        );
        let (checked, _) = warnings::collect_sync(|| check_body(&doc, LinkWrite::Update));
        assert!(checked.is_err());
    }

    #[test]
    fn control_characters_are_refused_before_dates() {
        let mut doc = dated(&["x"]);
        doc.content.extend(linked("a\u{1}").content);
        assert!(check_attributes(&doc)
            .unwrap_err()
            .to_string()
            .contains("control character"));
    }
}
