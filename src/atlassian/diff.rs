//! Structural diff over [`AdfDocument`].
//!
//! Produces an in-memory IR (`Diff`) that the `diff_format` module renders
//! into the YAML output for `confluence_compare`. The diff is structurally
//! aware: it walks the ADF tree, splits documents into heading-delimited
//! sections, and emits per-block change records rather than character-level
//! deltas over a serialization. See the design notes in issue #706.
//!
//! A block changes when its text does, and also when only its marks,
//! attributes or the arrangement of its children do: a link's URL, bold, a
//! panel's type, a status colour, a task's state or a macro's parameters. The
//! identifiers that Confluence assigns are not part of a block's content, and
//! nor are the attributes it adds for its own use, named `__...`, which it
//! puts in the body of a stored version.
//!
//! A block's text is that of its text nodes and what its status, date, emoji,
//! mention and smart link nodes show, which they keep in attributes.
//!
//! Node identity uses a three-tier matcher:
//!
//! 1. **Natural-key**: `attrs.localId` for `table` / `tableRow` / `tableCell`,
//!    `attrs.id` for `media` / `mention`, `attrs.url` for `inlineCard` /
//!    `blockCard`, top-level `localId` for `expand` / `nestedExpand`.
//! 2. **Content-hash**: stable hash of the canonicalized subtree, bucketed
//!    by node type. Catches "moved without edit" cases. Blocks that match
//!    exactly are paired before blocks that share only their text.
//! 3. **Positional**: index-based pairing of the residual.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};

use serde::Serialize;
use similar::{ChangeTag, TextDiff};

use crate::atlassian::adf::{is_editor_attr, AdfDocument, AdfNode};

// ── Public IR ────────────────────────────────────────────────────────

/// Diff between two ADF documents.
#[derive(Debug, Clone, Serialize)]
pub struct Diff {
    /// Sections present in either document, in `to` order with `Removed`
    /// sections appended at the end.
    pub sections: Vec<SectionDiff>,
    /// Aggregate change statistics.
    pub stats: DiffStats,
}

/// Aggregate counts across the diff.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct DiffStats {
    /// Sections that exist only in `to`.
    pub sections_added: u32,
    /// Sections that exist only in `from`.
    pub sections_removed: u32,
    /// Sections present on both sides with at least one delta.
    pub sections_modified: u32,
    /// Unedited sections whose order relative to the others changed.
    pub sections_moved: u32,
    /// Paragraph-shaped block edits (paragraph, blockquote leaves, etc.).
    pub paragraphs_modified: u32,
    /// Table edits (one or more cell changes).
    pub tables_modified: u32,
    /// Blocks whose marks, attributes or arrangement changed.
    pub blocks_reformatted: u32,
    /// Total characters added across all prose deltas.
    pub chars_added: u32,
    /// Total characters removed across all prose deltas.
    pub chars_removed: u32,
    /// Total words added across all prose deltas.
    pub words_added: u32,
    /// Total words removed across all prose deltas.
    pub words_removed: u32,
}

/// A single section-level diff entry.
#[derive(Debug, Clone, Serialize)]
pub struct SectionDiff {
    /// Heading text (empty for the document preamble preceding the first heading).
    pub heading: String,
    /// Heading-anchor path, e.g. `/h2#background`. Empty path for the preamble.
    pub path: String,
    /// Coarse change classification.
    pub change: ChangeKind,
    /// Per-block deltas inside the section.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deltas: Vec<NodeDelta>,
}

/// Coarse change classification.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// Section exists only in `to`.
    Added,
    /// Section exists only in `from`.
    Removed,
    /// Section exists on both sides with content edits.
    Modified,
    /// Section exists on both sides, in the same order relative to the other
    /// sections, with no content edits.
    Unchanged,
    /// Section exists on both sides with no content edits, but its order
    /// relative to other sections changed. Shifting because a section was added
    /// or removed is not a move.
    Moved,
}

/// A per-block delta inside a section.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeDelta {
    /// A whole block was added.
    Added(NodeSnapshot),
    /// A whole block was removed.
    Removed(NodeSnapshot),
    /// A paragraph or other prose-leaf block was modified.
    Paragraph(ParagraphDelta),
    /// A code block was modified (line-level).
    CodeBlock(CodeBlockDelta),
    /// A table was modified (cell-level).
    Table(TableDelta),
    /// A list was modified (item-level).
    List(ListDelta),
    /// A block changed but no specialized renderer is wired up.
    Opaque(OpaqueDelta),
    /// Marks, attributes or the arrangement of a block changed. It stands
    /// alone when the text is the same, and otherwise follows the text delta.
    Formatting(FormattingDelta),
}

/// Changes to a block that its text does not show.
#[derive(Debug, Clone, Serialize)]
pub struct FormattingDelta {
    /// ADF node type that changed.
    pub node_type: String,
    /// Plain text of the block, from the `to` side.
    pub text: String,
    /// One description per change.
    pub changes: Vec<String>,
}

/// Snapshot of a block as plain text, used for added/removed entries.
#[derive(Debug, Clone, Serialize)]
pub struct NodeSnapshot {
    /// ADF node type (`paragraph`, `codeBlock`, ...).
    pub node_type: String,
    /// Plain-text rendering of the node.
    pub text: String,
}

/// Paragraph-level prose change.
#[derive(Debug, Clone, Serialize)]
pub struct ParagraphDelta {
    /// Plain-text content before.
    pub from_text: String,
    /// Plain-text content after.
    pub to_text: String,
    /// Words added in this delta (for stats roll-up).
    pub words_added: u32,
    /// Words removed in this delta.
    pub words_removed: u32,
}

/// Code-block change.
#[derive(Debug, Clone, Serialize)]
pub struct CodeBlockDelta {
    /// Code language attribute, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Code text before.
    pub from_text: String,
    /// Code text after.
    pub to_text: String,
}

/// Table change (one or more cells modified).
#[derive(Debug, Clone, Serialize)]
pub struct TableDelta {
    /// Modified cells.
    pub cells: Vec<CellDelta>,
}

/// A single modified cell.
#[derive(Debug, Clone, Serialize)]
pub struct CellDelta {
    /// 0-based row.
    pub row: usize,
    /// 0-based column.
    pub col: usize,
    /// Cell text before.
    pub from_text: String,
    /// Cell text after.
    pub to_text: String,
}

/// List change.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ListDelta {
    /// New list items, as plain text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items_added: Vec<String>,
    /// Removed list items, as plain text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items_removed: Vec<String>,
    /// Items modified in place: `(from, to)` pairs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items_modified: Vec<(String, String)>,
}

/// Fallback delta for block types without a specialized renderer.
#[derive(Debug, Clone, Serialize)]
pub struct OpaqueDelta {
    /// ADF node type that changed.
    pub node_type: String,
    /// Plain-text snapshot of the `from` side.
    pub from_summary: String,
    /// Plain-text snapshot of the `to` side.
    pub to_summary: String,
}

/// Diff configuration.
#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    /// When true, runs of whitespace inside text nodes are collapsed to a
    /// single space before diffing. Eliminates whitespace-only edits.
    pub ignore_whitespace: bool,
}

// ── Entry point ──────────────────────────────────────────────────────

/// Computes a structural diff between two ADF documents.
#[must_use]
pub fn diff_documents(from: &AdfDocument, to: &AdfDocument, opts: &DiffOptions) -> Diff {
    let from_sections = split_into_sections(&from.content, opts);
    let to_sections = split_into_sections(&to.content, opts);

    let matches = match_sections(&from_sections, &to_sections, opts);

    let mut sections: Vec<SectionDiff> = Vec::new();

    // Where each section present on both sides was, in `to` order.
    let kept: Vec<usize> = matches.iter().copied().flatten().collect();
    let moved = moved_sections(&kept);

    for (to_section, matched) in to_sections.iter().zip(&matches) {
        if let Some(from_idx) = *matched {
            let from_section = &from_sections[from_idx];
            let mut deltas = match (&from_section.heading_node, &to_section.heading_node) {
                (Some(from_heading), Some(to_heading)) => diff_node(from_heading, to_heading, opts),
                _ => Vec::new(),
            };
            deltas.extend(diff_blocks(&from_section.blocks, &to_section.blocks, opts));
            let change = if !deltas.is_empty() {
                ChangeKind::Modified
            } else if moved.contains(&from_idx) {
                ChangeKind::Moved
            } else {
                ChangeKind::Unchanged
            };
            sections.push(SectionDiff {
                heading: to_section.heading.clone(),
                path: to_section.path.clone(),
                change,
                deltas,
            });
        } else {
            sections.push(SectionDiff {
                heading: to_section.heading.clone(),
                path: to_section.path.clone(),
                change: ChangeKind::Added,
                deltas: snapshot_blocks(&to_section.blocks, NodeDelta::Added),
            });
        }
    }

    // Append removed sections in their original order. One of a repeated title
    // can have had the path a remaining section now has, so it is given another.
    let matched_from: HashSet<usize> = kept.into_iter().collect();
    let mut taken: HashSet<String> = sections.iter().map(|s| s.path.clone()).collect();
    for (from_idx, from_section) in from_sections.iter().enumerate() {
        if !matched_from.contains(&from_idx) {
            let path = if taken.insert(from_section.path.clone()) {
                from_section.path.clone()
            } else {
                claim_path(&from_section.title, &mut taken)
            };
            sections.push(SectionDiff {
                heading: from_section.heading.clone(),
                path,
                change: ChangeKind::Removed,
                deltas: snapshot_blocks(&from_section.blocks, NodeDelta::Removed),
            });
        }
    }

    let stats = aggregate_stats(&sections);
    Diff { sections, stats }
}

/// A test of whether two sections of one title are to be paired.
type SectionTest<'a> = &'a dyn Fn(&RawSection, &RawSection) -> bool;

/// Finds the `from` section each `to` section came from: one with the same
/// heading level and title.
///
/// Where a title is repeated, sections that read the same are paired first,
/// then those with the same text, then those whose headings read the same
/// (headings of one title can differ in a status or date), and the rest in
/// order. Adding or removing one
/// of them therefore does not pair the others with the wrong text.
fn match_sections(
    from: &[RawSection],
    to: &[RawSection],
    opts: &DiffOptions,
) -> Vec<Option<usize>> {
    let mut unused: HashMap<&SectionTitle, Vec<usize>> = HashMap::new();
    for (idx, section) in from.iter().enumerate() {
        unused.entry(&section.title).or_default().push(idx);
    }

    let text = |section: &RawSection| -> Vec<String> {
        section
            .blocks
            .iter()
            .map(|block| extract_text(block, opts))
            .collect()
    };
    let same_shape = |a: &RawSection, b: &RawSection| {
        shapes(a.heading_node.as_slice(), opts) == shapes(b.heading_node.as_slice(), opts)
            && shapes(&a.blocks, opts) == shapes(&b.blocks, opts)
    };
    let same_text = |a: &RawSection, b: &RawSection| text(a) == text(b);
    let same_heading = |a: &RawSection, b: &RawSection| a.heading == b.heading;
    let any = |_: &RawSection, _: &RawSection| true;
    let passes: [SectionTest<'_>; 4] = [&same_shape, &same_text, &same_heading, &any];

    let mut matches = vec![None; to.len()];
    for alike in passes {
        for (section, matched) in to.iter().zip(&mut matches) {
            if matched.is_some() {
                continue;
            }
            let Some(candidates) = unused.get_mut(&section.title) else {
                continue;
            };
            if let Some(at) = candidates.iter().position(|&i| alike(&from[i], section)) {
                *matched = Some(candidates.remove(at));
            }
        }
    }
    matches
}

/// Picks out the sections that moved from `positions`: where each section on
/// both sides was in `from`, listed in `to` order.
///
/// What counts is order relative to the other sections, so one that only
/// shifted because a section was added or removed before it has not moved. A
/// section stayed put when every longest run of sections that kept their order
/// includes it: moving one section past others moves that one, and swapping two
/// moves both.
fn moved_sections(positions: &[usize]) -> HashSet<usize> {
    let count = positions.len();
    // The longest increasing run ending, and starting, at each section.
    let mut ending = vec![1_usize; count];
    let mut starting = vec![1_usize; count];
    for later in 0..count {
        for earlier in 0..later {
            if positions[earlier] < positions[later] {
                ending[later] = ending[later].max(ending[earlier] + 1);
            }
        }
    }
    for earlier in (0..count).rev() {
        for later in earlier + 1..count {
            if positions[earlier] < positions[later] {
                starting[earlier] = starting[earlier].max(starting[later] + 1);
            }
        }
    }
    let longest = ending.iter().copied().max().unwrap_or(0);
    let on_longest = |i: usize| ending[i] + starting[i] - 1 == longest;
    // How many sections could fill each place of a longest run.
    let mut candidates = vec![0_usize; longest + 1];
    for i in (0..count).filter(|&i| on_longest(i)) {
        candidates[ending[i]] += 1;
    }
    (0..count)
        .filter(|&i| !(on_longest(i) && candidates[ending[i]] == 1))
        .map(|i| positions[i])
        .collect()
}

// ── Section split ────────────────────────────────────────────────────

/// What a section is known by: its heading's level and slug. The preamble
/// before the first heading has level 0 and no slug.
type SectionTitle = (u8, String);

#[derive(Debug, Clone)]
struct RawSection {
    /// Original heading node (None for the document preamble).
    heading_node: Option<AdfNode>,
    /// Plain heading text (empty for the preamble).
    heading: String,
    /// Level and slug of the heading.
    title: SectionTitle,
    /// Section path, e.g. `/h2#background`, unique in its document; empty for
    /// the preamble.
    path: String,
    /// Body blocks of the section (excluding the heading itself).
    blocks: Vec<AdfNode>,
}

fn split_into_sections(content: &[AdfNode], opts: &DiffOptions) -> Vec<RawSection> {
    let mut sections: Vec<RawSection> = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    let mut current_blocks: Vec<AdfNode> = Vec::new();
    let mut current_heading: Option<AdfNode> = None;
    let mut current_level: u8 = 0;

    for node in content {
        if node.node_type == "heading" {
            // Close the previous section.
            sections.push(build_section(
                current_heading.take(),
                current_level,
                std::mem::take(&mut current_blocks),
                &mut taken,
                opts,
            ));
            current_level = heading_level(node).unwrap_or(0);
            current_heading = Some(node.clone());
        } else {
            current_blocks.push(node.clone());
        }
    }
    sections.push(build_section(
        current_heading,
        current_level,
        current_blocks,
        &mut taken,
        opts,
    ));

    // Drop a leading empty preamble (no heading and no blocks): common case.
    if let Some(first) = sections.first() {
        if first.heading_node.is_none() && first.blocks.is_empty() {
            sections.remove(0);
        }
    }
    sections
}

fn build_section(
    heading_node: Option<AdfNode>,
    level: u8,
    blocks: Vec<AdfNode>,
    taken: &mut HashSet<String>,
    opts: &DiffOptions,
) -> RawSection {
    let heading_text = heading_node
        .as_ref()
        .map(|n| extract_text(n, opts))
        .unwrap_or_default();
    let heading_text = heading_text.trim().to_string();
    let (title, path) = if let Some(heading) = &heading_node {
        // The title is that of the text nodes alone, so that a heading whose
        // status or date changes is still the same section, at the same path.
        let mut written = String::new();
        collect_text_nodes(heading, &mut written);
        let title = (level, slugify(&written));
        let path = claim_path(&title, taken);
        (title, path)
    } else {
        ((0, String::new()), String::new())
    };
    RawSection {
        heading_node,
        heading: heading_text,
        title,
        path,
        blocks,
    }
}

/// Takes the first path for a section of this title that is not in `taken`.
fn claim_path((level, slug): &SectionTitle, taken: &mut HashSet<String>) -> String {
    let mut occurrence = 1;
    loop {
        let path = section_path(*level, slug, occurrence);
        if taken.insert(path.clone()) {
            return path;
        }
        occurrence += 1;
    }
}

fn heading_level(node: &AdfNode) -> Option<u8> {
    let attrs = node.attrs.as_ref()?;
    attrs
        .get("level")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u8::try_from(n).ok())
}

fn section_path(level: u8, slug: &str, occurrence: u32) -> String {
    if occurrence <= 1 {
        format!("/h{level}#{slug}")
    } else {
        format!("/h{level}#{slug}-{occurrence}")
    }
}

fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for c in text.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("section");
    }
    out
}

// ── Text extraction & whitespace normalization ──────────────────────

fn extract_text(node: &AdfNode, opts: &DiffOptions) -> String {
    let mut out = String::new();
    collect_text(node, &mut out);
    if opts.ignore_whitespace {
        normalize_whitespace(&out)
    } else {
        out
    }
}

fn collect_text(node: &AdfNode, out: &mut String) {
    if let Some(t) = &node.text {
        out.push_str(t);
    } else if let Some(shown) = shown_text(node) {
        out.push_str(&shown);
    }
    if let Some(children) = &node.content {
        for child in children {
            collect_text(child, out);
        }
    }
}

/// Appends the text of the text nodes of `node`, and of nothing else.
fn collect_text_nodes(node: &AdfNode, out: &mut String) {
    if let Some(t) = &node.text {
        out.push_str(t);
    }
    for child in node.content.iter().flatten() {
        collect_text_nodes(child, out);
    }
}

/// The attributes that say what an inline node of type `node_type` shows, for
/// those that show text without holding a text node.
fn text_attrs(node_type: &str) -> &'static [&'static str] {
    match node_type {
        "status" => &["text"],
        "date" => &["timestamp"],
        "emoji" => &["shortName", "id", "text"],
        "mention" => &["text", "id"],
        "inlineCard" => &["url"],
        _ => &[],
    }
}

/// The day in UTC of a date's `timestamp`, milliseconds since 1970 that may be
/// negative, as `YYYY-MM-DD`, or the timestamp as written when it is not one.
fn day_of(timestamp: &str) -> String {
    timestamp
        .parse()
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .map_or_else(
            || timestamp.to_string(),
            |at| jiff::tz::Offset::UTC.to_datetime(at).date().to_string(),
        )
}

/// What a status, date, emoji, mention or smart link node shows, which it
/// keeps in its attributes: a status its text, a date its day in UTC, an emoji
/// its short name (which it always has, unlike its character), a mention its
/// text or else its ID, and a smart link its URL.
fn shown_text(node: &AdfNode) -> Option<String> {
    let attr = |name: &str| {
        node.attrs
            .as_ref()
            .and_then(|attrs| attrs.get(name))
            .and_then(serde_json::Value::as_str)
    };
    match node.node_type.as_str() {
        "status" => attr("text").map(str::to_string),
        "date" => attr("timestamp").map(day_of),
        "emoji" => attr("shortName")
            .or_else(|| attr("text"))
            .map(str::to_string),
        "mention" => attr("text")
            .map(str::to_string)
            .or_else(|| attr("id").map(|id| format!("@{id}"))),
        "inlineCard" => attr("url").map(str::to_string),
        _ => None,
    }
}

fn normalize_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(c);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

// ── Shapes: everything a block says ─────────────────────────────────

/// Longest attribute value or marked text quoted in a change description.
const QUOTE_CHARS: usize = 60;

/// Most change descriptions reported for one block.
const MAX_CHANGES: usize = 10;

/// The content of a node in a form that compares equal exactly when two nodes
/// say the same thing: without the identifiers Confluence assigns, with marks
/// and attributes in a fixed order, and with adjacent text of the same marks
/// joined.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Shape {
    node_type: String,
    /// What the node shows from its attributes (see [`shown_text`]).
    shown: Option<String>,
    /// Attribute values as JSON, keyed by dotted path.
    attrs: BTreeMap<String, String>,
    /// Marks on the node itself.
    marks: BTreeSet<String>,
    children: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Part {
    Text {
        marks: BTreeSet<String>,
        text: String,
    },
    Node(Shape),
}

fn shapes(nodes: &[AdfNode], opts: &DiffOptions) -> Vec<Shape> {
    nodes.iter().map(|node| shape_of(node, opts)).collect()
}

fn shape_of(node: &AdfNode, opts: &DiffOptions) -> Shape {
    let mut attrs = BTreeMap::new();
    if let Some(value) = &node.attrs {
        flatten_attrs("", value, &mut attrs);
    }
    if let Some(value) = &node.parameters {
        flatten_attrs("parameters", value, &mut attrs);
    }

    let mut runs: Vec<Part> = Vec::new();
    if let Some(text) = &node.text {
        push_text(&mut runs, BTreeSet::new(), text);
    }
    for child in node.content.iter().flatten() {
        if child.node_type == "text" {
            let text = child.text.as_deref().unwrap_or_default();
            push_text(&mut runs, mark_signatures(child), text);
        } else if !(opts.ignore_whitespace && child.node_type == "hardBreak") {
            runs.push(Part::Node(shape_of(child, opts)));
        }
    }

    let children = if opts.ignore_whitespace {
        // Joined again, since a run of whitespace alone leaves its neighbours
        // side by side.
        let mut normalized = Vec::with_capacity(runs.len());
        for part in runs {
            match part {
                Part::Text { marks, text } => {
                    let text = normalize_whitespace(&text);
                    if text.is_empty() {
                        continue;
                    }
                    match normalized.last_mut() {
                        Some(Part::Text {
                            marks: last,
                            text: joined,
                        }) if *last == marks => {
                            joined.push(' ');
                            joined.push_str(&text);
                        }
                        _ => normalized.push(Part::Text { marks, text }),
                    }
                }
                node @ Part::Node(_) => normalized.push(node),
            }
        }
        normalized
    } else {
        runs
    };

    Shape {
        node_type: node.node_type.clone(),
        shown: shown_text(node),
        attrs,
        marks: mark_signatures(node),
        children,
    }
}

/// Appends `text`, joining it to a preceding run with the same marks.
fn push_text(parts: &mut Vec<Part>, marks: BTreeSet<String>, text: &str) {
    match parts.last_mut() {
        Some(Part::Text {
            marks: last,
            text: joined,
        }) if *last == marks => joined.push_str(text),
        _ => parts.push(Part::Text {
            marks,
            text: text.to_string(),
        }),
    }
}

fn flatten_attrs(path: &str, value: &serde_json::Value, out: &mut BTreeMap<String, String>) {
    match value {
        serde_json::Value::Null => {}
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if is_assigned_by_confluence(path, key) {
                    continue;
                }
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                flatten_attrs(&path, value, out);
            }
        }
        other => {
            out.insert(path.to_string(), other.to_string());
        }
    }
}

/// Whether the attribute `key` under `path` is one Confluence fills in, and
/// rewrites on saves that change nothing: `localId`, and the identifiers of a
/// macro and of the content holding it. The attributes of a node or mark
/// that JFM does not carry either ([`is_editor_attr`]), which Confluence adds
/// to the body it returns for a stored version, are left out too; a key under
/// another, such as a macro's `__bodyContent` parameter, is content.
fn is_assigned_by_confluence(path: &str, key: &str) -> bool {
    key == "localId"
        || (path.is_empty() && is_editor_attr(key))
        || (key == "macroId" && path.ends_with("macroMetadata"))
        || (key == "_parentId" && path.ends_with("macroParams"))
}

/// Each mark of a node as `type` or `type(key="value", ...)`.
fn mark_signatures(node: &AdfNode) -> BTreeSet<String> {
    node.marks
        .iter()
        .flatten()
        .map(|mark| {
            let mut attrs = BTreeMap::new();
            if let Some(value) = &mark.attrs {
                flatten_attrs("", value, &mut attrs);
            }
            if attrs.is_empty() {
                return mark.mark_type.clone();
            }
            let attrs: Vec<String> = attrs
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            format!("{}({})", mark.mark_type, attrs.join(", "))
        })
        .collect()
}

/// Describes how `to` differs from `from`, for two blocks with the same text.
fn describe_changes(from: &Shape, to: &Shape) -> Vec<String> {
    let mut changes = Vec::new();
    describe_into(from, to, &mut changes);
    if changes.is_empty() {
        changes.push(format!("{}: content rearranged", to.node_type));
    }
    limit_changes(changes)
}

fn describe_into(from: &Shape, to: &Shape, out: &mut Vec<String>) {
    if from == to {
        return;
    }
    let name = &to.node_type;
    let new_keys = to.attrs.keys().filter(|key| !from.attrs.contains_key(*key));
    for key in from.attrs.keys().chain(new_keys) {
        let (before, after) = (from.attrs.get(key), to.attrs.get(key));
        if before != after {
            let show = |value: Option<&String>| {
                value.map_or_else(|| "unset".to_string(), |v| quote_limit(v))
            };
            out.push(format!("{name} {key}: {} → {}", show(before), show(after)));
        }
    }
    for mark in from.marks.difference(&to.marks) {
        out.push(format!("{name} mark {} removed", quote_limit(mark)));
    }
    for mark in to.marks.difference(&from.marks) {
        out.push(format!("{name} mark {} added", quote_limit(mark)));
    }

    let (before, after) = (marked_text(from), marked_text(to));
    let new_marks = after.keys().filter(|mark| !before.contains_key(*mark));
    for mark in before.keys().chain(new_marks) {
        let label = quote_limit(mark);
        match (before.get(mark), after.get(mark)) {
            (Some(old), None) => {
                out.push(format!("{label} removed from \"{}\"", quote_limit(old)));
            }
            (None, Some(new)) => {
                out.push(format!("{label} added to \"{}\"", quote_limit(new)));
            }
            (Some(old), Some(new)) if old != new => out.push(format!(
                "{label} moved from \"{}\" to \"{}\"",
                quote_limit(old),
                quote_limit(new)
            )),
            _ => {}
        }
    }

    let (before, after) = (child_nodes(from), child_nodes(to));
    let types =
        |nodes: &[&Shape]| -> Vec<String> { nodes.iter().map(|n| n.node_type.clone()).collect() };
    if types(&before) != types(&after) {
        out.push(format!(
            "{name} children: [{}] → [{}]",
            types(&before).join(", "),
            types(&after).join(", ")
        ));
        return;
    }
    let sorted = |nodes: &[&Shape]| {
        let mut nodes: Vec<Shape> = nodes.iter().copied().cloned().collect();
        nodes.sort();
        nodes
    };
    if before != after && sorted(&before) == sorted(&after) {
        out.push(format!("{name}: children reordered"));
        return;
    }
    for (from, to) in before.iter().zip(after) {
        describe_into(from, to, out);
    }
}

/// The text each mark covers among the direct children of a node.
fn marked_text(shape: &Shape) -> BTreeMap<&str, String> {
    let mut covered: BTreeMap<&str, String> = BTreeMap::new();
    for part in &shape.children {
        if let Part::Text { marks, text } = part {
            for mark in marks {
                covered.entry(mark).or_default().push_str(text);
            }
        }
    }
    covered
}

fn child_nodes(shape: &Shape) -> Vec<&Shape> {
    shape
        .children
        .iter()
        .filter_map(|part| match part {
            Part::Node(node) => Some(node),
            Part::Text { .. } => None,
        })
        .collect()
}

/// Describes the marks and attributes that appeared or disappeared anywhere
/// in a block whose text changed too. Text moving under an unchanged mark is
/// part of the text delta, and so is an attribute that says what a node shows
/// ([`text_attrs`]) when the other side has no node that shows the same.
fn feature_changes(from: &Shape, to: &Shape) -> Vec<String> {
    let (mut before, mut after) = (Features::default(), Features::default());
    before.collect(from);
    after.collect(to);
    let removed = before
        .not_in(&after)
        .map(|feature| format!("{} removed", quote_limit(feature)));
    let added = after
        .not_in(&before)
        .map(|feature| format!("{} added", quote_limit(feature)));
    limit_changes(removed.chain(added).collect())
}

/// A node's type and what it shows from its attributes.
type Shown<'a> = (&'a str, &'a str);

/// The marks and attributes found anywhere in a block.
#[derive(Default)]
struct Features<'a> {
    /// Each one described, with what each node it is found on shows, if it
    /// says that.
    found: BTreeMap<String, BTreeSet<Option<Shown<'a>>>>,
    /// What the block's nodes show from their attributes.
    shown: BTreeSet<Shown<'a>>,
}

impl<'a> Features<'a> {
    /// Adds the marks and attributes of `shape` and everything under it.
    fn collect(&mut self, shape: &'a Shape) {
        let shown = shape
            .shown
            .as_deref()
            .map(|shown| (shape.node_type.as_str(), shown));
        self.shown.extend(shown);
        for (key, value) in &shape.attrs {
            let says = shown.filter(|_| text_attrs(&shape.node_type).contains(&key.as_str()));
            self.insert(format!("{} {key}={value}", shape.node_type), says);
        }
        for mark in &shape.marks {
            self.insert(format!("{} mark {mark}", shape.node_type), None);
        }
        for part in &shape.children {
            match part {
                Part::Text { marks, .. } => {
                    for mark in marks {
                        self.insert(mark.clone(), None);
                    }
                }
                Part::Node(node) => self.collect(node),
            }
        }
    }

    /// Adds `feature`, found on a node that says `says` with it.
    fn insert(&mut self, feature: String, says: Option<Shown<'a>>) {
        self.found.entry(feature).or_default().insert(says);
    }

    /// The features found here and not in `other`, leaving out those the text
    /// delta shows.
    fn not_in<'b>(&'b self, other: &'b Self) -> impl Iterator<Item = &'b String> {
        self.found
            .iter()
            .filter(|(feature, says)| {
                !other.found.contains_key(*feature)
                    && says
                        .iter()
                        .any(|says| says.is_none_or(|shown| other.shown.contains(&shown)))
            })
            .map(|(feature, _)| feature)
    }
}

/// Drops repeated descriptions and keeps the list short.
fn limit_changes(changes: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut changes: Vec<String> = changes
        .into_iter()
        .filter(|change| seen.insert(change.clone()))
        .collect();
    if changes.len() > MAX_CHANGES {
        let more = changes.len() - MAX_CHANGES;
        changes.truncate(MAX_CHANGES);
        changes.push(format!("(+{more} more)"));
    }
    changes
}

fn quote_limit(value: &str) -> String {
    match value.char_indices().nth(QUOTE_CHARS) {
        Some((end, _)) => format!("{}…", &value[..end]),
        None => value.to_string(),
    }
}

/// What changed besides the text in a table that has cell edits.
fn table_formatting_changes(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Vec<String> {
    let mut changes = own_changes(from, to, opts);
    for (from_row, to_row) in table_rows(from).iter().zip(table_rows(to)) {
        for (from_cell, to_cell) in from_row.iter().zip(to_row) {
            changes.extend(paired_changes(from_cell, to_cell, opts));
        }
    }
    limit_changes(changes)
}

/// What changed besides the text in a list that has item edits. Items are
/// paired as [`diff_list`] pairs them: equal text first, then by position.
fn list_formatting_changes(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Vec<String> {
    let mut changes = own_changes(from, to, opts);
    let mut from_left: Vec<&AdfNode> = from.content.iter().flatten().collect();
    let mut to_left: Vec<&AdfNode> = to.content.iter().flatten().collect();
    // Items that are the same in every respect have nothing to report, and
    // pairing them first keeps equal texts from being crossed.
    from_left.retain(|item| {
        let shape = shape_of(item, opts);
        match to_left.iter().position(|t| shape_of(t, opts) == shape) {
            Some(pos) => {
                to_left.remove(pos);
                false
            }
            None => true,
        }
    });
    from_left.retain(|item| {
        let text = extract_text(item, opts);
        match to_left.iter().position(|t| extract_text(t, opts) == text) {
            Some(pos) => {
                changes.extend(paired_changes(item, to_left.remove(pos), opts));
                false
            }
            None => true,
        }
    });
    for (from_item, to_item) in from_left.into_iter().zip(to_left) {
        changes.extend(paired_changes(from_item, to_item, opts));
    }
    limit_changes(changes)
}

/// Changes to the attributes and marks of a container itself.
fn own_changes(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Vec<String> {
    let bare = |node: &AdfNode| Shape {
        children: Vec::new(),
        ..shape_of(node, opts)
    };
    let mut changes = Vec::new();
    describe_into(&bare(from), &bare(to), &mut changes);
    changes
}

fn paired_changes(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Vec<String> {
    let (before, after) = (shape_of(from, opts), shape_of(to, opts));
    if extract_text(from, opts) == extract_text(to, opts) {
        let mut changes = Vec::new();
        describe_into(&before, &after, &mut changes);
        changes
    } else {
        feature_changes(&before, &after)
    }
}

// ── Block-level diff with three-tier matching ───────────────────────

fn diff_blocks(from: &[AdfNode], to: &[AdfNode], opts: &DiffOptions) -> Vec<NodeDelta> {
    let pairs = match_nodes(from, to);
    let mut deltas: Vec<NodeDelta> = Vec::new();

    for pair in pairs {
        match pair {
            MatchPair::Both(fi, ti) => {
                deltas.extend(diff_node(&from[fi], &to[ti], opts));
            }
            MatchPair::OnlyFrom(fi) => {
                deltas.push(NodeDelta::Removed(snapshot_node(&from[fi], opts)));
            }
            MatchPair::OnlyTo(ti) => {
                deltas.push(NodeDelta::Added(snapshot_node(&to[ti], opts)));
            }
        }
    }
    // Every block found its equal, so any difference left is one of order.
    if deltas.is_empty() && shapes(from, opts) != shapes(to, opts) {
        deltas.push(NodeDelta::Formatting(FormattingDelta {
            node_type: "section".to_string(),
            text: String::new(),
            changes: vec!["blocks reordered".to_string()],
        }));
    }
    deltas
}

#[derive(Debug, Clone, Copy)]
enum MatchPair {
    Both(usize, usize),
    OnlyFrom(usize),
    OnlyTo(usize),
}

/// Three-tier matcher: natural keys first, then content hash, then position.
fn match_nodes(from: &[AdfNode], to: &[AdfNode]) -> Vec<MatchPair> {
    let mut from_used = vec![false; from.len()];
    let mut to_used = vec![false; to.len()];
    let mut pairs: Vec<MatchPair> = Vec::new();

    // Tier 1: natural-key match. Pair only when the same key occurs in both
    // and node types agree.
    let mut from_keys: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (i, n) in from.iter().enumerate() {
        if let Some(k) = natural_key(n) {
            from_keys
                .entry((n.node_type.clone(), k))
                .or_default()
                .push(i);
        }
    }
    for (i, n) in to.iter().enumerate() {
        if let Some(k) = natural_key(n) {
            if let Some(slots) = from_keys.get_mut(&(n.node_type.clone(), k)) {
                if let Some(fi) = slots.pop() {
                    pairs.push(MatchPair::Both(fi, i));
                    from_used[fi] = true;
                    to_used[i] = true;
                }
            }
        }
    }

    // Tier 2: content-hash match on the residual, bucketed by node type:
    // first the blocks that are the same in every respect, then those with the
    // same text.
    for hash in [content_hash, text_hash] {
        let mut from_hashes: HashMap<(String, u64), Vec<usize>> = HashMap::new();
        for (i, n) in from.iter().enumerate() {
            if from_used[i] {
                continue;
            }
            from_hashes
                .entry((n.node_type.clone(), hash(n)))
                .or_default()
                .push(i);
        }
        for (i, n) in to.iter().enumerate() {
            if to_used[i] {
                continue;
            }
            if let Some(slots) = from_hashes.get_mut(&(n.node_type.clone(), hash(n))) {
                if let Some(fi) = slots.pop() {
                    pairs.push(MatchPair::Both(fi, i));
                    from_used[fi] = true;
                    to_used[i] = true;
                }
            }
        }
    }

    // Tier 3: positional pairing of the remainder (only when node types match).
    let from_residual: Vec<usize> = (0..from.len()).filter(|&i| !from_used[i]).collect();
    let to_residual: Vec<usize> = (0..to.len()).filter(|&i| !to_used[i]).collect();
    let mut fi = 0;
    let mut ti = 0;
    while fi < from_residual.len() && ti < to_residual.len() {
        let f = from_residual[fi];
        let t = to_residual[ti];
        if from[f].node_type == to[t].node_type {
            pairs.push(MatchPair::Both(f, t));
            from_used[f] = true;
            to_used[t] = true;
            fi += 1;
            ti += 1;
        } else {
            // Type mismatch — emit removal of the earlier residual side.
            // Heuristic: drop the smaller index so we keep aligning forward.
            if from_residual[fi] <= to_residual[ti] {
                pairs.push(MatchPair::OnlyFrom(f));
                from_used[f] = true;
                fi += 1;
            } else {
                pairs.push(MatchPair::OnlyTo(t));
                to_used[t] = true;
                ti += 1;
            }
        }
    }
    while fi < from_residual.len() {
        pairs.push(MatchPair::OnlyFrom(from_residual[fi]));
        fi += 1;
    }
    while ti < to_residual.len() {
        pairs.push(MatchPair::OnlyTo(to_residual[ti]));
        ti += 1;
    }

    // Sort `Both` pairs by `to` index for stable output ordering.
    pairs.sort_by_key(|p| match p {
        MatchPair::Both(_, t) | MatchPair::OnlyTo(t) => (*t, 0),
        MatchPair::OnlyFrom(f) => (usize::MAX, *f),
    });
    pairs
}

fn natural_key(node: &AdfNode) -> Option<String> {
    if let Some(id) = &node.local_id {
        return Some(id.clone());
    }
    let attrs = node.attrs.as_ref()?;
    let key_attr: Option<&str> = match node.node_type.as_str() {
        "table" | "tableRow" | "tableCell" | "tableHeader" | "expand" | "nestedExpand" => {
            Some("localId")
        }
        "media" | "mention" => Some("id"),
        "inlineCard" | "blockCard" => Some("url"),
        _ => None,
    };
    let key_attr = key_attr?;
    attrs
        .get(key_attr)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Hash of everything a block says.
fn content_hash(node: &AdfNode) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    shape_of(node, &DiffOptions::default()).hash(&mut hasher);
    hasher.finish()
}

/// Hash of a block's node types and what it shows only.
fn text_hash(node: &AdfNode) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_node(node, &mut hasher);
    hasher.finish()
}

fn hash_node(node: &AdfNode, hasher: &mut impl Hasher) {
    node.node_type.hash(hasher);
    if let Some(t) = &node.text {
        t.hash(hasher);
    }
    shown_text(node).hash(hasher);
    if let Some(children) = &node.content {
        for c in children {
            hash_node(c, hasher);
        }
    }
}

// ── Per-node diff dispatch ──────────────────────────────────────────

/// The deltas between two paired blocks: what happened to the text, then what
/// happened besides.
fn diff_node(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Vec<NodeDelta> {
    let text_delta = match from.node_type.as_str() {
        "paragraph" | "blockquote" => diff_paragraph(from, to, opts),
        "codeBlock" => diff_code_block(from, to, opts),
        "table" => diff_table(from, to, opts),
        "bulletList" | "orderedList" | "taskList" => diff_list(from, to, opts),
        _ => diff_opaque(from, to, opts),
    };
    let (before, after) = (shape_of(from, opts), shape_of(to, opts));
    let changes = if before == after {
        Vec::new()
    } else if text_delta.is_none() {
        describe_changes(&before, &after)
    } else {
        match from.node_type.as_str() {
            "table" => table_formatting_changes(from, to, opts),
            "bulletList" | "orderedList" | "taskList" => list_formatting_changes(from, to, opts),
            _ => feature_changes(&before, &after),
        }
    };
    let formatting = (!changes.is_empty()).then(|| {
        NodeDelta::Formatting(FormattingDelta {
            node_type: to.node_type.clone(),
            text: extract_text(to, opts),
            changes,
        })
    });
    text_delta.into_iter().chain(formatting).collect()
}

fn diff_paragraph(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Option<NodeDelta> {
    let from_text = extract_text(from, opts);
    let to_text = extract_text(to, opts);
    if from_text == to_text {
        return None;
    }
    let (words_added, words_removed) = word_counts(&from_text, &to_text);
    Some(NodeDelta::Paragraph(ParagraphDelta {
        from_text,
        to_text,
        words_added,
        words_removed,
    }))
}

fn diff_code_block(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Option<NodeDelta> {
    let from_text = extract_text(from, opts);
    let to_text = extract_text(to, opts);
    if from_text == to_text {
        return None;
    }
    let language = code_language(from).or_else(|| code_language(to));
    Some(NodeDelta::CodeBlock(CodeBlockDelta {
        language,
        from_text,
        to_text,
    }))
}

fn code_language(node: &AdfNode) -> Option<String> {
    node.attrs
        .as_ref()?
        .get("language")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn diff_table(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Option<NodeDelta> {
    let from_rows = table_rows(from);
    let to_rows = table_rows(to);
    let row_count = from_rows.len().max(to_rows.len());
    let mut cells: Vec<CellDelta> = Vec::new();
    for r in 0..row_count {
        let from_cells = from_rows.get(r).map_or(&[][..], Vec::as_slice);
        let to_cells = to_rows.get(r).map_or(&[][..], Vec::as_slice);
        let col_count = from_cells.len().max(to_cells.len());
        for c in 0..col_count {
            let from_text = from_cells
                .get(c)
                .map(|n| extract_text(n, opts))
                .unwrap_or_default();
            let to_text = to_cells
                .get(c)
                .map(|n| extract_text(n, opts))
                .unwrap_or_default();
            if from_text != to_text {
                cells.push(CellDelta {
                    row: r,
                    col: c,
                    from_text,
                    to_text,
                });
            }
        }
    }
    if cells.is_empty() {
        None
    } else {
        Some(NodeDelta::Table(TableDelta { cells }))
    }
}

fn table_rows(node: &AdfNode) -> Vec<Vec<&AdfNode>> {
    let mut rows: Vec<Vec<&AdfNode>> = Vec::new();
    if let Some(children) = &node.content {
        for row in children {
            if row.node_type == "tableRow" {
                let mut cells: Vec<&AdfNode> = Vec::new();
                if let Some(row_children) = &row.content {
                    for cell in row_children {
                        if cell.node_type == "tableCell" || cell.node_type == "tableHeader" {
                            cells.push(cell);
                        }
                    }
                }
                rows.push(cells);
            }
        }
    }
    rows
}

fn diff_list(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Option<NodeDelta> {
    let mut from_remaining = list_items(from, opts);
    let mut to_remaining = list_items(to, opts);
    let mut delta = ListDelta::default();

    // Pair identical items by content first.
    from_remaining.retain(|f| {
        if let Some(pos) = to_remaining.iter().position(|t| t == f) {
            to_remaining.remove(pos);
            false
        } else {
            true
        }
    });

    // Pair the rest by position as "modified".
    let pair_count = from_remaining.len().min(to_remaining.len());
    for i in 0..pair_count {
        delta
            .items_modified
            .push((from_remaining[i].clone(), to_remaining[i].clone()));
    }
    delta
        .items_removed
        .extend(from_remaining.iter().skip(pair_count).cloned());
    delta
        .items_added
        .extend(to_remaining.iter().skip(pair_count).cloned());

    if delta.items_added.is_empty()
        && delta.items_removed.is_empty()
        && delta.items_modified.is_empty()
    {
        None
    } else {
        Some(NodeDelta::List(delta))
    }
}

fn list_items(node: &AdfNode, opts: &DiffOptions) -> Vec<String> {
    node.content
        .as_ref()
        .map(|children| {
            children
                .iter()
                .map(|item| extract_text(item, opts))
                .collect()
        })
        .unwrap_or_default()
}

fn diff_opaque(from: &AdfNode, to: &AdfNode, opts: &DiffOptions) -> Option<NodeDelta> {
    let from_text = extract_text(from, opts);
    let to_text = extract_text(to, opts);
    if from_text == to_text {
        return None;
    }
    Some(NodeDelta::Opaque(OpaqueDelta {
        node_type: from.node_type.clone(),
        from_summary: from_text,
        to_summary: to_text,
    }))
}

// ── Snapshot helpers (for added/removed blocks) ─────────────────────

fn snapshot_node(node: &AdfNode, opts: &DiffOptions) -> NodeSnapshot {
    NodeSnapshot {
        node_type: node.node_type.clone(),
        text: extract_text(node, opts),
    }
}

/// The blocks of a section that exists on one side only, each as `delta`
/// (added or removed).
fn snapshot_blocks(blocks: &[AdfNode], delta: fn(NodeSnapshot) -> NodeDelta) -> Vec<NodeDelta> {
    // Snapshots use no normalization — we just want plain text.
    let opts = DiffOptions::default();
    blocks
        .iter()
        .map(|n| delta(snapshot_node(n, &opts)))
        .collect()
}

// ── Word-counting helper using `similar` ────────────────────────────

fn word_counts(from: &str, to: &str) -> (u32, u32) {
    let diff = TextDiff::from_words(from, to);
    let mut added: u32 = 0;
    let mut removed: u32 = 0;
    for change in diff.iter_all_changes() {
        let val = change.value();
        if val.trim().is_empty() {
            continue;
        }
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

// ── Stats accumulation ───────────────────────────────────────────────

/// Totals the changes of `sections`.
pub(crate) fn aggregate_stats(sections: &[SectionDiff]) -> DiffStats {
    let mut stats = DiffStats::default();
    for section in sections {
        match section.change {
            ChangeKind::Added => stats.sections_added += 1,
            ChangeKind::Removed => stats.sections_removed += 1,
            ChangeKind::Modified => stats.sections_modified += 1,
            ChangeKind::Moved => stats.sections_moved += 1,
            ChangeKind::Unchanged => {}
        }
        for delta in &section.deltas {
            accumulate_delta(&mut stats, delta);
        }
    }
    stats
}

fn accumulate_delta(stats: &mut DiffStats, delta: &NodeDelta) {
    match delta {
        NodeDelta::Paragraph(p) => {
            stats.paragraphs_modified += 1;
            count_text(stats, &p.from_text, &p.to_text);
        }
        NodeDelta::CodeBlock(c) => count_text(stats, &c.from_text, &c.to_text),
        NodeDelta::Table(t) => {
            stats.tables_modified += 1;
            for cell in &t.cells {
                count_text(stats, &cell.from_text, &cell.to_text);
            }
        }
        NodeDelta::List(l) => {
            for item in &l.items_added {
                count_text(stats, "", item);
            }
            for item in &l.items_removed {
                count_text(stats, item, "");
            }
            for (from, to) in &l.items_modified {
                count_text(stats, from, to);
            }
        }
        NodeDelta::Added(s) => count_text(stats, "", &s.text),
        NodeDelta::Removed(s) => count_text(stats, &s.text, ""),
        NodeDelta::Opaque(o) => count_text(stats, &o.from_summary, &o.to_summary),
        NodeDelta::Formatting(_) => stats.blocks_reformatted += 1,
    }
}

/// Adds the characters and words that turning `from` into `to` adds and
/// removes.
fn count_text(stats: &mut DiffStats, from: &str, to: &str) {
    let (chars_added, chars_removed) = char_counts(from, to);
    stats.chars_added += chars_added;
    stats.chars_removed += chars_removed;
    let (words_added, words_removed) = word_counts(from, to);
    stats.words_added += words_added;
    stats.words_removed += words_removed;
}

fn char_counts(from: &str, to: &str) -> (u32, u32) {
    let diff = TextDiff::from_chars(from, to);
    let mut added: u32 = 0;
    let mut removed: u32 = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::AdfMark;
    use serde_json::json;

    fn doc(content: Vec<AdfNode>) -> AdfDocument {
        AdfDocument {
            version: 1,
            doc_type: "doc".to_string(),
            content,
        }
    }

    fn p(text: &str) -> AdfNode {
        AdfNode::paragraph(vec![AdfNode::text(text)])
    }

    fn h(level: u8, text: &str) -> AdfNode {
        AdfNode::heading(level, vec![AdfNode::text(text)])
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Background"), "background");
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("Foo, Bar & Baz!"), "foo-bar-baz");
        assert_eq!(slugify("   spaced   "), "spaced");
        assert_eq!(slugify("!!!"), "section");
    }

    #[test]
    fn section_path_includes_occurrence_for_collisions() {
        assert_eq!(section_path(2, "background", 1), "/h2#background");
        assert_eq!(section_path(2, "background", 2), "/h2#background-2");
    }

    #[test]
    fn split_into_sections_groups_by_heading() {
        let document = doc(vec![
            p("preamble"),
            h(2, "Background"),
            p("paragraph A"),
            h(2, "Architecture"),
            p("paragraph B"),
        ]);
        let sections = split_into_sections(&document.content, &DiffOptions::default());
        assert_eq!(sections.len(), 3);
        assert!(sections[0].path.is_empty());
        assert_eq!(sections[1].path, "/h2#background");
        assert_eq!(sections[2].path, "/h2#architecture");
    }

    #[test]
    fn duplicate_heading_gets_occurrence_suffix() {
        let document = doc(vec![h(2, "Notes"), p("a"), h(2, "Notes"), p("b")]);
        let sections = split_into_sections(&document.content, &DiffOptions::default());
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].path, "/h2#notes");
        assert_eq!(sections[1].path, "/h2#notes-2");
    }

    #[test]
    fn diff_paragraph_text_change_classifies_section_modified() {
        let from = doc(vec![h(2, "Background"), p("We use database version 12.")]);
        let to = doc(vec![h(2, "Background"), p("We use database version 14.")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.sections.len(), 1);
        assert_eq!(d.sections[0].change, ChangeKind::Modified);
        assert_eq!(d.stats.sections_modified, 1);
        assert_eq!(d.stats.paragraphs_modified, 1);
        assert!(d.stats.words_added > 0 || d.stats.words_removed > 0);
        match &d.sections[0].deltas[0] {
            NodeDelta::Paragraph(p) => {
                assert!(p.from_text.contains("12"));
                assert!(p.to_text.contains("14"));
            }
            other => panic!("expected paragraph delta, got {other:?}"),
        }
    }

    #[test]
    fn added_section_classified() {
        let from = doc(vec![h(2, "A"), p("a")]);
        let to = doc(vec![h(2, "A"), p("a"), h(2, "B"), p("b")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.stats.sections_added, 1);
        assert_eq!(d.stats.sections_removed, 0);
        let added = d
            .sections
            .iter()
            .find(|s| s.path == "/h2#b")
            .expect("section B should appear");
        assert_eq!(added.change, ChangeKind::Added);
    }

    #[test]
    fn removed_section_classified() {
        let from = doc(vec![h(2, "A"), p("a"), h(2, "B"), p("b")]);
        let to = doc(vec![h(2, "A"), p("a")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.stats.sections_removed, 1);
        let removed = d
            .sections
            .iter()
            .find(|s| s.path == "/h2#b")
            .expect("section B should appear");
        assert_eq!(removed.change, ChangeKind::Removed);
    }

    #[test]
    fn moved_section_classified() {
        let from = doc(vec![h(2, "A"), p("a"), h(2, "B"), p("b")]);
        let to = doc(vec![h(2, "B"), p("b"), h(2, "A"), p("a")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.stats.sections_moved, 2);
        for s in &d.sections {
            assert_eq!(s.change, ChangeKind::Moved);
        }
    }

    /// A document of one section per name, each with its own body.
    fn sections_named(names: &[&str]) -> AdfDocument {
        doc(names
            .iter()
            .flat_map(|name| [h(2, name), p(&format!("body of {name}"))])
            .collect())
    }

    /// The headings of the sections `compare` calls moved.
    fn moved_headings(from: &AdfDocument, to: &AdfDocument) -> Vec<String> {
        let diff = diff_documents(from, to, &DiffOptions::default());
        let moved: Vec<String> = diff
            .sections
            .iter()
            .filter(|s| s.change == ChangeKind::Moved)
            .map(|s| s.heading.clone())
            .collect();
        assert_eq!(diff.stats.sections_moved as usize, moved.len());
        moved
    }

    #[test]
    fn sections_shifted_by_an_addition_or_removal_have_not_moved() {
        let base = sections_named(&["A", "B", "C"]);
        for other in [
            sections_named(&["New", "A", "B", "C"]),
            sections_named(&["A", "New", "B", "C"]),
            sections_named(&["B", "C"]),
            sections_named(&["A", "C"]),
            sections_named(&["New", "C"]),
        ] {
            assert!(moved_headings(&base, &other).is_empty());
            assert!(moved_headings(&other, &base).is_empty());
        }
        // A preamble pushes every section along too.
        let mut preamble = base.clone();
        preamble.content.insert(0, p("before the first heading"));
        assert!(moved_headings(&base, &preamble).is_empty());
        assert!(moved_headings(&preamble, &base).is_empty());
    }

    #[test]
    fn only_the_section_moved_past_the_others_has_moved() {
        let base = sections_named(&["A", "B", "C", "D"]);
        for (order, moved) in [
            (["D", "A", "B", "C"], "D"),
            (["B", "C", "D", "A"], "A"),
            (["A", "C", "D", "B"], "B"),
        ] {
            assert_eq!(moved_headings(&base, &sections_named(&order)), [moved]);
        }
    }

    #[test]
    fn a_swap_moves_both_sections_and_leaves_the_rest() {
        let base = sections_named(&["A", "B", "C", "D"]);
        let swapped = sections_named(&["B", "A", "C", "D"]);
        assert_eq!(moved_headings(&base, &swapped), ["B", "A"]);
    }

    #[test]
    fn a_move_is_still_found_among_additions_and_removals() {
        let from = sections_named(&["A", "Old", "B", "C"]);
        let to = sections_named(&["New", "C", "A", "B"]);
        assert_eq!(moved_headings(&from, &to), ["C"]);
    }

    #[test]
    fn moved_sections_of_nothing_and_of_a_reversal() {
        assert!(moved_sections(&[]).is_empty());
        assert!(moved_sections(&[3]).is_empty());
        assert!(moved_sections(&[0, 2, 5]).is_empty());
        assert_eq!(moved_sections(&[2, 1, 0]), HashSet::from([0, 1, 2]));
    }

    /// A document of `(title, body)` sections.
    fn titled(sections: &[(&str, &str)]) -> AdfDocument {
        doc(sections
            .iter()
            .flat_map(|(title, body)| [h(2, title), p(body)])
            .collect())
    }

    /// Each section's path and change.
    fn changes(from: &AdfDocument, to: &AdfDocument) -> Vec<(String, ChangeKind)> {
        diff_documents(from, to, &DiffOptions::default())
            .sections
            .into_iter()
            .map(|s| (s.path, s.change))
            .collect()
    }

    fn change(path: &str, kind: ChangeKind) -> (String, ChangeKind) {
        (path.to_string(), kind)
    }

    #[test]
    fn removing_one_of_a_repeated_title_leaves_the_others_alone() {
        let from = titled(&[("Notes", "first"), ("Other", "o"), ("Notes", "second")]);
        let to = titled(&[("Other", "o"), ("Notes", "second")]);
        assert_eq!(
            changes(&from, &to),
            [
                change("/h2#other", ChangeKind::Unchanged),
                change("/h2#notes", ChangeKind::Unchanged),
                // The removed section's path is now the remaining one's.
                change("/h2#notes-2", ChangeKind::Removed),
            ]
        );
        assert_eq!(
            changes(&to, &from),
            [
                change("/h2#notes", ChangeKind::Added),
                change("/h2#other", ChangeKind::Unchanged),
                change("/h2#notes-2", ChangeKind::Unchanged),
            ]
        );
    }

    #[test]
    fn repeated_titles_are_paired_by_text_before_order() {
        let from = titled(&[("Notes", "gone"), ("Notes", "kept"), ("Notes", "old")]);
        let mut to = titled(&[("Notes", "kept"), ("Notes", "new")]);
        // The kept section is also reformatted, so only its text still matches.
        to.content[1] = AdfNode::paragraph(vec![AdfNode::text_with_marks(
            "kept",
            vec![AdfMark::strong()],
        )]);
        let diff = diff_documents(&from, &to, &DiffOptions::default());
        let found: Vec<_> = diff
            .sections
            .iter()
            .map(|s| (s.path.as_str(), s.change))
            .collect();
        assert_eq!(
            found,
            [
                ("/h2#notes", ChangeKind::Modified),
                ("/h2#notes-2", ChangeKind::Modified),
                ("/h2#notes-3", ChangeKind::Removed),
            ]
        );
        assert_eq!(diff.stats.blocks_reformatted, 1);
        assert_eq!(diff.sections[1].deltas.len(), 1, "{:?}", diff.sections[1]);
        assert!(
            matches!(&diff.sections[2].deltas[..], [NodeDelta::Removed(s)] if s.text == "old"),
            "{:?}",
            diff.sections[2]
        );
    }

    #[test]
    fn a_title_that_looks_numbered_does_not_share_a_path() {
        let same = titled(&[("Notes", "a"), ("Notes", "b"), ("Notes 2", "c")]);
        assert_eq!(
            changes(&same, &same),
            [
                change("/h2#notes", ChangeKind::Unchanged),
                change("/h2#notes-2", ChangeKind::Unchanged),
                change("/h2#notes-2-2", ChangeKind::Unchanged),
            ]
        );
    }

    #[test]
    fn unchanged_when_documents_identical() {
        let from = doc(vec![h(2, "A"), p("a"), h(2, "B"), p("b")]);
        let to = from.clone();
        let d = diff_documents(&from, &to, &DiffOptions::default());
        for s in &d.sections {
            assert_eq!(s.change, ChangeKind::Unchanged);
        }
        assert_eq!(d.stats.sections_modified, 0);
        assert_eq!(d.stats.sections_added, 0);
        assert_eq!(d.stats.sections_removed, 0);
    }

    #[test]
    fn whitespace_normalization_suppresses_trivial_diff() {
        let from = doc(vec![h(2, "A"), p("hello world")]);
        let to = doc(vec![h(2, "A"), p("hello   world")]);
        let opts = DiffOptions {
            ignore_whitespace: true,
        };
        let d = diff_documents(&from, &to, &opts);
        assert_eq!(d.sections[0].change, ChangeKind::Unchanged);
    }

    #[test]
    fn whitespace_normalization_off_keeps_diff() {
        let from = doc(vec![h(2, "A"), p("hello world")]);
        let to = doc(vec![h(2, "A"), p("hello   world")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.sections[0].change, ChangeKind::Modified);
    }

    #[test]
    fn code_block_diff_emits_delta() {
        let from = doc(vec![
            h(2, "Code"),
            AdfNode::code_block(Some("rust"), "fn a() {}"),
        ]);
        let to = doc(vec![
            h(2, "Code"),
            AdfNode::code_block(Some("rust"), "fn a() { 1 }"),
        ]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        match &d.sections[0].deltas[0] {
            NodeDelta::CodeBlock(c) => {
                assert_eq!(c.language.as_deref(), Some("rust"));
                assert!(c.to_text.contains('1'));
            }
            other => panic!("expected code block delta, got {other:?}"),
        }
    }

    #[test]
    fn table_cell_edit_emits_cell_delta() {
        let from_table = AdfNode::table(vec![AdfNode::table_row(vec![
            AdfNode::table_cell(vec![p("alpha")]),
            AdfNode::table_cell(vec![p("beta")]),
        ])]);
        let to_table = AdfNode::table(vec![AdfNode::table_row(vec![
            AdfNode::table_cell(vec![p("alpha")]),
            AdfNode::table_cell(vec![p("BETA")]),
        ])]);
        let from = doc(vec![h(2, "T"), from_table]);
        let to = doc(vec![h(2, "T"), to_table]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.stats.tables_modified, 1);
        match &d.sections[0].deltas[0] {
            NodeDelta::Table(t) => {
                assert_eq!(t.cells.len(), 1);
                assert_eq!(t.cells[0].row, 0);
                assert_eq!(t.cells[0].col, 1);
                assert_eq!(t.cells[0].from_text, "beta");
                assert_eq!(t.cells[0].to_text, "BETA");
            }
            other => panic!("expected table delta, got {other:?}"),
        }
    }

    #[test]
    fn list_item_add_remove_emits_list_delta() {
        let from = doc(vec![
            h(2, "L"),
            AdfNode::bullet_list(vec![
                AdfNode::list_item(vec![p("one")]),
                AdfNode::list_item(vec![p("two")]),
            ]),
        ]);
        let to = doc(vec![
            h(2, "L"),
            AdfNode::bullet_list(vec![
                AdfNode::list_item(vec![p("one")]),
                AdfNode::list_item(vec![p("three")]),
            ]),
        ]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        match &d.sections[0].deltas[0] {
            NodeDelta::List(l) => {
                // The matcher pairs the unchanged "one" first, then the
                // residual "two"/"three" become a modified pair.
                assert_eq!(l.items_modified.len(), 1);
                assert_eq!(l.items_modified[0].0, "two");
                assert_eq!(l.items_modified[0].1, "three");
            }
            other => panic!("expected list delta, got {other:?}"),
        }
    }

    #[test]
    fn natural_key_localid_pairs_moved_table_row() {
        let make_row = |local_id: &str, text: &str| AdfNode {
            node_type: "tableRow".to_string(),
            attrs: Some(json!({"localId": local_id})),
            content: Some(vec![AdfNode::table_cell(vec![p(text)])]),
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let from = vec![make_row("r1", "alpha"), make_row("r2", "beta")];
        let to = vec![make_row("r2", "beta"), make_row("r1", "ALPHA")];
        let pairs = match_nodes(&from, &to);
        // Both rows pair via natural-key, even though one was edited.
        let both = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::Both(_, _)))
            .count();
        assert_eq!(both, 2);
    }

    #[test]
    fn content_hash_pairs_moved_paragraph_without_localid() {
        let from = vec![p("alpha"), p("beta")];
        let to = vec![p("beta"), p("alpha")];
        let pairs = match_nodes(&from, &to);
        // Both paragraphs pair via content hash (tier 2).
        let both = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::Both(_, _)))
            .count();
        assert_eq!(both, 2);
    }

    #[test]
    fn position_pairs_residual_when_types_match() {
        let from = vec![p("one"), p("two")];
        let to = vec![p("uno"), p("dos")];
        // Neither hashes match, so both pair positionally.
        let pairs = match_nodes(&from, &to);
        let both = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::Both(_, _)))
            .count();
        assert_eq!(both, 2);
    }

    #[test]
    fn opaque_delta_fallback() {
        let from_panel = AdfNode {
            node_type: "panel".to_string(),
            attrs: Some(json!({"panelType": "info"})),
            content: Some(vec![p("note A")]),
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let to_panel = AdfNode {
            node_type: "panel".to_string(),
            attrs: Some(json!({"panelType": "info"})),
            content: Some(vec![p("note B")]),
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let from = doc(vec![h(2, "P"), from_panel]);
        let to = doc(vec![h(2, "P"), to_panel]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        match &d.sections[0].deltas[0] {
            NodeDelta::Opaque(o) => assert_eq!(o.node_type, "panel"),
            other => panic!("expected opaque delta, got {other:?}"),
        }
    }

    #[test]
    fn preamble_diff_works_without_heading() {
        let from = doc(vec![p("intro old")]);
        let to = doc(vec![p("intro new")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.sections.len(), 1);
        assert_eq!(d.sections[0].path, "");
        assert_eq!(d.sections[0].change, ChangeKind::Modified);
    }

    #[test]
    fn empty_documents_produce_empty_diff() {
        let from = doc(vec![]);
        let to = doc(vec![]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.sections.len(), 0);
        assert_eq!(d.stats, DiffStats::default());
    }

    #[test]
    fn heading_with_no_text_uses_section_slug() {
        let from = doc(vec![AdfNode::heading(2, vec![]), p("a")]);
        let to = doc(vec![AdfNode::heading(2, vec![]), p("b")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert_eq!(d.sections.len(), 1);
        assert_eq!(d.sections[0].path, "/h2#section");
    }

    // ── Three-tier matcher edge cases ─────────────────────────────

    #[test]
    fn match_nodes_residual_more_from_emits_only_from() {
        // Three from-only paragraphs; no to nodes — every block becomes OnlyFrom.
        let from = vec![p("a"), p("b"), p("c")];
        let to: Vec<AdfNode> = Vec::new();
        let pairs = match_nodes(&from, &to);
        assert_eq!(pairs.len(), 3);
        assert!(pairs.iter().all(|p| matches!(p, MatchPair::OnlyFrom(_))));
    }

    #[test]
    fn match_nodes_residual_more_to_emits_only_to() {
        let from: Vec<AdfNode> = Vec::new();
        let to = vec![p("a"), p("b"), p("c")];
        let pairs = match_nodes(&from, &to);
        assert_eq!(pairs.len(), 3);
        assert!(pairs.iter().all(|p| matches!(p, MatchPair::OnlyTo(_))));
    }

    #[test]
    fn match_nodes_type_mismatch_in_residual() {
        // Different node types at the same position force tier 3 to drop
        // one side rather than pair across types. With from=[paragraph,
        // codeBlock] and to=[codeBlock, paragraph]:
        //   fi=0 (para) vs ti=0 (code) — type mismatch → OnlyFrom(0)
        //   fi=1 (code) vs ti=0 (code) — match → Both(1, 0)
        //   leftover ti=1 (para) → OnlyTo(1)
        let from = vec![p("alpha"), AdfNode::code_block(None, "old code")];
        let to = vec![AdfNode::code_block(None, "new code"), p("beta")];
        let pairs = match_nodes(&from, &to);
        let both = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::Both(_, _)))
            .count();
        let only_from = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::OnlyFrom(_)))
            .count();
        let only_to = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::OnlyTo(_)))
            .count();
        // One typed pair plus one drop on each side — exercises the
        // type-mismatch branch of the residual loop.
        assert_eq!(both, 1);
        assert_eq!(only_from, 1);
        assert_eq!(only_to, 1);
    }

    #[test]
    fn match_nodes_type_mismatch_drops_to_when_to_index_smaller() {
        // Force the `else` branch of the type-mismatch heuristic where
        // `from_residual[fi] > to_residual[ti]` — tier 1 pairs nothing,
        // and the type mismatch sits with from-residual indices ahead of
        // to-residual indices. Construct: from = [code, code], to = [para, code].
        //   tier 2/3: from[0]=code matches from-residual[0]=0; to[1]=code
        //   gives the to-residual=[0,1], from-residual=[0,1]
        //
        // Instead, use natural keys to "anchor" early indices on one side:
        // from = [keyed-table, code], to = [para, keyed-table, code]
        //   tier 1 pairs from[0]<->to[1] → from_residual=[1], to_residual=[0,2]
        //   fi=0 (from[1]=code), ti=0 (to[0]=para): mismatch
        //     to_residual[0]=0 < from_residual[0]=1 → OnlyTo branch fires
        let make_keyed_table = |key: &str| AdfNode {
            node_type: "table".to_string(),
            attrs: Some(serde_json::json!({"localId": key})),
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let from = vec![make_keyed_table("t1"), AdfNode::code_block(None, "code")];
        let to = vec![
            p("orphan-para"),
            make_keyed_table("t1"),
            AdfNode::code_block(None, "code"),
        ];
        let pairs = match_nodes(&from, &to);
        let only_to = pairs
            .iter()
            .filter(|p| matches!(p, MatchPair::OnlyTo(_)))
            .count();
        assert!(only_to >= 1, "expected at least one OnlyTo, got {pairs:?}");
    }

    #[test]
    fn diff_blocks_emits_only_from_and_only_to_deltas() {
        // Force OnlyFrom (a block exists in from but not in to) and OnlyTo
        // (a block exists in to but not in from) by giving each side only
        // one block of an unmatched type.
        let from = vec![p("only-from")];
        let to = vec![AdfNode::code_block(None, "only-to")];
        let deltas = diff_blocks(&from, &to, &DiffOptions::default());
        let has_removed = deltas.iter().any(|d| matches!(d, NodeDelta::Removed(_)));
        let has_added = deltas.iter().any(|d| matches!(d, NodeDelta::Added(_)));
        assert!(has_removed && has_added, "got {deltas:?}");
    }

    // ── Per-block diff "no change" returns None ───────────────────

    #[test]
    fn diff_code_block_returns_none_when_text_matches() {
        let from = AdfNode::code_block(Some("rust"), "fn a() {}");
        let to = AdfNode::code_block(Some("rust"), "fn a() {}");
        assert!(diff_code_block(&from, &to, &DiffOptions::default()).is_none());
    }

    #[test]
    fn diff_table_returns_none_when_no_cells_changed() {
        let make_t = || {
            AdfNode::table(vec![AdfNode::table_row(vec![
                AdfNode::table_cell(vec![p("a")]),
                AdfNode::table_cell(vec![p("b")]),
            ])])
        };
        assert!(diff_table(&make_t(), &make_t(), &DiffOptions::default()).is_none());
    }

    #[test]
    fn diff_list_returns_none_when_items_match() {
        let make_l = || {
            AdfNode::bullet_list(vec![
                AdfNode::list_item(vec![p("one")]),
                AdfNode::list_item(vec![p("two")]),
            ])
        };
        assert!(diff_list(&make_l(), &make_l(), &DiffOptions::default()).is_none());
    }

    #[test]
    fn diff_opaque_returns_none_when_identical() {
        let panel = AdfNode {
            node_type: "panel".to_string(),
            attrs: Some(serde_json::json!({"panelType": "info"})),
            content: Some(vec![p("note")]),
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(diff_opaque(&panel, &panel, &DiffOptions::default()).is_none());
    }

    // ── Table edge cases ──────────────────────────────────────────

    #[test]
    fn diff_table_with_unequal_row_counts() {
        let from = AdfNode::table(vec![AdfNode::table_row(vec![AdfNode::table_cell(vec![
            p("a"),
        ])])]);
        let to = AdfNode::table(vec![
            AdfNode::table_row(vec![AdfNode::table_cell(vec![p("a")])]),
            AdfNode::table_row(vec![AdfNode::table_cell(vec![p("b")])]),
        ]);
        let delta = diff_table(&from, &to, &DiffOptions::default()).unwrap();
        if let NodeDelta::Table(t) = delta {
            assert!(t.cells.iter().any(|c| c.row == 1));
        } else {
            panic!("expected table delta");
        }
    }

    #[test]
    fn diff_table_with_table_header_cells() {
        // table_rows accepts both tableCell and tableHeader.
        let from = AdfNode::table(vec![AdfNode::table_row(vec![AdfNode::table_header(vec![
            p("h1"),
        ])])]);
        let to = AdfNode::table(vec![AdfNode::table_row(vec![AdfNode::table_header(vec![
            p("h2"),
        ])])]);
        let delta = diff_table(&from, &to, &DiffOptions::default()).unwrap();
        if let NodeDelta::Table(t) = delta {
            assert_eq!(t.cells.len(), 1);
        } else {
            panic!("expected table delta");
        }
    }

    // ── snapshot_blocks ───────────────────────────────────────────

    #[test]
    fn snapshot_blocks_renders_each_block_as_added_delta() {
        let blocks = vec![p("alpha"), p("beta")];
        let snaps = snapshot_blocks(&blocks, NodeDelta::Added);
        assert_eq!(snaps.len(), 2);
        for s in snaps {
            assert!(matches!(s, NodeDelta::Added(_)));
        }
    }

    // ── Changes the text does not show (issue 25) ─────────────────

    fn node(value: serde_json::Value) -> AdfNode {
        serde_json::from_value(value).unwrap()
    }

    fn paragraph(content: serde_json::Value) -> AdfNode {
        node(json!({"type": "paragraph", "content": content}))
    }

    /// The change descriptions of the one formatting delta between two blocks
    /// that have the same text.
    fn reformatting(from: AdfNode, to: AdfNode) -> Vec<String> {
        let diff = diff_documents(
            &doc(vec![from]),
            &doc(vec![to]),
            &DiffOptions {
                ignore_whitespace: true,
            },
        );
        assert_eq!(diff.sections[0].change, ChangeKind::Modified);
        assert_eq!(diff.stats.sections_modified, 1);
        assert_eq!(diff.stats.blocks_reformatted, 1);
        assert_eq!((diff.stats.chars_added, diff.stats.chars_removed), (0, 0));
        match diff.sections[0].deltas.as_slice() {
            [NodeDelta::Formatting(f)] => f.changes.clone(),
            other => panic!("expected one formatting delta, got {other:?}"),
        }
    }

    #[test]
    fn changed_link_url_and_mark_are_reported() {
        let linked = |href: &str| {
            paragraph(json!([{"type": "text", "text": "docs", "marks": [
                {"type": "link", "attrs": {"href": href}}
            ]}]))
        };
        assert_eq!(
            reformatting(linked("https://a.test"), linked("https://b.test")),
            [
                r#"link(href="https://a.test") removed from "docs""#,
                r#"link(href="https://b.test") added to "docs""#,
            ]
        );

        let plain = paragraph(json!([{"type": "text", "text": "some plain words"}]));
        let bold = paragraph(json!([
            {"type": "text", "text": "some "},
            {"type": "text", "text": "plain", "marks": [{"type": "strong"}]},
            {"type": "text", "text": " words"}
        ]));
        assert_eq!(reformatting(plain, bold), [r#"strong added to "plain""#]);
    }

    #[test]
    fn changed_attributes_are_reported() {
        let panel = |kind: &str| {
            node(json!({"type": "panel", "attrs": {"panelType": kind},
                        "content": [{"type": "paragraph",
                                     "content": [{"type": "text", "text": "x"}]}]}))
        };
        assert_eq!(
            reformatting(panel("info"), panel("warning")),
            [r#"panel panelType: "info" → "warning""#]
        );

        let status = |color: &str| {
            paragraph(json!([{"type": "status", "attrs": {"text": "OPEN", "color": color}}]))
        };
        assert_eq!(
            reformatting(status("neutral"), status("green")),
            [r#"status color: "neutral" → "green""#]
        );

        let task = |state: &str| {
            node(json!({"type": "taskList", "content": [
                {"type": "taskItem", "attrs": {"state": state},
                 "content": [{"type": "text", "text": "task"}]}
            ]}))
        };
        assert_eq!(
            reformatting(task("TODO"), task("DONE")),
            [r#"taskItem state: "TODO" → "DONE""#]
        );

        let toc = |level: &str| {
            node(json!({"type": "extension", "attrs": {
                "extensionKey": "toc",
                "parameters": {"macroParams": {"maxLevel": {"value": level}}}
            }}))
        };
        assert_eq!(
            reformatting(toc("2"), toc("3")),
            [r#"extension parameters.macroParams.maxLevel.value: "2" → "3""#]
        );
    }

    #[test]
    fn reordered_blocks_and_items_are_reported() {
        let diff = diff_documents(
            &doc(vec![p("one"), p("two")]),
            &doc(vec![p("two"), p("one")]),
            &DiffOptions::default(),
        );
        assert_eq!(diff.sections[0].change, ChangeKind::Modified);

        let list = |items: [&str; 2]| {
            AdfNode::bullet_list(
                items
                    .iter()
                    .map(|item| AdfNode::list_item(vec![p(item)]))
                    .collect(),
            )
        };
        assert_eq!(
            reformatting(list(["a", "b"]), list(["b", "a"])),
            ["bulletList: children reordered"]
        );
    }

    #[test]
    fn local_ids_and_run_splits_are_not_changes() {
        let from = paragraph(json!([{"type": "text", "text": "one two"}]));
        let to = node(json!({
            "type": "paragraph",
            "attrs": {"localId": "abc"},
            "content": [{"type": "text", "text": "one "}, {"type": "text", "text": "two"}]
        }));
        for ignore_whitespace in [true, false] {
            let diff = diff_documents(
                &doc(vec![from.clone()]),
                &doc(vec![to.clone()]),
                &DiffOptions { ignore_whitespace },
            );
            assert_eq!(diff.sections[0].change, ChangeKind::Unchanged);
        }
    }

    /// Confluence rewrites these on saves that leave the macro alone.
    #[test]
    fn macro_identifiers_assigned_by_confluence_are_not_changes() {
        let toc = |macro_id: &str, parent: Option<&str>| {
            let mut value = json!({"type": "extension", "attrs": {
                "extensionKey": "toc",
                "parameters": {
                    "macroMetadata": {"macroId": {"value": macro_id}},
                    "macroParams": {"maxLevel": {"value": "2"}}
                }
            }});
            if let Some(parent) = parent {
                value["attrs"]["parameters"]["macroParams"]["_parentId"] = json!({"value": parent});
            }
            node(value)
        };
        let diff = diff_documents(
            &doc(vec![toc("one", Some("1"))]),
            &doc(vec![toc("two", None)]),
            &DiffOptions::default(),
        );
        assert_eq!(diff.sections[0].change, ChangeKind::Unchanged);
    }

    // ── Attributes of a stored version (rust-works/jiraiya#491) ───

    fn adf(value: serde_json::Value) -> AdfDocument {
        serde_json::from_value(value).unwrap()
    }

    /// Confluence adds `__...` attributes, and `_parentId`, to the body of a
    /// stored version, so an older version compared with the current one
    /// differs only in them, in either order.
    #[test]
    fn attributes_only_a_stored_version_has_are_not_changes() {
        use crate::test_support::{current_version_adf, stored_version_adf};
        let stored = adf(stored_version_adf("Some text."));
        let current = adf(current_version_adf("Some text."));
        for (from, to) in [(&stored, &current), (&current, &stored)] {
            let diff = diff_documents(from, to, &DiffOptions::default());
            assert_eq!(diff.stats, DiffStats::default());
            assert!(diff
                .sections
                .iter()
                .all(|s| s.change == ChangeKind::Unchanged && s.deltas.is_empty()));
        }
    }

    /// Only the edit is reported between a stored version and the current one.
    #[test]
    fn an_edit_since_a_stored_version_is_all_that_is_reported() {
        use crate::test_support::{current_version_adf, stored_version_adf};
        let diff = diff_documents(
            &adf(stored_version_adf("Some text.")),
            &adf(current_version_adf("Some revised text.")),
            &DiffOptions::default(),
        );
        assert_eq!(diff.stats.blocks_reformatted, 0);
        assert_eq!(diff.stats.paragraphs_modified, 1);
        assert_eq!(diff.stats.sections_modified, 1);
        let changes: Vec<_> = diff
            .sections
            .iter()
            .map(|s| (s.path.as_str(), s.change))
            .collect();
        assert_eq!(
            changes,
            [
                ("/h1#overview", ChangeKind::Unchanged),
                ("/h1#details", ChangeKind::Modified)
            ]
        );
        assert!(matches!(
            diff.sections[1].deltas.as_slice(),
            [NodeDelta::Paragraph(_)]
        ));
    }

    /// An attribute a reader sees is still a change beside those Confluence adds.
    #[test]
    fn visible_attributes_beside_those_confluence_adds_are_changes() {
        use crate::test_support::{current_version_adf, stored_version_adf};
        type Edit = fn(&mut serde_json::Value);
        let edits: [(Edit, &str); 4] = [
            (
                |body| {
                    body["content"][6]["content"][1]["marks"][0]["attrs"]["href"] =
                        json!("https://example.atlassian.net/wiki/spaces/SPACE/pages/654321");
                },
                "link(href=",
            ),
            (
                |body| body["content"][2]["content"][0]["attrs"]["width"] = json!(16),
                "media width: 8 → 16",
            ),
            (
                |body| {
                    body["content"][3]["attrs"]["parameters"]["macroParams"]["maxLevel"] =
                        json!({"value": "3"});
                },
                "extension parameters.macroParams.maxLevel.value: \"2\" → \"3\"",
            ),
            (
                |body| {
                    body["content"][1]["content"][1]["marks"][0]["attrs"]["href"] =
                        json!("https://example.com/other");
                },
                "link(href=",
            ),
        ];
        for (edit, expected) in edits {
            let mut current = current_version_adf("Some text.");
            edit(&mut current);
            let diff = diff_documents(
                &adf(stored_version_adf("Some text.")),
                &adf(current),
                &DiffOptions::default(),
            );
            assert_eq!(diff.stats.blocks_reformatted, 1, "{expected}");
            assert_eq!(diff.stats.sections_modified, 1, "{expected}");
            let deltas: Vec<&NodeDelta> = diff.sections.iter().flat_map(|s| &s.deltas).collect();
            assert!(
                matches!(deltas.as_slice(), [NodeDelta::Formatting(_)]),
                "{expected}: {deltas:?}"
            );
            let delta = serde_json::to_string(&deltas).unwrap();
            let named = serde_json::to_string(expected).unwrap();
            assert!(
                delta.contains(named.trim_matches('"')),
                "{expected}: {delta}"
            );
            assert!(
                !delta.contains("__") && !delta.contains("_parentId"),
                "{delta}"
            );
        }
    }

    /// A macro's parameters are its content, whatever their names: a
    /// plain-text macro keeps its body in `__bodyContent`.
    #[test]
    fn a_macro_parameter_named_like_an_editor_attribute_is_content() {
        let html = |body: &str| {
            node(json!({"type": "extension", "attrs": {
                "extensionKey": "html",
                "extensionType": "com.atlassian.confluence.macro.core",
                "parameters": {"macroParams": {"__bodyContent": {"value": body}}}
            }}))
        };
        let diff = diff_documents(
            &doc(vec![html("<b>old</b>")]),
            &doc(vec![html("<b>new</b>")]),
            &DiffOptions::default(),
        );
        assert_eq!(diff.sections[0].change, ChangeKind::Modified);
        assert_eq!(diff.stats.blocks_reformatted, 1);
        assert_eq!(
            serde_json::to_value(&diff.sections[0].deltas).unwrap(),
            json!([{"kind": "formatting", "node_type": "extension", "text": "", "changes": [
                "extension parameters.macroParams.__bodyContent.value: \"<b>old</b>\" → \"<b>new</b>\""
            ]}])
        );
    }

    #[test]
    fn whitespace_alone_counts_only_when_not_ignored() {
        let bold = |text: &str, tail: &str| {
            paragraph(json!([
                {"type": "text", "text": text, "marks": [{"type": "strong"}]},
                {"type": "text", "text": tail}
            ]))
        };
        let (from, to) = (bold("a  b ", "c"), bold("a b", " c"));
        for (ignore_whitespace, expected) in
            [(true, ChangeKind::Unchanged), (false, ChangeKind::Modified)]
        {
            let diff = diff_documents(
                &doc(vec![from.clone()]),
                &doc(vec![to.clone()]),
                &DiffOptions { ignore_whitespace },
            );
            assert_eq!(diff.sections[0].change, expected);
        }
    }

    #[test]
    fn formatting_follows_a_text_change_in_the_same_block() {
        let linked = |text: &str, href: &str| {
            paragraph(json!([{"type": "text", "text": text, "marks": [
                {"type": "link", "attrs": {"href": href}}
            ]}]))
        };
        let tasks = |second: &str, state: &str| {
            node(json!({"type": "taskList", "content": [
                {"type": "taskItem", "attrs": {"state": state},
                 "content": [{"type": "text", "text": "first"}]},
                {"type": "taskItem", "attrs": {"state": "TODO"},
                 "content": [{"type": "text", "text": second}]}
            ]}))
        };
        let diff = diff_documents(
            &doc(vec![
                linked("old", "https://a.test"),
                tasks("second", "TODO"),
            ]),
            &doc(vec![
                linked("new", "https://b.test"),
                tasks("changed", "DONE"),
            ]),
            &DiffOptions::default(),
        );
        match diff.sections[0].deltas.as_slice() {
            [NodeDelta::Paragraph(_), NodeDelta::Formatting(link), NodeDelta::List(_), NodeDelta::Formatting(task)] =>
            {
                assert!(link.changes[0].contains("a.test"), "{link:?}");
                assert!(link.changes[1].contains("b.test"), "{link:?}");
                assert_eq!(task.changes, [r#"taskItem state: "TODO" → "DONE""#]);
            }
            other => panic!("{other:?}"),
        }

        // Editing text under an unchanged mark is the text delta alone.
        let diff = diff_documents(
            &doc(vec![linked("old", "https://a.test")]),
            &doc(vec![linked("new", "https://a.test")]),
            &DiffOptions::default(),
        );
        assert!(matches!(
            diff.sections[0].deltas.as_slice(),
            [NodeDelta::Paragraph(_)]
        ));
    }

    #[test]
    fn heading_changes_modify_their_section() {
        let heading = |marks: serde_json::Value| {
            node(json!({"type": "heading", "attrs": {"level": 2},
                        "content": [{"type": "text", "text": "Title", "marks": marks}]}))
        };
        let diff = diff_documents(
            &doc(vec![heading(json!([]))]),
            &doc(vec![heading(json!([{"type": "em"}]))]),
            &DiffOptions::default(),
        );
        assert_eq!(diff.sections[0].change, ChangeKind::Modified);
    }

    #[test]
    fn removed_sections_are_removals_and_every_edit_is_counted() {
        let code = |text: &str| AdfNode::code_block(Some("rust"), text);
        let list = |text: &str| AdfNode::bullet_list(vec![AdfNode::list_item(vec![p(text)])]);
        let from = doc(vec![
            p("abc"),
            code("x"),
            list("li"),
            h(2, "Gone"),
            p("four more"),
        ]);
        let to = doc(vec![p("abcde"), code("xyz"), list("list")]);
        let diff = diff_documents(&from, &to, &DiffOptions::default());

        let removed = diff.sections.last().unwrap();
        assert_eq!(removed.change, ChangeKind::Removed);
        assert!(matches!(removed.deltas.as_slice(), [NodeDelta::Removed(_)]));
        // "de", "yz" and "st" added; "four more" removed.
        assert_eq!(diff.stats.chars_added, 6);
        assert_eq!(diff.stats.chars_removed, 9);
        assert_eq!(diff.stats.words_removed, 5);
    }

    // ── Word/char counters ────────────────────────────────────────

    #[test]
    fn word_counts_skips_pure_whitespace_changes() {
        let (added, removed) = word_counts("hello world", "hello   world");
        // Whitespace changes shouldn't bump word counts (the trim filter).
        assert_eq!(added, 0);
        assert_eq!(removed, 0);
    }

    #[test]
    fn char_counts_handles_full_replacement() {
        let (added, removed) = char_counts("foo", "bar");
        assert!(added >= 3 && removed >= 3);
    }

    // ── List with only additions (skip > items_modified path) ────

    #[test]
    fn diff_list_pure_addition() {
        let from = AdfNode::bullet_list(vec![]);
        let to = AdfNode::bullet_list(vec![
            AdfNode::list_item(vec![p("a")]),
            AdfNode::list_item(vec![p("b")]),
        ]);
        let delta = diff_list(&from, &to, &DiffOptions::default()).unwrap();
        if let NodeDelta::List(l) = delta {
            assert_eq!(l.items_added.len(), 2);
            assert!(l.items_removed.is_empty());
            assert!(l.items_modified.is_empty());
        } else {
            panic!("expected list delta");
        }
    }

    #[test]
    fn diff_list_pure_removal() {
        let from = AdfNode::bullet_list(vec![
            AdfNode::list_item(vec![p("a")]),
            AdfNode::list_item(vec![p("b")]),
        ]);
        let to = AdfNode::bullet_list(vec![]);
        let delta = diff_list(&from, &to, &DiffOptions::default()).unwrap();
        if let NodeDelta::List(l) = delta {
            assert_eq!(l.items_removed.len(), 2);
            assert!(l.items_added.is_empty());
            assert!(l.items_modified.is_empty());
        } else {
            panic!("expected list delta");
        }
    }

    // ── code_language: missing attrs / missing field ─────────────

    #[test]
    fn code_language_returns_none_when_attrs_missing() {
        let n = AdfNode {
            node_type: "codeBlock".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(code_language(&n).is_none());
    }

    #[test]
    fn code_language_returns_none_when_attrs_lack_language() {
        let n = AdfNode {
            node_type: "codeBlock".to_string(),
            attrs: Some(serde_json::json!({"other": "x"})),
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(code_language(&n).is_none());
    }

    // ── natural_key fallbacks ─────────────────────────────────────

    #[test]
    fn natural_key_uses_id_attr_for_media_node() {
        let n = AdfNode {
            node_type: "media".to_string(),
            attrs: Some(serde_json::json!({"id": "media-uuid-1"})),
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert_eq!(natural_key(&n).as_deref(), Some("media-uuid-1"));
    }

    #[test]
    fn natural_key_uses_url_attr_for_inline_card() {
        let n = AdfNode {
            node_type: "inlineCard".to_string(),
            attrs: Some(serde_json::json!({"url": "https://example.com/x"})),
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert_eq!(natural_key(&n).as_deref(), Some("https://example.com/x"));
    }

    #[test]
    fn natural_key_returns_none_for_unknown_node_type() {
        let n = AdfNode {
            node_type: "unknown".to_string(),
            attrs: Some(serde_json::json!({"some": "value"})),
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(natural_key(&n).is_none());
    }

    #[test]
    fn natural_key_returns_none_when_node_has_no_attrs() {
        let n = AdfNode {
            node_type: "table".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(natural_key(&n).is_none());
    }

    // ── heading_level: missing attrs ──────────────────────────────

    #[test]
    fn paragraph_added_within_matched_section_accumulates_into_stats() {
        // Same heading on both sides + an extra paragraph in `to`. The
        // matcher emits an `Added` block delta inside the modified section,
        // which exercises the `NodeDelta::Added` arm of `accumulate_delta`.
        let from = doc(vec![h(2, "S"), p("kept")]);
        let to = doc(vec![h(2, "S"), p("kept"), p("hello world")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        // `chars_added` and `words_added` should reflect the snapshot of the
        // newly-added paragraph.
        assert!(d.stats.chars_added >= 11, "got {:?}", d.stats);
        assert_eq!(d.stats.words_added, 2);
    }

    #[test]
    fn paragraph_removed_within_matched_section_accumulates_into_stats() {
        let from = doc(vec![h(2, "S"), p("kept"), p("removed text")]);
        let to = doc(vec![h(2, "S"), p("kept")]);
        let d = diff_documents(&from, &to, &DiffOptions::default());
        assert!(d.stats.chars_removed >= 12, "got {:?}", d.stats);
        assert_eq!(d.stats.words_removed, 2);
    }

    #[test]
    fn table_rows_skips_non_row_children() {
        // A table whose direct children include a non-tableRow node
        // exercises the false branch of `if row.node_type == "tableRow"`
        // inside `table_rows`.
        let from = AdfNode::table(vec![
            p("not-a-row"), // skipped by the row-type filter
            AdfNode::table_row(vec![AdfNode::table_cell(vec![p("alpha")])]),
        ]);
        let to = AdfNode::table(vec![
            p("not-a-row"),
            AdfNode::table_row(vec![AdfNode::table_cell(vec![p("beta")])]),
        ]);
        let delta = diff_table(&from, &to, &DiffOptions::default()).unwrap();
        // Inspect via the serialized form to avoid an unreachable
        // destructuring branch — `delta` is structurally guaranteed to be
        // `Table` by the call above.
        let json = serde_json::to_value(&delta).unwrap();
        assert_eq!(json["kind"], "table");
        assert_eq!(json["cells"].as_array().unwrap().len(), 1);
        assert_eq!(json["cells"][0]["from_text"], "alpha");
        assert_eq!(json["cells"][0]["to_text"], "beta");
    }

    #[test]
    fn table_rows_handles_table_with_no_content() {
        // A `table` node with no children at all exercises the false branch
        // of `if let Some(children)` inside `table_rows`.
        let empty_table = AdfNode {
            node_type: "table".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let result = diff_table(&empty_table, &empty_table, &DiffOptions::default());
        assert!(result.is_none());
    }

    #[test]
    fn table_rows_skips_non_cell_children() {
        // A `tableRow` with a non-cell child (here a paragraph) exercises
        // the false branch of the cell-type filter inside `table_rows`.
        let from = AdfNode::table(vec![AdfNode::table_row(vec![
            AdfNode::table_cell(vec![p("alpha")]),
            p("ignored"),
        ])]);
        let to = AdfNode::table(vec![AdfNode::table_row(vec![
            AdfNode::table_cell(vec![p("beta")]),
            p("ignored"),
        ])]);
        let delta = diff_table(&from, &to, &DiffOptions::default()).unwrap();
        if let NodeDelta::Table(t) = delta {
            // Only the real cell shows up.
            assert_eq!(t.cells.len(), 1);
        } else {
            panic!("expected table delta");
        }
    }

    #[test]
    fn table_rows_skips_rows_without_content() {
        // A `tableRow` without any children exercises the early-skip branch
        // (`if let Some(row_children)` false).
        let from = AdfNode::table(vec![AdfNode {
            node_type: "tableRow".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        }]);
        let to = from.clone();
        // Identical empty rows produce no cells, hence no delta.
        assert!(diff_table(&from, &to, &DiffOptions::default()).is_none());
    }

    #[test]
    fn heading_level_returns_none_when_attrs_missing() {
        let n = AdfNode {
            node_type: "heading".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(heading_level(&n).is_none());
    }

    // ── Inline nodes that show text (rust-works/jiraiya#504) ──────

    /// A paragraph of `text` followed by `node`.
    fn with_inline(text: &str, node: serde_json::Value) -> AdfDocument {
        adf(serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": text}, node]}
        ]}))
    }

    /// The only deltas between two documents of one section, as JSON.
    fn deltas_between(from: &AdfDocument, to: &AdfDocument) -> serde_json::Value {
        let diff = diff_documents(from, to, &DiffOptions::default());
        assert_eq!(diff.sections.len(), 1, "{:?}", diff.sections);
        serde_json::to_value(&diff.sections[0].deltas).unwrap()
    }

    #[test]
    fn a_change_to_what_an_inline_node_shows_is_a_text_change() {
        use serde_json::json;
        let status =
            |text: &str| json!({"type": "status", "attrs": {"text": text, "color": "blue"}});
        let date = |ms: &str| json!({"type": "date", "attrs": {"timestamp": ms}});
        let emoji = |name: &str, id: &str| json!({"type": "emoji", "attrs": {"shortName": name, "id": id, "text": id}});
        let mention =
            |id: &str, text: &str| json!({"type": "mention", "attrs": {"id": id, "text": text}});
        let unnamed = |id: &str| json!({"type": "mention", "attrs": {"id": id}});
        let card = |url: &str| json!({"type": "inlineCard", "attrs": {"url": url}});
        for (before, after, shown_before, shown_after) in [
            (status("Open"), status("Done"), "Open", "Done"),
            (
                date("1796083200000"),
                date("1796774400000"),
                "2026-12-01",
                "2026-12-09",
            ),
            (emoji(":smile:", "a"), emoji(":x:", "b"), ":smile:", ":x:"),
            (mention("1", "@Ann"), mention("2", "@Bob"), "@Ann", "@Bob"),
            (unnamed("1"), unnamed("2"), "@1", "@2"),
            (
                card("https://example.com/a"),
                card("https://example.com/b"),
                "https://example.com/a",
                "https://example.com/b",
            ),
        ] {
            let (from, to) = (with_inline("Now: ", before), with_inline("Now: ", after));
            assert_eq!(
                deltas_between(&from, &to),
                json!([{
                    "kind": "paragraph",
                    "from_text": format!("Now: {shown_before}"),
                    "to_text": format!("Now: {shown_after}"),
                    "words_added": word_counts(shown_before, shown_after).0,
                    "words_removed": word_counts(shown_before, shown_after).1,
                }])
            );
            let stats = diff_documents(&from, &to, &DiffOptions::default()).stats;
            assert_eq!(stats.paragraphs_modified, 1);
            assert_eq!(stats.blocks_reformatted, 0);
            assert!(
                stats.words_added > 0 && stats.words_removed > 0,
                "{stats:?}"
            );
        }
    }

    #[test]
    fn what_the_text_of_an_inline_node_does_not_show_is_still_formatting() {
        use serde_json::json;
        let status = |text: &str, color: &str| json!({"type": "status", "attrs": {"text": text, "color": color}});
        // The colour changes with the text.
        let deltas = deltas_between(
            &with_inline("a ", status("Open", "blue")),
            &with_inline("a ", status("Done", "green")),
        );
        assert_eq!(deltas[0]["kind"], "paragraph");
        assert_eq!(
            deltas[1]["changes"],
            json!([
                r#"status color="blue" removed"#,
                r#"status color="green" added"#
            ])
        );

        // Another person of the same name, beside a reworded sentence.
        let mention = |id: &str| json!({"type": "mention", "attrs": {"id": id, "text": "@Ann"}});
        let deltas = deltas_between(
            &with_inline("Ask ", mention("1")),
            &with_inline("Tell ", mention("2")),
        );
        assert_eq!(deltas[0]["kind"], "paragraph");
        assert_eq!(
            deltas[1]["changes"],
            json!([r#"mention id="1" removed"#, r#"mention id="2" added"#])
        );

        // Another time on the same day changes no text.
        let date = |ms: &str| json!({"type": "date", "attrs": {"timestamp": ms}});
        let deltas = deltas_between(
            &with_inline("On ", date("1796083200000")),
            &with_inline("On ", date("1796086800000")),
        );
        assert_eq!(
            deltas,
            json!([{
                "kind": "formatting",
                "node_type": "paragraph",
                "text": "On 2026-12-01",
                "changes": [r#"date timestamp: "1796083200000" → "1796086800000""#],
            }])
        );
    }

    #[test]
    fn an_added_inline_node_is_not_also_reported_as_new_attributes() {
        use serde_json::json;
        let deltas = deltas_between(
            &with_inline("Due ", json!({"type": "text", "text": "soon"})),
            &with_inline(
                "Due ",
                json!({"type": "date", "attrs": {"timestamp": "1796083200000"}}),
            ),
        );
        assert_eq!(deltas.as_array().unwrap().len(), 1, "{deltas}");
        assert_eq!(deltas[0]["to_text"], "Due 2026-12-01");
    }

    #[test]
    fn a_heading_whose_status_changes_stays_one_section_at_its_path() {
        use serde_json::json;
        let release = |state: &str| {
            adf(json!({"type": "doc", "version": 1, "content": [
                {"type": "heading", "attrs": {"level": 2}, "content": [
                    {"type": "text", "text": "Release "},
                    {"type": "status", "attrs": {"text": state, "color": "blue"}}
                ]},
                {"type": "paragraph", "content": [{"type": "text", "text": "body"}]}
            ]}))
        };
        let diff = diff_documents(&release("Open"), &release("Done"), &DiffOptions::default());
        assert_eq!(diff.sections.len(), 1);
        let section = &diff.sections[0];
        assert_eq!(section.change, ChangeKind::Modified);
        assert_eq!(section.path, "/h2#release");
        assert_eq!(section.heading, "Release Done");
        assert_eq!(
            serde_json::to_value(&section.deltas).unwrap(),
            json!([{
                "kind": "opaque",
                "node_type": "heading",
                "from_summary": "Release Open",
                "to_summary": "Release Done",
            }])
        );
    }

    #[test]
    fn a_mark_on_a_block_whose_status_changes_is_still_formatting() {
        use serde_json::json;
        let centred = |text: &str, marks: serde_json::Value| {
            adf(json!({"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "marks": marks, "content": [
                    {"type": "status", "attrs": {"text": text, "color": "blue"}}
                ]}
            ]}))
        };
        let deltas = deltas_between(
            &centred("Open", json!([])),
            &centred(
                "Done",
                json!([{"type": "alignment", "attrs": {"align": "center"}}]),
            ),
        );
        assert_eq!(deltas[0]["kind"], "paragraph");
        assert_eq!(
            deltas[1]["changes"],
            json!([r#"paragraph mark alignment(align="center") added"#])
        );
    }

    #[test]
    fn an_emoji_without_a_short_name_reads_as_its_character() {
        let emoji = adf(serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "emoji", "attrs": {"text": "x"}}
        ]}));
        assert_eq!(shown_text(&emoji.content[0]).as_deref(), Some("x"));
        // A node that shows nothing from its attributes has none to name.
        assert!(text_attrs("paragraph").is_empty());
    }

    #[test]
    fn a_date_before_1970_is_shown_as_its_day() {
        assert_eq!(day_of("-315619200000"), "1960-01-01");
        assert_eq!(day_of("-1"), "1969-12-31");
        assert_eq!(day_of("0"), "1970-01-01");
        assert_eq!(day_of("2026-01-02"), "2026-01-02");
        assert_eq!(day_of("9223372036854775807"), "9223372036854775807");
    }

    #[test]
    fn headings_that_differ_in_a_date_are_paired_by_what_they_read() {
        use serde_json::json;
        let page = |sections: &[(&str, &str)]| {
            let content: Vec<_> = sections
                .iter()
                .flat_map(|(ms, body)| {
                    [
                        json!({"type": "heading", "attrs": {"level": 2}, "content": [
                            {"type": "date", "attrs": {"timestamp": ms}}
                        ]}),
                        json!({"type": "paragraph",
                               "content": [{"type": "text", "text": body}]}),
                    ]
                })
                .collect();
            adf(json!({"type": "doc", "version": 1, "content": content}))
        };
        let diff = diff_documents(
            &page(&[("1796083200000", "x")]),
            &page(&[("1796774400000", "new"), ("1796083200000", "x, y")]),
            &DiffOptions::default(),
        );
        let changes: Vec<_> = diff
            .sections
            .iter()
            .map(|s| (s.heading.as_str(), s.change))
            .collect();
        assert_eq!(
            changes,
            [
                ("2026-12-09", ChangeKind::Added),
                ("2026-12-01", ChangeKind::Modified)
            ]
        );
    }

    #[test]
    fn an_attribute_two_nodes_share_is_reported_for_the_one_that_remains() {
        use serde_json::json;
        let emoji =
            |name: &str, id: &str| json!({"type": "emoji", "attrs": {"shortName": name, "id": id}});
        let paragraph = |text: &str, nodes: Vec<serde_json::Value>| {
            let mut content = vec![json!({"type": "text", "text": text})];
            content.extend(nodes);
            adf(json!({"type": "doc", "version": 1,
                       "content": [{"type": "paragraph", "content": content}]}))
        };
        let deltas = deltas_between(
            &paragraph("a ", vec![emoji(":a:", "x"), emoji(":b:", "x")]),
            &paragraph("b ", vec![emoji(":a:", "y")]),
        );
        assert_eq!(
            deltas[1]["changes"],
            json!([r#"emoji id="x" removed"#, r#"emoji id="y" added"#])
        );
    }

    #[test]
    fn table_cells_and_list_items_show_their_inline_nodes() {
        use serde_json::json;
        let both = |state: &str| {
            let status = json!({"type": "status", "attrs": {"text": state, "color": "blue"}});
            let paragraph = json!({"type": "paragraph", "content": [status]});
            adf(json!({"type": "doc", "version": 1, "content": [
                {"type": "table", "content": [{"type": "tableRow", "content": [
                    {"type": "tableCell", "content": [paragraph]}
                ]}]},
                {"type": "bulletList", "content": [{"type": "listItem", "content": [paragraph]}]}
            ]}))
        };
        assert_eq!(
            deltas_between(&both("Open"), &both("Done")),
            json!([
                {"kind": "table", "cells": [
                    {"row": 0, "col": 0, "from_text": "Open", "to_text": "Done"}
                ]},
                {"kind": "list", "items_modified": [["Open", "Done"]]},
            ])
        );
    }

    #[test]
    fn paragraphs_are_paired_by_what_their_inline_nodes_show() {
        use serde_json::json;
        let dated = |entries: &[(&str, &str)]| {
            let content: Vec<_> = entries
                .iter()
                .map(|(name, color)| {
                    json!({"type": "paragraph", "content": [
                        {"type": "status", "attrs": {"text": name, "color": color}}
                    ]})
                })
                .collect();
            adf(json!({"type": "doc", "version": 1, "content": content}))
        };
        // Reordered, and one of them recoloured: that one is paired with its
        // own old self, not with whatever stands in its place.
        let deltas = deltas_between(
            &dated(&[("A", "blue"), ("B", "blue")]),
            &dated(&[("B", "green"), ("A", "blue")]),
        );
        assert_eq!(
            deltas,
            json!([{
                "kind": "formatting",
                "node_type": "paragraph",
                "text": "B",
                "changes": [r#"status color: "blue" → "green""#],
            }])
        );
    }
}
