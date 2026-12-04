//! Reads one section of an ADF document, and edits one part of it in place,
//! leaving the rest as it was.
//!
//! A section is a heading and the blocks that follow it in the same container
//! (the document, a layout column, an expand, a panel, a table cell), up to
//! the next heading of the same or a higher level there, or the end of that
//! container. It never runs out of the container it starts in.
//!
//! The edit works on the ADF tree, not on its markdown rendering: only the new
//! content is converted from JFM, and every node outside the edited part is
//! kept as the same value, so inline-comment `annotation` marks, extensions,
//! `localId`s and anything JFM cannot spell stay exactly as they were.
//!
//! Three edits are offered (issue rust-works/jiraiya#444):
//!
//! - [`PatchEdit::ReplaceSection`] replaces the body of a section. The heading
//!   node is kept, so its anchor and links into the page stay valid.
//! - [`PatchEdit::AppendToSection`] adds blocks at the end of a section.
//! - [`PatchEdit::FindReplace`] replaces literal text in the text nodes of the
//!   document, or of one section.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use anyhow::{bail, Result};
use similar::TextDiff;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::convert::{adf_to_markdown, adf_to_markdown_with_options, RenderOptions};

/// How many headings or matches an error lists before it counts the rest.
const LISTED: usize = 20;

/// How many characters on either side of a match its location quotes.
const CONTEXT_CHARS: usize = 20;

/// Names one section of a document by its heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionSelector {
    /// The heading's text, as `read` shows it or as plain text. A leading
    /// `#`..`######` and a space give the level, as a JFM heading line does.
    pub heading: String,
    /// The heading's level, 1 to 6, to choose among headings of the same text.
    pub level: Option<u8>,
    /// Which of the headings that match to take, counting from 1 in document
    /// order.
    pub occurrence: Option<usize>,
}

/// Which matches of a find and replace to replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matches {
    /// The only match: more than one is refused.
    Only,
    /// Every match.
    All,
    /// The match with this number, counting from 1 in document order.
    Nth(usize),
}

/// An edit of one part of a document.
#[derive(Debug, Clone, PartialEq)]
pub enum PatchEdit {
    /// Replaces the body of a section with `content`, keeping its heading.
    ReplaceSection {
        /// The section.
        section: SectionSelector,
        /// The new body.
        content: Vec<AdfNode>,
    },
    /// Adds `content` at the end of a section.
    AppendToSection {
        /// The section.
        section: SectionSelector,
        /// The blocks to add.
        content: Vec<AdfNode>,
    },
    /// Replaces literal text.
    FindReplace {
        /// The section to search; the whole document when `None`.
        section: Option<SectionSelector>,
        /// The text to find. Case-sensitive, and found only within one text
        /// node.
        find: String,
        /// The text to put in its place.
        replace: String,
        /// Which matches to replace.
        matches: Matches,
    },
}

/// The result of [`apply_patch`].
#[derive(Debug, Clone, PartialEq)]
pub struct Patched {
    /// The edited document.
    pub doc: AdfDocument,
    /// What the edit did, as a phrase ("replaced the body of section ...").
    pub summary: String,
    /// Where the edit applied: the section, or the matches replaced.
    pub target: String,
    /// The number of matches found, for a find and replace.
    pub matches: Option<usize>,
    /// What the edit changes that the caller may not expect.
    pub warnings: Vec<String>,
}

/// A heading found in a document.
#[derive(Debug, Clone)]
struct HeadingAt {
    /// Indices from the document's content down to the container holding the
    /// heading; empty for the document itself.
    container: Vec<usize>,
    /// The heading's index in its container.
    index: usize,
    /// Its level.
    level: u8,
    /// Its text as plain text.
    plain: String,
    /// Its text as `read` renders it, without the `#`s.
    jfm: String,
    /// The node types of the containers on the way, for a location.
    trail: Vec<String>,
}

impl HeadingAt {
    /// Names the heading for a message.
    fn describe(&self) -> String {
        format!("\"{}\" (h{})", self.plain, self.level)
    }

    /// Where the heading's container is, as "the document" or a path of
    /// node types with 1-based positions.
    fn location(&self) -> String {
        if self.container.is_empty() {
            return "the document".to_string();
        }
        let steps: Vec<String> = self
            .trail
            .iter()
            .zip(&self.container)
            .map(|(node_type, index)| format!("{node_type} {}", index + 1))
            .collect();
        format!("the document > {}", steps.join(" > "))
    }
}

/// One section of a document, as [`read_section`] finds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    /// The section's blocks: its heading, then its body, which is what
    /// [`PatchEdit::ReplaceSection`] replaces.
    pub blocks: Vec<AdfNode>,
    /// The heading as a JFM heading line (`## Install`) that names it in a
    /// [`SectionSelector`].
    pub heading: String,
    /// Which of the headings that `heading` matches this is, counting from 1;
    /// `None` when it matches no other.
    pub occurrence: Option<usize>,
    /// How many headings `heading` matches.
    pub matching: usize,
}

/// The one section of `doc` that `selector` names: the same one an edit of it
/// would change.
///
/// Fails when no heading matches, or more than one, listing the candidates.
pub fn read_section(doc: &AdfDocument, selector: &SectionSelector) -> Result<Section> {
    let heading = find_section(doc, selector)?;
    let blocks = container(&doc.content, &heading.container);
    let end = section_end(blocks, heading.index, heading.level);
    let blocks = blocks[heading.index..end].to_vec();

    // The plain text is the shorter name; a heading without any (only a node
    // that has no plain text) is named as `read` renders it.
    let text = if heading.plain.is_empty() {
        &heading.jfm
    } else {
        &heading.plain
    };
    let line = format!("{} {text}", "#".repeat(usize::from(heading.level)));
    let wanted = parse_heading(&SectionSelector {
        heading: line.clone(),
        level: None,
        occurrence: None,
    })?;
    let headings = all_headings(doc);
    let matching = matching_headings(&headings, &wanted);
    let occurrence = matching
        .iter()
        .position(|other| other.container == heading.container && other.index == heading.index)
        .filter(|_| matching.len() > 1)
        .map(|position| position + 1);
    Ok(Section {
        blocks,
        heading: line,
        occurrence,
        matching: matching.len(),
    })
}

/// Whether `content` starts with the heading of the section `selector` names
/// in `doc` as a read of it gives that heading: of its level, and rendering
/// as it does, so that a change of its text or formatting is not taken for a
/// copy of it.
pub(crate) fn starts_with_heading(
    doc: &AdfDocument,
    selector: &SectionSelector,
    content: &[AdfNode],
) -> Result<bool> {
    let heading = find_section(doc, selector)?;
    Ok(content.first().is_some_and(|first| {
        heading_level(first) == Some(heading.level) && heading_texts(first).1 == heading.jfm
    }))
}

/// Where a section read found its heading: the heading line and occurrence its
/// frontmatter gives, and how many headings the line matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadAt {
    /// The heading, as [`Section::heading`] names it.
    pub heading: String,
    /// [`Section::occurrence`].
    pub occurrence: Option<usize>,
    /// How many headings of the document `heading` matched.
    pub matching: usize,
}

/// Whether `selector` names, in `doc`, the heading found `at` in the document
/// a section was read from. `None` when `doc` no longer has as many headings
/// of that name, so that which one was read cannot be told.
pub(crate) fn names_heading_read(
    doc: &AdfDocument,
    selector: &SectionSelector,
    at: &ReadAt,
) -> Result<Option<bool>> {
    let wanted = parse_heading(&SectionSelector {
        heading: at.heading.clone(),
        level: None,
        occurrence: None,
    })?;
    let headings = all_headings(doc);
    let matching = matching_headings(&headings, &wanted);
    let read = matching
        .get(at.occurrence.unwrap_or(1).saturating_sub(1))
        .filter(|_| matching.len() == at.matching);
    let Some(read) = read else {
        return Ok(None);
    };
    let named = find_section(doc, selector)?;
    Ok(Some(
        named.container == read.container && named.index == read.index,
    ))
}

/// Applies `edit` to `doc`, returning the edited copy.
///
/// Fails, changing nothing, when the section is not found or more than one
/// heading matches, when the new content reuses an id the rest of the
/// document holds, or when a find matches nothing, matches more than once
/// without [`Matches::All`] or [`Matches::Nth`], or matches across a change of
/// formatting.
pub fn apply_patch(doc: &AdfDocument, edit: &PatchEdit) -> Result<Patched> {
    match edit {
        PatchEdit::ReplaceSection { section, content } => {
            splice_section(doc, section, content, Splice::Replace)
        }
        PatchEdit::AppendToSection { section, content } => {
            splice_section(doc, section, content, Splice::Append)
        }
        PatchEdit::FindReplace {
            section,
            find,
            replace,
            matches,
        } => find_replace(doc, section.as_ref(), find, replace, *matches),
    }
}

/// Renders the change from `before` to `after` as a unified diff of their
/// JFM, with three lines of context.
///
/// A context line for a blank line is left empty, without the usual space, so
/// that the diff carries no trailing whitespace and reads as a block in YAML.
pub fn jfm_diff(before: &AdfDocument, after: &AdfDocument) -> Result<String> {
    let before = adf_to_markdown(before)?;
    let after = adf_to_markdown(after)?;
    let diff = TextDiff::from_lines(&before, &after)
        .unified_diff()
        .context_radius(3)
        .header("current", "edited")
        .to_string();
    Ok(diff
        .split_inclusive('\n')
        .map(|line| if line == " \n" { "\n" } else { line })
        .collect())
}

// ── Sections ────────────────────────────────────────────────────────

/// What a section edit does with the section's body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Splice {
    Replace,
    Append,
}

/// Replaces the body of, or appends to, the section `selector` names.
fn splice_section(
    doc: &AdfDocument,
    selector: &SectionSelector,
    content: &[AdfNode],
    splice: Splice,
) -> Result<Patched> {
    let heading = find_section(doc, selector)?;
    let container = container(&doc.content, &heading.container);
    let end = section_end(container, heading.index, heading.level);
    let start = heading.index + 1;

    let mut content = content.to_vec();
    // A copy of the heading at the top of the new content is the heading
    // itself, which is kept as it is: a second one would make the section
    // ambiguous.
    let dropped_heading = content
        .first()
        .is_some_and(|first| same_heading(first, &heading));
    if dropped_heading {
        content.remove(0);
    }
    // Empty content is more likely a mistake (an empty file or standard
    // input) than a wish to delete the section's body. A heading alone, put
    // back on a section that has no body, deletes nothing: that is a section
    // read put back as it was.
    let as_it_was = splice == Splice::Replace && dropped_heading && start == end;
    if content.is_empty() && !as_it_was {
        let besides = if dropped_heading {
            " besides a copy of its heading"
        } else {
            ""
        };
        bail!(
            "The new content for section {} is empty{besides}, so nothing was changed. Give the \
             blocks to {}",
            heading.describe(),
            match splice {
                Splice::Replace => "put in place of its body",
                Splice::Append => "add to it",
            }
        );
    }

    let range = match splice {
        Splice::Replace => start..end,
        Splice::Append => end..end,
    };
    check_ids(doc, &heading.container, range.clone(), &content)?;

    let mut edited = doc.clone();
    let blocks = container_mut(&mut edited.content, &heading.container)?;
    let removed = range.len();
    let added = content.len();
    blocks.splice(range, content);

    let section = heading.describe();
    let mut summary = match splice {
        Splice::Replace => format!(
            "replaced the body of section {section} ({removed} block{} with {added})",
            plural(removed)
        ),
        Splice::Append => format!(
            "appended {added} block{} to section {section}",
            plural(added)
        ),
    };
    if dropped_heading {
        summary.push_str("; the copy of its heading at the top of the new content was dropped");
    }
    Ok(Patched {
        doc: edited,
        summary,
        target: describe_range(&heading, start, end),
        matches: None,
        warnings: Vec::new(),
    })
}

/// Says where the section of `heading` is: its container and the blocks of
/// its body there, numbered from 1 with the heading.
fn describe_range(heading: &HeadingAt, start: usize, end: usize) -> String {
    let body = if start == end {
        "no body".to_string()
    } else if end - start == 1 {
        format!("body block {}", start + 1)
    } else {
        format!("body blocks {}-{}", start + 1, end)
    };
    format!(
        "section {} in {}: heading at block {}, {body}",
        heading.describe(),
        heading.location(),
        heading.index + 1
    )
}

/// `"s"` unless `count` is 1.
const fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The index just past the section whose heading is at `index`: that of the
/// next heading of `level` or higher in `blocks`, or their end.
fn section_end(blocks: &[AdfNode], index: usize, level: u8) -> usize {
    blocks
        .iter()
        .enumerate()
        .skip(index + 1)
        .find(|(_, node)| heading_level(node).is_some_and(|other| other <= level))
        .map_or(blocks.len(), |(end, _)| end)
}

/// Whether `node` is a heading of the level and text of `heading`.
fn same_heading(node: &AdfNode, heading: &HeadingAt) -> bool {
    heading_level(node) == Some(heading.level) && {
        let (plain, jfm) = heading_texts(node);
        plain == heading.plain || jfm == heading.jfm
    }
}

/// Every heading of `doc`, in document order.
fn all_headings(doc: &AdfDocument) -> Vec<HeadingAt> {
    let mut headings = Vec::new();
    collect_headings(
        &doc.content,
        &mut Vec::new(),
        &mut Vec::new(),
        &mut headings,
    );
    headings
}

/// The headings that any of the texts and levels of `wanted` names.
fn matching_headings<'a>(
    headings: &'a [HeadingAt],
    wanted: &[(String, Option<u8>)],
) -> Vec<&'a HeadingAt> {
    headings
        .iter()
        .filter(|heading| {
            wanted.iter().any(|(text, level)| {
                (heading.plain == *text || heading.jfm == *text)
                    && level.is_none_or(|level| heading.level == level)
            })
        })
        .collect()
}

/// The one heading `selector` names, or an error listing the candidates.
fn find_section(doc: &AdfDocument, selector: &SectionSelector) -> Result<HeadingAt> {
    let wanted = parse_heading(selector)?;
    let headings = all_headings(doc);
    let matching = matching_headings(&headings, &wanted);
    let named = match &wanted[0] {
        (text, Some(level)) => format!("\"{text}\" (h{level})"),
        (text, None) => format!("\"{text}\""),
    };

    if let Some(occurrence) = selector.occurrence {
        if occurrence == 0 {
            bail!("The occurrence of a heading counts from 1");
        }
        return match matching.get(occurrence - 1) {
            Some(heading) => Ok((*heading).clone()),
            None => bail!(
                "There is no occurrence {occurrence} of heading {named}: {} heading{} match{}",
                matching.len(),
                plural(matching.len()),
                if matching.len() == 1 { "es" } else { "" }
            ),
        };
    }
    match matching.as_slice() {
        [heading] => Ok((*heading).clone()),
        [] => {
            if headings.is_empty() {
                bail!("There is no heading {named}: the document has no headings")
            }
            let listed = list(headings.iter().map(HeadingAt::describe));
            bail!("There is no heading {named}. The headings are: {listed}")
        }
        several => {
            let listed = list(several.iter().enumerate().map(|(n, heading)| {
                format!(
                    "occurrence {} at level {} in {}",
                    n + 1,
                    heading.level,
                    heading.location()
                )
            }));
            bail!(
                "{} headings match {named}, so the section is ambiguous: {listed}. Name one by \
                 its level or occurrence (`--level`/`--occurrence`; MCP `level`/`occurrence`)",
                several.len()
            )
        }
    }
}

/// The heading texts and levels `selector` may mean, most likely first. A
/// leading run of up to six `#` and a space gives the level, as a JFM heading
/// line does, unless the level asked for is another: then, and as a second
/// choice, the `#`s are part of the text (a heading such as "# of users").
fn parse_heading(selector: &SectionSelector) -> Result<Vec<(String, Option<u8>)>> {
    if let Some(level) = selector.level {
        if !(1..=6).contains(&level) {
            bail!("A heading level is 1 to 6, not {level}");
        }
    }
    let text = selector.heading.trim();
    let hashes = text.chars().take_while(|c| *c == '#').count();
    let after_hashes = &text[hashes..];
    let rest = after_hashes
        .strip_prefix(' ')
        .or_else(|| after_hashes.is_empty().then_some(""));
    let mut wanted = Vec::new();
    if let Some(rest) = rest.filter(|_| (1..=6).contains(&hashes)) {
        let from_hashes = u8::try_from(hashes).ok();
        if selector.level.is_none() || selector.level == from_hashes {
            wanted.push((normalize_space(rest), from_hashes));
        }
    }
    wanted.push((normalize_space(text), selector.level));
    wanted.retain(|(text, _)| !text.is_empty());
    if wanted.is_empty() {
        bail!("The heading to find is empty");
    }
    Ok(wanted)
}

/// Lists up to [`LISTED`] items, counting the rest.
fn list(items: impl Iterator<Item = String>) -> String {
    let items: Vec<String> = items.collect();
    let mut listed = items
        .iter()
        .take(LISTED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > LISTED {
        let _ = write!(listed, " and {} more", items.len() - LISTED);
    }
    listed
}

/// Collects the headings in `nodes` and their descendants, in document order.
fn collect_headings(
    nodes: &[AdfNode],
    path: &mut Vec<usize>,
    trail: &mut Vec<String>,
    out: &mut Vec<HeadingAt>,
) {
    for (index, node) in nodes.iter().enumerate() {
        if let Some(level) = heading_level(node) {
            let (plain, jfm) = heading_texts(node);
            out.push(HeadingAt {
                container: path.clone(),
                index,
                level,
                plain,
                jfm,
                trail: trail.clone(),
            });
        } else if let Some(children) = &node.content {
            path.push(index);
            trail.push(node.node_type.clone());
            collect_headings(children, path, trail, out);
            path.pop();
            trail.pop();
        }
    }
}

/// The level of a heading node; `None` for any other node.
fn heading_level(node: &AdfNode) -> Option<u8> {
    if node.node_type != "heading" {
        return None;
    }
    node.attrs
        .as_ref()
        .and_then(|attrs| attrs.get("level"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|level| u8::try_from(level).ok())
}

/// A heading's text as plain text, and as `read` renders it without the `#`s
/// and with whitespace collapsed.
fn heading_texts(node: &AdfNode) -> (String, String) {
    let mut plain = String::new();
    collect_plain_text(node, &mut plain);
    let doc = AdfDocument {
        content: vec![node.clone()],
        ..AdfDocument::new()
    };
    let jfm = adf_to_markdown_with_options(
        &doc,
        &RenderOptions {
            strip_local_ids: true,
        },
    )
    .unwrap_or_default();
    let jfm = jfm.trim().trim_start_matches('#');
    (normalize_space(&plain), normalize_space(jfm))
}

/// Appends the text a reader sees in `node`: text nodes, and the text of an
/// emoji, mention, status, date or card.
fn collect_plain_text(node: &AdfNode, out: &mut String) {
    if let Some(text) = &node.text {
        out.push_str(text);
        return;
    }
    let attr = |name: &str| {
        node.attrs
            .as_ref()
            .and_then(|attrs| attrs.get(name))
            .and_then(serde_json::Value::as_str)
    };
    match node.node_type.as_str() {
        "hardBreak" => out.push(' '),
        "emoji" => out.push_str(
            attr("text")
                .or_else(|| attr("shortName"))
                .unwrap_or_default(),
        ),
        "mention" | "status" => out.push_str(attr("text").unwrap_or_default()),
        "date" => out.push_str(attr("timestamp").unwrap_or_default()),
        "inlineCard" => out.push_str(attr("url").unwrap_or_default()),
        _ => {}
    }
    for child in node.content.iter().flatten() {
        collect_plain_text(child, out);
    }
}

/// `text` with each run of whitespace made one space, and trimmed.
fn normalize_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The blocks of the container at `path` below `nodes`.
fn container<'a>(nodes: &'a [AdfNode], path: &[usize]) -> &'a [AdfNode] {
    let mut nodes = nodes;
    for &index in path {
        nodes = nodes
            .get(index)
            .and_then(|node| node.content.as_deref())
            .unwrap_or_default();
    }
    nodes
}

/// The blocks of the container at `path` below `nodes`, to change.
fn container_mut<'a>(nodes: &'a mut Vec<AdfNode>, path: &[usize]) -> Result<&'a mut Vec<AdfNode>> {
    let mut nodes = nodes;
    for &index in path {
        nodes = match nodes.get_mut(index).and_then(|node| node.content.as_mut()) {
            Some(children) => children,
            None => bail!("The section's container was not found"),
        };
    }
    Ok(nodes)
}

// ── Ids ─────────────────────────────────────────────────────────────

/// Refuses `content`, to go in place of `range` of the container at `path`,
/// when it carries a `localId` or inline-comment id that the rest of `doc`
/// holds. Two nodes with one `localId` confuse Confluence's and Jira's
/// editors, and an `annotation` id on two runs of text gives a comment two
/// highlights.
fn check_ids(
    doc: &AdfDocument,
    path: &[usize],
    range: std::ops::Range<usize>,
    content: &[AdfNode],
) -> Result<()> {
    let mut listed_ids = Vec::new();
    collect_ids(content, &mut listed_ids);
    let new_ids: BTreeSet<String> = listed_ids.iter().cloned().collect();
    if new_ids.is_empty() {
        return Ok(());
    }
    let twice: BTreeSet<&String> = listed_ids
        .iter()
        .enumerate()
        .filter(|(n, id)| listed_ids[..*n].contains(id))
        .map(|(_, id)| id)
        .collect();
    if !twice.is_empty() {
        bail!(
            "The new content holds {} more than once: {}. Keep one of each",
            if twice.len() == 1 { "an id" } else { "ids" },
            list(twice.into_iter().cloned())
        );
    }
    let mut outside = doc.clone();
    container_mut(&mut outside.content, path)?.drain(range);
    let mut kept_ids = Vec::new();
    collect_ids(&outside.content, &mut kept_ids);
    let kept_ids: BTreeSet<String> = kept_ids.into_iter().collect();
    let reused: Vec<String> = new_ids.intersection(&kept_ids).cloned().collect();
    if reused.is_empty() {
        return Ok(());
    }
    let pronoun = if reused.len() == 1 { "it" } else { "them" };
    bail!(
        "The new content reuses {} that the rest of the document holds: {}. Remove {pronoun} \
         from the new content (a missing `localId` is assigned on write)",
        if reused.len() == 1 { "an id" } else { "ids" },
        list(reused.into_iter())
    )
}

/// Collects the non-empty `localId`s (in `attrs` or on the node) and
/// inline-comment `annotation` ids of `nodes` and their descendants. An empty
/// id names nothing: an `annotation` mark with one anchors no comment.
fn collect_ids(nodes: &[AdfNode], out: &mut Vec<String>) {
    for node in nodes {
        let attr_id = node
            .attrs
            .as_ref()
            .and_then(|attrs| attrs.get("localId"))
            .and_then(serde_json::Value::as_str);
        for id in [attr_id, node.local_id.as_deref()].into_iter().flatten() {
            if !id.is_empty() {
                out.push(format!("localId {id}"));
            }
        }
        let annotations = node
            .marks
            .iter()
            .flatten()
            .filter(|mark| mark.mark_type == "annotation")
            .filter_map(|mark| mark.attrs.as_ref()?.get("id")?.as_str())
            .filter(|id| !id.is_empty());
        out.extend(annotations.map(|id| format!("annotation-id {id}")));
        if let Some(children) = &node.content {
            collect_ids(children, out);
        }
    }
}

// ── Find and replace ────────────────────────────────────────────────

/// A match of a find, for a message.
#[derive(Debug, Clone)]
struct Found {
    /// The heading the match is under, if any.
    heading: Option<String>,
    /// The match with some text either side.
    context: String,
}

impl Found {
    fn describe(&self, number: usize) -> String {
        let under = self
            .heading
            .as_ref()
            .map_or_else(String::new, |heading| format!(" under \"{heading}\""));
        format!("{number}: {:?}{under}", self.context)
    }
}

/// What a walk over the text nodes does.
struct Walk<'a> {
    find: &'a str,
    replace: &'a str,
    matches: Matches,
    /// Whether to change the text, or only to count.
    apply: bool,
    /// The matches seen so far.
    found: Vec<Found>,
    /// The matches that cross from one text node into the next.
    straddling: Vec<Found>,
    /// The heading the walk is under.
    heading: Option<String>,
    /// Whether the walk is in a heading's own text.
    in_heading: bool,
    /// The headings whose text a replacement changed.
    renamed: Vec<String>,
}

impl Walk<'_> {
    /// Whether the match with this 1-based number is to be replaced.
    fn selected(&self, number: usize) -> bool {
        match self.matches {
            Matches::Only | Matches::All => true,
            Matches::Nth(n) => n == number,
        }
    }

    /// Walks `nodes` and their descendants in document order. Returns the
    /// indices of the text nodes among `nodes` that a replacement emptied.
    fn nodes(&mut self, nodes: &mut [AdfNode]) -> Vec<usize> {
        let mut emptied = Vec::new();
        for (index, node) in nodes.iter_mut().enumerate() {
            let is_heading = node.node_type == "heading";
            if is_heading {
                self.heading = Some(heading_texts(node).0);
            }
            if let Some(text) = node.text.as_mut() {
                let edited = self.text(text);
                if edited.is_empty() && !text.is_empty() {
                    emptied.push(index);
                }
                *text = edited;
            } else if let Some(children) = node.content.as_mut() {
                self.in_heading = is_heading;
                self.straddles(children);
                let empty = self.nodes(children);
                self.in_heading = false;
                if self.apply {
                    // A match replaced with nothing leaves an empty text
                    // node, which ADF does not allow.
                    let mut index = 0;
                    children.retain(|_| {
                        index += 1;
                        !empty.contains(&(index - 1))
                    });
                }
            }
        }
        emptied
    }

    /// Counts the matches in `text`, and returns it with the selected ones
    /// replaced when applying.
    fn text(&mut self, text: &str) -> String {
        let mut edited = String::with_capacity(text.len());
        let mut last = 0;
        for (start, _) in text.match_indices(self.find) {
            let end = start + self.find.len();
            self.found.push(Found {
                heading: self.heading.clone(),
                context: context(text, start, end),
            });
            edited.push_str(&text[last..start]);
            if self.selected(self.found.len()) {
                // In a heading's text, the walk is under that heading.
                if self.apply && self.in_heading {
                    let heading = self.heading.clone().unwrap_or_default();
                    if !self.renamed.contains(&heading) {
                        self.renamed.push(heading);
                    }
                }
                edited.push_str(self.replace);
            } else {
                edited.push_str(&text[start..end]);
            }
            last = end;
        }
        edited.push_str(&text[last..]);
        edited
    }

    /// Records the matches in runs of adjacent text nodes of `nodes` that
    /// cross from one node into the next.
    fn straddles(&mut self, nodes: &[AdfNode]) {
        let mut run = String::new();
        let mut bounds = Vec::new();
        for node in nodes
            .iter()
            .chain(std::iter::once(&AdfNode::paragraph(vec![])))
        {
            if let Some(text) = &node.text {
                run.push_str(text);
                bounds.push(run.len());
                continue;
            }
            if bounds.len() > 1 {
                for (start, _) in run.match_indices(self.find) {
                    let end = start + self.find.len();
                    if bounds.iter().any(|bound| start < *bound && *bound < end) {
                        self.straddling.push(Found {
                            heading: self.heading.clone(),
                            context: context(&run, start, end),
                        });
                    }
                }
            }
            run.clear();
            bounds.clear();
        }
    }
}

/// `text[start..end]` with up to [`CONTEXT_CHARS`] characters either side.
fn context(text: &str, start: usize, end: usize) -> String {
    let before: String = text[..start]
        .chars()
        .rev()
        .take(CONTEXT_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let after: String = text[end..].chars().take(CONTEXT_CHARS).collect();
    format!("{before}{}{after}", &text[start..end])
}

/// Replaces `find` with `replace` in the text nodes of `doc`, or of the
/// section `selector` names.
fn find_replace(
    doc: &AdfDocument,
    selector: Option<&SectionSelector>,
    find: &str,
    replace: &str,
    matches: Matches,
) -> Result<Patched> {
    if find.is_empty() {
        bail!("The text to find is empty");
    }
    if matches == Matches::Nth(0) {
        bail!("Matches are numbered from 1");
    }
    let section = selector
        .map(|selector| find_section(doc, selector))
        .transpose()?;
    let scope = section.as_ref().map_or_else(
        || "the document".to_string(),
        |heading| format!("section {}", heading.describe()),
    );

    let mut edited = doc.clone();
    let mut walk = Walk {
        find,
        replace,
        matches,
        apply: false,
        found: Vec::new(),
        straddling: Vec::new(),
        heading: section.as_ref().map(|heading| heading.plain.clone()),
        in_heading: false,
        renamed: Vec::new(),
    };
    let blocks = scope_blocks(&mut edited, section.as_ref())?;
    let _ = walk.nodes(&mut blocks.to_vec());

    let count = walk.found.len();
    if !walk.straddling.is_empty() {
        let listed = list(
            walk.straddling
                .iter()
                .enumerate()
                .map(|(n, found)| found.describe(n + 1)),
        );
        bail!(
            "{find:?} runs across a change of formatting (bold, a link, an inline-comment \
             highlight, ...) in {scope} {} time{}: {listed}. Nothing was changed: replace the \
             section instead, or find text that lies within one formatting",
            walk.straddling.len(),
            plural(walk.straddling.len())
        );
    }
    let listed = || {
        list(
            walk.found
                .iter()
                .enumerate()
                .map(|(n, f)| f.describe(n + 1)),
        )
    };
    match matches {
        _ if count == 0 => bail!("{find:?} was not found in {scope}"),
        Matches::Only if count > 1 => bail!(
            "{find:?} occurs {count} times in {scope}: {}. Replace all of them, or name the \
             one to replace by its number (`--all` or `--nth N`; MCP `all: true` or `nth`)",
            listed()
        ),
        Matches::Nth(n) if n > count => bail!(
            "There is no match {n} of {find:?}: it occurs {count} time{} in {scope}: {}",
            plural(count),
            listed()
        ),
        _ => {}
    }

    walk.apply = true;
    walk.found.clear();
    walk.heading = section.as_ref().map(|heading| heading.plain.clone());
    // The blocks themselves are not text, so none is emptied.
    let _ = walk.nodes(blocks);

    let replaced = match matches {
        Matches::Nth(n) => format!("match {n} of {count} of {find:?}"),
        _ => format!(
            "{count} match{} of {find:?}",
            if count == 1 { "" } else { "es" }
        ),
    };
    let target = match matches {
        Matches::Nth(n) => walk.found[n - 1].describe(n),
        _ => list(
            walk.found
                .iter()
                .enumerate()
                .map(|(n, f)| f.describe(n + 1)),
        ),
    };
    Ok(Patched {
        doc: edited,
        summary: format!("replaced {replaced} with {replace:?} in {scope}"),
        target: format!("in {scope}, match {target}"),
        matches: Some(count),
        warnings: walk
            .renamed
            .iter()
            .map(|heading| {
                format!(
                    "the edit renames the heading \"{heading}\", which changes its anchor: links \
                     to it from other pages stop going to it"
                )
            })
            .collect(),
    })
}

/// The blocks a find searches: the body of `section`, or the whole document.
fn scope_blocks<'a>(
    doc: &'a mut AdfDocument,
    section: Option<&HeadingAt>,
) -> Result<&'a mut [AdfNode]> {
    let Some(heading) = section else {
        return Ok(&mut doc.content);
    };
    let blocks = container_mut(&mut doc.content, &heading.container)?;
    let end = section_end(blocks, heading.index, heading.level);
    Ok(&mut blocks[heading.index + 1..end])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::AdfMark;
    use crate::atlassian::adf_validated::ValidatedAdfDocument;
    use crate::atlassian::convert::markdown_to_adf;
    use serde_json::json;

    /// A page with inline-comment highlights, an extension, task ids and a
    /// layout around the sections the tests edit.
    fn page() -> AdfDocument {
        serde_json::from_value(json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "Intro "},
                    {"type": "text", "text": "highlighted", "marks": [
                        {"type": "annotation", "attrs": {"annotationType": "inlineComment", "id": "ann-intro"}}
                    ]},
                    {"type": "text", "text": " text."}
                ]},
                {"type": "heading", "attrs": {"level": 1, "localId": "h-overview"}, "content": [
                    {"type": "text", "text": "Overview"}
                ]},
                {"type": "extension", "attrs": {
                    "extensionType": "com.atlassian.confluence.macro.core",
                    "extensionKey": "toc",
                    "parameters": {"macroParams": {"maxLevel": {"value": "2"}}, "macroMetadata": {"macroId": {"value": "m-1"}}},
                    "localId": "ext-1"
                }},
                {"type": "heading", "attrs": {"level": 2}, "content": [
                    {"type": "text", "text": "Install"}
                ]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Run the installer."}]},
                {"type": "heading", "attrs": {"level": 3}, "content": [
                    {"type": "text", "text": "Linux"}
                ]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Use the package."}]},
                {"type": "heading", "attrs": {"level": 2}, "content": [
                    {"type": "text", "text": "Usage"}
                ]},
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "Call it "},
                    {"type": "text", "text": "carefully", "marks": [
                        {"type": "strong"},
                        {"type": "annotation", "attrs": {"annotationType": "inlineComment", "id": "ann-usage"}}
                    ]},
                    {"type": "text", "text": " and often."}
                ]},
                {"type": "taskList", "attrs": {"localId": "tl-1"}, "content": [
                    {"type": "taskItem", "attrs": {"localId": "ti-1", "state": "TODO"}, "content": [
                        {"type": "text", "text": "Check it"}
                    ]}
                ]},
                {"type": "layoutSection", "content": [
                    {"type": "layoutColumn", "attrs": {"width": 50}, "content": [
                        {"type": "heading", "attrs": {"level": 2}, "content": [
                            {"type": "text", "text": "In column"}
                        ]},
                        {"type": "paragraph", "content": [{"type": "text", "text": "Left."}]}
                    ]},
                    {"type": "layoutColumn", "attrs": {"width": 50}, "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "Right."}]}
                    ]}
                ]},
                {"type": "expand", "attrs": {"title": "More"}, "content": [
                    {"type": "heading", "attrs": {"level": 2}, "content": [
                        {"type": "text", "text": "Install"}
                    ]},
                    {"type": "paragraph", "content": [{"type": "text", "text": "Expanded."}]}
                ]}
            ]
        }))
        .unwrap()
    }

    fn section(heading: &str) -> SectionSelector {
        SectionSelector {
            heading: heading.to_string(),
            level: None,
            occurrence: None,
        }
    }

    fn first_install() -> SectionSelector {
        SectionSelector {
            occurrence: Some(1),
            ..section("Install")
        }
    }

    fn blocks(markdown: &str) -> Vec<AdfNode> {
        markdown_to_adf(markdown).unwrap().content
    }

    /// Asserts that `after` is `before` with the blocks `range` of the
    /// container at `path` replaced by `inserted` blocks, and nothing else
    /// changed: putting the old blocks back gives `before`, node for node.
    fn assert_only_changed(
        before: &AdfDocument,
        after: &AdfDocument,
        path: &[usize],
        range: std::ops::Range<usize>,
        inserted: usize,
    ) {
        let old = container(&before.content, path)[range.clone()].to_vec();
        let mut restored = after.clone();
        container_mut(&mut restored.content, path)
            .unwrap()
            .splice(range.start..range.start + inserted, old);
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(before).unwrap()
        );
    }

    #[test]
    fn replacing_a_section_leaves_the_rest_of_the_adf_identical() {
        let before = page();
        let edit = PatchEdit::ReplaceSection {
            section: first_install(),
            content: blocks("New install steps.\n\n- one\n- two\n"),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        // The body ran from the paragraph after the heading through the h3
        // subsection, up to the next h2.
        assert_only_changed(&before, &patched.doc, &[], 4..7, 2);
        assert_eq!(patched.doc.content[3], before.content[3], "heading kept");
        assert_eq!(patched.doc.content[4], blocks("New install steps.")[0]);
        assert_eq!(
            patched.summary,
            "replaced the body of section \"Install\" (h2) (3 blocks with 2)"
        );
        assert_eq!(
            patched.target,
            "section \"Install\" (h2) in the document: heading at block 4, body blocks 5-7"
        );
        assert_eq!(patched.matches, None);
        // The annotations and the extension outside are the same values.
        assert_eq!(patched.doc.content[0], before.content[0]);
        assert_eq!(patched.doc.content[2], before.content[2]);
        assert_eq!(patched.doc.content[6], before.content[7]);
        ValidatedAdfDocument::try_new(patched.doc).unwrap();
    }

    #[test]
    fn appending_adds_blocks_at_the_end_of_the_section() {
        let before = page();
        let edit = PatchEdit::AppendToSection {
            section: first_install(),
            content: blocks("Then restart."),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        assert_only_changed(&before, &patched.doc, &[], 7..7, 1);
        assert_eq!(patched.doc.content[7], blocks("Then restart.")[0]);
        assert_eq!(
            patched.summary,
            "appended 1 block to section \"Install\" (h2)"
        );
    }

    #[test]
    fn empty_new_content_is_refused() {
        for (edit, wanted) in [
            (
                PatchEdit::AppendToSection {
                    section: first_install(),
                    content: Vec::new(),
                },
                "The new content for section \"Install\" (h2) is empty, so nothing was changed. \
                 Give the blocks to add to it",
            ),
            (
                PatchEdit::ReplaceSection {
                    section: section("Usage"),
                    content: blocks("## Usage\n"),
                },
                "The new content for section \"Usage\" (h2) is empty besides a copy of its \
                 heading, so nothing was changed. Give the blocks to put in place of its body",
            ),
        ] {
            let err = apply_patch(&page(), &edit).unwrap_err().to_string();
            assert_eq!(err, wanted);
        }
    }

    #[test]
    fn a_section_body_runs_to_the_end_of_its_container() {
        let before = page();
        let edit = PatchEdit::ReplaceSection {
            section: section("Usage"),
            content: blocks("Only this."),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        // The layout and the expand are blocks of the document, so of the
        // last section in it.
        assert_only_changed(&before, &patched.doc, &[], 8..12, 1);
        assert_eq!(patched.doc.content.len(), 9);
    }

    #[test]
    fn a_section_in_a_layout_column_ends_with_the_column() {
        let before = page();
        let edit = PatchEdit::ReplaceSection {
            section: section("In column"),
            content: blocks("Left, edited."),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        assert_only_changed(&before, &patched.doc, &[10, 0], 1..2, 1);
        assert_eq!(
            patched.target,
            "section \"In column\" (h2) in the document > layoutSection 11 > layoutColumn 1: \
             heading at block 1, body block 2"
        );
        // The other column is the same value.
        let layout = patched.doc.content[10].content.as_ref().unwrap();
        assert_eq!(layout[1], before.content[10].content.as_ref().unwrap()[1]);
    }

    #[test]
    fn an_ambiguous_heading_is_refused_naming_each() {
        let err = apply_patch(
            &page(),
            &PatchEdit::ReplaceSection {
                section: section("Install"),
                content: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("2 headings match \"Install\""), "{err}");
        assert!(
            err.contains("occurrence 1 at level 2 in the document, occurrence 2 at level 2 in the document > expand 12"),
            "{err}"
        );
    }

    #[test]
    fn the_occurrence_picks_one_of_several_headings() {
        let before = page();
        let edit = PatchEdit::ReplaceSection {
            section: SectionSelector {
                occurrence: Some(2),
                ..section("Install")
            },
            content: blocks("Expanded, edited."),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        assert_only_changed(&before, &patched.doc, &[11], 1..2, 1);

        for occurrence in [0, 3] {
            let edit = PatchEdit::ReplaceSection {
                section: SectionSelector {
                    occurrence: Some(occurrence),
                    ..section("Install")
                },
                content: Vec::new(),
            };
            let err = apply_patch(&before, &edit).unwrap_err().to_string();
            assert!(
                err.contains("counts from 1") || err.contains("no occurrence 3"),
                "{err}"
            );
        }
    }

    #[test]
    fn the_level_picks_among_headings_of_one_text() {
        let mut before = page();
        before.content[5] = AdfNode::heading(3, vec![AdfNode::text("Usage")]);
        let edit = PatchEdit::ReplaceSection {
            section: SectionSelector {
                level: Some(3),
                ..section("Usage")
            },
            content: blocks("Sub usage."),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        assert_only_changed(&before, &patched.doc, &[], 6..7, 1);
        // A JFM heading line gives the level.
        let edit = PatchEdit::ReplaceSection {
            section: section("### Usage"),
            content: blocks("Sub usage."),
        };
        assert_eq!(apply_patch(&before, &edit).unwrap().doc, patched.doc);

        for (level, heading, wanted) in [
            (Some(7), "Usage", "A heading level is 1 to 6, not 7"),
            (
                Some(2),
                "### Usage",
                "There is no heading \"### Usage\" (h2)",
            ),
        ] {
            let edit = PatchEdit::ReplaceSection {
                section: SectionSelector {
                    level,
                    ..section(heading)
                },
                content: Vec::new(),
            };
            let err = apply_patch(&before, &edit).unwrap_err().to_string();
            assert!(err.starts_with(wanted), "{err}");
        }
    }

    #[test]
    fn a_missing_heading_is_refused_listing_the_headings() {
        let err = apply_patch(
            &page(),
            &PatchEdit::ReplaceSection {
                section: section("Uninstall"),
                content: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "There is no heading \"Uninstall\". The headings are: \"Overview\" (h1), \"Install\" \
             (h2), \"Linux\" (h3), \"Usage\" (h2), \"In column\" (h2), \"Install\" (h2)"
        );
        let err = apply_patch(
            &AdfDocument::new(),
            &PatchEdit::ReplaceSection {
                section: section("Install"),
                content: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "There is no heading \"Install\": the document has no headings"
        );
        let err = apply_patch(
            &page(),
            &PatchEdit::ReplaceSection {
                section: section("   "),
                content: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "The heading to find is empty");
    }

    #[test]
    fn a_heading_that_starts_with_hashes_is_found_by_its_text() {
        let doc = AdfDocument {
            content: vec![
                AdfNode::heading(3, vec![AdfNode::text("# of users")]),
                AdfNode::paragraph(vec![AdfNode::text("Ten.")]),
            ],
            ..AdfDocument::new()
        };
        for selector in [
            section("# of users"),
            SectionSelector {
                level: Some(3),
                ..section("# of users")
            },
        ] {
            let edit = PatchEdit::ReplaceSection {
                section: selector,
                content: blocks("Eleven."),
            };
            let patched = apply_patch(&doc, &edit).unwrap();
            assert_only_changed(&doc, &patched.doc, &[], 1..2, 1);
        }
    }

    #[test]
    fn a_long_list_of_headings_is_cut_short() {
        let doc = AdfDocument {
            content: (0..25)
                .map(|n| AdfNode::heading(2, vec![AdfNode::text(&format!("H{n}"))]))
                .collect(),
            ..AdfDocument::new()
        };
        let err = apply_patch(
            &doc,
            &PatchEdit::ReplaceSection {
                section: section("Nope"),
                content: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.ends_with("\"H19\" (h2) and 5 more"), "{err}");
    }

    #[test]
    fn a_formatted_heading_matches_by_its_text_or_as_read_shows_it() {
        let doc = markdown_to_adf(
            "## Set **up** the `cli` with [docs](https://example.com) :smile:\n\nBody.\n\n## Next\n",
        )
        .unwrap();
        let jfm = adf_to_markdown(&doc).unwrap();
        let line = jfm.lines().next().unwrap().to_string();
        for heading in [
            "Set up the cli with docs :smile:",
            line.as_str(),
            line.trim_start_matches("## "),
        ] {
            let edit = PatchEdit::ReplaceSection {
                section: section(heading),
                content: blocks("New."),
            };
            let patched =
                apply_patch(&doc, &edit).unwrap_or_else(|err| panic!("{heading:?}: {err}"));
            assert_only_changed(&doc, &patched.doc, &[], 1..2, 1);
        }
    }

    #[test]
    fn plain_text_covers_inline_nodes() {
        let heading: AdfNode = serde_json::from_value(json!({
            "type": "heading", "attrs": {"level": 1}, "content": [
                {"type": "text", "text": "A"},
                {"type": "hardBreak"},
                {"type": "mention", "attrs": {"id": "1", "text": "@Someone"}},
                {"type": "status", "attrs": {"text": "DONE", "color": "green"}},
                {"type": "date", "attrs": {"timestamp": "0"}},
                {"type": "inlineCard", "attrs": {"url": "https://example.com"}},
                {"type": "emoji", "attrs": {"shortName": ":x:"}}
            ]
        }))
        .unwrap();
        assert_eq!(
            heading_texts(&heading).0,
            "A @SomeoneDONE0https://example.com:x:"
        );
        assert_eq!(heading_level(&AdfNode::text("x")), None);
    }

    #[test]
    fn a_copy_of_the_heading_atop_the_new_body_is_dropped() {
        let before = page();
        let edit = PatchEdit::ReplaceSection {
            section: section("Usage"),
            content: blocks("## Usage\n\nNew usage.\n"),
        };
        let patched = apply_patch(&before, &edit).unwrap();
        assert_only_changed(&before, &patched.doc, &[], 8..12, 1);
        let append = PatchEdit::AppendToSection {
            section: section("Usage"),
            content: blocks("## Usage\n\nMore usage.\n"),
        };
        let appended = apply_patch(&before, &append).unwrap();
        assert_only_changed(&before, &appended.doc, &[], 12..12, 1);
        assert!(patched
            .summary
            .ends_with("the copy of its heading at the top of the new content was dropped"));
    }

    #[test]
    fn new_content_reusing_an_id_kept_outside_is_refused() {
        let before = page();
        let reused_task = blocks("- [ ] Copied {localId=ti-1}\n");
        let task_id = collect_ids_of(&reused_task);
        assert!(task_id.contains(&"localId ti-1".to_string()), "{task_id:?}");
        for content in [
            reused_task,
            blocks(r#"Some :span[text]{annotation-id="ann-usage"} here."#),
        ] {
            let edit = PatchEdit::ReplaceSection {
                section: first_install(),
                content,
            };
            let err = apply_patch(&before, &edit).unwrap_err().to_string();
            assert!(
                err.starts_with("The new content reuses an id")
                    && err.ends_with(
                        "Remove it from the new content (a missing `localId` is assigned on write)"
                    ),
                "{err}"
            );
        }
        // Nor may the new content hold one id twice, even one being replaced.
        let edit = PatchEdit::ReplaceSection {
            section: section("Usage"),
            content: blocks(
                "[a]{annotation-id=\"ann-usage\" annotation-type=inlineComment}\n\n\
                 [b]{annotation-id=\"ann-usage\" annotation-type=inlineComment}\n",
            ),
        };
        let err = apply_patch(&before, &edit).unwrap_err().to_string();
        assert_eq!(
            err,
            "The new content holds an id more than once: annotation-id ann-usage. Keep one of each"
        );
        // The ids of the blocks being replaced may come back.
        let edit = PatchEdit::ReplaceSection {
            section: section("Usage"),
            content: blocks(r#"Call it :span[again]{annotation-id="ann-usage"}."#),
        };
        apply_patch(&before, &edit).unwrap();
    }

    /// An earlier re-anchor of an unanchored comment wrote marks with an empty
    /// id (rust-works/jiraiya#682). They are no comment's, so content may carry
    /// them any number of times.
    #[test]
    fn annotation_marks_with_an_empty_id_are_not_ids() {
        let mut before = page();
        let empty: AdfNode = serde_json::from_value(json!(
            {"type": "paragraph", "content": [
                {"type": "text", "text": "orphan", "marks": [
                    {"type": "annotation", "attrs": {"annotationType": "inlineComment", "id": ""}}
                ]}
            ]}
        ))
        .unwrap();
        before.content.push(empty.clone());
        assert!(collect_ids_of(std::slice::from_ref(&empty)).is_empty());
        let edit = PatchEdit::ReplaceSection {
            section: first_install(),
            content: vec![empty.clone(), empty],
        };
        apply_patch(&before, &edit).unwrap();
    }

    fn collect_ids_of(nodes: &[AdfNode]) -> Vec<String> {
        let mut ids = Vec::new();
        collect_ids(nodes, &mut ids);
        ids
    }

    fn find(find: &str, replace: &str, matches: Matches) -> PatchEdit {
        PatchEdit::FindReplace {
            section: None,
            find: find.to_string(),
            replace: replace.to_string(),
            matches,
        }
    }

    #[test]
    fn find_and_replace_keeps_the_marks_of_the_text() {
        let before = page();
        let patched = apply_patch(&before, &find("carefully", "gently", Matches::Only)).unwrap();
        let mut expected = before;
        expected.content[8].content.as_mut().unwrap()[1].text = Some("gently".to_string());
        assert_eq!(patched.doc, expected);
        assert_eq!(patched.matches, Some(1));
        assert_eq!(
            patched.summary,
            "replaced 1 match of \"carefully\" with \"gently\" in the document"
        );
        assert_eq!(
            patched.target,
            "in the document, match 1: \"carefully\" under \"Usage\""
        );
    }

    #[test]
    fn several_matches_need_all_or_a_number() {
        let before = page();
        let err = apply_patch(&before, &find("Install", "Setup", Matches::Only))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "\"Install\" occurs 2 times in the document: 1: \"Install\" under \"Install\", 2: \
             \"Install\" under \"Install\". Replace all of them, or name the one to replace by its \
             number (`--all` or `--nth N`; MCP `all: true` or `nth`)"
        );

        let all = apply_patch(&before, &find("Install", "Setup", Matches::All)).unwrap();
        assert_eq!(all.matches, Some(2));
        assert_eq!(heading_texts(&all.doc.content[3]).0, "Setup");
        assert!(all.summary.starts_with("replaced 2 matches"));

        let second = apply_patch(&before, &find("Install", "Setup", Matches::Nth(2))).unwrap();
        assert_eq!(second.doc.content[3], before.content[3]);
        let expand = second.doc.content[11].content.as_ref().unwrap();
        assert_eq!(heading_texts(&expand[0]).0, "Setup");
        assert_eq!(
            second.summary,
            "replaced match 2 of 2 of \"Install\" with \"Setup\" in the document"
        );
        assert_eq!(
            second.target,
            "in the document, match 2: \"Install\" under \"Install\""
        );

        for (matches, wanted) in [
            (Matches::Nth(3), "There is no match 3"),
            (Matches::Nth(0), "numbered from 1"),
        ] {
            let err = apply_patch(&before, &find("Install", "x", matches))
                .unwrap_err()
                .to_string();
            assert!(err.contains(wanted), "{err}");
        }
    }

    #[test]
    fn a_match_across_formatting_is_refused() {
        let err = apply_patch(&page(), &find("it carefully", "x", Matches::All))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "\"it carefully\" runs across a change of formatting (bold, a link, an inline-comment \
             highlight, ...) in the document 1 time: 1: \"Call it carefully and often.\" under \
             \"Usage\". Nothing was changed: replace the section instead, or find text that lies \
             within one formatting"
        );
    }

    #[test]
    fn a_find_with_no_match_or_no_text_is_refused() {
        for (text, wanted) in [
            ("absent", "\"absent\" was not found in the document"),
            ("", "The text to find is empty"),
        ] {
            let err = apply_patch(&page(), &find(text, "x", Matches::All))
                .unwrap_err()
                .to_string();
            assert_eq!(err, wanted);
        }
    }

    #[test]
    fn a_find_in_a_section_searches_only_its_body() {
        let before = page();
        let edit = PatchEdit::FindReplace {
            section: Some(first_install()),
            find: "the".to_string(),
            replace: "a".to_string(),
            matches: Matches::All,
        };
        let patched = apply_patch(&before, &edit).unwrap();
        assert_eq!(patched.matches, Some(2));
        assert_only_changed(&before, &patched.doc, &[], 4..7, 3);
        assert_eq!(heading_texts(&patched.doc.content[4]).0, "Run a installer.");
        assert_eq!(heading_texts(&patched.doc.content[6]).0, "Use a package.");
        assert!(patched.summary.ends_with("in section \"Install\" (h2)"));
        // Text outside the section is not counted.
        let err = apply_patch(
            &before,
            &PatchEdit::FindReplace {
                section: Some(first_install()),
                find: "Intro".to_string(),
                replace: "x".to_string(),
                matches: Matches::All,
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "\"Intro\" was not found in section \"Install\" (h2)");
    }

    #[test]
    fn replacing_a_whole_text_node_with_nothing_removes_it() {
        let before = page();
        let patched = apply_patch(&before, &find(" and often.", "", Matches::Only)).unwrap();
        let paragraph = patched.doc.content[8].content.as_ref().unwrap();
        assert_eq!(paragraph.len(), 2);
        assert_eq!(paragraph[1], before.content[8].content.as_ref().unwrap()[1]);
    }

    #[test]
    fn only_the_text_nodes_a_replacement_empties_are_removed() {
        let mut before = page();
        // An empty text node that the find does not touch stays.
        before.content[4]
            .content
            .as_mut()
            .unwrap()
            .push(AdfNode::text(""));
        let patched = apply_patch(&before, &find("Run the installer.", "", Matches::Only)).unwrap();
        assert_eq!(
            patched.doc.content[4].content.as_ref().unwrap(),
            &vec![AdfNode::text("")]
        );
    }

    #[test]
    fn renaming_a_heading_warns_of_its_anchor() {
        let patched = apply_patch(&page(), &find("Linux", "GNU/Linux", Matches::Only)).unwrap();
        assert_eq!(
            patched.warnings,
            ["the edit renames the heading \"Linux\", which changes its anchor: links to it from \
              other pages stop going to it"]
        );
        let patched = apply_patch(&page(), &find("package", "crate", Matches::Only)).unwrap();
        assert!(patched.warnings.is_empty());
    }

    #[test]
    fn a_heading_renamed_twice_is_named_once() {
        let doc = markdown_to_adf("## Go go\n\nText.\n").unwrap();
        let patched = apply_patch(&doc, &find("go", "run", Matches::All)).unwrap();
        assert_eq!(patched.matches, Some(1));
        let patched = apply_patch(&doc, &find("o", "0", Matches::All)).unwrap();
        assert_eq!(patched.matches, Some(2));
        assert_eq!(patched.warnings.len(), 1, "{:?}", patched.warnings);
    }

    #[test]
    fn a_find_in_a_missing_section_is_refused() {
        let edit = PatchEdit::FindReplace {
            section: Some(section("Nowhere")),
            find: "a".to_string(),
            replace: "b".to_string(),
            matches: Matches::All,
        };
        let err = apply_patch(&page(), &edit).unwrap_err().to_string();
        assert!(err.starts_with("There is no heading \"Nowhere\""), "{err}");
    }

    #[test]
    fn appending_to_a_section_with_no_body_says_so() {
        let doc = markdown_to_adf("## Empty\n\n## Next\n\nText.\n").unwrap();
        let edit = PatchEdit::AppendToSection {
            section: section("Empty"),
            content: blocks("Filled."),
        };
        let patched = apply_patch(&doc, &edit).unwrap();
        assert_only_changed(&doc, &patched.doc, &[], 1..1, 1);
        assert_eq!(
            patched.target,
            "section \"Empty\" (h2) in the document: heading at block 1, no body"
        );
    }

    #[test]
    fn the_diff_has_no_trailing_whitespace() {
        let before = page();
        let patched = apply_patch(&before, &find("Left.", "Left!", Matches::Only)).unwrap();
        let diff = jfm_diff(&before, &patched.doc).unwrap();
        assert!(diff.contains("\n\n"), "{diff}");
        assert!(diff.lines().all(|line| line == line.trim_end()), "{diff:?}");
    }

    #[test]
    fn the_diff_shows_only_the_edited_lines() {
        let before = page();
        let patched = apply_patch(&before, &find("Left.", "Left, edited.", Matches::Only)).unwrap();
        let diff = jfm_diff(&before, &patched.doc).unwrap();
        assert!(diff.starts_with("--- current\n+++ edited\n"), "{diff}");
        let changed: Vec<&str> = diff
            .lines()
            .filter(|line| {
                (line.starts_with('-') || line.starts_with('+'))
                    && !line.starts_with("---")
                    && !line.starts_with("+++")
            })
            .collect();
        assert_eq!(changed, ["-Left.", "+Left, edited."], "{diff}");
    }

    #[test]
    fn a_long_context_is_cut_at_both_ends() {
        let text = "a".repeat(30) + "X" + &"b".repeat(30);
        assert_eq!(
            context(&text, 30, 31),
            format!("{}X{}", "a".repeat(20), "b".repeat(20))
        );
    }

    #[test]
    fn a_missing_container_is_an_error() {
        let mut nodes = vec![AdfNode::text("x")];
        assert!(container_mut(&mut nodes, &[0]).is_err());
        assert!(container(&nodes, &[3]).is_empty());
    }

    // ── Reading a section ───────────────────────────────────────────

    /// The `occurrence`th section named `heading` of [`page`].
    fn nth_section(heading: &str, occurrence: usize) -> SectionSelector {
        SectionSelector {
            occurrence: Some(occurrence),
            ..section(heading)
        }
    }

    #[test]
    fn a_read_section_is_its_heading_and_what_a_replace_would_replace() {
        let doc = page();
        for selector in [
            section("Overview"),
            nth_section("Install", 1),
            nth_section("Install", 2),
            section("Linux"),
            section("Usage"),
            section("In column"),
        ] {
            let read = read_section(&doc, &selector).unwrap();
            assert_eq!(read.blocks[0].node_type, "heading", "{selector:?}");
            // Putting the body read back where a replace puts new content
            // leaves the document as it was, so it is what a replace removes.
            // (Overview has no equal heading after it.)
            let replaced = apply_patch(
                &doc,
                &PatchEdit::ReplaceSection {
                    section: selector.clone(),
                    content: read.blocks.clone(),
                },
            )
            .unwrap();
            assert_eq!(replaced.doc, doc, "{selector:?}");
            // The name it gives finds the same section again.
            let again = read_section(
                &doc,
                &SectionSelector {
                    heading: read.heading.clone(),
                    level: None,
                    occurrence: read.occurrence,
                },
            )
            .unwrap();
            assert_eq!(again, read, "{selector:?}");
        }
    }

    #[test]
    fn a_read_section_keeps_its_subsections_and_stops_at_its_container() {
        let doc = page();
        let types = |selector: &SectionSelector| -> Vec<String> {
            read_section(&doc, selector)
                .unwrap()
                .blocks
                .iter()
                .map(|node| node.node_type.clone())
                .collect()
        };
        assert_eq!(
            types(&nth_section("Install", 1)),
            ["heading", "paragraph", "heading", "paragraph"]
        );
        assert_eq!(types(&section("In column")), ["heading", "paragraph"]);
        assert_eq!(types(&nth_section("Install", 2)), ["heading", "paragraph"]);
    }

    #[test]
    fn a_read_section_says_which_of_equal_headings_it_is() {
        let doc = page();
        let first = read_section(&doc, &nth_section("Install", 1)).unwrap();
        assert_eq!(first.heading, "## Install");
        assert_eq!(first.occurrence, Some(1));
        let second = read_section(&doc, &nth_section("Install", 2)).unwrap();
        assert_eq!(second.occurrence, Some(2));
        let only = read_section(&doc, &section("### Linux")).unwrap();
        assert_eq!(only.heading, "### Linux");
        assert_eq!(only.occurrence, None);
    }

    #[test]
    fn a_heading_without_plain_text_is_named_as_it_renders() {
        let mut doc = AdfDocument::new();
        doc.content = vec![serde_json::from_value(json!(
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "inlineExtension", "attrs": {
                    "extensionType": "com.atlassian.confluence.macro.core",
                    "extensionKey": "anchor"
                }}
            ]}
        ))
        .unwrap()];
        let jfm = heading_texts(&doc.content[0]).1;
        let read = read_section(&doc, &section(&jfm)).unwrap();
        assert_eq!(read.heading, format!("## {jfm}"));
        assert_eq!(read.blocks, doc.content);
    }

    #[test]
    fn a_missing_or_ambiguous_section_is_not_read() {
        let doc = page();
        let err = read_section(&doc, &section("Install"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 headings match \"Install\""), "{err}");
        let err = read_section(&doc, &section("Nope"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("The headings are: \"Overview\" (h1)"), "{err}");
    }

    #[test]
    fn a_bodiless_section_put_back_changes_nothing() {
        let mut doc = page();
        // "Overview" with nothing under it.
        doc.content.truncate(2);
        let blocks = read_section(&doc, &section("Overview")).unwrap().blocks;
        let put_back = PatchEdit::ReplaceSection {
            section: section("Overview"),
            content: blocks.clone(),
        };
        assert_eq!(apply_patch(&doc, &put_back).unwrap().doc, doc);
        // Appending nothing, or putting nothing, is still refused.
        for edit in [
            PatchEdit::AppendToSection {
                section: section("Overview"),
                content: blocks,
            },
            PatchEdit::ReplaceSection {
                section: section("Overview"),
                content: Vec::new(),
            },
        ] {
            assert!(apply_patch(&doc, &edit).is_err(), "{edit:?}");
        }
    }

    #[test]
    fn the_heading_read_is_the_one_named_only_while_as_many_match() {
        let doc = page();
        let read = read_section(&doc, &nth_section("Install", 2)).unwrap();
        let at = ReadAt {
            heading: read.heading,
            occurrence: read.occurrence,
            matching: read.matching,
        };
        assert_eq!(at.matching, 2);
        let names = |doc: &AdfDocument, selector: &SectionSelector| {
            names_heading_read(doc, selector, &at).unwrap()
        };
        assert_eq!(names(&doc, &nth_section("Install", 2)), Some(true));
        assert_eq!(names(&doc, &nth_section("## Install", 2)), Some(true));
        assert_eq!(names(&doc, &nth_section("Install", 1)), Some(false));
        let mut grown = doc.clone();
        grown
            .content
            .insert(0, AdfNode::heading(2, vec![AdfNode::text("Install")]));
        assert_eq!(names(&grown, &nth_section("Install", 2)), None);
    }

    #[test]
    fn content_starts_with_the_heading_only_when_it_is_that_heading() {
        let doc = page();
        let usage = read_section(&doc, &section("Usage")).unwrap().blocks;
        assert!(starts_with_heading(&doc, &section("Usage"), &usage).unwrap());
        assert!(!starts_with_heading(&doc, &section("Linux"), &usage).unwrap());
        assert!(!starts_with_heading(&doc, &section("Usage"), &usage[1..]).unwrap());
        assert!(!starts_with_heading(&doc, &section("Usage"), &[]).unwrap());
        // The same text, made bold: a change, not a copy.
        let mut bold = usage.clone();
        bold[0] = AdfNode::heading(
            2,
            vec![AdfNode::text_with_marks("Usage", vec![AdfMark::strong()])],
        );
        assert!(!starts_with_heading(&doc, &section("Usage"), &bold).unwrap());
        assert!(starts_with_heading(&doc, &section("Nope"), &usage).is_err());
    }
}
