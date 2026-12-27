//! Inline-comment drift auditing and re-anchoring for Confluence pages and
//! blog posts.
//!
//! Confluence inline comments are anchored to a run of characters in the page
//! ADF via an `annotation` mark carrying an `id`. When the underlying text is
//! edited, Confluence keeps the mark on whatever *original characters* survive —
//! it does not follow the *meaning* of the annotated text. Substantive rewrites
//! therefore leave inline comments "torn" across disjoint fragments, slid onto
//! unrelated text, or dropped entirely.
//!
//! This module provides:
//!
//! - [`audit_inline_comments`] — read-only: for every inline comment on a page
//!   or blog post,
//!   compare the text currently bearing its annotation mark against the
//!   reviewer's original highlight and classify the drift ([`DriftStatus`]).
//!   Confluence stores the highlight on the comment
//!   (`inlineOriginalSelection`), but rewrites it to whatever the mark covers on
//!   the first edit of a page, so it is read from the page version that was
//!   current when the comment was made.
//! - [`reanchor_inline_comment`] — write: move a comment's annotation mark to a
//!   new run in the current-version ADF and PUT the page or blog post back in
//!   one update.
//! - [`check_write_anchors`] — read-only: before a write replaces a page's
//!   body, find the open inline comments the new body would detach, and refuse
//!   the write unless the caller allows it. [`check_restore_anchors`] does the
//!   same for a restore of an earlier version of a page.
//!
//! Both operate directly on the typed ADF (`atlas_doc_format`) — never via JFM,
//! which would lose the mark structure the anchor depends on.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::atlassian::adf::{is_editor_attr, AdfDocument, AdfMark, AdfNode};
use crate::atlassian::adf_compare::canonical;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_media::{resolve_write_media, BodyWrite, OnUnknownMedia};
use crate::atlassian::confluence_types::{
    CommentKind, ConfluenceComment, ConfluenceContentType, PageStatus, PageVersion, VersionRestore,
};
use crate::atlassian::editor_draft::{check_write_draft, OnEditorDraft};

// ── Drift classification ────────────────────────────────────────────

/// How an inline comment's anchor relates to the reviewer's original highlight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftStatus {
    /// The marked text matches the original highlight and is unbroken — the
    /// anchor is healthy. It may span formatting changes and blocks.
    Ok,
    /// The mark survives and the joined text still matches the original, but
    /// unmarked text now sits inside it (a "torn" anchor). Cosmetic; the comment
    /// still points at the right words.
    Torn,
    /// No run in the current ADF bears the mark — Confluence dropped it during
    /// an edit. The comment no longer highlights anything.
    MarkLost,
    /// One or more runs bear the mark but their joined text no longer matches
    /// the original highlight — the anchor has drifted onto different text.
    Drifted,
    /// The comment has no marker, so no mark in any version can be its own.
    /// Confluence leaves a reply like this when the first comment of its
    /// inline thread is deleted. There is no mark to move, so
    /// [`reanchor_inline_comment`] refuses it.
    Unanchored,
}

/// Per-comment drift report produced by [`audit_inline_comments`].
#[derive(Debug, Clone, Serialize)]
pub struct CommentDrift {
    /// The inline comment's ID.
    pub comment_id: String,
    /// Comment author account ID.
    pub author: String,
    /// ISO 8601 creation timestamp.
    pub created: String,
    /// Confluence's resolution status, e.g. `open` or `resolved`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_status: Option<String>,
    /// The `annotation`-mark `id` this comment is anchored to. `None` for an
    /// [`DriftStatus::Unanchored`] comment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker_ref: Option<String>,
    /// Drift classification.
    pub status: DriftStatus,
    /// The plaintext the reviewer originally highlighted. An
    /// [`DriftStatus::Unanchored`] comment has no mark to find it by in the
    /// page history, so this is the selection Confluence stores on it, which a
    /// page edit can have rewritten; empty when it stores none.
    pub original_selection: String,
    /// The text currently bearing the annotation mark (joined across runs).
    /// `None` when the mark was lost, or the comment is unanchored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_anchored_text: Option<String>,
    /// A suggested new anchor for a drifted/lost comment: the original
    /// selection, when [`reanchor_inline_comment`] can still find it.
    /// `None` when it no longer appears (low confidence — a human should pick).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_new_anchor: Option<String>,
    /// How many occurrences of `suggested_new_anchor` the comment can be moved
    /// to (so the caller can pass a match index to
    /// [`reanchor_inline_comment`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_match_count: Option<usize>,
}

/// Result of a successful [`reanchor_inline_comment`] call.
#[derive(Debug, Clone, Serialize)]
pub struct ReanchorOutcome {
    /// The re-anchored comment's ID.
    pub comment_id: String,
    /// The annotation-mark `id` that was moved.
    pub marker_ref: String,
    /// The text the mark was moved to.
    pub new_anchor_text: String,
    /// The text that previously bore the mark (joined across runs), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_anchored_text: Option<String>,
    /// The reviewer's original highlight, for context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_selection: Option<String>,
    /// True when this was a dry run — the page was validated and the move
    /// computed, but no write was performed.
    pub dry_run: bool,
    /// What to show with the move, such as the editor draft it overwrites
    /// when that was allowed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

// ── Orchestration ───────────────────────────────────────────────────

/// Audits every inline comment on the page or blog post `page_id` for anchor
/// drift.
///
/// Read-only. Fetches the current ADF, the inline comments and the versions
/// they were made on, then for each comment compares the currently-annotated
/// text against the original highlight. A comment with no marker reference is
/// reported as [`DriftStatus::Unanchored`], with the highlight Confluence
/// stored on it.
pub async fn audit_inline_comments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
) -> Result<Vec<CommentDrift>> {
    let doc = fetch_page_adf(api, content_type, page_id).await?.doc;
    let comments = api
        .get_comments_of(content_type, page_id, CommentKind::Inline)
        .await?;
    let mut originals = original_selections(api, content_type, page_id, &comments).await?;

    let mut reports = Vec::new();
    for comment in comments {
        let marker = comment.inline_marker_ref;
        let (original, runs, status) = match marker.as_deref() {
            Some(marker) => {
                let original = originals.remove(&comment.id).unwrap_or_default();
                let status = classify(&anchored_text(&doc, marker), &original);
                (original, collect_annotation_runs(&doc, marker), status)
            }
            // Without a marker there is no mark to look for, here or in the
            // history.
            None => (
                comment.inline_original_selection.unwrap_or_default(),
                Vec::new(),
                DriftStatus::Unanchored,
            ),
        };
        let joined = runs.concat();

        let (suggested_new_anchor, suggested_match_count) = match status {
            // An unanchored comment cannot be moved, so none is suggested.
            DriftStatus::Ok | DriftStatus::Torn | DriftStatus::Unanchored => (None, None),
            DriftStatus::MarkLost | DriftStatus::Drifted => {
                let count = count_anchor_occurrences(&doc, &original);
                if !original.is_empty() && count > 0 {
                    (Some(original.clone()), Some(count))
                } else {
                    (None, None)
                }
            }
        };

        reports.push(CommentDrift {
            comment_id: comment.id,
            author: comment.author,
            created: comment.created,
            resolution_status: comment.resolution_status,
            marker_ref: marker,
            status,
            original_selection: original,
            current_anchored_text: if runs.is_empty() { None } else { Some(joined) },
            suggested_new_anchor,
            suggested_match_count,
        });
    }

    Ok(reports)
}

/// Moves the annotation mark of inline comment `comment_id` to a new run of
/// text (`anchor_text`) in the current-version ADF of the page or blog post
/// `page_id` and writes it back.
///
/// `match_index` (1-based) disambiguates when `anchor_text` occurs more than
/// once. The mark is removed from every run currently bearing it and re-applied
/// to the chosen run in a single mutated document, so the page is written in one
/// PUT — the server never observes a half-applied state.
///
/// When `dry_run` is true, the page is fetched, the move is computed, and the
/// resulting ADF is validated, but no write is performed — so callers can
/// preview (and surface anchor/validation errors) without mutating the page.
/// A trashed or archived page is refused either way, and so is a published one
/// whose draft in the Confluence editor differs from it, unless `on_draft`
/// allows that (see [`check_write_draft`]).
///
/// Operates entirely on ADF (`atlas_doc_format`); it never round-trips through
/// JFM, which would discard the annotation marks the anchor depends on.
// Each argument is one thing the CLI and the MCP tool ask of the re-anchor.
#[allow(clippy::too_many_arguments)]
pub async fn reanchor_inline_comment(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    comment_id: &str,
    anchor_text: &str,
    match_index: Option<usize>,
    on_draft: OnEditorDraft,
    dry_run: bool,
) -> Result<ReanchorOutcome> {
    let comments = api
        .get_comments_of(content_type, page_id, CommentKind::Inline)
        .await?;
    let Some(comment) = comments.iter().find(|c| c.id == comment_id) else {
        return Err(api
            .unlisted_inline_comment(content_type, page_id, comment_id)
            .await);
    };
    let marker = comment.inline_marker_ref.clone().with_context(|| {
        format!(
            "Inline comment {comment_id} is anchored to no text: Confluence gives it no marker, \
             as for a reply left behind when the first comment of its thread is deleted. There is \
             no highlight to move, so nothing was changed. To comment on the text, add a new \
             inline comment (`comment add-inline`, MCP: `confluence_comment_add_inline`)"
        )
    })?;
    // Reported for context only, so history that cannot be read does not stop
    // the move.
    let original_selection =
        original_selections(api, content_type, page_id, std::slice::from_ref(comment))
            .await
            .map_or_else(
                |err| {
                    tracing::debug!("original highlight of {comment_id} not read: {err:#}");
                    comment.inline_original_selection.clone()
                },
                |mut selections| selections.remove(comment_id),
            );

    let FetchedPage {
        mut doc,
        version,
        status,
        item,
    } = fetch_page_adf(api, content_type, page_id).await?;
    // The write refuses trashed or archived content; so does a dry run.
    PageStatus::of_content(content_type, page_id, status.as_deref())?;
    let content = api.content(content_type);
    // Unchanged `id=UNKNOWN_MEDIA_ID` media on the page is rebuilt from its
    // storage format so moving an inline comment does not unlink it
    // (rust-works/jiraiya#532).
    let (_, rebuilt) = resolve_write_media(
        &content,
        &item,
        &doc,
        BodyWrite::Reanchor,
        content_type,
        page_id,
        OnUnknownMedia::Refuse(None),
    )
    .await?;

    let previous_runs = collect_annotation_runs(&doc, &marker);
    let previous_anchored_text = if previous_runs.is_empty() {
        None
    } else {
        Some(previous_runs.concat())
    };

    remove_annotation(&mut doc, &marker);
    apply_annotation(&mut doc, anchor_text, match_index, &marker)?;

    let stored = AttachmentRefs::of_stored(item.body_adf.as_ref());
    let validated = ValidatedAdfDocument::try_new_over(doc, None, &stored)
        .context("re-anchored ADF failed schema validation")?;
    let warnings = check_write_draft(&content, page_id, &item, on_draft).await?;
    if !dry_run {
        // The new ADF is the old page with a mark moved: writing it over a newer
        // version would undo that version's changes.
        match &rebuilt {
            Some(rebuilt) => {
                content
                    .update_rebuilt_content(page_id, &validated, rebuilt, None, version)
                    .await?;
            }
            None => {
                content
                    .update_content(page_id, &validated, None, version)
                    .await?;
            }
        }
    }

    Ok(ReanchorOutcome {
        comment_id: comment_id.to_string(),
        marker_ref: marker,
        new_anchor_text: anchor_text.to_string(),
        previous_anchored_text,
        original_selection,
        dry_run,
        warnings,
    })
}

/// A page body as a typed [`AdfDocument`]; empty when there is none.
fn page_adf(body: Option<serde_json::Value>) -> Result<AdfDocument> {
    match body {
        Some(value) => serde_json::from_value(value).context("failed to parse page ADF"),
        None => Ok(AdfDocument::new()),
    }
}

/// A page body as Confluence sends it, ADF JSON in a string, as a typed
/// [`AdfDocument`]; empty when there is none.
fn raw_adf(body: Option<&str>) -> Result<AdfDocument> {
    match body {
        Some(value) => serde_json::from_str(value).context("failed to parse page ADF"),
        None => Ok(AdfDocument::new()),
    }
}

/// The current version of a page or blog post, as the re-anchor and audit
/// read it.
struct FetchedPage {
    /// The body; empty when there is none.
    doc: AdfDocument,
    /// The version number.
    version: Option<u32>,
    /// The status Confluence reports, such as `current` or `trashed`.
    status: Option<String>,
    /// The page or blog post as read.
    item: ContentItem,
}

/// Fetches the current-version ADF of the page or blog post `page_id` as a
/// typed [`AdfDocument`], with that version's number and status.
async fn fetch_page_adf(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
) -> Result<FetchedPage> {
    let item = api.content(content_type).get_content(page_id).await?;
    let (version, status) = match &item.metadata {
        ContentMetadata::Confluence {
            version, status, ..
        } => (*version, status.clone()),
        ContentMetadata::Jira { .. } => (None, None),
    };
    Ok(FetchedPage {
        doc: page_adf(item.body_adf.clone())?,
        version,
        status,
        item,
    })
}

/// The version that was current at `created`, the time a comment was made:
/// the newest of `versions`, listed newest first, that existed then. `None`
/// when the time or every version's cannot be read.
pub(crate) fn version_current_at<'a>(
    versions: &'a [PageVersion],
    created: &str,
) -> Option<&'a PageVersion> {
    let created = created.parse::<jiff::Timestamp>().ok()?;
    versions
        .iter()
        .find(|version| version.created_instant().is_some_and(|at| at <= created))
}

/// How many characters of text are kept on each side of a highlight.
const CONTEXT_CHARS: usize = 80;

/// A highlight and the text around it, which is enough to find it again
/// without the page it was on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnchorContext {
    /// The text from the first marked character to the last.
    pub(crate) quote: String,
    /// Up to [`CONTEXT_CHARS`] characters before the quote.
    pub(crate) before: String,
    /// Up to [`CONTEXT_CHARS`] characters after the quote.
    pub(crate) after: String,
}

/// What stands in an anchor's text for a node that has none to show, such as
/// an image without a description.
const OBJECT: &str = "\u{fffc}";

/// How a node that is not text reads in an anchor's text; `None` for one that
/// holds other nodes. These are the nodes besides text that can bear a
/// comment's mark.
fn atom_text(node: &AdfNode) -> Option<String> {
    let attr = |name: &str| {
        node.attrs
            .as_ref()
            .and_then(|attrs| attrs.get(name))
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let shown = match node.node_type.as_str() {
        "hardBreak" => Some("\n".to_string()),
        "mention" | "status" | "placeholder" => attr("text").map(str::to_string),
        "emoji" => attr("text")
            .or_else(|| attr("shortName"))
            .map(str::to_string),
        "date" => attr("timestamp")
            .and_then(|millis| millis.parse().ok())
            .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
            .map(|at| at.strftime("%Y-%m-%d").to_string()),
        "inlineCard" => attr("url").map(str::to_string),
        "media" | "mediaInline" => attr("alt").map(str::to_string),
        "inlineExtension" => None,
        _ => return None,
    };
    Some(shown.unwrap_or_else(|| OBJECT.to_string()))
}

/// A node that stands in a page's text: a text node, or one [`atom_text`]
/// reads.
#[derive(Debug, Clone)]
pub(crate) struct PageLeaf<'a> {
    /// The `content` indices that lead from the document to the node.
    pub(crate) path: Vec<usize>,
    /// Where its reading starts in [`PageReading::text`], in bytes.
    pub(crate) start: usize,
    /// Where it ends.
    pub(crate) end: usize,
    /// Whether it is a text node, so that positions inside it mean something.
    pub(crate) is_text: bool,
    /// The node.
    pub(crate) node: &'a AdfNode,
}

impl PageLeaf<'_> {
    /// Whether the node bears the mark `marker_id`.
    pub(crate) fn has_marker(&self, marker_id: &str) -> bool {
        has_annotation(self.node, marker_id)
    }
}

/// A page read as one string, with where each node stands in it.
#[derive(Debug, Clone, Default)]
pub(crate) struct PageReading<'a> {
    /// The text.
    pub(crate) text: String,
    /// The nodes that make it up, in document order.
    pub(crate) leaves: Vec<PageLeaf<'a>>,
}

impl PageReading<'_> {
    /// From the first byte of the first node bearing the mark `marker_id` to
    /// the last of the last; `None` when nothing bears it.
    pub(crate) fn marked(&self, marker_id: &str) -> Option<std::ops::Range<usize>> {
        let mut bearers = self.leaves.iter().filter(|leaf| leaf.has_marker(marker_id));
        let first = bearers.next()?;
        let end = bearers.next_back().map_or(first.end, |last| last.end);
        Some(first.start..end)
    }
}

/// Reads `doc` as its text, with a newline where a block or a line ends, and
/// each other node that can bear a mark as [`atom_text`] has it (ADR-0014).
pub(crate) fn page_reading(doc: &AdfDocument) -> PageReading<'_> {
    fn visit<'a>(node: &'a AdfNode, path: &mut Vec<usize>, reading: &mut PageReading<'a>) {
        let is_text = is_text_node(node);
        let own = if is_text {
            Some(node.text.clone().unwrap_or_default())
        } else {
            atom_text(node)
        };
        if let Some(own) = own {
            let start = reading.text.len();
            reading.text.push_str(&own);
            reading.leaves.push(PageLeaf {
                path: path.clone(),
                start,
                end: reading.text.len(),
                is_text,
                node,
            });
            return;
        }
        for (index, child) in node.content.iter().flatten().enumerate() {
            path.push(index);
            visit(child, path, reading);
            path.pop();
        }
        if !reading.text.is_empty() && !reading.text.ends_with('\n') {
            reading.text.push('\n');
        }
    }
    let mut reading = PageReading::default();
    for (index, node) in doc.content.iter().enumerate() {
        visit(node, &mut vec![index], &mut reading);
    }
    reading
}

/// The [`AnchorContext`] of the mark `marker_id` in `doc`; `None` when nothing
/// bears it. The page is read as [`page_reading`] has it.
pub(crate) fn anchor_context(doc: &AdfDocument, marker_id: &str) -> Option<AnchorContext> {
    let reading = page_reading(doc);
    let span = reading.marked(marker_id)?;
    Some(context_at(&reading.text, span))
}

/// The [`AnchorContext`] of `span`, a range of a page's reading `text`.
pub(crate) fn context_at(text: &str, span: std::ops::Range<usize>) -> AnchorContext {
    let (start, end) = (span.start, span.end);
    let skipped = text[..start].chars().count().saturating_sub(CONTEXT_CHARS);
    AnchorContext {
        quote: text[start..end].to_string(),
        before: text[..start].chars().skip(skipped).collect(),
        after: text[end..]
            .trim_end_matches('\n')
            .chars()
            .take(CONTEXT_CHARS)
            .collect(),
    }
}

/// The text each comment was put on, keyed by comment ID.
///
/// Confluence adds a comment's mark to the version of the page that is current
/// when the comment is made, and earlier versions never change. What the mark
/// covers there is the highlight. When that version lacks the mark, as it can
/// for a comment made while the page was being edited, the highlight is the one
/// Confluence stored on the comment.
async fn original_selections(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    comments: &[ConfluenceComment],
) -> Result<HashMap<String, String>> {
    let made_at = |comment: &ConfluenceComment| comment.created.parse::<jiff::Timestamp>().ok();
    // Without a time to go by, the history cannot be consulted.
    let dated = comments
        .iter()
        .any(|c| c.inline_marker_ref.is_some() && made_at(c).is_some());
    let versions = if dated {
        api.list_versions_of(content_type, page_id, None, 0)
            .await?
            .0
    } else {
        Vec::new()
    };
    let mut pages: HashMap<u32, AdfDocument> = HashMap::new();
    let mut selections = HashMap::new();

    for comment in comments {
        let Some(marker) = comment.inline_marker_ref.as_deref() else {
            continue;
        };
        let version = version_current_at(&versions, &comment.created);
        let highlighted = if let Some(version) = version {
            let page = match pages.entry(version.number) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let page = api
                        .get_content_at_version(content_type, page_id, version.number)
                        .await?;
                    entry.insert(page_adf(page.body_adf)?)
                }
            };
            collect_annotation_runs(page, marker).concat()
        } else {
            String::new()
        };
        let highlighted = if highlighted.is_empty() {
            comment
                .inline_original_selection
                .clone()
                .unwrap_or_default()
        } else {
            highlighted
        };
        selections.insert(comment.id.clone(), highlighted);
    }
    Ok(selections)
}

/// Classifies a comment's anchor from what it covers now vs. the original
/// highlight.
fn classify(anchor: &AnchoredText, original: &str) -> DriftStatus {
    if anchor.pieces.is_empty() {
        DriftStatus::MarkLost
    } else if !anchor.matches(original) {
        DriftStatus::Drifted
    } else if anchor.torn {
        DriftStatus::Torn
    } else {
        DriftStatus::Ok
    }
}

// ── Keeping highlights added since a read ───────────────────────────

/// Stands around what a textblock reads as for an inline node that is not text.
/// Confluence keeps no control characters, so page text cannot hold it.
const NODE_BOUNDARY: char = '\u{1f}';

/// What [`keep_added_highlights`] did with the highlights the page has gained
/// since the document being written was read.
#[derive(Debug, Default)]
pub struct KeptHighlights {
    /// The new body with those highlights put on it; `None` when it has none
    /// to put.
    pub body: Option<AdfDocument>,
    /// The mark ID of each highlight put on the body, and its text, quoted.
    pub kept: Vec<(String, String)>,
    /// The mark IDs added since the read that could not be put on the body.
    pub unkept: Vec<String>,
}

impl KeptHighlights {
    /// What to say with a write that keeps highlights, if it keeps any.
    pub fn note(&self) -> Option<String> {
        if self.kept.is_empty() {
            return None;
        }
        let count = self.kept.len();
        let plural = if count == 1 { "" } else { "s" };
        Some(format!(
            "keeping {count} inline-comment highlight{plural} added since the document was read, \
             on {}",
            name_some(
                &self
                    .kept
                    .iter()
                    .map(|(_, quoted)| quoted.clone())
                    .collect::<Vec<_>>()
            )
        ))
    }
}

/// Puts on `new_body` each `annotation` mark that `current_body`, the page's
/// body now, carries and the document being written never had.
///
/// An inline comment adds its mark to the current version without making a new
/// one, so a document read before the comment lacks it. `listed` is the mark
/// IDs the body had when it was read (the `comment_markers` frontmatter key):
/// a missing mark that is listed was removed on purpose, and is left for
/// [`check_write_anchors`] to refuse. Without a list, nothing is put back.
///
/// A mark is put back only where that is certain. Each textblock bearing it
/// reads the same in `new_body` and is the only one that reads so in either
/// body, with the same surroundings: the kinds of node it is in, the
/// headings above it, the table row and header row, list item, expand or panel
/// around it, where it links and what it refers to, and the lines before and
/// after it up to the nearest on each side that is the only one of its kind. A mark in a code block, or on anything but
/// text, such as an image, is not put back.
pub fn keep_added_highlights(
    new_body: &AdfDocument,
    current_body: Option<&serde_json::Value>,
    listed: Option<&[String]>,
) -> KeptHighlights {
    let mut outcome = KeptHighlights::default();
    let Some(listed) = listed else {
        return outcome;
    };
    // A body that cannot be read has no marks to keep; the write's check says
    // that it was not checked.
    let Some(current) =
        current_body.and_then(|value| serde_json::from_value::<AdfDocument>(value.clone()).ok())
    else {
        return outcome;
    };
    let present: HashSet<String> = annotation_ids(new_body).into_iter().collect();
    let added: Vec<String> = annotation_ids(&current)
        .into_iter()
        .filter(|id| !present.contains(id) && !listed.contains(id))
        .collect();
    if added.is_empty() {
        return outcome;
    }

    let before = lines(&current);
    let after = lines(new_body);
    let mut body = new_body.clone();
    for marker in added {
        match highlight_places(&current, &before, &after, &marker) {
            Some(places) => {
                let mut index = 0;
                mark_textblocks(&mut body.content, &places, &mut index);
                let text = normalize(&anchored_text(&current, &marker).pieces.join(" "));
                outcome.kept.push((marker, quote(&text)));
            }
            None => outcome.unkept.push(marker),
        }
    }
    if !outcome.kept.is_empty() {
        outcome.body = Some(body);
    }
    outcome
}

/// A textblock, or a node without content such as a rule or a card, with what
/// is around it.
pub(crate) struct Line<'a> {
    /// The types of the nodes it is in, outermost first, and its own.
    path: Vec<&'a str>,
    /// What says which part of the document it is in: the headings above it,
    /// and the table row and header row, list item, expand or panel around it.
    pub(crate) context: Vec<String>,
    /// Its text, with a token for each inline node that is not text.
    pub(crate) reads: String,
    /// Which parts of it lead where.
    links: Vec<(std::ops::Range<usize>, String)>,
    /// The node, when it is a textblock.
    pub(crate) textblock: Option<&'a AdfNode>,
}

impl Line<'_> {
    /// Whether it has text to be told apart by.
    pub(crate) fn has_text(&self) -> bool {
        self.textblock.is_some()
            && self
                .reads
                .split(NODE_BOUNDARY)
                .step_by(2)
                .any(|text| !text.trim().is_empty())
    }

    /// Whether both read the same in the same surroundings.
    pub(crate) fn same_as(&self, other: &Line<'_>) -> bool {
        self.reads == other.reads
            && self.links == other.links
            && self.path == other.path
            && self.context == other.context
    }
}

/// Where a mark goes in one textblock: the byte ranges of what the block reads
/// as, each with the mark to add.
type Ranges = Vec<(std::ops::Range<usize>, AdfMark)>;

fn is_textblock(node: &AdfNode) -> bool {
    matches!(
        node.node_type.as_str(),
        "paragraph" | "heading" | "codeBlock" | "taskItem" | "decisionItem" | "caption"
    ) || node.content.iter().flatten().any(is_text_node)
}

/// What an inline node adds to the text of its textblock.
fn inline_reading(node: &AdfNode) -> String {
    if is_text_node(node) {
        return node.text.clone().unwrap_or_default();
    }
    format!("{NODE_BOUNDARY}{}{NODE_BOUNDARY}", identity(node))
}

/// What tells a node that is not text apart from others of its type: what it
/// refers to or says, and where it links. Attributes that only lay it out, or
/// that the server or the editor fill in, are left out.
fn identity(node: &AdfNode) -> String {
    // A file is its ID, or its URL when it is not stored on the site.
    let keys: &[&str] = match node.node_type.as_str() {
        "media" | "mediaInline" => &["id", "url"],
        // Its `text` is the line break the server spells out.
        "hardBreak" => &[],
        _ => &[
            "id",
            "shortName",
            "text",
            "color",
            "timestamp",
            "url",
            "data",
            "title",
            "extensionType",
            "extensionKey",
            "parameters",
        ],
    };
    let mut identity = node.node_type.clone();
    for &key in keys {
        let Some(value) = node.attrs.as_ref().and_then(|attrs| attrs.get(key)) else {
            continue;
        };
        if value.is_null() || value.as_str() == Some("") {
            continue;
        }
        let value = if key == "parameters" {
            macro_content(value)
        } else {
            canonical(value)
        };
        identity.push_str(&format!(" {key}={value}"));
    }
    if let Some(href) = link_of(node) {
        identity.push_str(&format!(" href={}", serde_json::Value::from(href)));
    }
    identity
}

/// The parameters of a macro, less what Confluence keeps about it: its
/// metadata, the content it is in or shows, and `__` keys.
fn macro_content(parameters: &serde_json::Value) -> serde_json::Value {
    let mut parameters = canonical(parameters);
    if let Some(object) = parameters.as_object_mut() {
        object.retain(|key, _| key != "macroMetadata" && !is_editor_attr(key));
    }
    if let Some(params) = parameters
        .get_mut("macroParams")
        .and_then(serde_json::Value::as_object_mut)
    {
        params.remove("_parentId");
        params.remove("_referencedContentId");
    }
    parameters
}

/// Where `node` links to, if it bears a link.
fn link_of(node: &AdfNode) -> Option<&str> {
    node.marks
        .iter()
        .flatten()
        .find(|mark| mark.mark_type == "link")
        .and_then(|mark| mark.attrs.as_ref()?.get("href")?.as_str())
}

/// The links of the text of a textblock: which parts of what it reads as lead
/// where, however the text is split into nodes.
fn text_links(node: &AdfNode) -> Vec<(std::ops::Range<usize>, String)> {
    let mut links: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut offset = 0;
    for child in node.content.iter().flatten() {
        let end = offset + inline_reading(child).len();
        if let Some(href) = link_of(child).filter(|_| is_text_node(child)) {
            match links.last_mut() {
                Some((range, last)) if range.end == offset && last == href => range.end = end,
                _ => links.push((offset..end, href.to_string())),
            }
        }
        offset = end;
    }
    links
}

/// What a textblock reads as.
fn textblock_reading(node: &AdfNode) -> String {
    node.content.iter().flatten().map(inline_reading).collect()
}

/// Everything `node` reads as, with where each node in it starts and ends.
fn whole_reading(node: &AdfNode) -> String {
    if is_textblock(node) {
        let links = text_links(node);
        return format!(
            "{}{NODE_BOUNDARY}{links:?}{NODE_BOUNDARY}",
            textblock_reading(node)
        );
    }
    let inner: String = node.content.iter().flatten().map(whole_reading).collect();
    format!("{NODE_BOUNDARY}{}{inner}{NODE_BOUNDARY}", identity(node))
}

/// What tells the content of `node` apart from that of others like it.
fn label(node: &AdfNode) -> Option<String> {
    let first = || node.content.iter().flatten().next();
    let attr = |key: &str| {
        let value = node.attrs.as_ref().and_then(|attrs| attrs.get(key));
        value.map(ToString::to_string).unwrap_or_default()
    };
    let label = match node.node_type.as_str() {
        // A table by its header row, a list item by its first block.
        "table" | "listItem" | "blockTaskItem" => first().map(whole_reading)?,
        "tableRow" => whole_reading(node),
        "expand" | "nestedExpand" => attr("title"),
        "panel" => attr("panelType"),
        // A macro around content, and a link on a figure.
        "bodiedExtension" | "multiBodiedExtension" => identity(node),
        "mediaSingle" => link_of(node)?.to_string(),
        _ => return None,
    };
    Some(format!("{} {label}", node.node_type))
}

/// The walk that lists the [`Line`]s of a document.
#[derive(Default)]
struct Lines<'a> {
    path: Vec<&'a str>,
    labels: Vec<String>,
    /// The headings above, with their levels.
    headings: Vec<(u64, String)>,
    out: Vec<Line<'a>>,
}

impl<'a> Lines<'a> {
    fn visit(&mut self, node: &'a AdfNode) {
        self.path.push(node.node_type.as_str());
        let textblock = is_textblock(node);
        let children = node.content.as_deref().unwrap_or_default();
        if textblock || children.is_empty() {
            let reads = if textblock {
                textblock_reading(node)
            } else {
                inline_reading(node)
            };
            let level = (node.node_type == "heading").then(|| {
                let level = node.attrs.as_ref().and_then(|attrs| attrs.get("level"));
                level.and_then(serde_json::Value::as_u64).unwrap_or(1)
            });
            if let Some(level) = level {
                self.headings.retain(|(above, _)| *above < level);
            }
            let context = self
                .headings
                .iter()
                .map(|(_, heading)| heading.clone())
                .chain(self.labels.iter().cloned())
                .collect();
            if let Some(level) = level {
                self.headings.push((level, reads.clone()));
            }
            self.out.push(Line {
                path: self.path.clone(),
                context,
                reads,
                links: text_links(node),
                textblock: textblock.then_some(node),
            });
        } else {
            let label = label(node);
            let labelled = label.is_some();
            self.labels.extend(label);
            // A heading inside a node does not head what follows the node.
            let headings = self.headings.clone();
            let mut previous: Option<&AdfNode> = None;
            for child in children {
                // A nested task list follows the task it belongs to.
                let task = previous
                    .filter(|task| child.node_type == "taskList" && task.node_type == "taskItem");
                self.labels
                    .extend(task.map(|task| format!("task {}", textblock_reading(task))));
                self.visit(child);
                if task.is_some() {
                    self.labels.pop();
                }
                previous = Some(child);
            }
            self.headings = headings;
            if labelled {
                self.labels.pop();
            }
        }
        self.path.pop();
    }
}

/// The lines of `doc`, in document order.
pub(crate) fn lines(doc: &AdfDocument) -> Vec<Line<'_>> {
    let mut walk = Lines::default();
    for node in &doc.content {
        walk.visit(node);
    }
    walk.out
}

/// How many nodes of `doc` bear the mark `marker_id`, line breaks aside.
fn count_marked(nodes: &[AdfNode], marker_id: &str) -> usize {
    nodes
        .iter()
        .map(|node| {
            usize::from(node.node_type != "hardBreak" && has_annotation(node, marker_id))
                + count_marked(node.content.as_deref().unwrap_or_default(), marker_id)
        })
        .sum()
}

/// Where the mark `marker_id` of `current` goes in the new body, by textblock
/// index, or `None` when that is not certain (see [`keep_added_highlights`]).
fn highlight_places(
    current: &AdfDocument,
    before: &[Line<'_>],
    after: &[Line<'_>],
    marker_id: &str,
) -> Option<HashMap<usize, Ranges>> {
    let mut places = HashMap::new();
    let mut found = 0;
    for (index, line) in before.iter().enumerate() {
        let Some(block) = line.textblock else {
            continue;
        };
        let mut ranges = Ranges::new();
        let mut offset = 0;
        for child in block.content.iter().flatten() {
            let end = offset + inline_reading(child).len();
            let mark = child
                .marks
                .iter()
                .flatten()
                .find(|mark| is_target_annotation(mark, marker_id));
            if let Some(mark) = mark.filter(|_| is_text_node(child)) {
                found += 1;
                ranges.push((offset..end, mark.clone()));
            }
            offset = end;
        }
        if ranges.is_empty() {
            continue;
        }
        // Code cannot be given the mark.
        if block.node_type == "codeBlock" {
            return None;
        }
        let target = same_line(before, after, index)?;
        // Textblocks are numbered as `mark_textblocks` counts them.
        let target = after[..target]
            .iter()
            .filter(|line| line.textblock.is_some())
            .count();
        places.insert(target, ranges);
    }
    // A mark on anything else, such as an image, is not all text.
    (found > 0 && found == count_marked(&current.content, marker_id)).then_some(places)
}

/// The index of the line of `after` that is certainly `before[index]`.
fn same_line(before: &[Line<'_>], after: &[Line<'_>], index: usize) -> Option<usize> {
    let line = &before[index];
    let only = |lines: &[Line<'_>], reads: &str| {
        let mut matches = lines
            .iter()
            .enumerate()
            .filter(|(_, other)| other.textblock.is_some() && other.reads == reads);
        match (matches.next(), matches.next()) {
            (Some((index, _)), None) => Some(index),
            _ => None,
        }
    };
    only(before, &line.reads)?;
    let target = only(after, &line.reads)?;
    if !after[target].same_as(line) {
        return None;
    }
    // On each side, the lines read the same up to one that can be told apart
    // from every other, or up to the end of the document in both. An empty or
    // repeated line says nothing of where this one is, so the walk goes on.
    let side = |step: isize| {
        for distance in 1.. {
            let at = |index: usize| index.checked_add_signed(step * distance);
            let old = at(index).and_then(|index| before.get(index));
            let new = at(target).and_then(|index| after.get(index));
            match (old, new) {
                (None, None) => return true,
                (Some(old), Some(new)) if old.same_as(new) => {
                    if old.has_text()
                        && only(before, &old.reads).is_some()
                        && only(after, &old.reads).is_some()
                    {
                        return true;
                    }
                }
                _ => return false,
            }
        }
        false
    };
    (side(-1) && side(1)).then_some(target)
}

/// Adds the marks of `places` to the textblocks of `nodes`, counted as
/// [`lines`] lists them.
fn mark_textblocks(nodes: &mut [AdfNode], places: &HashMap<usize, Ranges>, index: &mut usize) {
    for node in nodes {
        if is_textblock(node) {
            if let (Some(ranges), Some(content)) = (places.get(index), node.content.as_mut()) {
                mark_ranges(content, ranges);
            }
            *index += 1;
        } else if let Some(content) = node.content.as_mut() {
            mark_textblocks(content, places, index);
        }
    }
}

/// Splits the text of `content` at the ends of `ranges` and marks what lies in
/// them.
fn mark_ranges(content: &mut Vec<AdfNode>, ranges: &Ranges) {
    let mut offset = 0;
    let mut out = Vec::with_capacity(content.len());
    for node in std::mem::take(content) {
        let start = offset;
        offset += inline_reading(&node).len();
        let Some(text) = node.text.as_deref().filter(|_| is_text_node(&node)) else {
            out.push(node);
            continue;
        };
        let mut cuts = vec![0, text.len()];
        cuts.extend(
            ranges
                .iter()
                .flat_map(|(range, _)| [range.start, range.end])
                .filter(|&at| at > start && at < offset)
                .map(|at| at - start),
        );
        cuts.sort_unstable();
        cuts.dedup();
        for cut in cuts.windows(2) {
            let mut segment = node.clone();
            segment.text = Some(text[cut[0]..cut[1]].to_string());
            let at = start + cut[0];
            if let Some((_, mark)) = ranges.iter().find(|(range, _)| range.contains(&at)) {
                segment
                    .marks
                    .get_or_insert_with(Vec::new)
                    .push(mark.clone());
            }
            out.push(segment);
        }
    }
    *content = out;
}

// ── Write guard ─────────────────────────────────────────────────────

/// What to do with a write whose new body would detach open inline comments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDetach {
    /// Fail. The string, if any, tells the user how to write it regardless.
    Refuse(Option<&'static str>),
    /// Write, with a warning naming the comments.
    Allow,
}

/// How many comments a refusal or warning names before it counts the rest.
const NAMED_COMMENTS: usize = 20;

/// How many characters of a highlight a refusal or warning quotes.
const QUOTED_CHARS: usize = 60;

/// What replaces a body whose inline-comment anchors are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyChange {
    /// A write of a new body.
    Write,
    /// A restore of this earlier version of the page.
    Restore(u32),
}

impl BodyChange {
    /// The change as the subject of "was not checked".
    fn subject(self) -> String {
        match self {
            Self::Write => "the write".to_string(),
            Self::Restore(version) => format!("the restore of version {version}"),
        }
    }
}

/// Checks a write of `new_body` over `current`, the page or blog post `id` as
/// it was read, against the inline comments its body anchors.
///
/// Confluence anchors an inline comment to the run of text that bears its
/// `annotation` mark. A body that drops the mark detaches the comment: it stays
/// open, but highlights nothing, and nobody is told. So when the new body drops
/// the mark of an open comment, the write is refused, naming each comment and
/// the text it highlights, unless `on_detach` allows it, in which case the
/// same list is returned as a warning. An open comment whose text is reworded
/// under a kept mark stays attached, and Confluence takes the new words as its
/// highlight; that is returned as a warning.
///
/// The comments are listed only when a mark the current body carries is
/// dropped or covers other text, so a write that keeps every anchor costs no
/// request. A comment whose mark the current body already lacks is not
/// reported: the write does not change it. Resolved comments are not guarded.
///
/// Returns the warnings to show with the write.
pub async fn check_write_anchors(
    api: &dyn AtlassianApi,
    id: &str,
    current: &ContentItem,
    new_body: &AdfDocument,
    on_detach: OnDetach,
) -> Result<Vec<String>> {
    check_write_anchors_after(api, id, current, new_body, on_detach, &[]).await
}

/// [`check_write_anchors`] of a body that [`keep_added_highlights`] could not
/// put the marks `unkept` on: their comments are said to be newer than the
/// document.
pub async fn check_write_anchors_after(
    api: &dyn AtlassianApi,
    id: &str,
    current: &ContentItem,
    new_body: &AdfDocument,
    on_detach: OnDetach,
    unkept: &[String],
) -> Result<Vec<String>> {
    let noun = match &current.metadata {
        ContentMetadata::Confluence { content_type, .. } => content_type.noun(),
        ContentMetadata::Jira { .. } => ConfluenceContentType::Page.noun(),
    };
    // A body that cannot be read has no anchors to compare; the write itself
    // does not need it.
    let current_body = match page_adf(current.body_adf.clone()) {
        Ok(body) => body,
        Err(err) => return Ok(vec![unread_body(noun, id, &err, BodyChange::Write)]),
    };
    report_anchor_changes(
        api,
        noun,
        id,
        &current_body,
        new_body,
        on_detach,
        BodyChange::Write,
        unkept,
    )
    .await
}

/// Checks a planned restore of an earlier version of a page or blog post
/// against the inline comments its current body anchors.
///
/// Confluence restores the version's body as it stored it, so the restore
/// detaches each open comment whose `annotation` mark the current body carries
/// and that version's body lacks, including one on text the version has
/// unmarked. It is refused, or warned of when `on_detach` allows it, as
/// [`check_write_anchors`] treats a write. A version stored with the mark (an
/// inline comment adds its mark to the stored body of the version that is
/// current then) keeps the comment attached.
///
/// The version's body is read only when the current body carries an
/// `annotation` mark, and the comments are listed only when a mark is dropped
/// or covers other text.
///
/// Returns the warnings to show with the restore.
pub async fn check_restore_anchors(
    api: &ConfluenceApi,
    restore: &VersionRestore,
    on_detach: OnDetach,
) -> Result<Vec<String>> {
    let id = restore.page_id.as_str();
    let content_type = restore.content_type;
    let change = BodyChange::Restore(restore.version);
    let noun = content_type.noun();
    let current_body = match raw_adf(restore.current_body.as_deref()) {
        Ok(body) => body,
        Err(err) => return Ok(vec![unread_body(noun, id, &err, change)]),
    };
    if annotation_ids(&current_body).is_empty() {
        return Ok(Vec::new());
    }
    let restored = match api
        .body_at_version_of(content_type, id, restore.version)
        .await
    {
        Ok(restored) => restored,
        Err(err) if on_detach == OnDetach::Allow => {
            return Ok(vec![format!(
                "version {} of {noun} {id} could not be read ({err:#}), so {} was not checked \
                 for inline comments it detaches or rewords",
                restore.version,
                change.subject()
            )]);
        }
        Err(err) => {
            return Err(err.context(format!(
                "Version {} of {noun} {id} could not be read to see which inline comments \
                 restoring it detaches. Nothing was restored{}",
                restore.version,
                skip_hint(on_detach, change)
            )));
        }
    };
    // Unlike a write's current body, this one is what the restore sends, so
    // one that cannot be read may drop every highlight.
    let restored_body = match raw_adf(restored.as_deref()) {
        Ok(body) => body,
        Err(err) if on_detach == OnDetach::Allow => {
            return Ok(vec![format!(
                "the body of version {} of {noun} {id} could not be read ({err:#}), so {} was \
                 not checked for inline comments it detaches or rewords",
                restore.version,
                change.subject()
            )]);
        }
        Err(err) => {
            return Err(err.context(format!(
                "The body of version {} of {noun} {id} could not be read to see which inline \
                 comments restoring it detaches. Nothing was restored{}",
                restore.version,
                skip_hint(on_detach, change)
            )));
        }
    };
    report_anchor_changes(
        &api.content(content_type),
        noun,
        id,
        &current_body,
        &restored_body,
        on_detach,
        change,
        &[],
    )
    .await
}

/// The warning that the current body of `noun` `id` could not be parsed, so
/// `change` was not checked.
fn unread_body(noun: &str, id: &str, err: &anyhow::Error, change: BodyChange) -> String {
    format!(
        "the current body of {noun} {id} could not be read ({err:#}), so {} was not checked \
         for inline comments it detaches or rewords",
        change.subject()
    )
}

/// The sentence telling how to make `change` without the check, if
/// `on_detach` has one.
fn skip_hint(on_detach: OnDetach, change: BodyChange) -> String {
    let verb = match change {
        BodyChange::Write => "write",
        BodyChange::Restore(_) => "restore",
    };
    match on_detach {
        OnDetach::Refuse(Some(hint)) => format!(". To {verb} without the check, {hint}"),
        _ => String::new(),
    }
}

/// Compares the `annotation` marks of `current_body`, the body of `noun`
/// `id`, with those of `new_body`, which `change` puts in its place, and
/// reports the open comments it detaches or rewords: see
/// [`check_write_anchors`].
// Each argument is one side of the comparison or what to say about it.
#[allow(clippy::too_many_arguments)]
async fn report_anchor_changes(
    api: &dyn AtlassianApi,
    noun: &str,
    id: &str,
    current_body: &AdfDocument,
    new_body: &AdfDocument,
    on_detach: OnDetach,
    change: BodyChange,
    unkept: &[String],
) -> Result<Vec<String>> {
    let changes = anchor_changes(current_body, new_body);
    if changes.dropped.is_empty() && changes.reworded.is_empty() {
        return Ok(Vec::new());
    }

    let comments = match api.get_inline_comments(id).await {
        Ok(comments) => comments,
        Err(err) if changes.dropped.is_empty() || on_detach == OnDetach::Allow => {
            return Ok(vec![format!(
                "the inline comments of {noun} {id} could not be listed ({err:#}), so {} was \
                 not checked for comments it detaches or rewords",
                change.subject()
            )]);
        }
        Err(err) => {
            let hint = skip_hint(on_detach, change);
            let context = match change {
                BodyChange::Write => format!(
                    "The new body drops inline-comment highlights of {noun} {id}, but its inline \
                     comments could not be listed to see which are open. Nothing was \
                     written{hint}"
                ),
                BodyChange::Restore(version) => format!(
                    "Version {version} of {noun} {id} lacks inline-comment highlights its \
                     current body has, but its inline comments could not be listed to see \
                     which are open. Nothing was restored{hint}"
                ),
            };
            return Err(err.context(context));
        }
    };
    let open: HashMap<&str, &ConfluenceComment> = comments
        .iter()
        .filter(|comment| is_open(comment))
        .filter_map(|comment| Some((comment.inline_marker_ref.as_deref()?, comment)))
        .collect();

    let detached: Vec<String> = changes
        .dropped
        .iter()
        .filter_map(|marker| {
            let comment = open.get(marker.as_str())?;
            let highlight = Some(normalize(
                &anchored_text(current_body, marker).pieces.join(" "),
            ))
            .filter(|text| !text.is_empty())
            .or_else(|| comment.inline_original_selection.clone())
            .unwrap_or_default();
            let newer = if unkept.contains(marker) {
                " (added since the document was read, and not kept: the text it is on, or \
                 around it, has changed or is repeated, or is code or not text)"
            } else {
                ""
            };
            Some(format!(
                "comment {} on {}{newer}",
                comment.id,
                quote(&highlight)
            ))
        })
        .collect();

    let mut warnings: Vec<String> = changes
        .reworded
        .iter()
        .filter_map(|(marker, before, after)| {
            let comment = open.get(marker.as_str())?;
            Some(format!(
                "inline comment {} will highlight {} instead of {}",
                comment.id,
                quote(after),
                quote(before)
            ))
        })
        .collect();
    if detached.is_empty() {
        return Ok(warnings);
    }

    // A span typed back by hand is not in the list, so removing it later would
    // put it back: a new read is the way to take in a newer comment.
    let advice = if changes
        .dropped
        .iter()
        .any(|marker| unkept.contains(marker) && open.contains_key(marker.as_str()))
    {
        format!(
            "Read the {noun} again and make your edit to that: it has the new spans, and lists \
             them in `comment_markers`"
        )
    } else {
        "Keep the `annotation-id` spans that `read` shows around the commented text".to_string()
    };
    let count = detached.len();
    let plural = if count == 1 { "" } else { "s" };
    let named = name_some(&detached);
    match on_detach {
        OnDetach::Refuse(hint) => {
            let hint = hint
                .map(|hint| {
                    format!(
                        ". To detach {} anyway, {hint}",
                        if count == 1 { "it" } else { "them" }
                    )
                })
                .unwrap_or_default();
            let pronoun = if count == 1 { "it" } else { "them" };
            match change {
                BodyChange::Write => bail!(
                    "Refusing to write {noun} {id}: the new body drops the highlight of {count} \
                     open inline comment{plural} ({named}). Confluence would keep {pronoun} open \
                     but attached to no text, and nobody is told. {advice}{hint}"
                ),
                BodyChange::Restore(version) => bail!(
                    "Refusing to restore version {version} of {noun} {id}: its body lacks the \
                     highlight of {count} open inline comment{plural} ({named}). Confluence would \
                     keep {pronoun} open but attached to no text, and nobody is told. Restore a \
                     version that has the highlights, or re-anchor the comments afterwards{hint}"
                ),
            }
        }
        OnDetach::Allow => {
            warnings.push(format!(
                "detaching {count} open inline comment{plural} from the text of {noun} {id} \
                 ({named}); `comment reanchor` (MCP: `confluence_comment_reanchor`) attaches \
                 one to text again"
            ));
            Ok(warnings)
        }
    }
}

/// Whether an inline comment is open: neither resolved nor already detached
/// by Confluence. A comment without a status counts as open.
fn is_open(comment: &ConfluenceComment) -> bool {
    !comment.resolution_status.as_deref().is_some_and(|status| {
        status.eq_ignore_ascii_case("resolved") || status.eq_ignore_ascii_case("dangling")
    })
}

/// `text` in double quotes, cut short when long.
fn quote(text: &str) -> String {
    let mut chars = text.chars();
    let mut quoted: String = chars.by_ref().take(QUOTED_CHARS).collect();
    if chars.next().is_some() {
        quoted.push('…');
    }
    format!("{quoted:?}")
}

/// The first [`NAMED_COMMENTS`] of `items`, joined, with a count of the rest.
fn name_some(items: &[String]) -> String {
    let mut named = items
        .iter()
        .take(NAMED_COMMENTS)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if items.len() > NAMED_COMMENTS {
        named.push_str(&format!("; and {} more", items.len() - NAMED_COMMENTS));
    }
    named
}

/// What a new body does to the inline-comment anchors of the current one.
#[derive(Debug, Default, PartialEq, Eq)]
struct AnchorChanges {
    /// The `annotation` mark IDs the current body carries and the new one
    /// does not, in document order.
    dropped: Vec<String>,
    /// The mark IDs both carry, over different text: the ID, the text before
    /// and the text after.
    reworded: Vec<(String, String, String)>,
}

/// Compares the `annotation` marks of `current` and `new`.
fn anchor_changes(current: &AdfDocument, new: &AdfDocument) -> AnchorChanges {
    let kept: HashSet<String> = annotation_ids(new).into_iter().collect();
    let mut changes = AnchorChanges::default();
    for marker in annotation_ids(current) {
        if !kept.contains(&marker) {
            changes.dropped.push(marker);
            continue;
        }
        let before = normalize(&anchored_text(current, &marker).pieces.join(" "));
        let after = normalize(&anchored_text(new, &marker).pieces.join(" "));
        if before != after {
            changes.reworded.push((marker, before, after));
        }
    }
    changes
}

/// The distinct `annotation` mark IDs on the nodes of `doc`, in document
/// order. A line break's marks are left out: JFM has no syntax for them, so a
/// document read as JFM and written back never keeps them. So is an empty ID,
/// which anchors no comment.
pub(crate) fn annotation_ids(doc: &AdfDocument) -> Vec<String> {
    fn visit(node: &AdfNode, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        let marks = if node.node_type == "hardBreak" {
            None
        } else {
            node.marks.as_ref()
        };
        for mark in marks.into_iter().flatten() {
            if mark.mark_type != "annotation" {
                continue;
            }
            let id = mark.attrs.as_ref().and_then(|attrs| attrs.get("id"));
            if let Some(id) = id.and_then(serde_json::Value::as_str) {
                if !id.is_empty() && seen.insert(id.to_string()) {
                    out.push(id.to_string());
                }
            }
        }
        for child in node.content.iter().flatten() {
            visit(child, seen, out);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for node in &doc.content {
        visit(node, &mut seen, &mut out);
    }
    out
}

// ── ADF mark helpers ────────────────────────────────────────────────

/// Returns the text of each run that bears an `annotation` mark with `marker_id`,
/// in document order.
fn collect_annotation_runs(doc: &AdfDocument, marker_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    for node in &doc.content {
        collect_runs_in_node(node, marker_id, &mut out);
    }
    out
}

fn collect_runs_in_node(node: &AdfNode, marker_id: &str, out: &mut Vec<String>) {
    if is_text_node(node) && has_annotation(node, marker_id) {
        if let Some(text) = &node.text {
            out.push(text.clone());
        }
    }
    if let Some(content) = &node.content {
        for child in content {
            collect_runs_in_node(child, marker_id, out);
        }
    }
}

/// What an annotation covers.
#[derive(Debug, Default)]
struct AnchoredText {
    /// The marked text, one piece for each block or line it runs through.
    pieces: Vec<String>,
    /// Whether unmarked text lies between marked text.
    torn: bool,
}

impl AnchoredText {
    /// Whether the pieces read as `original`, which may have whitespace of any
    /// kind, or none, where one piece ends and the next begins.
    fn matches(&self, original: &str) -> bool {
        let original = normalize(original);
        let mut rest = original.as_str();
        for piece in &self.pieces {
            let Some(after) = rest.strip_prefix(&normalize(piece)) else {
                return false;
            };
            rest = after.trim_start();
        }
        rest.is_empty()
    }
}

fn anchored_text(doc: &AdfDocument, marker_id: &str) -> AnchoredText {
    let mut walk = AnchorWalk::default();
    for node in &doc.content {
        walk.visit(node, marker_id);
    }
    walk.anchor
}

#[derive(Default)]
struct AnchorWalk {
    anchor: AnchoredText,
    /// Whether the next marked run starts a piece of its own.
    new_piece: bool,
    /// Whether unmarked text has followed the last marked run.
    interrupted: bool,
}

impl AnchorWalk {
    fn visit(&mut self, node: &AdfNode, marker_id: &str) {
        if is_text_node(node) {
            let text = node.text.as_deref().unwrap_or_default();
            if has_annotation(node, marker_id) {
                match self.anchor.pieces.last_mut() {
                    Some(piece) if !self.new_piece => piece.push_str(text),
                    _ => self.anchor.pieces.push(text.to_string()),
                }
                self.anchor.torn |= self.interrupted;
                self.new_piece = false;
            } else if !self.anchor.pieces.is_empty() && !text.trim().is_empty() {
                self.interrupted = true;
            }
            return;
        }
        if node.node_type == "hardBreak" {
            self.new_piece = true;
        }
        // Code cannot bear the mark, so a selection that runs past a code block
        // is not torn by it.
        if is_code_block(node) {
            self.new_piece = true;
            return;
        }
        if let Some(content) = &node.content {
            self.new_piece = true;
            for child in content {
                self.visit(child, marker_id);
            }
            self.new_piece = true;
        }
    }
}

/// Removes the `annotation` mark with `marker_id` from every run in the document.
/// Runs left with no marks have their `marks` collapsed to `None`.
fn remove_annotation(doc: &mut AdfDocument, marker_id: &str) {
    for node in &mut doc.content {
        remove_annotation_in_node(node, marker_id);
    }
}

fn remove_annotation_in_node(node: &mut AdfNode, marker_id: &str) {
    if let Some(marks) = &mut node.marks {
        marks.retain(|m| !is_target_annotation(m, marker_id));
        if marks.is_empty() {
            node.marks = None;
        }
    }
    if let Some(content) = &mut node.content {
        for child in content {
            remove_annotation_in_node(child, marker_id);
        }
    }
}

/// State threaded through the mutating anchor-application walk.
struct ApplyState {
    anchor: String,
    marker_id: String,
    /// 1-based occurrence to annotate.
    target: usize,
    /// Occurrences seen so far, in document order.
    current: usize,
    /// Set once the target occurrence has been annotated.
    applied: bool,
}

/// Adds an `annotation` mark (`marker_id`) to the run of text matching
/// `anchor_text`.
///
/// Supports **cross-run** anchors: a phrase split across sibling text runs by
/// formatting (e.g. `the **bold** word`) is matched within its inline container
/// and the covered runs are split at the match boundaries and re-marked. A
/// selection that crosses a non-text inline node or a block boundary is not
/// matched (it is not a contiguous run) and yields a "not found" error. So is
/// text in a code block, which cannot bear the mark.
///
/// `match_index` (1-based) selects which occurrence to annotate; `None` requires
/// the anchor to be unique.
fn apply_annotation(
    doc: &mut AdfDocument,
    anchor_text: &str,
    match_index: Option<usize>,
    marker_id: &str,
) -> Result<()> {
    if anchor_text.is_empty() {
        bail!("anchor text must not be empty");
    }

    let total = count_anchor_occurrences(doc, anchor_text);
    if total == 0 {
        bail!(
            "anchor text {anchor_text:?} was not found as a contiguous run of text on the page; \
             it may span a formatting or block boundary, or be in a code block, which cannot \
             hold a comment — choose a phrase that appears intact"
        );
    }

    let target = match match_index {
        Some(i) if i == 0 || i > total => bail!(
            "match index {i} out of range: anchor text {anchor_text:?} appears \
             {total} time(s) on the page (valid range: 1..={total})"
        ),
        Some(i) => i,
        None if total > 1 => bail!(
            "anchor text {anchor_text:?} appears {total} times on the page; \
             specify a 1-based match index to choose which occurrence to anchor to"
        ),
        None => 1,
    };

    let mut state = ApplyState {
        anchor: anchor_text.to_string(),
        marker_id: marker_id.to_string(),
        target,
        current: 0,
        applied: false,
    };
    apply_in_children(&mut doc.content, &mut state);

    if !state.applied {
        bail!("internal error: failed to apply annotation for occurrence {target}");
    }
    Ok(())
}

fn apply_in_node(node: &mut AdfNode, state: &mut ApplyState) {
    if state.applied || is_code_block(node) {
        return;
    }
    if let Some(content) = &mut node.content {
        apply_in_children(content, state);
    }
}

fn apply_in_children(children: &mut Vec<AdfNode>, state: &mut ApplyState) {
    if state.applied {
        return;
    }
    let old = std::mem::take(children);
    let mut rebuilt: Vec<AdfNode> = Vec::with_capacity(old.len());
    let mut span: Vec<AdfNode> = Vec::new();

    for mut child in old {
        if is_text_node(&child) {
            span.push(child);
        } else {
            flush_span(&mut span, state, &mut rebuilt);
            apply_in_node(&mut child, state);
            rebuilt.push(child);
        }
    }
    flush_span(&mut span, state, &mut rebuilt);

    *children = rebuilt;
}

/// Processes a maximal run of consecutive text-node siblings: searches for the
/// anchor within their concatenated text and, if the target occurrence falls
/// here, splits the covered runs and applies the annotation mark.
fn flush_span(span: &mut Vec<AdfNode>, state: &mut ApplyState, out: &mut Vec<AdfNode>) {
    if span.is_empty() {
        return;
    }
    let nodes = std::mem::take(span);

    if state.applied {
        out.extend(nodes);
        return;
    }

    // Concatenate the span and record each node's byte range within it.
    let mut combined = String::new();
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(nodes.len());
    for node in &nodes {
        let start = combined.len();
        combined.push_str(node.text.as_deref().unwrap_or(""));
        ranges.push((start, combined.len()));
    }

    // Count occurrences in document order until we reach the target.
    let mut target_range: Option<(usize, usize)> = None;
    for match_start in match_starts(&combined, &state.anchor) {
        state.current += 1;
        if state.current == state.target {
            target_range = Some((match_start, match_start + state.anchor.len()));
            state.applied = true;
            break;
        }
    }

    match target_range {
        Some((s, e)) => {
            for (idx, node) in nodes.iter().enumerate() {
                let (a, b) = ranges[idx];
                slice_node(node, a, b, s, e, &state.marker_id, out);
            }
        }
        None => out.extend(nodes),
    }
}

/// Emits `node`, split so the portion overlapping the global byte range `[s, e)`
/// bears the annotation mark. `[a, b)` is `node`'s byte range within the span.
fn slice_node(
    node: &AdfNode,
    a: usize,
    b: usize,
    s: usize,
    e: usize,
    marker_id: &str,
    out: &mut Vec<AdfNode>,
) {
    let text = node.text.as_deref().unwrap_or("");
    if text.is_empty() {
        out.push(node.clone());
        return;
    }

    let s_c = s.clamp(a, b);
    let e_c = e.clamp(a, b);
    for (lo, hi, annotate) in [(a, s_c, false), (s_c, e_c, true), (e_c, b, false)] {
        if lo >= hi {
            continue;
        }
        let segment = &text[(lo - a)..(hi - a)];
        out.push(make_segment(node, segment, annotate, marker_id));
    }
}

/// Clones `base` as a text node carrying `text`, optionally adding the
/// annotation mark on top of `base`'s existing marks.
fn make_segment(base: &AdfNode, text: &str, annotate: bool, marker_id: &str) -> AdfNode {
    let mut node = base.clone();
    node.text = Some(text.to_string());
    if annotate {
        let mark = AdfMark::annotation(marker_id, "inlineComment");
        match &mut node.marks {
            Some(marks) => {
                if !marks.iter().any(|m| is_target_annotation(m, marker_id)) {
                    marks.push(mark);
                }
            }
            None => node.marks = Some(vec![mark]),
        }
    }
    node
}

/// Counts occurrences of `anchor` across all contiguous text-run spans in the
/// document, in the same order [`apply_in_children`] visits them.
fn count_anchor_occurrences(doc: &AdfDocument, anchor: &str) -> usize {
    let mut total = 0;
    count_in_children(&doc.content, anchor, &mut total);
    total
}

fn count_in_children(children: &[AdfNode], anchor: &str, total: &mut usize) {
    let mut span = String::new();
    for child in children {
        if is_text_node(child) {
            span.push_str(child.text.as_deref().unwrap_or(""));
        } else {
            if !span.is_empty() {
                *total += count_occurrences(&span, anchor);
                span.clear();
            }
            count_in_children_of(child, anchor, total);
        }
    }
    if !span.is_empty() {
        *total += count_occurrences(&span, anchor);
    }
}

fn count_in_children_of(node: &AdfNode, anchor: &str, total: &mut usize) {
    if let Some(content) = node.content.as_ref().filter(|_| !is_code_block(node)) {
        count_in_children(content, anchor, total);
    }
}

// ── Selecting text for a new comment ────────────────────────────────

/// The text Confluence searches for the selection of a new inline comment:
/// every text node outside code blocks, in document order, with nothing in
/// between, so that a selection can run from one block into the next. What a
/// node says only in its attributes (a status, a mention, an expand's title) is
/// no part of it. Confluence refuses a comment whose count of matches differs
/// from its own.
pub(crate) fn selectable_text(doc: &AdfDocument) -> String {
    let mut text = String::new();
    for node in &doc.content {
        collect_selectable_text(node, &mut text);
    }
    text
}

fn collect_selectable_text(node: &AdfNode, out: &mut String) {
    if is_code_block(node) {
        return;
    }
    if is_text_node(node) {
        out.push_str(node.text.as_deref().unwrap_or_default());
    }
    for child in node.content.iter().flatten() {
        collect_selectable_text(child, out);
    }
}

/// [`selectable_text`] with where each of its stretches stands in the page's
/// [`PageReading`].
#[derive(Debug)]
pub(crate) struct Selectable {
    /// [`selectable_text`] of the document.
    pub(crate) text: String,
    /// For each text node in it: where it starts in `text`, where it starts
    /// in the reading, and its length.
    runs: Vec<(usize, usize, usize)>,
}

impl Selectable {
    /// Of `doc`, whose reading is `reading`.
    pub(crate) fn of(doc: &AdfDocument, reading: &PageReading<'_>) -> Self {
        let in_code = |path: &[usize]| {
            let mut nodes = &doc.content;
            path.iter().any(|index| {
                let Some(node) = nodes.get(*index) else {
                    return false;
                };
                nodes = match &node.content {
                    Some(content) => content,
                    None => return is_code_block(node),
                };
                is_code_block(node)
            })
        };
        let mut text = String::new();
        let mut runs = Vec::new();
        for leaf in &reading.leaves {
            if !leaf.is_text || in_code(&leaf.path) {
                continue;
            }
            runs.push((text.len(), leaf.start, leaf.end - leaf.start));
            text.push_str(&reading.text[leaf.start..leaf.end]);
        }
        Self { text, runs }
    }

    /// The range of the reading that `range` of [`Self::text`] is.
    pub(crate) fn to_reading(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<std::ops::Range<usize>> {
        let at = |offset: usize| {
            self.runs
                .iter()
                .find(|(start, _, len)| *start <= offset && offset < start + len)
                .map(|(start, read, _)| read + (offset - start))
        };
        Some(at(range.start)?..at(range.end.checked_sub(1)?)? + 1)
    }

    /// Where `range` of the reading starts in [`Self::text`]; `None` when it
    /// starts outside it, as in a code block.
    pub(crate) fn offset_of(&self, range: &std::ops::Range<usize>) -> Option<usize> {
        self.runs
            .iter()
            .find(|(_, read, len)| *read <= range.start && range.start < read + len)
            .map(|(start, read, _)| start + (range.start - read))
    }
}

/// Whether `needle` appears in one of the document's code blocks.
pub(crate) fn code_block_contains(doc: &AdfDocument, needle: &str) -> bool {
    fn contains(node: &AdfNode, needle: &str) -> bool {
        let children = node.content.iter().flatten();
        if is_code_block(node) {
            let code: String = children.filter_map(|c| c.text.as_deref()).collect();
            return code.contains(needle);
        }
        node.content
            .iter()
            .flatten()
            .any(|child| contains(child, needle))
    }
    doc.content.iter().any(|node| contains(node, needle))
}

// ── Small predicates / string utilities ─────────────────────────────

fn is_code_block(node: &AdfNode) -> bool {
    node.node_type == "codeBlock"
}

fn is_text_node(node: &AdfNode) -> bool {
    node.node_type == "text" && node.text.is_some()
}

fn has_annotation(node: &AdfNode, marker_id: &str) -> bool {
    node.marks
        .iter()
        .flatten()
        .any(|m| is_target_annotation(m, marker_id))
}

fn is_target_annotation(mark: &AdfMark, marker_id: &str) -> bool {
    mark.mark_type == "annotation"
        && mark
            .attrs
            .as_ref()
            .and_then(|a| a.get("id"))
            .and_then(|v| v.as_str())
            == Some(marker_id)
}

/// Collapses all runs of whitespace to a single space and trims, so anchored
/// text and the original highlight compare equal despite incidental whitespace
/// differences (e.g. a line wrap re-flow).
fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The byte offsets at which `needle` starts in `haystack`, including matches
/// that overlap (`aa` is in `aaa` twice), as Confluence counts them. An empty
/// needle matches nowhere.
pub(crate) fn match_starts<'a>(
    haystack: &'a str,
    needle: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    haystack
        .char_indices()
        .map(|(start, _)| start)
        .filter(move |&start| !needle.is_empty() && haystack[start..].starts_with(needle))
}

/// Counts the occurrences of `needle` in `haystack`, as [`match_starts`] finds
/// them.
pub(crate) fn count_occurrences(haystack: &str, needle: &str) -> usize {
    match_starts(haystack, needle).count()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};

    /// What [`keep_added_highlights`] does with `new` (markdown) over
    /// `current` (markdown with `annotation-id` spans), read without marks.
    fn keep(current: &str, new: &str) -> KeptHighlights {
        let current = serde_json::to_value(markdown_to_adf(current).unwrap()).unwrap();
        keep_added_highlights(&markdown_to_adf(new).unwrap(), Some(&current), Some(&[]))
    }

    /// The markdown of the body `current` leaves `new` with.
    fn kept_markdown(current: &str, new: &str) -> Option<String> {
        let outcome = keep(current, new);
        assert_eq!(
            outcome.body.is_some(),
            outcome.unkept.is_empty(),
            "{outcome:?}"
        );
        outcome
            .body
            .map(|body| adf_to_markdown(&body).unwrap().trim_end().to_string())
    }

    const LONG: &str = "The [rollout plan]{annotation-id=a} is due on the first Monday of March.";
    const LONG_PLAIN: &str = "The rollout plan is due on the first Monday of March.";

    #[test]
    fn keeps_an_added_highlight_on_an_unchanged_paragraph() {
        // Text beyond the lines around it may change.
        let current = format!("Before.\n\n{LONG}\n\nAfter.\n\nLast.");
        let new = format!("New.\n\nBefore.\n\n{LONG_PLAIN}\n\nAfter.\n\nChanged.");
        let spanned = adf_to_markdown(&markdown_to_adf(LONG).unwrap()).unwrap();
        assert_eq!(
            kept_markdown(&current, &new).unwrap(),
            format!(
                "New.\n\nBefore.\n\n{}\n\nAfter.\n\nChanged.",
                spanned.trim_end()
            )
        );
        let outcome = keep(LONG, LONG_PLAIN);
        assert_eq!(
            outcome.kept,
            [("a".to_string(), "\"rollout plan\"".to_string())]
        );
        assert!(outcome
            .note()
            .unwrap()
            .starts_with("keeping 1 inline-comment highlight added since the document was read"));
    }

    #[test]
    fn keeps_an_added_highlight_across_formatting_and_blocks() {
        let current = "Read the [**whole** of]{annotation-id=a} this first paragraph, please.\n\n\
                       [Then]{annotation-id=a} the second one, which is long enough to stand alone.";
        let new = "Read the **whole** of this first paragraph, please.\n\n\
                   Then the second one, which is long enough to stand alone.";
        let outcome = keep(current, new);
        let body = outcome.body.unwrap();
        let before = markdown_to_adf(current).unwrap();
        assert_eq!(
            collect_annotation_runs(&body, "a").concat(),
            collect_annotation_runs(&before, "a").concat()
        );
    }

    fn assert_not_kept(why: &str, current: &str, new: &str) {
        let outcome = keep(current, new);
        assert!(outcome.body.is_none(), "{why}: {outcome:?}");
        assert_eq!(outcome.unkept, ["a"], "{why}");
    }

    #[test]
    fn does_not_keep_a_highlight_that_is_not_certain() {
        let reworded = LONG_PLAIN.replace("March", "April");
        assert_not_kept("reworded", LONG, &reworded);
        assert_not_kept("deleted", LONG, "Something else.");
        assert_not_kept("repeated", LONG, &format!("{LONG_PLAIN}\n\n{LONG_PLAIN}"));
        assert_not_kept(
            "repeated before",
            &format!("{LONG}\n\n{LONG_PLAIN}"),
            LONG_PLAIN,
        );
        assert_not_kept("another kind", LONG, &format!("## {LONG_PLAIN}"));
        assert_not_kept("another node", LONG, &format!("- {LONG_PLAIN}"));
        // One neighbour that reads the same is not enough, however long the
        // line is.
        let between = format!("Alpha.\n\n{LONG}\n\nOmega.");
        assert_not_kept(
            "next changed",
            &between,
            &format!("Alpha.\n\n{LONG_PLAIN}\n\nElse."),
        );
        assert_not_kept(
            "previous changed",
            &between,
            &format!("Else.\n\n{LONG_PLAIN}\n\nOmega."),
        );
        assert_not_kept("appended to", LONG, &format!("{LONG_PLAIN}\n\nMore."));
    }

    #[test]
    fn does_not_move_a_highlight_between_rows_sections_or_records() {
        let header = "| Name | Approved |\n| --- | --- |\n";
        assert_not_kept(
            "another row",
            &format!("{header}| Alice | [Yes]{{annotation-id=a}} |\n| Bob | No |"),
            &format!("{header}| Alice | No |\n| Carol | Yes |\n| Bob | No |"),
        );
        assert_not_kept(
            "a row that now reads otherwise",
            &format!("{header}| Alice | [Yes]{{annotation-id=a}} |"),
            &format!("{header}| Carol | Yes |"),
        );
        assert_not_kept(
            "another header",
            &format!("{header}| Alice | [Yes]{{annotation-id=a}} |"),
            "| Name | Paid |\n| --- | --- |\n| Alice | Yes |",
        );
        assert_not_kept(
            "another section",
            "## Alice\n\n[Approved]{annotation-id=a}\n\n## Bob",
            "## Alice\n\nRejected\n\n## Carol\n\nApproved\n\n## Bob",
        );
        assert_not_kept(
            "an empty neighbour",
            "| Task | State | Note |\n| --- | --- | --- |\n\
             | Build | [Done]{annotation-id=a} |  |\n| Deploy | Open |  |",
            "| Task | State | Note |\n| --- | --- | --- |\n\
             | Build | Open |  |\n| Deploy | Done |  |",
        );
        assert_not_kept(
            "repeated records",
            "Alice\n\nStatus\n\n[Approved]{annotation-id=a}\n\nComments\n\n\
             Bob\n\nStatus\n\nPending\n\nComments",
            "Alice\n\nStatus\n\nPending\n\nComments\n\n\
             Bob\n\nStatus\n\nApproved\n\nComments",
        );
        assert_not_kept(
            "a section moved under another heading",
            "# Alice\n\nReview\n\n[Approved]{annotation-id=a}\n\nEnd",
            "# Bob\n\nReview\n\nApproved\n\nEnd",
        );
        assert_not_kept(
            "another list item",
            "- Alice\n\n  Result\n\n  [Approved]{annotation-id=a}\n\n  Done",
            "- Bob\n\n  Result\n\n  Approved\n\n  Done",
        );
        assert_not_kept(
            "another task",
            "- [ ] Alice\n  - [ ] Result\n  - [ ] [Approved]{annotation-id=a}\n  - [ ] Done",
            "- [ ] Bob\n  - [ ] Result\n  - [ ] Approved\n  - [ ] Done",
        );
        assert_not_kept(
            "another expand",
            ":::expand{title=\"Alice\"}\nResult\n\n[Approved]{annotation-id=a}\n\nDone\n:::",
            ":::expand{title=\"Bob\"}\nResult\n\nApproved\n\nDone\n:::",
        );
        assert_not_kept(
            "another panel",
            ":::panel{type=success}\n[Approved]{annotation-id=a}\n:::",
            ":::panel{type=error}\nApproved\n:::",
        );
    }

    /// A table whose one row holds `cell` beside "Approved", which bears the
    /// mark `a`, as the server holds it.
    fn row_beside(cell: &serde_json::Value) -> AdfDocument {
        let cell_of = |content: &serde_json::Value| {
            serde_json::json!({"type": "tableCell",
            "attrs": {}, "content": [{"type": "paragraph",
                "attrs": {"localId": "p-1"}, "content": [content]}]})
        };
        let approved = serde_json::json!({"type": "text", "text": "Approved",
            "marks": [{"type": "annotation",
                "attrs": {"id": "a", "annotationType": "inlineComment"}}]});
        serde_json::from_value(serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "table", "content": [{"type": "tableRow",
                "content": [cell_of(cell), cell_of(&approved)]}]}]}))
        .unwrap()
    }

    /// [`keep_added_highlights`] of what a read of the page holding `before`
    /// converts back to, over the page as it is.
    fn keep_over_read_back(before: &serde_json::Value, now: &serde_json::Value) -> KeptHighlights {
        let mut read = row_beside(before);
        remove_annotation(&mut read, "a");
        let new = markdown_to_adf(&adf_to_markdown(&read).unwrap()).unwrap();
        let current = serde_json::to_value(row_beside(now)).unwrap();
        keep_added_highlights(&new, Some(&current), Some(&[]))
    }

    fn jira_macro(key: &str, macro_id: &str) -> serde_json::Value {
        serde_json::json!({"type": "inlineExtension", "attrs": {
            "extensionType": "com.atlassian.confluence.macro.core", "extensionKey": "jira",
            "localId": "e-1",
            "parameters": {
                "macroParams": {"key": {"value": key}},
                "macroMetadata": {"macroId": {"value": macro_id}, "schemaVersion": {"value": "1"},
                    "title": "Jira"}}}})
    }

    fn linked(href: &str) -> serde_json::Value {
        serde_json::json!({"type": "text", "text": "the ticket", "marks": [
            {"type": "link", "attrs": {"href": href,
                "__confluenceMetadata": {"linkType": "page"}}}]})
    }

    fn status(color: &str) -> serde_json::Value {
        serde_json::json!({"type": "status",
            "attrs": {"text": "Q1", "color": color, "localId": "s-1", "style": "bold"}})
    }

    fn inline_media(id: &str) -> serde_json::Value {
        serde_json::json!({"type": "mediaInline", "attrs": {"id": id, "collection": "c",
            "type": "file", "localId": "m-1", "__fileName": "a.pdf"}})
    }

    #[test]
    fn what_a_row_refers_to_has_to_be_unchanged() {
        for (what, before, after) in [
            (
                "macro parameters",
                jira_macro("ABC-1", "m"),
                jira_macro("ABC-2", "m"),
            ),
            (
                "link",
                linked("https://example.com/1"),
                linked("https://example.com/2"),
            ),
            ("status colour", status("green"), status("red")),
            ("media", inline_media("f-1"), inline_media("f-2")),
        ] {
            // The document was read while the row said `before`.
            let outcome = keep_over_read_back(&before, &after);
            assert!(outcome.body.is_none(), "{what}: {outcome:?}");
            assert_eq!(outcome.unkept, ["a"], "{what}");
            // And a plain read-back keeps the highlight, despite what the
            // server adds.
            for same in [&before, &after] {
                let outcome = keep_over_read_back(same, same);
                assert!(outcome.body.is_some(), "{what}: {outcome:?}");
            }
        }
        // What Confluence keeps about a macro is not what it refers to.
        let outcome = keep_over_read_back(&jira_macro("ABC-1", "m"), &jira_macro("ABC-1", "n"));
        assert!(outcome.body.is_some(), "{outcome:?}");
    }

    #[test]
    fn a_read_back_keeps_highlights_beside_every_inline_node() {
        for node in [
            serde_json::json!({"type": "mention", "attrs": {"id": "u-1", "text": "@Ada",
                "accessLevel": "CONTAINER", "localId": "n-1"}}),
            serde_json::json!({"type": "emoji", "attrs": {"shortName": ":smile:",
                "id": "1f604", "text": "\u{1f604}"}}),
            serde_json::json!({"type": "date", "attrs": {"timestamp": "1700000000000"}}),
            serde_json::json!({"type": "inlineCard",
                "attrs": {"url": "https://example.com/card"}}),
        ] {
            let outcome = keep_over_read_back(&node, &node);
            assert!(outcome.body.is_some(), "{node}: {outcome:?}");
        }
    }

    #[test]
    fn does_not_keep_a_highlight_in_a_code_block() {
        // Markdown cannot say it, so the current body is built.
        let mut current = markdown_to_adf("```\nlet x = 1;\n```").unwrap();
        current.content[0].content.as_mut().unwrap()[0].marks =
            Some(vec![AdfMark::annotation("a", "inlineComment")]);
        let current = serde_json::to_value(current).unwrap();
        let new = markdown_to_adf("```\nlet x = 1;\n```").unwrap();
        let outcome = keep_added_highlights(&new, Some(&current), Some(&[]));
        assert!(outcome.body.is_none(), "{outcome:?}");
        assert_eq!(outcome.unkept, ["a"]);
    }

    #[test]
    fn keeps_a_highlight_where_the_surroundings_are_unchanged() {
        for (current, new) in [
            (
                "Alpha.\n\n[Done]{annotation-id=a}\n\nOmega.",
                "Intro.\n\nAlpha.\n\nDone\n\nOmega.\n\nMore.",
            ),
            (
                "| K | V |\n| --- | --- |\n| a | [Done]{annotation-id=a} |\n| b | x |\n\nEnd.",
                "Intro.\n\n| K | V |\n| --- | --- |\n| a | Done |\n| b | x |\n\nMore.",
            ),
            ("Some [`code`]{annotation-id=a} here.", "Some `code` here."),
        ] {
            assert!(
                kept_markdown(current, new).is_some(),
                "{new}: {:?}",
                keep(current, new)
            );
        }
    }

    #[test]
    fn leaves_listed_and_present_highlights_alone() {
        let current = serde_json::to_value(markdown_to_adf(LONG).unwrap()).unwrap();
        let plain = markdown_to_adf(LONG_PLAIN).unwrap();
        let listed = ["a".to_string()];
        for outcome in [
            // Removed on purpose.
            keep_added_highlights(&plain, Some(&current), Some(&listed)),
            // No list: nothing says the document never had it.
            keep_added_highlights(&plain, Some(&current), None),
            // Still in the body.
            keep_added_highlights(&markdown_to_adf(LONG).unwrap(), Some(&current), Some(&[])),
        ] {
            assert!(
                outcome.body.is_none() && outcome.unkept.is_empty(),
                "{outcome:?}"
            );
        }
    }

    fn strong() -> AdfMark {
        AdfMark {
            mark_type: "strong".to_string(),
            attrs: None,
            extra: serde_json::Map::new(),
        }
    }

    fn annotated(text: &str, id: &str) -> AdfNode {
        AdfNode::text_with_marks(text, vec![AdfMark::annotation(id, "inlineComment")])
    }

    fn doc(paras: Vec<Vec<AdfNode>>) -> AdfDocument {
        AdfDocument {
            version: 1,
            doc_type: "doc".to_string(),
            content: paras.into_iter().map(AdfNode::paragraph).collect(),
        }
    }

    // ── collect_annotation_runs ─────────────────────────────────────

    #[test]
    fn collect_runs_single() {
        let d = doc(vec![vec![
            AdfNode::text("The cache TTL is "),
            annotated("200ms", "aaa"),
            AdfNode::text(" by default."),
        ]]);
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["200ms"]);
    }

    #[test]
    fn collect_runs_torn_across_fragments_in_order() {
        let d = doc(vec![vec![
            AdfNode::text("The cache TTL is "),
            annotated("200ms", "aaa"),
            AdfNode::text(". Downstream services "),
            annotated("depend on this", "aaa"),
            AdfNode::text(" value."),
        ]]);
        assert_eq!(
            collect_annotation_runs(&d, "aaa"),
            vec!["200ms", "depend on this"]
        );
    }

    #[test]
    fn collect_runs_ignores_other_ids() {
        let d = doc(vec![vec![annotated("x", "bbb")]]);
        assert!(collect_annotation_runs(&d, "aaa").is_empty());
    }

    // ── classify ────────────────────────────────────────────────────

    /// Classifies what comment `aaa` covers in a document of `paragraphs`.
    fn classified(paragraphs: Vec<Vec<AdfNode>>, original: &str) -> DriftStatus {
        classify(&anchored_text(&doc(paragraphs), "aaa"), original)
    }

    #[test]
    fn classify_ok_torn_lost_drifted() {
        assert_eq!(
            classified(vec![vec![annotated("hello", "aaa")]], "hello"),
            DriftStatus::Ok
        );
        assert_eq!(
            classified(
                vec![vec![
                    annotated("hel", "aaa"),
                    AdfNode::text("p me, hel"),
                    annotated("lo", "aaa"),
                ]],
                "hello"
            ),
            DriftStatus::Torn
        );
        assert_eq!(
            classified(vec![vec![AdfNode::text("hello")]], "hello"),
            DriftStatus::MarkLost
        );
        assert_eq!(
            classified(vec![vec![annotated("goodbye", "aaa")]], "hello"),
            DriftStatus::Drifted
        );
    }

    #[test]
    fn classify_normalizes_whitespace() {
        assert_eq!(
            classified(vec![vec![annotated("a  b\n c", "aaa")]], "a b c"),
            DriftStatus::Ok
        );
    }

    /// Formatting splits an anchor into several runs without breaking it.
    #[test]
    fn classify_accepts_an_anchor_spanning_formatting() {
        let bold = AdfNode::text_with_marks(
            "brown",
            vec![strong(), AdfMark::annotation("aaa", "inlineComment")],
        );
        let paragraph = vec![
            AdfNode::text("The "),
            annotated("quick ", "aaa"),
            bold,
            annotated(" fox", "aaa"),
            AdfNode::text(" jumps."),
        ];
        assert_eq!(
            classified(vec![paragraph], "quick brown fox"),
            DriftStatus::Ok
        );
    }

    /// Between blocks, Confluence stores the selection with no separator, and
    /// another client may store one.
    #[test]
    fn classify_accepts_an_anchor_spanning_blocks() {
        let paragraphs = || {
            vec![
                vec![
                    AdfNode::text("First block "),
                    annotated("ends here.", "aaa"),
                ],
                vec![annotated("Second", "aaa"), AdfNode::text(" block.")],
            ]
        };
        for original in [
            "ends here.Second",
            "ends here. Second",
            "ends here.\nSecond",
        ] {
            assert_eq!(
                classified(paragraphs(), original),
                DriftStatus::Ok,
                "{original:?}"
            );
        }
        assert_eq!(
            classified(paragraphs(), "ends here. Third"),
            DriftStatus::Drifted
        );
        // A word break inside one block still counts.
        assert_eq!(
            classified(vec![vec![annotated("now here", "aaa")]], "nowhere"),
            DriftStatus::Drifted
        );
    }

    /// Confluence lets a selection run past a code block, which it leaves
    /// unmarked.
    #[test]
    fn classify_accepts_an_anchor_running_past_a_code_block() {
        let mut d = doc(vec![
            vec![annotated("one.", "aaa")],
            vec![annotated("two", "aaa")],
        ]);
        d.content.insert(1, AdfNode::code_block(None, "code"));
        assert_eq!(
            classify(&anchored_text(&d, "aaa"), "one.two"),
            DriftStatus::Ok
        );
    }

    #[test]
    fn classify_calls_unmarked_text_between_blocks_torn() {
        let status = classified(
            vec![
                vec![annotated("one", "aaa")],
                vec![AdfNode::text("inserted")],
                vec![annotated("two", "aaa")],
            ],
            "onetwo",
        );
        assert_eq!(status, DriftStatus::Torn);
    }

    // ── remove_annotation ───────────────────────────────────────────

    #[test]
    fn remove_annotation_strips_mark_and_collapses_empty_marks() {
        let mut d = doc(vec![vec![annotated("200ms", "aaa")]]);
        remove_annotation(&mut d, "aaa");
        assert!(collect_annotation_runs(&d, "aaa").is_empty());
        // The run had only the annotation mark, so marks collapses to None.
        let run = &d.content[0].content.as_ref().unwrap()[0];
        assert!(run.marks.is_none());
        assert_eq!(run.text.as_deref(), Some("200ms"));
    }

    #[test]
    fn remove_annotation_preserves_other_marks() {
        let run = AdfNode::text_with_marks(
            "x",
            vec![strong(), AdfMark::annotation("aaa", "inlineComment")],
        );
        let mut d = doc(vec![vec![run]]);
        remove_annotation(&mut d, "aaa");
        let run = &d.content[0].content.as_ref().unwrap()[0];
        let marks = run.marks.as_ref().unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].mark_type, "strong");
    }

    // ── apply_annotation ────────────────────────────────────────────

    fn first_para_runs(d: &AdfDocument) -> &Vec<AdfNode> {
        d.content[0].content.as_ref().unwrap()
    }

    #[test]
    fn apply_annotation_splits_substring_within_single_run() {
        let mut d = doc(vec![vec![AdfNode::text(
            "The cache TTL is 200ms by default.",
        )]]);
        apply_annotation(&mut d, "200ms", None, "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["200ms"]);
        // Round-trips: three runs "The cache TTL is " / "200ms" / " by default.".
        let runs = first_para_runs(&d);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text.as_deref(), Some("The cache TTL is "));
        assert_eq!(runs[1].text.as_deref(), Some("200ms"));
        assert_eq!(runs[2].text.as_deref(), Some(" by default."));
    }

    #[test]
    fn apply_annotation_cross_run_phrase_split_by_formatting() {
        // "the bold word" is split across three runs by a strong mark.
        let mut d = doc(vec![vec![
            AdfNode::text("say the "),
            AdfNode::text_with_marks("bold", vec![strong()]),
            AdfNode::text(" word now"),
        ]]);
        apply_annotation(&mut d, "the bold word", None, "aaa").unwrap();
        // The joined annotated text spans the phrase.
        assert_eq!(collect_annotation_runs(&d, "aaa").concat(), "the bold word");
        // The strong mark is preserved on the "bold" run alongside the annotation.
        let bold_run = first_para_runs(&d)
            .iter()
            .find(|n| n.text.as_deref() == Some("bold"))
            .unwrap();
        let marks = bold_run.marks.as_ref().unwrap();
        assert!(marks.iter().any(|m| m.mark_type == "strong"));
        assert!(marks.iter().any(|m| is_target_annotation(m, "aaa")));
    }

    #[test]
    fn apply_annotation_respects_match_index() {
        let mut d = doc(vec![vec![AdfNode::text("foo bar foo baz foo")]]);
        apply_annotation(&mut d, "foo", Some(2), "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["foo"]);
        // The annotated "foo" is the middle occurrence: preceded by "foo bar ".
        let runs = first_para_runs(&d);
        let annotated_pos = runs.iter().position(|n| has_annotation(n, "aaa")).unwrap();
        let before: String = runs[..annotated_pos]
            .iter()
            .filter_map(|n| n.text.clone())
            .collect();
        assert_eq!(before, "foo bar ");
    }

    #[test]
    fn apply_annotation_ambiguous_without_index_errors() {
        let mut d = doc(vec![vec![AdfNode::text("foo and foo")]]);
        let err = apply_annotation(&mut d, "foo", None, "aaa").unwrap_err();
        assert!(err.to_string().contains("appears 2 times"));
    }

    #[test]
    fn apply_annotation_not_found_errors() {
        let mut d = doc(vec![vec![AdfNode::text("hello world")]]);
        let err = apply_annotation(&mut d, "missing", None, "aaa").unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn apply_annotation_index_out_of_range_errors() {
        let mut d = doc(vec![vec![AdfNode::text("foo foo")]]);
        let err = apply_annotation(&mut d, "foo", Some(3), "aaa").unwrap_err();
        assert!(err.to_string().contains("out of range"));
    }

    #[test]
    fn apply_annotation_cross_block_not_matched() {
        // The phrase spans two paragraphs — not a contiguous run.
        let mut d = doc(vec![
            vec![AdfNode::text("end of first")],
            vec![AdfNode::text("second begins")],
        ]);
        let err = apply_annotation(&mut d, "first second", None, "aaa").unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn apply_annotation_matches_occurrence_in_second_block() {
        let mut d = doc(vec![
            vec![AdfNode::text("alpha here")],
            vec![AdfNode::text("beta there")],
        ]);
        apply_annotation(&mut d, "beta", None, "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["beta"]);
    }

    // ── remove + apply round trip (the reanchor core) ───────────────

    #[test]
    fn reanchor_core_moves_mark_from_old_to_new_run() {
        // Mark starts torn across two fragments; reanchor should move it whole.
        let mut d = doc(vec![vec![
            AdfNode::text("The cache TTL is "),
            annotated("200ms", "aaa"),
            AdfNode::text(". Downstream services "),
            annotated("depend on this", "aaa"),
            AdfNode::text(" value, so it is fixed."),
        ]]);
        remove_annotation(&mut d, "aaa");
        assert!(collect_annotation_runs(&d, "aaa").is_empty());
        apply_annotation(
            &mut d,
            "Downstream services depend on this value",
            None,
            "aaa",
        )
        .unwrap();
        assert_eq!(
            collect_annotation_runs(&d, "aaa").concat(),
            "Downstream services depend on this value"
        );
    }

    #[test]
    fn apply_annotation_handles_multibyte_text() {
        let mut d = doc(vec![vec![AdfNode::text("café serves 200ms résumé")]]);
        apply_annotation(&mut d, "200ms", None, "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["200ms"]);
        // Surrounding multibyte text is preserved intact.
        let joined: String = first_para_runs(&d)
            .iter()
            .filter_map(|n| n.text.clone())
            .collect();
        assert_eq!(joined, "café serves 200ms résumé");
    }

    // ── audit / reanchor over a mocked Confluence API ───────────────

    use crate::atlassian::client::AtlassianClient;

    fn mock_api(server: &wiremock::MockServer) -> ConfluenceApi {
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        ConfluenceApi::new(client)
    }

    /// Mounts the page-read endpoints (`get_content` + its space lookup) so the
    /// page returns `page` as its ADF body.
    async fn mount_page(server: &wiremock::MockServer, id: &str, page: &AdfDocument) {
        mount_page_at_version(server, id, page, 1).await;
    }

    async fn mount_page_at_version(
        server: &wiremock::MockServer,
        id: &str,
        page: &AdfDocument,
        version: u32,
    ) {
        let value = serde_json::to_string(page).unwrap();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Mock",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": version},
                    "body": {"atlas_doc_format": {"value": value}}
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    async fn mount_inline_comments(
        server: &wiremock::MockServer,
        id: &str,
        body: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{id}/inline-comments"
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Mounts the version listing of page `id`: version `n` was created at
    /// 10:00 on day `n`.
    async fn mount_versions(server: &wiremock::MockServer, id: &str, numbers: &[u32]) {
        let results: Vec<_> = numbers
            .iter()
            .map(|n| serde_json::json!({"number": n, "createdAt": format!("2026-05-0{n}T10:00:00.000Z")}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{id}/versions"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": results})),
            )
            .mount(server)
            .await;
    }

    /// Confluence rewrites `inlineOriginalSelection` to what the mark covers on
    /// a page edit, so the highlight comes from the version the comment was made
    /// on.
    #[tokio::test]
    async fn audit_reads_the_original_highlight_from_the_page_history() {
        let server = wiremock::MockServer::start().await;
        let before = doc(vec![vec![annotated("alpha text", "aaa")]]);
        let after = doc(vec![vec![annotated("beta words", "aaa")]]);
        for (version, page) in [(1, &before), (2, &after)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param(
                    "version",
                    version.to_string(),
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "12345", "title": "Mock", "status": "current", "spaceId": "98",
                        "version": {"number": version},
                        "body": {"atlas_doc_format": {
                            "value": serde_json::to_string(page).unwrap()
                        }}
                    }),
                ))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        mount_page_at_version(&server, "12345", &after, 2).await;
        mount_versions(&server, "12345", &[2, 1]).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({"results": [
                // Made between the two versions.
                {"id": "ic1", "resolutionStatus": "resolved",
                 "version": {"number": 1, "authorId": "a", "createdAt": "2026-05-01T11:00:00.000Z"},
                 "properties": {"inlineMarkerRef": "aaa",
                                "inlineOriginalSelection": "beta words"}}
            ]}),
        )
        .await;

        let api = mock_api(&server);
        let reports = audit_inline_comments(&api, ConfluenceContentType::Page, "12345")
            .await
            .unwrap();

        assert_eq!(reports[0].original_selection, "alpha text");
        assert_eq!(reports[0].status, DriftStatus::Drifted);
        assert_eq!(reports[0].resolution_status.as_deref(), Some("resolved"));
    }

    /// A comment made while the page was being edited is not marked on the
    /// version current at the time.
    #[tokio::test]
    async fn audit_falls_back_to_the_stored_selection() {
        let server = wiremock::MockServer::start().await;
        let page = doc(vec![vec![annotated("stored", "aaa")]]);
        let unmarked = doc(vec![vec![AdfNode::text("stored")]]);
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Mock", "status": "current", "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {
                        "value": serde_json::to_string(&unmarked).unwrap()
                    }}
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        mount_page_at_version(&server, "12345", &page, 2).await;
        mount_versions(&server, "12345", &[2, 1]).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({"results": [
                {"id": "ic1",
                 "version": {"number": 1, "authorId": "a", "createdAt": "2026-05-01T11:00:00.000Z"},
                 "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "stored"}}
            ]}),
        )
        .await;

        let api = mock_api(&server);
        let reports = audit_inline_comments(&api, ConfluenceContentType::Page, "12345")
            .await
            .unwrap();

        assert_eq!(reports[0].original_selection, "stored");
        assert_eq!(reports[0].status, DriftStatus::Ok);
    }

    #[tokio::test]
    async fn audit_classifies_ok_mark_lost_and_drifted() {
        let server = wiremock::MockServer::start().await;
        let page = doc(vec![vec![
            AdfNode::text("The cache TTL is "),
            annotated("200ms", "aaa"),
            AdfNode::text(" by default. "),
            annotated("wrong", "bbb"),
            AdfNode::text(" end."),
        ]]);
        mount_page(&server, "12345", &page).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "200ms"}},
                    {"id": "ic2", "version": {"authorId": "b", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "zzz", "inlineOriginalSelection": "missing text"}},
                    {"id": "ic3", "version": {"authorId": "c", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "bbb", "inlineOriginalSelection": "200ms"}}
                ]
            }),
        )
        .await;

        let api = mock_api(&server);
        let drifts = audit_inline_comments(&api, ConfluenceContentType::Page, "12345")
            .await
            .unwrap();
        assert_eq!(drifts.len(), 3);

        let ic1 = drifts.iter().find(|d| d.comment_id == "ic1").unwrap();
        assert_eq!(ic1.status, DriftStatus::Ok);
        assert_eq!(ic1.current_anchored_text.as_deref(), Some("200ms"));

        let ic2 = drifts.iter().find(|d| d.comment_id == "ic2").unwrap();
        assert_eq!(ic2.status, DriftStatus::MarkLost);
        assert!(ic2.current_anchored_text.is_none());
        assert!(ic2.suggested_new_anchor.is_none());

        let ic3 = drifts.iter().find(|d| d.comment_id == "ic3").unwrap();
        assert_eq!(ic3.status, DriftStatus::Drifted);
        assert_eq!(ic3.current_anchored_text.as_deref(), Some("wrong"));
        assert_eq!(ic3.suggested_new_anchor.as_deref(), Some("200ms"));
        assert_eq!(ic3.suggested_match_count, Some(1));
    }

    #[tokio::test]
    async fn reanchor_moves_mark_and_puts_bumped_version() {
        let server = wiremock::MockServer::start().await;
        let page = doc(vec![vec![
            AdfNode::text("Before "),
            annotated("old", "aaa"),
            AdfNode::text(" and 200ms here."),
        ]]);
        mount_page(&server, "12345", &page).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"version": {"number": 2}}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let outcome = reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap();
        assert_eq!(outcome.new_anchor_text, "200ms");
        assert_eq!(outcome.previous_anchored_text.as_deref(), Some("old"));
        assert!(!outcome.dry_run);

        // Inspect the PUT body: the mark must now sit on "200ms", not "old".
        let requests = server.received_requests().await.unwrap();
        let put = requests
            .iter()
            .find(|r| r.method == wiremock::http::Method::PUT)
            .unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
        let adf_value = sent["body"]["value"].as_str().unwrap();
        let updated: AdfDocument = serde_json::from_str(adf_value).unwrap();
        assert_eq!(collect_annotation_runs(&updated, "aaa"), vec!["200ms"]);
    }

    #[tokio::test]
    async fn reanchor_does_not_overwrite_a_page_changed_after_it_was_read() {
        let server = wiremock::MockServer::start().await;
        let page = doc(vec![vec![
            annotated("old", "aaa"),
            AdfNode::text(" and 200ms here."),
        ]]);
        // The first read sees version 1; by the time of the update the page is
        // at version 2.
        let value = serde_json::to_string(&page).unwrap();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Mock",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": value}}
                })),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_page_at_version(&server, "12345", &page, 2).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let err = reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Version conflict"), "{err}");
    }

    #[tokio::test]
    async fn reanchor_dry_run_does_not_put() {
        let server = wiremock::MockServer::start().await;
        let page = doc(vec![vec![
            AdfNode::text("Before "),
            annotated("old", "aaa"),
            AdfNode::text(" and 200ms here."),
        ]]);
        mount_page(&server, "12345", &page).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;
        // No PUT is mounted: if reanchor tried to write, update_content would 404.

        let api = mock_api(&server);
        let outcome = reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            true,
        )
        .await
        .unwrap();
        assert!(outcome.dry_run);

        let requests = server.received_requests().await.unwrap();
        assert!(!requests
            .iter()
            .any(|r| r.method == wiremock::http::Method::PUT));
    }

    #[tokio::test]
    async fn reanchor_dry_run_refuses_a_page_the_write_would_refuse() {
        for status in ["trashed", "archived"] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "12345", "title": "Mock", "status": status, "spaceId": "98",
                        "version": {"number": 2},
                        "body": {"atlas_doc_format": {"value":
                            "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
                    }),
                ))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"key": "ENG"})),
                )
                .mount(&server)
                .await;
            mount_inline_comments(
                &server,
                "12345",
                serde_json::json!({
                    "results": [
                        {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                         "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                    ]
                }),
            )
            .await;

            let api = mock_api(&server);
            let err = reanchor_inline_comment(
                &api,
                ConfluenceContentType::Page,
                "12345",
                "ic1",
                "200ms",
                None,
                OnEditorDraft::Refuse(None),
                true,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(status), "{err}");
        }
    }

    #[tokio::test]
    async fn reanchor_rebuilds_unresolved_media_from_storage_and_refuses_broken_storage() {
        let mut page = doc(vec![vec![
            AdfNode::text("Before "),
            annotated("old", "aaa"),
            AdfNode::text(" and 200ms here."),
        ]]);
        // An image whose attachment is in the trash, as Confluence reads it.
        page.content.push(
            serde_json::from_value(serde_json::json!({
                "type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                    {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID",
                        "collection": ""}}]
            }))
            .unwrap(),
        );

        // 1. Storage already holds `UNKNOWN_ATTACHMENT`: refused with no PUT.
        let server = wiremock::MockServer::start().await;
        mount_page(&server, "12345", &page).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("body-format", "storage"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Mock", "status": "current", "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"storage": {"representation": "storage", "value":
                        "<p>Before old and 200ms here.</p><ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>"
                    }}
                })),
            )
            .mount(&server)
            .await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;

        let api = mock_api(&server);
        for dry_run in [true, false] {
            let err = reanchor_inline_comment(
                &api,
                ConfluenceContentType::Page,
                "12345",
                "ic1",
                "200ms",
                None,
                OnEditorDraft::Refuse(None),
                dry_run,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                err.starts_with("Refusing to write page 12345: its body holds an image whose"),
                "{err}"
            );
        }
        let requests = server.received_requests().await.unwrap();
        assert!(!requests
            .iter()
            .any(|r| r.method == wiremock::http::Method::PUT));

        // 2. Storage holds `<ri:attachment ri:filename="diagram.png" />`:
        // reanchor succeeds and sends `representation: "storage"`.
        let server = wiremock::MockServer::start().await;
        mount_page(&server, "12345", &page).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("body-format", "storage"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Mock", "status": "current", "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"storage": {"representation": "storage", "value":
                        "<p>Before old and 200ms here.</p><ac:image><ri:attachment ri:filename=\"diagram.png\" /></ac:image>"
                    }}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/contentbody/convert/async/storage",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"asyncId": "reanchor-1"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/contentbody/convert/async/reanchor-1",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "status": "COMPLETED",
                    "representation": "storage",
                    "value": "<p>Before old and <ac:inline-comment-marker ac:ref=\"aaa\">200ms</ac:inline-comment-marker> here.</p><ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "12345", "version": {"number": 2}})),
            )
            .mount(&server)
            .await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;

        let api = mock_api(&server);
        reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            true,
        )
        .await
        .unwrap();
        let outcome = reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap();
        assert_eq!(outcome.new_anchor_text, "200ms");
        let puts: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["body"]["representation"], "storage");
        assert!(puts[0]["body"]["value"]
            .as_str()
            .unwrap()
            .contains("<ri:attachment ri:filename=\"diagram.png\" />"));
    }

    #[tokio::test]
    async fn reanchor_unknown_comment_errors() {
        let server = wiremock::MockServer::start().await;
        mount_inline_comments(&server, "12345", serde_json::json!({ "results": [] })).await;
        let api = mock_api(&server);
        let err = reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "nope",
            "x",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    /// The two ways Confluence gives an inline comment no marker: an empty one,
    /// as on a reply left behind when the first comment of its thread is
    /// deleted, and none.
    fn unanchored(id: &str, marker: Option<&str>) -> serde_json::Value {
        let mut comment = serde_json::json!({
            "id": id,
            "version": {"authorId": "a", "createdAt": "2026-05-02T12:00:00.000Z"},
            "resolutionStatus": "open",
            "properties": {"inlineOriginalSelection": "200ms"}
        });
        if let Some(marker) = marker {
            comment["properties"]["inlineMarkerRef"] = serde_json::json!(marker);
        }
        comment
    }

    #[tokio::test]
    async fn reanchor_refuses_a_comment_anchored_to_no_text() {
        for marker in [Some(""), None] {
            for dry_run in [true, false] {
                let server = wiremock::MockServer::start().await;
                mount_inline_comments(
                    &server,
                    "12345",
                    serde_json::json!({"results": [unanchored("ic1", marker)]}),
                )
                .await;
                let err = reanchor_inline_comment(
                    &mock_api(&server),
                    ConfluenceContentType::Page,
                    "12345",
                    "ic1",
                    "200ms",
                    None,
                    OnEditorDraft::Refuse(None),
                    dry_run,
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "Inline comment ic1 is anchored to no text: Confluence gives it no marker, \
                     as for a reply left behind when the first comment of its thread is deleted. \
                     There is no highlight to move, so nothing was changed. To comment on the \
                     text, add a new inline comment (`comment add-inline`, MCP: \
                     `confluence_comment_add_inline`)"
                );
                // Neither the page nor its history is read, and nothing is
                // written.
                let requests = server.received_requests().await.unwrap();
                assert_eq!(requests.len(), 1, "{requests:?}");
            }
        }
    }

    #[tokio::test]
    async fn reanchor_lost_mark_reports_no_previous_text() {
        let server = wiremock::MockServer::start().await;
        // The page no longer bears marker "aaa" anywhere — the mark was lost.
        let page = doc(vec![vec![AdfNode::text("Plain text with 200ms here.")]]);
        mount_page(&server, "12345", &page).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let outcome = reanchor_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap();
        assert!(outcome.previous_anchored_text.is_none());
        assert_eq!(outcome.new_anchor_text, "200ms");
    }

    /// A page that holds a mark with an empty ID, as a re-anchor of an
    /// unanchored comment once wrote, does not make that mark any comment's.
    #[tokio::test]
    async fn audit_reports_comments_anchored_to_no_text_as_unanchored() {
        let server = wiremock::MockServer::start().await;
        let page = doc(vec![vec![
            annotated("200ms", ""),
            annotated("budget", "aaa"),
        ]]);
        mount_page(&server, "12345", &page).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    unanchored("ic1", Some("")),
                    unanchored("ic2", None),
                    {"id": "ic3", "version": {"authorId": "b", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "budget"}},
                    {"id": "ic4", "version": {"authorId": "b", "createdAt": "t"}}
                ]
            }),
        )
        .await;

        let drifts =
            audit_inline_comments(&mock_api(&server), ConfluenceContentType::Page, "12345")
                .await
                .unwrap();
        assert_eq!(drifts.len(), 4);
        for (drift, original) in [
            (&drifts[0], "200ms"),
            (&drifts[1], "200ms"),
            (&drifts[3], ""),
        ] {
            assert_eq!(drift.status, DriftStatus::Unanchored, "{drift:?}");
            assert_eq!(drift.marker_ref, None);
            assert_eq!(drift.original_selection, original);
            assert_eq!(drift.current_anchored_text, None);
            // The highlight is on the page, but the comment cannot be moved.
            assert_eq!(drift.suggested_new_anchor, None);
            assert_eq!(drift.suggested_match_count, None);
        }
        assert_eq!(drifts[0].resolution_status.as_deref(), Some("open"));
        assert_eq!(drifts[2].status, DriftStatus::Ok);
        assert_eq!(drifts[2].marker_ref.as_deref(), Some("aaa"));
        // The unanchored comments are dated, but have no mark to look for in
        // the history, so it is not listed.
        let requests = server.received_requests().await.unwrap();
        assert!(
            !requests.iter().any(|r| r.url.path().ends_with("/versions")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn audit_page_without_adf_body_reports_mark_lost() {
        let server = wiremock::MockServer::start().await;
        // Page response carries no `body` — `fetch_page_adf` yields an empty doc.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Mock",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "200ms"}}
                ]
            }),
        )
        .await;

        let api = mock_api(&server);
        let drifts = audit_inline_comments(&api, ConfluenceContentType::Page, "12345")
            .await
            .unwrap();
        assert_eq!(drifts.len(), 1);
        assert_eq!(drifts[0].status, DriftStatus::MarkLost);
        // The empty page contains no occurrence of the original selection.
        assert!(drifts[0].suggested_new_anchor.is_none());
    }

    // ── edge branches in the anchor-application walk ────────────────

    #[test]
    fn apply_annotation_empty_anchor_errors() {
        let mut d = doc(vec![vec![AdfNode::text("hello")]]);
        let err = apply_annotation(&mut d, "", None, "aaa").unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
    }

    #[test]
    fn apply_annotation_match_in_first_block_leaves_later_blocks_untouched() {
        let mut d = doc(vec![
            vec![AdfNode::text("alpha here")],
            vec![AdfNode::text("beta there")],
        ]);
        apply_annotation(&mut d, "alpha", None, "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["alpha"]);
        // The second paragraph is untouched (a single unsplit run).
        let second = d.content[1].content.as_ref().unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].text.as_deref(), Some("beta there"));
    }

    fn hard_break() -> AdfNode {
        AdfNode {
            node_type: "hardBreak".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn apply_annotation_spans_reset_at_inline_non_text_nodes() {
        // "foo" appears once before and once after a hard break: two separate
        // spans, so the anchor is ambiguous and match_index selects the first.
        let mut d = doc(vec![vec![
            AdfNode::text("see foo here"),
            hard_break(),
            AdfNode::text("and foo there"),
        ]]);
        apply_annotation(&mut d, "foo", Some(1), "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["foo"]);
        // The annotated occurrence is the one before the break.
        let runs = first_para_runs(&d);
        let pos = runs.iter().position(|n| has_annotation(n, "aaa")).unwrap();
        let break_pos = runs
            .iter()
            .position(|n| n.node_type == "hardBreak")
            .unwrap();
        assert!(pos < break_pos);
    }

    #[test]
    fn apply_annotation_preserves_empty_text_runs() {
        let mut d = doc(vec![vec![AdfNode::text(""), AdfNode::text("foo bar")]]);
        apply_annotation(&mut d, "foo", None, "aaa").unwrap();
        assert_eq!(collect_annotation_runs(&d, "aaa"), vec!["foo"]);
        // The empty run survives the split untouched.
        let runs = first_para_runs(&d);
        assert_eq!(runs[0].text.as_deref(), Some(""));
    }

    #[test]
    fn count_occurrences_includes_overlapping_matches() {
        assert_eq!(count_occurrences("aaaa", "aa"), 3);
        assert_eq!(count_occurrences("one two one", "one"), 2);
        assert_eq!(count_occurrences("\u{e9}\u{e9}\u{e9}", "\u{e9}\u{e9}"), 2);
        assert_eq!(count_occurrences("abc", "abcd"), 0);
        assert_eq!(count_occurrences("abc", ""), 0);
    }

    #[test]
    fn selectable_text_is_all_text_outside_code_blocks() {
        let d: AdfDocument = serde_json::from_value(serde_json::json!({
            "version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "a "},
                    {"type": "status", "attrs": {"text": "S", "color": "blue"}},
                    {"type": "text", "text": " b", "marks": [{"type": "code"}]},
                    {"type": "hardBreak"},
                    {"type": "text", "text": "c"}
                ]},
                {"type": "codeBlock", "content": [{"type": "text", "text": "code"}]},
                {"type": "expand", "attrs": {"title": "T"}, "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "d"}]},
                    {"type": "codeBlock", "content": [{"type": "text", "text": "nested"}]}
                ]},
                {"type": "paragraph", "content": [{"type": "text", "text": "e"}]}
            ]
        }))
        .unwrap();
        assert_eq!(selectable_text(&d), "a  bcde");
        assert!(code_block_contains(&d, "nest"));
        assert!(!code_block_contains(&d, "a "));
    }

    #[test]
    fn apply_annotation_skips_code_blocks_and_counts_overlaps() {
        let mut d = doc(vec![vec![AdfNode::text("aaa")]]);
        d.content.insert(0, AdfNode::code_block(None, "aa in code"));
        assert_eq!(count_anchor_occurrences(&d, "aa"), 2);
        apply_annotation(&mut d, "aa", Some(2), "aaa-id").unwrap();

        assert!(collect_runs_in(&d.content[0], "aaa-id").is_empty());
        let runs = d.content[1].content.as_ref().unwrap();
        assert_eq!(runs[0].text.as_deref(), Some("a"));
        assert_eq!(runs[1].text.as_deref(), Some("aa"));
        assert!(has_annotation(&runs[1], "aaa-id"));

        let err = apply_annotation(&mut d, "in code", None, "x").unwrap_err();
        assert!(err.to_string().contains("code block"), "{err}");
    }

    fn collect_runs_in(node: &AdfNode, marker: &str) -> Vec<String> {
        let mut out = Vec::new();
        collect_runs_in_node(node, marker, &mut out);
        out
    }

    #[test]
    fn apply_in_children_is_noop_once_applied() {
        // The short-circuit guard: once the target occurrence has been
        // annotated, later subtree walks must leave nodes untouched even if
        // they contain further matches.
        let mut state = ApplyState {
            anchor: "foo".to_string(),
            marker_id: "aaa".to_string(),
            target: 1,
            current: 0,
            applied: true,
        };
        let mut children = vec![AdfNode::text("foo bar")];
        apply_in_children(&mut children, &mut state);
        assert_eq!(children.len(), 1);
        assert!(children[0].marks.is_none());
        assert_eq!(children[0].text.as_deref(), Some("foo bar"));
    }

    // ── check_write_anchors ─────────────────────────────────────────

    #[test]
    fn anchor_changes_finds_dropped_and_reworded_marks() {
        let current = doc(vec![
            vec![AdfNode::text("See "), annotated("the plan", "a")],
            vec![annotated("the budget", "b")],
            vec![annotated("the date", "c")],
            vec![annotated("the move", "d")],
        ]);
        // `a` reworded, `b` dropped with its text, `c` dropped with its text
        // kept, `d` kept as it was.
        let new = doc(vec![
            vec![AdfNode::text("See "), annotated("the new plan", "a")],
            vec![AdfNode::text("the date")],
            vec![AdfNode::text("x "), annotated("the move", "d")],
        ]);
        assert_eq!(
            anchor_changes(&current, &new),
            AnchorChanges {
                dropped: vec!["b".to_string(), "c".to_string()],
                reworded: vec![(
                    "a".to_string(),
                    "the plan".to_string(),
                    "the new plan".to_string()
                )],
            }
        );
    }

    #[test]
    fn anchor_changes_ignores_order_formatting_and_whitespace() {
        let current = doc(vec![
            vec![annotated("one", "a")],
            vec![annotated("two  words", "b")],
        ]);
        let mut bold = annotated("two", "b");
        bold.marks.as_mut().unwrap().push(strong());
        let new = doc(vec![
            vec![bold, annotated(" words", "b")],
            vec![annotated("one", "a")],
        ]);
        assert_eq!(anchor_changes(&current, &new), AnchorChanges::default());
        let plain = doc(vec![vec![AdfNode::text("no comments")]]);
        assert_eq!(anchor_changes(&plain, &plain), AnchorChanges::default());
    }

    #[test]
    fn annotation_ids_reads_marks_on_any_node_once() {
        let mut mention = AdfNode::mention("u1", "@someone");
        mention.marks = Some(vec![AdfMark::annotation("m", "inlineComment")]);
        let d = doc(vec![vec![
            annotated("a", "x"),
            mention,
            AdfNode::text_with_marks("b", vec![strong()]),
            annotated("c", "x"),
        ]]);
        assert_eq!(annotation_ids(&d), ["x", "m"]);

        // A mark without an ID anchors nothing.
        let unnamed = AdfNode::text_with_marks(
            "b",
            vec![AdfMark {
                mark_type: "annotation".to_string(),
                attrs: Some(serde_json::json!({"annotationType": "inlineComment"})),
                extra: serde_json::Map::new(),
            }],
        );
        assert!(annotation_ids(&doc(vec![vec![unnamed]])).is_empty());

        // JFM drops a line break's marks, so they are not compared.
        let mut line_break = AdfNode::hard_break();
        line_break.marks = Some(vec![AdfMark::annotation("h", "inlineComment")]);
        let d = doc(vec![vec![annotated("a", "x"), line_break]]);
        assert_eq!(annotation_ids(&d), ["x"]);
    }

    /// A site whose page and blog post `12345` list their inline comments
    /// with a fixed answer.
    struct CommentsApi {
        server: wiremock::MockServer,
        api: ConfluenceApi,
    }

    impl CommentsApi {
        async fn answering(response: wiremock::ResponseTemplate) -> Self {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path_regex(
                    r"^/wiki/api/v2/(pages|blogposts)/12345/inline-comments$",
                ))
                .respond_with(response)
                .mount(&server)
                .await;
            let api = mock_api(&server);
            Self { server, api }
        }

        async fn new(comments: Vec<serde_json::Value>) -> Self {
            Self::answering(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": comments })),
            )
            .await
        }

        async fn failing() -> Self {
            Self::answering(wiremock::ResponseTemplate::new(500).set_body_string("boom")).await
        }

        /// How many times the comments were listed.
        async fn listings(&self) -> usize {
            self.server.received_requests().await.unwrap().len()
        }
    }

    fn inline(id: &str, marker: &str, status: Option<&str>) -> serde_json::Value {
        let mut comment = serde_json::json!({
            "id": id,
            "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
            "properties": {
                "inlineMarkerRef": marker,
                "inlineOriginalSelection": format!("original {marker}")
            }
        });
        if let Some(status) = status {
            comment["resolutionStatus"] = serde_json::json!(status);
        }
        comment
    }

    fn item(body: &AdfDocument, content_type: ConfluenceContentType) -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Page".to_string(),
            body_adf: Some(serde_json::to_value(body).unwrap()),
            metadata: ContentMetadata::Confluence {
                content_type,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(3),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    /// A page with comments `a` ("rollout plan"), `b` ("budget review") and
    /// `c` ("hiring freeze") anchored.
    fn commented() -> AdfDocument {
        doc(vec![
            vec![AdfNode::text("About the "), annotated("rollout plan", "a")],
            vec![annotated("budget review", "b")],
            vec![annotated("hiring freeze", "c")],
        ])
    }

    async fn check(
        api: &CommentsApi,
        current: &AdfDocument,
        new: &AdfDocument,
        on_detach: OnDetach,
    ) -> Result<Vec<String>> {
        check_write_anchors(
            &api.api,
            "12345",
            &item(current, ConfluenceContentType::Page),
            new,
            on_detach,
        )
        .await
    }

    const REFUSE: OnDetach = OnDetach::Refuse(Some("pass --detach-comments"));

    #[tokio::test]
    async fn a_write_that_keeps_every_anchor_lists_no_comments() {
        let api = CommentsApi::failing().await;
        let current = commented();
        assert!(check(&api, &current, &current, REFUSE)
            .await
            .unwrap()
            .is_empty());
        let mut grown = commented();
        grown
            .content
            .push(AdfNode::paragraph(vec![AdfNode::text("More")]));
        assert!(check(&api, &current, &grown, REFUSE)
            .await
            .unwrap()
            .is_empty());
        // Nor does a page without inline comments.
        let plain = doc(vec![vec![AdfNode::text("Plain")]]);
        assert!(check(&api, &plain, &doc(vec![]), REFUSE)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(api.listings().await, 0);
    }

    #[tokio::test]
    async fn dropping_the_anchor_of_open_comments_is_refused_naming_them() {
        let api = CommentsApi::new(vec![
            inline("101", "a", Some("open")),
            inline("102", "b", Some("reopened")),
            inline("103", "c", Some("open")),
        ])
        .await;
        let new = doc(vec![
            vec![AdfNode::text("hiring freeze")],
            vec![annotated("budget review", "b")],
        ]);
        let err = check(&api, &commented(), &new, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Refusing to write page 12345: the new body drops the highlight of 2 open inline \
             comments (comment 101 on \"rollout plan\"; comment 103 on \"hiring freeze\"). \
             Confluence would keep them open but attached to no text, and nobody is told. Keep \
             the `annotation-id` spans that `read` shows around the commented text. To detach \
             them anyway, pass --detach-comments"
        );
        assert_eq!(api.listings().await, 1);
    }

    /// A mark with an empty ID anchors no comment, so dropping one needs no
    /// comments listed, and is not refused when they cannot be.
    #[tokio::test]
    async fn dropping_a_mark_with_an_empty_id_lists_no_comments() {
        let api = CommentsApi::failing().await;
        let current = doc(vec![vec![annotated("rollout plan", "")]]);
        let new = doc(vec![vec![AdfNode::text("rollout plan")]]);
        assert!(check(&api, &current, &new, REFUSE)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(api.listings().await, 0);
    }

    #[tokio::test]
    async fn a_refusal_without_a_hint_offers_no_override() {
        let api = CommentsApi::new(vec![inline("101", "a", None)]).await;
        let err = check(&api, &commented(), &doc(vec![]), OnDetach::Refuse(None))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("1 open inline comment (comment 101"), "{err}");
        assert!(err.contains("keep it open"), "{err}");
        assert!(!err.contains("anyway"), "{err}");
    }

    #[tokio::test]
    async fn an_allowed_detach_is_a_warning() {
        let api = CommentsApi::new(vec![inline("101", "a", Some("open"))]).await;
        let mut current = commented();
        current.content.truncate(1);
        let warnings = check(&api, &current, &doc(vec![]), OnDetach::Allow)
            .await
            .unwrap();
        assert_eq!(
            warnings,
            [
                "detaching 1 open inline comment from the text of page 12345 (comment 101 on \
                 \"rollout plan\"); `comment reanchor` (MCP: `confluence_comment_reanchor`) \
                 attaches one to text again"
            ]
        );
    }

    #[tokio::test]
    async fn resolved_detached_and_unknown_anchors_are_not_reported() {
        // `a` is resolved, `b` dangling, and `c` belongs to no comment listed;
        // `z` is open but its mark was already gone from the page.
        let api = CommentsApi::new(vec![
            inline("101", "a", Some("resolved")),
            inline("102", "b", Some("DANGLING")),
            inline("109", "z", Some("open")),
        ])
        .await;
        let warnings = check(&api, &commented(), &doc(vec![]), REFUSE)
            .await
            .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(api.listings().await, 1);
    }

    #[tokio::test]
    async fn rewording_commented_text_is_a_warning() {
        let api = CommentsApi::new(vec![
            inline("101", "a", Some("open")),
            inline("102", "b", Some("resolved")),
        ])
        .await;
        let new = doc(vec![
            vec![AdfNode::text("About the "), annotated("release plan", "a")],
            vec![annotated("spending review", "b")],
            vec![annotated("hiring freeze", "c")],
        ]);
        let warnings = check(&api, &commented(), &new, REFUSE).await.unwrap();
        assert_eq!(
            warnings,
            ["inline comment 101 will highlight \"release plan\" instead of \"rollout plan\""]
        );
    }

    #[tokio::test]
    async fn a_comment_on_a_node_without_text_is_named_by_its_original_highlight() {
        let mut mention = AdfNode::mention("u1", "@someone");
        mention.marks = Some(vec![AdfMark::annotation("m", "inlineComment")]);
        let current = doc(vec![vec![mention]]);
        let api = CommentsApi::new(vec![inline("101", "m", Some("open"))]).await;
        let err = check(&api, &current, &doc(vec![]), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("comment 101 on \"original m\""), "{err}");
    }

    #[tokio::test]
    async fn a_blog_post_is_named_as_one() {
        let api = CommentsApi::new(vec![inline("101", "a", Some("open"))]).await;
        let err = check_write_anchors(
            &api.api.content(ConfluenceContentType::BlogPost),
            "12345",
            &item(&commented(), ConfluenceContentType::BlogPost),
            &doc(vec![]),
            REFUSE,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("Refusing to write blog post 12345"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn comments_that_cannot_be_listed_refuse_a_detach_unless_allowed() {
        let api = CommentsApi::failing().await;
        let err = check(&api, &commented(), &doc(vec![]), REFUSE)
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.starts_with(
                "The new body drops inline-comment highlights of page 12345, but its inline \
                 comments could not be listed to see which are open. Nothing was written. To \
                 write without the check, pass --detach-comments"
            ),
            "{message}"
        );
        assert!(message.contains("500"), "{message}");
        let err = check(&api, &commented(), &doc(vec![]), OnDetach::Refuse(None))
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("without the check"), "{err}");

        for (new, on_detach) in [
            (doc(vec![]), OnDetach::Allow),
            // Only a reworded highlight is at stake.
            (
                doc(vec![
                    vec![AdfNode::text("About the "), annotated("release plan", "a")],
                    vec![annotated("budget review", "b")],
                    vec![annotated("hiring freeze", "c")],
                ]),
                REFUSE,
            ),
        ] {
            let warnings = check(&api, &commented(), &new, on_detach).await.unwrap();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].starts_with("the inline comments of page 12345 could not be listed ("),
                "{warnings:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_page_body_that_is_not_adf_is_not_checked() {
        let api = CommentsApi::new(Vec::new()).await;
        let mut page = item(&commented(), ConfluenceContentType::Page);
        page.body_adf = Some(serde_json::json!({"content": 5}));
        let warnings = check_write_anchors(&api.api, "12345", &page, &doc(vec![]), REFUSE)
            .await
            .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "the current body of page 12345 could not be read (failed to parse page ADF"
            ),
            "{warnings:?}"
        );
        assert_eq!(api.listings().await, 0);
    }

    #[tokio::test]
    async fn content_read_without_confluence_metadata_is_called_a_page() {
        let api = CommentsApi::new(vec![inline("101", "a", Some("open"))]).await;
        let mut page = item(&commented(), ConfluenceContentType::BlogPost);
        page.metadata = ContentMetadata::Jira {
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            parent: None,
        };
        let err = check_write_anchors(&api.api, "12345", &page, &doc(vec![]), REFUSE)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Refusing to write page"),
            "{err}"
        );
    }

    // ── check_restore_anchors ───────────────────────────────────────

    /// A restore of version 2 of page 12345, whose current body is `current`
    /// (ADF JSON).
    fn version_restore(current: Option<String>) -> VersionRestore {
        use crate::atlassian::confluence_types::{
            ConfluenceVersionRestoreParams, ConfluenceVersionRestoreRequest,
        };
        VersionRestore {
            content_type: ConfluenceContentType::Page,
            page_id: "12345".to_string(),
            title: "Page".to_string(),
            restored_title: None,
            current_version: 5,
            version: 2,
            unchecked: None,
            current_body: current,
            live_doc: false,
            request: ConfluenceVersionRestoreRequest {
                operation_key: "restore",
                params: ConfluenceVersionRestoreParams {
                    version_number: 2,
                    message: None,
                    restore_title: false,
                },
            },
        }
    }

    fn json(body: &AdfDocument) -> Option<String> {
        Some(serde_json::to_string(body).unwrap())
    }

    /// [`CommentsApi::new`], whose page 12345 answers `version` at version 2.
    async fn restore_api(
        comments: Vec<serde_json::Value>,
        version: wiremock::ResponseTemplate,
    ) -> CommentsApi {
        let api = CommentsApi::new(comments).await;
        mount_version_two(&api, version).await;
        api
    }

    async fn mount_version_two(api: &CommentsApi, version: wiremock::ResponseTemplate) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("version", "2"))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(version)
            .mount(&api.server)
            .await;
    }

    /// Version 2 of page 12345, with `body` (ADF JSON).
    fn version_two(body: Option<String>) -> wiremock::ResponseTemplate {
        let mut page = serde_json::json!({
            "id": "12345", "title": "Page", "status": "historical", "spaceId": "98",
            "version": {"number": 2}
        });
        if let Some(body) = body {
            page["body"] = serde_json::json!({"atlas_doc_format": {"value": body}});
        }
        wiremock::ResponseTemplate::new(200).set_body_json(page)
    }

    /// The paths (with queries) of the requests `api` received.
    async fn requests(api: &CommentsApi) -> Vec<String> {
        api.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{}{query}", r.url.path())
            })
            .collect()
    }

    const VERSION_TWO: &str = "/wiki/api/v2/pages/12345?version=2&body-format=atlas_doc_format";
    const LISTING: &str = "/wiki/api/v2/pages/12345/inline-comments?body-format=atlas_doc_format";

    #[tokio::test]
    async fn a_restore_over_a_body_without_highlights_reads_nothing() {
        let api = CommentsApi::failing().await;
        let plain = doc(vec![vec![AdfNode::text("Plain")]]);
        for current in [json(&plain), None] {
            let warnings = check_restore_anchors(&api.api, &version_restore(current), REFUSE)
                .await
                .unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
        assert!(requests(&api).await.is_empty());
    }

    #[tokio::test]
    async fn restoring_a_version_without_the_highlights_is_refused_naming_them() {
        // Issue #329: version 2 has the text but not the marks of `a` and `c`.
        let old = doc(vec![
            vec![AdfNode::text("About the rollout plan")],
            vec![annotated("budget review", "b")],
        ]);
        let api = restore_api(
            vec![
                inline("101", "a", Some("open")),
                inline("102", "b", Some("open")),
                inline("103", "c", None),
            ],
            version_two(json(&old)),
        )
        .await;
        let err = check_restore_anchors(&api.api, &version_restore(json(&commented())), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Refusing to restore version 2 of page 12345: its body lacks the highlight of 2 open \
             inline comments (comment 101 on \"rollout plan\"; comment 103 on \"hiring \
             freeze\"). Confluence would keep them open but attached to no text, and nobody is \
             told. Restore a version that has the highlights, or re-anchor the comments \
             afterwards. To detach them anyway, pass --detach-comments"
        );
        assert_eq!(requests(&api).await, [VERSION_TWO, LISTING]);
    }

    #[tokio::test]
    async fn a_blog_post_restore_reads_the_blog_posts_version_and_comments() {
        // Issue rust-works/jiraiya#250: the same check, for a blog post.
        let old = doc(vec![
            vec![AdfNode::text("About the rollout plan")],
            vec![annotated("budget review", "b")],
        ]);
        let api = CommentsApi::new(vec![
            inline("101", "a", Some("open")),
            inline("102", "b", Some("open")),
        ])
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/12345"))
            .and(wiremock::matchers::query_param("version", "2"))
            .respond_with(version_two(json(&old)))
            .mount(&api.server)
            .await;
        let mut restore = version_restore(json(&commented()));
        restore.content_type = ConfluenceContentType::BlogPost;
        let err = check_restore_anchors(&api.api, &restore, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "Refusing to restore version 2 of blog post 12345: its body lacks the highlight \
                 of 1 open inline comment (comment 101 on \"rollout plan\")"
            ),
            "{err}"
        );
        assert_eq!(
            requests(&api).await,
            [
                "/wiki/api/v2/blogposts/12345?version=2&body-format=atlas_doc_format",
                "/wiki/api/v2/blogposts/12345/inline-comments?body-format=atlas_doc_format",
            ]
        );
    }

    #[tokio::test]
    async fn a_blog_post_version_that_cannot_be_read_is_named_in_the_refusal() {
        let api = CommentsApi::new(vec![]).await;
        let mut restore = version_restore(json(&commented()));
        restore.content_type = ConfluenceContentType::BlogPost;
        let err = check_restore_anchors(&api.api, &restore, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Version 2 of blog post 12345 could not be read"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_allowed_restore_warns_of_the_comments_it_detaches_and_rewords() {
        let old = doc(vec![vec![
            AdfNode::text("About the "),
            annotated("release plan", "a"),
        ]]);
        let api = restore_api(
            vec![
                inline("101", "a", Some("open")),
                inline("102", "b", Some("open")),
            ],
            version_two(json(&old)),
        )
        .await;
        let warnings = check_restore_anchors(
            &api.api,
            &version_restore(json(&commented())),
            OnDetach::Allow,
        )
        .await
        .unwrap();
        assert_eq!(
            warnings,
            [
                "inline comment 101 will highlight \"release plan\" instead of \"rollout plan\"",
                "detaching 1 open inline comment from the text of page 12345 (comment 102 on \
                 \"budget review\"); `comment reanchor` (MCP: `confluence_comment_reanchor`) \
                 attaches one to text again"
            ]
        );
    }

    #[tokio::test]
    async fn restoring_a_version_that_keeps_every_highlight_lists_no_comments() {
        // A comment adds its mark to the version current then, so restoring
        // that version keeps the comment attached.
        let api = restore_api(Vec::new(), version_two(json(&commented()))).await;
        let warnings =
            check_restore_anchors(&api.api, &version_restore(json(&commented())), REFUSE)
                .await
                .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(requests(&api).await, [VERSION_TWO]);
    }

    #[tokio::test]
    async fn a_version_without_a_body_drops_every_highlight() {
        let api = restore_api(vec![inline("101", "a", Some("open"))], version_two(None)).await;
        let err = check_restore_anchors(&api.api, &version_restore(json(&commented())), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("1 open inline comment (comment 101"), "{err}");
    }

    #[tokio::test]
    async fn a_version_that_cannot_be_read_refuses_the_restore_unless_allowed() {
        let api = restore_api(
            Vec::new(),
            wiremock::ResponseTemplate::new(500).set_body_string("boom"),
        )
        .await;
        let restore = version_restore(json(&commented()));
        let err = check_restore_anchors(&api.api, &restore, REFUSE)
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.starts_with(
                "Version 2 of page 12345 could not be read to see which inline comments \
                 restoring it detaches. Nothing was restored. To restore without the check, \
                 pass --detach-comments: "
            ),
            "{message}"
        );
        assert!(message.contains("500"), "{message}");

        let warnings = check_restore_anchors(&api.api, &restore, OnDetach::Allow)
            .await
            .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("version 2 of page 12345 could not be read ("),
            "{warnings:?}"
        );
        assert!(
            warnings[0].ends_with(
                "so the restore of version 2 was not checked for inline comments it detaches \
                 or rewords"
            ),
            "{warnings:?}"
        );
        // Nothing was listed.
        assert!(!requests(&api).await.iter().any(|r| r == LISTING));
    }

    #[tokio::test]
    async fn bodies_that_are_not_adf_are_not_checked() {
        let api = restore_api(
            vec![inline("101", "a", Some("open"))],
            version_two(Some("{\"content\": 5}".to_string())),
        )
        .await;
        // The version's body is what the restore sends, so one that cannot be
        // read refuses it unless detaching is allowed.
        let message = format!(
            "{:#}",
            check_restore_anchors(&api.api, &version_restore(json(&commented())), REFUSE)
                .await
                .unwrap_err()
        );
        assert!(
            message.starts_with(
                "The body of version 2 of page 12345 could not be read to see which inline \
                 comments restoring it detaches. Nothing was restored. To restore without the \
                 check, pass --detach-comments: failed to parse page ADF"
            ),
            "{message}"
        );
        let warnings = check_restore_anchors(
            &api.api,
            &version_restore(json(&commented())),
            OnDetach::Allow,
        )
        .await
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "the body of version 2 of page 12345 could not be read (failed to parse page ADF"
            ),
            "{warnings:?}"
        );

        let warnings = check_restore_anchors(
            &api.api,
            &version_restore(Some("not json".to_string())),
            REFUSE,
        )
        .await
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("the current body of page 12345 could not be read ("),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("so the restore of version 2 was not checked"),
            "{warnings:?}"
        );
        assert!(!requests(&api).await.iter().any(|r| r == LISTING));
    }

    #[tokio::test]
    async fn comments_that_cannot_be_listed_refuse_a_detaching_restore_unless_allowed() {
        let api = CommentsApi::failing().await;
        mount_version_two(&api, version_two(json(&doc(vec![])))).await;
        let restore = version_restore(json(&commented()));
        let message = format!(
            "{:#}",
            check_restore_anchors(&api.api, &restore, REFUSE)
                .await
                .unwrap_err()
        );
        assert!(
            message.starts_with(
                "Version 2 of page 12345 lacks inline-comment highlights its current body has, \
                 but its inline comments could not be listed to see which are open. Nothing was \
                 restored. To restore without the check, pass --detach-comments"
            ),
            "{message}"
        );
        let warnings = check_restore_anchors(&api.api, &restore, OnDetach::Allow)
            .await
            .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("the inline comments of page 12345 could not be listed (")
                && warnings[0].contains("so the restore of version 2 was not checked"),
            "{warnings:?}"
        );
    }

    // ── blog posts ──────────────────────────────────────────────────

    /// Mounts blog post 777 with `body` at `version`, its status, its space
    /// and the inline comment `ic1` on marker `aaa`, made at 11:00 on day 1.
    async fn mount_blog_post(
        server: &wiremock::MockServer,
        body: &AdfDocument,
        version: u32,
        status: &str,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": status, "spaceId": "98",
                    "version": {"number": version},
                    "body": {"atlas_doc_format": {"value": serde_json::to_string(body).unwrap()}}
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": [
                    {"id": "ic1",
                     "version": {"number": 1, "authorId": "a", "createdAt": "2026-05-01T11:00:00.000Z"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]})),
            )
            .mount(server)
            .await;
    }

    /// The paths of the requests `server` received.
    async fn request_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn audit_of_a_blog_post_reads_the_blog_post_its_comments_and_its_history() {
        let server = wiremock::MockServer::start().await;
        let before = doc(vec![vec![annotated("alpha text", "aaa")]]);
        let after = doc(vec![vec![annotated("beta words", "aaa")]]);
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "historical",
                    "spaceId": "98", "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": serde_json::to_string(&before).unwrap()}}
                })),
            )
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        mount_blog_post(&server, &after, 2, "current").await;
        let results: Vec<_> = [2, 1]
            .iter()
            .map(|n| serde_json::json!({"number": n, "createdAt": format!("2026-05-0{n}T10:00:00.000Z")}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": results})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let reports = audit_inline_comments(&api, ConfluenceContentType::BlogPost, "777")
            .await
            .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].original_selection, "alpha text");
        assert_eq!(reports[0].status, DriftStatus::Drifted);
        let paths = request_paths(&server).await;
        assert!(!paths.iter().any(|p| p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test]
    async fn reanchor_of_a_blog_post_puts_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        let body = doc(vec![vec![
            annotated("old", "aaa"),
            AdfNode::text(" and 200ms here."),
        ]]);
        mount_blog_post(&server, &body, 3, "current").await;
        // Its history cannot be read: the stored highlight is reported.
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"id": "777", "status": "current", "version": {"number": 4}}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let outcome = reanchor_inline_comment(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap();

        assert_eq!(outcome.previous_anchored_text.as_deref(), Some("old"));
        assert_eq!(outcome.original_selection.as_deref(), Some("old"));
        let requests = server.received_requests().await.unwrap();
        let put = requests
            .iter()
            .find(|r| r.method == wiremock::http::Method::PUT)
            .unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
        let updated: AdfDocument =
            serde_json::from_str(sent["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(collect_annotation_runs(&updated, "aaa"), vec!["200ms"]);
        let paths = request_paths(&server).await;
        assert!(!paths.iter().any(|p| p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test]
    async fn reanchor_refuses_a_trashed_blog_post_by_name_even_in_a_dry_run() {
        let server = wiremock::MockServer::start().await;
        let body = doc(vec![vec![annotated("old", "aaa"), AdfNode::text(" 200ms")]]);
        mount_blog_post(&server, &body, 3, "trashed").await;

        let api = mock_api(&server);
        let err = reanchor_inline_comment(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            true,
        )
        .await
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.starts_with("Blog post 777 is trashed, so nothing was written"),
            "{message}"
        );
        assert!(
            message.contains("jiraiya confluence blog restore 777"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn reanchor_names_the_blog_post_a_comment_is_not_on() {
        let server = wiremock::MockServer::start().await;
        let body = doc(vec![vec![annotated("old", "aaa")]]);
        mount_blog_post(&server, &body, 3, "current").await;

        let api = mock_api(&server);
        let err = reanchor_inline_comment(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            "nope",
            "old",
            None,
            OnEditorDraft::Refuse(None),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "inline comment nope not found on blog post 777"
        );
    }

    #[test]
    fn quote_cuts_a_long_highlight_short() {
        assert_eq!(quote("short \"one\""), r#""short \"one\"""#);
        let long = "é".repeat(QUOTED_CHARS + 1);
        assert_eq!(quote(&long), format!("\"{}…\"", "é".repeat(QUOTED_CHARS)));
        assert_eq!(
            quote(&long[..QUOTED_CHARS * 2]).chars().count(),
            QUOTED_CHARS + 2
        );
    }

    #[test]
    fn name_some_counts_the_comments_it_does_not_name() {
        let items: Vec<String> = (1..=NAMED_COMMENTS + 2).map(|n| n.to_string()).collect();
        let named = name_some(&items);
        assert!(named.starts_with("1; 2; "), "{named}");
        assert!(
            named.ends_with(&format!("; {NAMED_COMMENTS}; and 2 more")),
            "{named}"
        );
        assert_eq!(name_some(&items[..2]), "1; 2");
    }

    #[tokio::test]
    async fn reanchor_writes_back_the_attachment_image_the_page_holds() {
        // Issue rust-works/jiraiya#915.
        let server = wiremock::MockServer::start().await;
        let mut page = doc(vec![vec![
            annotated("old", "aaa"),
            AdfNode::text(" and 200ms here."),
        ]]);
        let broken: AdfDocument =
            serde_json::from_value(crate::test_support::broken_image_body()).unwrap();
        page.content.push(broken.content[0].clone());
        mount_page(&server, "12345", &page).await;
        mount_inline_comments(
            &server,
            "12345",
            serde_json::json!({
                "results": [
                    {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                     "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                ]
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        reanchor_inline_comment(
            &mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "200ms",
            None,
            OnEditorDraft::Refuse(None),
            false,
        )
        .await
        .unwrap();
        let sent = crate::test_support::put_bodies(&server).await;
        let body = sent[0]["body"]["value"].as_str().unwrap();
        assert!(body.contains("attachment:a.png"), "{body}");
    }

    #[test]
    fn a_highlight_takes_in_the_nodes_that_are_not_text() {
        let mark = serde_json::json!([{"type": "annotation", "attrs": {"id": "m"}}]);
        for (node, attrs, shown) in [
            ("mention", serde_json::json!({"text": "@Ann"}), "@Ann"),
            (
                "emoji",
                serde_json::json!({"shortName": ":wave:"}),
                ":wave:",
            ),
            ("status", serde_json::json!({"text": "DONE"}), "DONE"),
            (
                "date",
                serde_json::json!({"timestamp": "1767312000000"}),
                "2026-01-02",
            ),
            (
                "inlineCard",
                serde_json::json!({"url": "https://x.test/"}),
                "https://x.test/",
            ),
            ("mediaInline", serde_json::json!({"alt": "a cat"}), "a cat"),
            ("mediaInline", serde_json::json!({}), OBJECT),
            ("inlineExtension", serde_json::json!({}), OBJECT),
            ("hardBreak", serde_json::json!({}), "\n"),
        ] {
            let doc: AdfDocument = serde_json::from_value(serde_json::json!({
                "version": 1, "type": "doc", "content": [{"type": "paragraph", "content": [
                    {"type": "text", "text": "a "},
                    {"type": node, "attrs": attrs, "marks": mark},
                    {"type": "text", "text": " z"}
                ]}]
            }))
            .unwrap();
            let context = anchor_context(&doc, "m").expect(node);
            assert_eq!(
                (
                    context.before.as_str(),
                    context.quote.as_str(),
                    context.after.as_str()
                ),
                ("a ", shown, " z"),
                "{node}"
            );
        }
    }

    #[test]
    fn a_highlight_on_an_image_or_running_past_a_mention_is_whole() {
        let mark = serde_json::json!([{"type": "annotation", "attrs": {"id": "m"}}]);
        let doc: AdfDocument = serde_json::from_value(serde_json::json!({
            "version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "ask ", "marks": mark},
                    {"type": "mention", "attrs": {"text": "@Ann"}, "marks": mark}
                ]},
                {"type": "mediaSingle", "content": [
                    {"type": "media", "attrs": {"type": "file"}, "marks": mark}
                ]}
            ]
        }))
        .unwrap();
        let context = anchor_context(&doc, "m").unwrap();
        assert_eq!(context.quote, format!("ask @Ann\n{OBJECT}"));
    }
}
