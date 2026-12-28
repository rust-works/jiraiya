//! What the store holds on a page's comments, as the JSON `confluence comment
//! stored` prints. Reads nothing but what it is given: no request is made.
//!
//! The shape is a public contract, described in the user guide. Adding a field,
//! or a value of `reason`, keeps [`FORMAT`]; anything else raises it.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::comment_body::render_comment_body_jfm;
use crate::atlassian::confluence_placement::{place, Placement, Reason, State};
use crate::atlassian::confluence_store::{CommentState, PageState};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::convert::markdown_to_adf_spanned;
use crate::atlassian::inline_comment::{page_reading, PageReading};
use crate::atlassian::warnings;

/// The version of the JSON's shape.
pub const FORMAT: u32 = 1;

/// The most places listed for one comment.
pub const MAX_CANDIDATES: usize = 10;

/// The comments of one page.
#[derive(Debug, Serialize)]
pub struct StoredPage {
    /// [`FORMAT`].
    pub format: u32,
    /// Page or blog post ID.
    pub page_id: String,
    /// `page` or `blogpost`; `null` when the store does not say.
    pub content_type: Option<ConfluenceContentType>,
    /// The instance URL whose store was read.
    pub instance: String,
    /// Whether the store holds anything on the page.
    pub synced: bool,
    /// Files of the store that could not be used: damaged, or written by a
    /// newer jiraiya. What they hold is missing from the rest.
    pub unreadable_files: usize,
    /// The threads, oldest first.
    pub threads: Vec<Thread>,
}

/// A comment and its replies.
#[derive(Debug, Serialize)]
pub struct Thread {
    /// The first comment.
    #[serde(flatten)]
    pub comment: Comment,
    /// Where it stands in the file given; `null` when none was.
    pub placement: Option<PlacementReport>,
    /// Every reply, at any depth, oldest first.
    pub replies: Vec<Comment>,
}

/// One comment or reply.
#[derive(Debug, Serialize)]
pub struct Comment {
    /// Comment ID.
    pub id: String,
    /// `footer` or `inline`.
    pub kind: CommentKind,
    /// The comment it replies to.
    pub parent_id: Option<String>,
    /// The account ID of who made it.
    pub author_id: String,
    /// When it was made.
    pub created_at: String,
    /// The number of the latest version held; `null` when none is.
    pub version: Option<u32>,
    /// When that version was made.
    pub updated_at: Option<String>,
    /// Who made that version.
    pub updated_by: Option<String>,
    /// The body as JFM; `null` when empty or not to be rendered.
    pub body: Option<String>,
    /// The body as ADF.
    pub body_adf: Option<Value>,
    /// The status last seen, such as `open` or `resolved`.
    pub status: Option<String>,
    /// `false` once it was seen to be no longer on Confluence: deleted, or
    /// hidden from the account.
    pub on_confluence: bool,
    /// When that was seen.
    pub gone_since: Option<String>,
    /// `true` when it is gone because jiraiya deleted it.
    pub deleted_by_jiraiya: bool,
    /// The page version current when it was made.
    pub page_version: Option<u32>,
    /// The page version the quote was read from.
    pub text_version: Option<u32>,
    /// The highlighted text as stored; `null` for a footer comment or reply.
    pub quote: Option<String>,
    /// What Confluence said was selected when the comment was first stored.
    pub original_selection: Option<String>,
    /// `true` when only the repository store holds the comment: it was
    /// committed by someone, and no sync of this copy has seen it.
    pub shared_only: bool,
    /// `true` when the text shown is one only the repository store holds: a
    /// later version than this copy has seen, or all of a comment it has not.
    pub shared_text: bool,
    /// `true` when only the repository store says which thread it is in.
    pub shared_parent: bool,
    /// `true` when `status`, `on_confluence` or `deleted_by_jiraiya` is the
    /// repository store's word, and not what this copy saw.
    pub shared_status: bool,
}

/// Where a thread stands in the file.
#[derive(Debug, Serialize)]
pub struct PlacementReport {
    /// What is said of it.
    pub state: State,
    /// Why.
    pub reason: Reason,
    /// Where it is; `null` when there is no one place.
    pub position: Option<Position>,
    /// The places it could be, when `uncertain`: the first
    /// [`MAX_CANDIDATES`].
    pub candidates: Vec<Position>,
    /// How many places there are.
    pub candidate_count: usize,
}

/// A stretch of the file.
#[derive(Debug, Serialize)]
pub struct Position {
    /// The first line of the top-level block it starts in, from 1.
    pub start_line: usize,
    /// The last line of the block it ends in.
    pub end_line: usize,
    /// Where it starts in the ADF `convert to-adf` makes of the file.
    pub start: Point,
    /// Where it ends, after its last character.
    pub end: Point,
    /// The text there.
    pub text: String,
}

/// A place in an ADF document.
#[derive(Debug, Serialize)]
pub struct Point {
    /// The `content` indices that lead from the document to the node.
    pub path: Vec<usize>,
    /// UTF-16 code units into a text node's text; for another node, 0 is
    /// before it and 1 after.
    pub offset: usize,
}

/// A file to place comments against.
#[derive(Debug)]
pub struct Against {
    doc: AdfDocument,
    /// The lines of each top-level node, counted from 1.
    lines: Vec<(usize, usize)>,
}

impl Against {
    /// Reads `body`, the markdown of a document, `skipped` lines into its
    /// file.
    pub fn parse(body: &str, skipped: usize) -> Result<Self> {
        let (doc, spans) =
            markdown_to_adf_spanned(body).context("Failed to read the file as JFM")?;
        let lines = spans
            .into_iter()
            .map(|span| (skipped + span.start + 1, skipped + span.end))
            .collect();
        Ok(Self { doc, lines })
    }

    /// `range` of `reading`, a range of this document's text.
    fn position(&self, reading: &PageReading<'_>, range: &Range<usize>) -> Option<Position> {
        let first = reading.leaves.iter().find(|leaf| leaf.end > range.start)?;
        let last = reading
            .leaves
            .iter()
            .rev()
            .find(|leaf| leaf.start < range.end)?;
        let point = |leaf: &crate::atlassian::inline_comment::PageLeaf<'_>, byte: usize| Point {
            path: leaf.path.clone(),
            offset: if leaf.is_text {
                let within = byte.clamp(leaf.start, leaf.end);
                reading.text[leaf.start..within].encode_utf16().count()
            } else {
                usize::from(byte >= leaf.end)
            },
        };
        let block = |path: &[usize]| self.lines.get(*path.first()?);
        Some(Position {
            start_line: block(&first.path)?.0,
            end_line: block(&last.path)?.1,
            start: point(first, range.start),
            end: point(last, range.end),
            text: reading.text[range.clone()].to_string(),
        })
    }
}

/// `text` as a time, for ordering; one that cannot be read comes last.
fn time_key(text: &str) -> (bool, Option<jiff::Timestamp>) {
    let time = text.parse::<jiff::Timestamp>().ok();
    (time.is_none(), time)
}

fn comment(id: &str, held: &CommentState) -> Option<Comment> {
    let fact = held.fact.as_ref()?;
    let latest = held.versions.iter().next_back();
    let body_adf = latest.and_then(|(_, text)| text.body_adf.clone());
    let body = render_comment_body_jfm(body_adf.as_ref()).unwrap_or_else(|err| {
        warnings::report(format!("comment {id} could not be rendered: {err}"));
        None
    });
    Some(Comment {
        id: id.to_string(),
        kind: fact.comment_kind,
        parent_id: fact.parent_id.clone(),
        author_id: fact.author_id.clone(),
        created_at: fact.created_at.clone(),
        version: latest.map(|(number, _)| *number),
        updated_at: latest.map(|(_, text)| text.created_at.clone()),
        updated_by: latest.map(|(_, text)| text.author_id.clone()),
        body,
        body_adf,
        status: held.resolution().map(str::to_string),
        on_confluence: held.listed(),
        gone_since: held.unlisted_since().map(|at| at.to_string()),
        deleted_by_jiraiya: held.deleted_by_jiraiya(),
        page_version: fact.page_version,
        text_version: fact.anchor.as_ref().and_then(|anchor| anchor.text_version),
        quote: fact.anchor.as_ref().map(|anchor| anchor.quote.clone()),
        original_selection: fact.original_selection.clone(),
        shared_only: held.shared_only,
        shared_text: held.shared_text,
        shared_parent: held.shared_parent,
        shared_status: held.shared_status,
    })
}

/// The ID of the first comment of the thread each of `shown` is in: the
/// furthest parent that is shown. A loop of parents has no first, and what
/// leads into one is then its own.
///
/// Each parent is followed once, however long the chains a repository store
/// gives.
fn roots_of(shown: &BTreeMap<String, Comment>) -> BTreeMap<&str, &str> {
    // `None` for one that leads into a loop.
    let mut known: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for id in shown.keys() {
        let mut path = Vec::new();
        let mut on_path = BTreeSet::new();
        let mut at = id.as_str();
        let root = loop {
            if let Some(found) = known.get(at) {
                break *found;
            }
            if !on_path.insert(at) {
                break None;
            }
            path.push(at);
            match shown
                .get(at)
                .and_then(|comment| comment.parent_id.as_deref())
                .filter(|parent| shown.contains_key(*parent))
            {
                Some(parent) => at = parent,
                None => break Some(at),
            }
        };
        known.extend(path.into_iter().map(|id| (id, root)));
    }
    known
        .into_iter()
        .map(|(id, root)| (id, root.unwrap_or(id)))
        .collect()
}

/// The parsed copies of the text of each version a comment's quote was read
/// from.
fn old_texts(state: &PageState) -> BTreeMap<u32, Vec<AdfDocument>> {
    let wanted: BTreeSet<u32> = state
        .comments
        .values()
        .filter_map(|held| held.fact.as_ref()?.anchor.as_ref()?.text_version)
        .collect();
    wanted
        .into_iter()
        .map(|version| {
            let copies = state
                .texts_of(version)
                .filter_map(|adf| {
                    serde_json::from_value(adf.clone())
                        .map_err(|err| {
                            warnings::report(format!(
                                "the stored text of version {version} could not be parsed: {err}"
                            ));
                        })
                        .ok()
                })
                .collect();
            (version, copies)
        })
        .collect()
}

/// The comments `state` holds, each thread placed in `against` if given.
pub fn stored_page(
    state: &PageState,
    page_id: &str,
    instance: &str,
    against: Option<&Against>,
) -> StoredPage {
    // A comment with no `comment` fact is not shown (ADR-0014).
    let mut shown: BTreeMap<String, Comment> = state
        .comments
        .iter()
        .filter_map(|(id, held)| Some((id.clone(), comment(id, held)?)))
        .collect();
    let mut replies: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut roots = Vec::new();
    for (id, first) in roots_of(&shown) {
        if first == id {
            roots.push(id.to_string());
        } else {
            replies
                .entry(first.to_string())
                .or_default()
                .push(id.to_string());
        }
    }

    let old = old_texts(state);
    let new = against.map(|against| (against, page_reading(&against.doc)));
    let placement = |id: &str, kind: CommentKind| -> Option<PlacementReport> {
        let (against, new) = new.as_ref()?;
        let fact = state.comments.get(id)?.fact.as_ref()?;
        let placed = match (kind, &fact.anchor) {
            (CommentKind::Footer, _) => Placement::nowhere(State::WholePage, Reason::Footer),
            (CommentKind::Inline, None) => Placement::nowhere(State::Uncertain, Reason::NoAnchor),
            (CommentKind::Inline, Some(anchor)) => place(
                anchor,
                fact.page_version,
                anchor
                    .text_version
                    .and_then(|version| old.get(&version))
                    .map_or(&[], Vec::as_slice),
                &against.doc,
                new,
            ),
        };
        Some(PlacementReport {
            state: placed.state,
            reason: placed.reason,
            position: placed.range.and_then(|range| against.position(new, &range)),
            candidate_count: placed.candidates.len(),
            candidates: placed
                .candidates
                .iter()
                .take(MAX_CANDIDATES)
                .filter_map(|range| against.position(new, range))
                .collect(),
        })
    };

    let by_time = |a: &Comment, b: &Comment| {
        (time_key(&a.created_at), &a.id).cmp(&(time_key(&b.created_at), &b.id))
    };
    let mut threads: Vec<Thread> = Vec::new();
    for id in roots {
        let mut answers: Vec<Comment> = replies
            .remove(&id)
            .unwrap_or_default()
            .iter()
            .filter_map(|reply| shown.remove(reply))
            .collect();
        answers.sort_by(&by_time);
        let Some(first) = shown.remove(&id) else {
            continue;
        };
        threads.push(Thread {
            placement: placement(&id, first.kind),
            comment: first,
            replies: answers,
        });
    }
    threads.sort_by(|a, b| by_time(&a.comment, &b.comment));
    StoredPage {
        format: FORMAT,
        page_id: page_id.to_string(),
        content_type: state.content_type,
        instance: instance.to_string(),
        synced: !state.is_empty(),
        unreadable_files: state.unreadable,
        threads,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_store::{Anchor, CommentFact, Fact, PageStore, Store};
    use serde_json::json;

    fn page() -> (tempfile::TempDir, PageStore) {
        let dir = tempfile::tempdir().unwrap();
        let page = Store::at(dir.path())
            .page("https://org.atlassian.net", "9")
            .unwrap();
        (dir, page)
    }

    fn fact(id: &str, parent: Option<&str>, at: &str, anchor: Option<Anchor>) -> Fact {
        Fact::Comment(CommentFact {
            comment_id: id.into(),
            comment_kind: if anchor.is_some() || parent.is_some() {
                CommentKind::Inline
            } else {
                CommentKind::Footer
            },
            parent_id: parent.map(Into::into),
            author_id: "author".into(),
            created_at: at.into(),
            page_version: Some(1),
            anchor,
            original_selection: None,
        })
    }

    fn body(id: &str, number: u32, text: &str) -> Fact {
        Fact::CommentVersion {
            comment_id: id.into(),
            number,
            author_id: format!("editor{number}"),
            created_at: format!("2026-01-0{number}T00:00:00Z"),
            body_adf: Some(json!({"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": text}]}]})),
        }
    }

    fn anchor(quote: &str, before: &str, after: &str) -> Anchor {
        Anchor {
            marker_ref: "m".into(),
            quote: quote.into(),
            before: before.into(),
            after: after.into(),
            text_version: Some(1),
        }
    }

    fn render(page: &PageStore, file: Option<&str>) -> Value {
        let against = file.map(|body| Against::parse(body, 4).unwrap());
        let out = stored_page(
            &page.read().unwrap(),
            "9",
            "https://org.atlassian.net",
            against.as_ref(),
        );
        serde_json::to_value(out).unwrap()
    }

    #[test]
    fn a_page_never_synced_says_so() {
        let (_dir, page) = page();
        let out = render(&page, None);
        assert_eq!(out["format"], 1);
        assert_eq!(out["synced"], false);
        assert_eq!(out["content_type"], Value::Null);
        assert_eq!(out["threads"], json!([]));
    }

    #[test]
    fn threads_carry_their_replies_state_and_latest_text() {
        let (_dir, page) = page();
        let facts = [
            Fact::Page {
                content_type: ConfluenceContentType::Page,
            },
            fact("2", None, "2026-01-02T00:00:00Z", None),
            fact("1", None, "2026-01-01T00:00:00Z", None),
            fact("4", Some("3"), "2026-01-04T00:00:00Z", None),
            fact("3", Some("1"), "2026-01-03T00:00:00Z", None),
            body("1", 1, "first"),
            body("1", 2, "edited"),
            Fact::Resolution {
                comment_id: "1".into(),
                status: "resolved".into(),
                observed_at: "2026-01-05T00:00:00Z".into(),
                follows: Vec::new(),
            },
            Fact::Listing {
                comment_id: "1".into(),
                listed: false,
                observed_at: "2026-01-06T00:00:00Z".into(),
                follows: Vec::new(),
                deleted: false,
            },
            // No comment fact, so none of this is shown.
            body("7", 1, "orphan"),
        ];
        for fact in &facts {
            page.put(fact).unwrap();
        }
        let out = render(&page, None);
        assert_eq!(out["synced"], true);
        assert_eq!(out["content_type"], "page");
        let threads = out["threads"].as_array().unwrap();
        assert_eq!(threads.len(), 2);
        let first = &threads[0];
        assert_eq!(first["id"], "1");
        assert_eq!(first["kind"], "footer");
        assert_eq!(first["body"], "edited");
        assert_eq!(first["version"], 2);
        assert_eq!(first["updated_by"], "editor2");
        assert_eq!(first["status"], "resolved");
        assert_eq!(first["on_confluence"], false);
        assert_eq!(first["gone_since"], "2026-01-06T00:00:00Z");
        assert_eq!(first["placement"], Value::Null);
        let replies: Vec<&str> = first["replies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|reply| reply["id"].as_str().unwrap())
            .collect();
        assert_eq!(replies, ["3", "4"]);
        assert_eq!(threads[1]["on_confluence"], true);
        assert!(!out.to_string().contains("orphan"));
    }

    #[test]
    fn a_reply_whose_parent_is_unknown_and_a_loop_of_parents_are_still_shown() {
        let (_dir, page) = page();
        for fact in [
            fact("2", Some("99"), "2026-01-01T00:00:00Z", None),
            fact("3", Some("4"), "2026-01-02T00:00:00Z", None),
            fact("4", Some("3"), "2026-01-03T00:00:00Z", None),
        ] {
            page.put(&fact).unwrap();
        }
        let out = render(&page, Some("Text.\n"));
        let threads = out["threads"].as_array().unwrap();
        assert_eq!(threads.len(), 3);
        assert_eq!(threads[0]["placement"]["reason"], "no_anchor");
    }

    #[test]
    fn a_long_chain_of_parents_and_one_into_a_loop_are_followed_once() {
        let mut state = PageState::default();
        for n in 0..50_000u32 {
            let parent = (n > 0).then(|| format!("{:05}", n - 1));
            state.comments.entry(format!("{n:05}")).or_default().fact = Some(
                match fact(&format!("{n:05}"), parent.as_deref(), "", None) {
                    Fact::Comment(fact) => fact,
                    _ => unreachable!(),
                },
            );
        }
        for (id, parent) in [("a", "b"), ("b", "a"), ("c", "a")] {
            state.comments.entry(id.into()).or_default().fact =
                Some(match fact(id, Some(parent), "", None) {
                    Fact::Comment(fact) => fact,
                    _ => unreachable!(),
                });
        }
        let started = std::time::Instant::now();
        let out = stored_page(&state, "9", "https://org.atlassian.net", None);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(out.threads.len(), 4);
        assert_eq!(
            out.threads.iter().map(|t| t.replies.len()).max(),
            Some(49_999)
        );
    }

    #[test]
    fn candidates_are_capped_and_counted() {
        let (_dir, page) = page();
        page.put(&fact(
            "1",
            None,
            "2026-01-01T00:00:00Z",
            Some(anchor("a", "", "")),
        ))
        .unwrap();
        let out = render(&page, Some(&format!("{}\n", "a ".repeat(500))));
        let placement = &out["threads"][0]["placement"];
        assert_eq!(placement["state"], "uncertain");
        assert_eq!(
            placement["candidates"].as_array().unwrap().len(),
            MAX_CANDIDATES
        );
        assert_eq!(placement["candidate_count"], 500);
        assert_eq!(out["threads"][0]["text_version"], 1);
    }

    #[test]
    fn files_that_cannot_be_read_are_counted() {
        let (_dir, page) = page();
        page.put(&fact("1", None, "2026-01-01T00:00:00Z", None))
            .unwrap();
        let damaged = page
            .dir()
            .join("facts")
            .join(format!("{}.json", "0".repeat(64)));
        std::fs::write(damaged, b"torn").unwrap();
        assert_eq!(render(&page, None)["unreadable_files"], 1);
    }

    #[test]
    fn positions_count_lines_of_the_file_and_utf16_units_of_the_adf() {
        let (_dir, page) = page();
        for fact in [
            fact(
                "1",
                None,
                "2026-01-01T00:00:00Z",
                Some(anchor(
                    "end of March",
                    "Title\nitem\n\u{1f680} We ship at the ",
                    ".",
                )),
            ),
            fact("2", None, "2026-01-02T00:00:00Z", None),
        ] {
            page.put(&fact).unwrap();
        }
        let out = render(
            &page,
            Some("# Title\n\n- item\n\n  \u{1f680} We ship at the end of March.\n"),
        );
        let placement = &out["threads"][0]["placement"];
        assert_eq!(placement["state"], "on_this_text", "{placement}");
        assert_eq!(
            placement["position"],
            json!({
                "start_line": 7,
                "end_line": 9,
                "start": {"path": [1, 0, 1, 0], "offset": 18},
                "end": {"path": [1, 0, 1, 0], "offset": 30},
                "text": "end of March",
            })
        );
        assert_eq!(out["threads"][1]["placement"]["state"], "whole_page");
    }

    #[test]
    fn a_position_across_blocks_and_on_a_node_that_is_not_text() {
        let (_dir, page) = page();
        page.put(&fact(
            "1",
            None,
            "2026-01-01T00:00:00Z",
            Some(anchor(
                "one\n@Ada",
                "A line long enough to be told by ",
                " and no other line at all.",
            )),
        ))
        .unwrap();
        let out = render(
            &page,
            Some("A line long enough to be told by one\n\n:mention[@Ada]{id=abc} and no other line at all.\n"),
        );
        let position = &out["threads"][0]["placement"]["position"];
        assert_eq!(position["start"]["path"], json!([0, 0]), "{out}");
        assert_eq!(position["end"], json!({"path": [1, 0], "offset": 1}));
    }
}
