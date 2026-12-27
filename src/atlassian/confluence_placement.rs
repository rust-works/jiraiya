//! Where an inline comment stands in a given text
//! ([ADR-0014](../../docs/adrs/adr-0014.md)).
//!
//! A marker in the text is the comment's position. Without one, the highlight
//! is followed by a diff from the version its quote was read from, and checked
//! against the words that surrounded it. Where the two do not settle it, the
//! answer is [`State::Uncertain`] rather than a guess.

use std::ops::Range;

use serde::Serialize;
use similar::{capture_diff_slices, Algorithm, DiffOp};

use crate::atlassian::confluence_store::Anchor;
use crate::atlassian::inline_comment::{match_starts, PageReading};

/// How many characters of the words on one side must agree for that side to
/// hold.
const SIDE_CHARS: usize = 12;

/// What is said of a comment against a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The words commented on are here.
    OnThisText,
    /// The place is here, with other words.
    TextChanged,
    /// The words commented on are not in this text.
    NotInThisVersion,
    /// A footer comment, on no words.
    WholePage,
    /// It cannot be told.
    Uncertain,
}

/// Why a [`State`] was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A footer comment.
    Footer,
    /// The text bears the comment's marker.
    Marker,
    /// The text bears the marker on other words than were stored.
    MarkerTextDiffers,
    /// The marker is in several places.
    MarkerRepeated,
    /// Followed by a diff, and the surrounding words agree.
    Diff,
    /// Found by the quote and the surrounding words.
    Context,
    /// The surrounding words hold and what is between them differs.
    Changed,
    /// The quoted words are gone.
    Absent,
    /// Several places fit.
    RepeatedText,
    /// The surrounding words do not settle it.
    WeakContext,
    /// The stored quote is what the marker covered after the comment was made,
    /// or only what Confluence says was selected.
    HighlightReadLater,
    /// The store has no highlight for the comment.
    NoAnchor,
}

/// A comment's place in a text. Ranges are bytes of [`PageReading::text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    pub(crate) state: State,
    pub(crate) reason: Reason,
    /// Where it is; `None` when there is no one place.
    pub(crate) range: Option<Range<usize>>,
    /// The places it could be, when [`State::Uncertain`].
    pub(crate) candidates: Vec<Range<usize>>,
}

impl Placement {
    pub(crate) fn nowhere(state: State, reason: Reason) -> Self {
        Self {
            state,
            reason,
            range: None,
            candidates: Vec::new(),
        }
    }

    fn at(state: State, reason: Reason, range: Range<usize>) -> Self {
        Self {
            range: Some(range),
            ..Self::nowhere(state, reason)
        }
    }

    fn unsure(reason: Reason, candidates: Vec<Range<usize>>) -> Self {
        Self {
            candidates,
            ..Self::nowhere(State::Uncertain, reason)
        }
    }
}

/// The words stored on each side of a highlight.
struct Sides<'a> {
    before: &'a str,
    after: &'a str,
}

/// The characters the ends of `a` and `b` have in common.
fn common_end(a: &str, b: &str) -> usize {
    a.chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(a, b)| a == b)
        .count()
}

/// The characters the starts of `a` and `b` have in common.
fn common_start(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count()
}

impl Sides<'_> {
    /// Whether the words before, and those after, `range` of `text` agree.
    fn hold(&self, text: &str, range: &Range<usize>) -> (bool, bool) {
        let before = &text[..range.start];
        let after = text[range.end..].trim_end_matches('\n');
        // A side shorter than that reached the end of the page, and must
        // again.
        let holds = |stored: &str, found: &str, common: usize| {
            if stored.chars().count() < SIDE_CHARS {
                stored == found
            } else {
                common >= SIDE_CHARS
            }
        };
        (
            holds(self.before, before, common_end(self.before, before)),
            holds(self.after, after, common_start(self.after, after)),
        )
    }

    fn both(&self, text: &str, range: &Range<usize>) -> bool {
        self.hold(text, range) == (true, true)
    }

    fn either(&self, text: &str, range: &Range<usize>) -> bool {
        let (before, after) = self.hold(text, range);
        before || after
    }

    fn score(&self, text: &str, range: &Range<usize>) -> usize {
        common_end(self.before, &text[..range.start]) + common_start(self.after, &text[range.end..])
    }
}

/// Every place `quote` stands in `text`.
fn occurrences(text: &str, quote: &str) -> Vec<Range<usize>> {
    match_starts(text, quote)
        .map(|start| start..start + quote.len())
        .collect()
}

/// `text` in words, runs of space, and single characters otherwise, each with
/// where it starts.
fn tokens(text: &str) -> (Vec<&str>, Vec<usize>) {
    // Writing without spaces between words is compared by the character.
    let class = |c: char| match c {
        '\n' => 0,
        c if c.is_whitespace() => 1,
        c if c.is_alphanumeric() && u32::from(c) < 0x2E80 => 2,
        _ => 0,
    };
    let mut starts = Vec::new();
    let mut last = 0;
    for (at, c) in text.char_indices() {
        let kind = class(c);
        if kind == 0 || kind != last {
            starts.push(at);
        }
        last = kind;
    }
    let ends = starts.iter().skip(1).copied().chain([text.len()]);
    let words = starts.iter().zip(ends).map(|(a, b)| &text[*a..b]).collect();
    (words, starts)
}

/// Where a highlight of the old text went.
struct Followed {
    /// The range between the nearest words that stayed.
    region: Range<usize>,
    /// Whether every word of the highlight stayed, together.
    kept: bool,
    /// Whether most of its letters stayed.
    survives: bool,
}

/// Follows `quote`, a range of `old`, into `new` by a diff of their words.
fn follow(old: &str, new: &str, quote: &Range<usize>) -> Followed {
    let (old_words, old_starts) = tokens(old);
    let (new_words, new_starts) = tokens(new);
    let mut mapped: Vec<Option<usize>> = vec![None; old_words.len()];
    for op in capture_diff_slices(Algorithm::Patience, &old_words, &new_words) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for offset in 0..len {
                mapped[old_index + offset] = Some(new_index + offset);
            }
        }
    }
    let token_at = |byte: usize| old_starts.partition_point(|&s| s <= byte).saturating_sub(1);
    let (first, last) = (token_at(quote.start), token_at(quote.end - 1));
    let new_end_of = |token: usize| new_starts[token] + new_words[token].len();
    let start = match mapped[first] {
        Some(token) => new_starts[token] + (quote.start - old_starts[first]),
        None => mapped[..first]
            .iter()
            .rev()
            .find_map(|t| *t)
            .map_or(0, new_end_of),
    };
    let end = match mapped[last] {
        Some(token) => new_starts[token] + (quote.end - old_starts[last]),
        None => mapped[last + 1..]
            .iter()
            .find_map(|t| *t)
            .map_or(new.len(), |token| new_starts[token]),
    };
    let inside = &mapped[first..=last];
    let kept = inside
        .windows(2)
        .all(|pair| matches!(pair, [Some(a), Some(b)] if a + 1 == *b))
        && inside.iter().all(Option::is_some);
    let letters = |all: bool| -> usize {
        (first..=last)
            .filter(|&i| all || mapped[i].is_some())
            .map(|i| old_words[i].trim().len())
            .sum()
    };
    Followed {
        region: start..end.max(start),
        kept: kept && new.get(start..end) == old.get(quote.clone()),
        survives: letters(false) * 2 > letters(true),
    }
}

/// The highlight in a copy of the text the quote was read from, and that text.
fn highlight_in<'a>(
    anchor: &Anchor,
    old: &'a [PageReading<'a>],
) -> Option<(&'a str, Range<usize>)> {
    let sides = Sides {
        before: &anchor.before,
        after: &anchor.after,
    };
    let marked = old.iter().find_map(|copy| {
        let range = copy.marked(&anchor.marker_ref)?;
        (copy.text[range.clone()] == anchor.quote).then_some((copy.text.as_str(), range))
    });
    marked.or_else(|| {
        old.iter().find_map(|copy| {
            let mut fits = occurrences(&copy.text, &anchor.quote)
                .into_iter()
                .filter(|range| sides.both(&copy.text, range));
            let only = fits.next()?;
            fits.next().is_none().then_some((copy.text.as_str(), only))
        })
    })
}

/// Where the comment with `anchor` stands in `new`. `old` is every held copy
/// of the text of the version the quote was read from
/// ([`Anchor::text_version`]), and `page_version` the version the comment was
/// made on.
pub(crate) fn place(
    anchor: &Anchor,
    page_version: Option<u32>,
    old: &[PageReading<'_>],
    new: &PageReading<'_>,
) -> Placement {
    let as_made = anchor.text_version.is_some() && anchor.text_version == page_version;
    let found = match marker_place(anchor, new) {
        Some(found) => found,
        None => quote_place(anchor, old, &new.text),
    };
    if as_made || found.state == State::Uncertain {
        return found;
    }
    // The quote is not known to be what was commented on (ADR-0014).
    Placement {
        state: State::Uncertain,
        reason: Reason::HighlightReadLater,
        ..found
    }
}

/// The place the comment's marker gives, if `new` bears it.
fn marker_place(anchor: &Anchor, new: &PageReading<'_>) -> Option<Placement> {
    let span = new.marked(&anchor.marker_ref)?;
    if new.text[span.clone()] == anchor.quote {
        return Some(Placement::at(State::OnThisText, Reason::Marker, span));
    }
    // Runs of bearers with nothing unmarked between them.
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut joined = false;
    for leaf in &new.leaves {
        if !leaf.has_marker(&anchor.marker_ref) {
            joined = false;
            continue;
        }
        match runs.last_mut() {
            Some(run) if joined => run.end = leaf.end,
            _ => runs.push(leaf.start..leaf.end),
        }
        joined = true;
    }
    if runs.len() > 1 && runs.iter().any(|run| new.text[run.clone()] == anchor.quote) {
        return Some(Placement::unsure(Reason::MarkerRepeated, runs));
    }
    Some(Placement::at(
        State::TextChanged,
        Reason::MarkerTextDiffers,
        span,
    ))
}

/// The place the quote and its surroundings give in `new`.
fn quote_place(anchor: &Anchor, old: &[PageReading<'_>], new: &str) -> Placement {
    let quote = anchor.quote.as_str();
    if quote.is_empty() {
        return Placement::nowhere(State::Uncertain, Reason::NoAnchor);
    }
    let sides = Sides {
        before: &anchor.before,
        after: &anchor.after,
    };
    let here = occurrences(new, quote);
    let strong: Vec<Range<usize>> = here
        .iter()
        .filter(|range| sides.both(new, range))
        .cloned()
        .collect();
    let on = |reason, range: &Range<usize>| Placement::at(State::OnThisText, reason, range.clone());
    let Some((old_text, highlight)) = highlight_in(anchor, old) else {
        // Without the text it was read from, only the words around it speak.
        if anchor.before.is_empty() && anchor.after.is_empty() && !here.is_empty() {
            return Placement::unsure(Reason::WeakContext, here);
        }
        return match strong.as_slice() {
            [only] => on(Reason::Context, only),
            [] if !here.is_empty() => Placement::unsure(Reason::WeakContext, here),
            [] if [sides.before, sides.after].iter().any(|side| {
                side.trim().chars().count() >= SIDE_CHARS && new.contains(side.trim())
            }) =>
            {
                Placement::nowhere(State::Uncertain, Reason::WeakContext)
            }
            [] => Placement::nowhere(State::NotInThisVersion, Reason::Absent),
            _ => Placement::unsure(Reason::RepeatedText, strong),
        };
    };

    let followed = follow(old_text, new, &highlight);
    let region = followed.region;
    let kept = followed.kept.then(|| region.clone());
    let there = occurrences(old_text, quote);
    let fitting = there
        .iter()
        .filter(|range| sides.both(old_text, range))
        .count();
    // A repeated quote is told from its twins by fitting better than any of
    // them did.
    let rival = there
        .iter()
        .filter(|range| **range != highlight)
        .map(|range| sides.score(old_text, range))
        .max();
    let distinct = |range: &Range<usize>| rival.is_none_or(|rival| sides.score(new, range) > rival);

    if let Some(kept) = kept.as_ref().filter(|kept| strong.contains(kept)) {
        // Identical places can be told apart only while none is added or
        // removed.
        return if strong.len() == fitting || (strong.len() == 1 && fitting <= 1) {
            on(Reason::Diff, kept)
        } else {
            Placement::unsure(Reason::RepeatedText, strong)
        };
    }

    let changed_here = kept.is_none() && sides.both(new, &region);
    if changed_here {
        return match () {
            () if !strong.is_empty() => {
                let mut candidates = strong;
                candidates.push(region);
                Placement::unsure(Reason::RepeatedText, candidates)
            }
            () if new[region.clone()].trim().is_empty() => {
                if here.is_empty() {
                    Placement::nowhere(State::NotInThisVersion, Reason::Absent)
                } else {
                    Placement::unsure(Reason::RepeatedText, here)
                }
            }
            () if &new[region.clone()] == quote => on(Reason::Diff, &region),
            () => Placement::at(State::TextChanged, Reason::Changed, region),
        };
    }

    match strong.as_slice() {
        [only] => {
            return if let Some(kept) = kept {
                Placement::unsure(Reason::RepeatedText, vec![kept, only.clone()])
            } else if fitting <= 1 && distinct(only) {
                on(Reason::Context, only)
            } else {
                Placement::unsure(Reason::RepeatedText, strong)
            };
        }
        [] => {}
        _ => return Placement::unsure(Reason::RepeatedText, strong),
    }

    if let Some(kept) = &kept {
        return if sides.either(new, kept) && distinct(kept) {
            on(Reason::Diff, kept)
        } else {
            Placement::unsure(Reason::WeakContext, here)
        };
    }
    match here.as_slice() {
        [only] if there.len() == 1 && sides.either(new, only) => on(Reason::Context, only),
        [] => {
            let near = !new[region.clone()].trim().is_empty() && sides.either(new, &region);
            if followed.survives || near {
                let candidates = Some(region).filter(|r| !r.is_empty()).into_iter().collect();
                Placement::unsure(Reason::WeakContext, candidates)
            } else {
                Placement::nowhere(State::NotInThisVersion, Reason::Absent)
            }
        }
        _ => Placement::unsure(Reason::WeakContext, here),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::AdfDocument;
    use crate::atlassian::convert::markdown_to_adf;
    use crate::atlassian::inline_comment::{anchor_context, page_reading};

    fn doc(markdown: &str) -> AdfDocument {
        markdown_to_adf(markdown).unwrap()
    }

    /// `text` under the comment's marker.
    fn marked(text: &str) -> String {
        format!("[{text}]{{annotation-id=\"m\"}}")
    }

    /// The anchor a sync would take from `old`.
    fn anchor(old: &str) -> Anchor {
        let context = anchor_context(&doc(old), "m").unwrap();
        Anchor {
            marker_ref: "m".into(),
            quote: context.quote,
            before: context.before,
            after: context.after,
            text_version: Some(1),
        }
    }

    /// What is said of the highlight of `old` against `new`, and the text at
    /// its place.
    fn placed(old: &str, new: &str) -> (State, Reason, String) {
        placed_with(&anchor(old), Some(1), Some(old), new)
    }

    fn placed_with(
        anchor: &Anchor,
        page_version: Option<u32>,
        old: Option<&str>,
        new: &str,
    ) -> (State, Reason, String) {
        let old: Vec<AdfDocument> = old.into_iter().map(doc).collect();
        let old: Vec<PageReading<'_>> = old.iter().map(page_reading).collect();
        let new = doc(new);
        let new = page_reading(&new);
        let found = place(anchor, page_version, &old, &new);
        let text = found
            .range
            .map(|range| new.text[range].to_string())
            .unwrap_or_default();
        (found.state, found.reason, text)
    }

    /// The same page without the marker's span, as a file read before the
    /// comment was made has it.
    fn unmarked(markdown: &str) -> String {
        markdown
            .replace("]{annotation-id=\"m\"}", "")
            .replace('[', "")
    }

    const INTRO: &str = "The first paragraph says what the page is about.";
    const BEFORE: &str = "We expect the rollout to finish before";
    const AFTER: &str = "and the support team will be told in advance.";

    fn page(quote: &str) -> String {
        format!("{INTRO}\n\n{BEFORE} {quote} {AFTER}\n\nA closing line about something else.\n")
    }

    #[test]
    fn a_marker_is_the_place() {
        let old = page(&marked("the end of March"));
        let new = format!("A new paragraph.\n\n{old}");
        assert_eq!(
            placed(&old, &new),
            (State::OnThisText, Reason::Marker, "the end of March".into())
        );
        let new = page(&marked("the end of April"));
        let (state, reason, text) = placed(&old, &new);
        assert_eq!(
            (state, reason, text.as_str()),
            (
                State::TextChanged,
                Reason::MarkerTextDiffers,
                "the end of April"
            )
        );
    }

    #[test]
    fn a_marker_copied_elsewhere_is_not_guessed_at() {
        let old = page(&marked("the end of March"));
        let new = format!("{old}\n{}\n", page(&marked("the end of March")));
        assert_eq!(placed(&old, &new).1, Reason::MarkerRepeated);
    }

    #[test]
    fn an_unmarked_file_is_followed_by_the_words_around() {
        let old = page(&marked("the end of March"));
        assert_eq!(
            placed(&old, &unmarked(&old)),
            (State::OnThisText, Reason::Diff, "the end of March".into())
        );
    }

    #[test]
    fn an_edited_quote_is_changed_text() {
        let old = page(&marked("the end of March"));
        let (state, reason, text) = placed(&old, &page("the end of April"));
        assert_eq!(
            (state, reason, text.as_str()),
            (State::TextChanged, Reason::Changed, "the end of April")
        );
        let (state, _, text) = placed(&old, &page("late summer"));
        assert_eq!((state, text.as_str()), (State::TextChanged, "late summer"));
    }

    #[test]
    fn a_deleted_quote_is_not_in_this_version() {
        let old = page(&marked("the end of March"));
        let new = format!("{INTRO}\n\nA closing line about something else.\n");
        assert_eq!(placed(&old, &new).0, State::NotInThisVersion);
        let new = page("");
        assert_eq!(
            placed(&old, &new.replace("  ", " ")).0,
            State::NotInThisVersion
        );
        // A file of an earlier version, before the words were written.
        assert_eq!(placed(&old, "Only a title.\n").0, State::NotInThisVersion);
    }

    #[test]
    fn a_moved_section_keeps_its_comment() {
        let section = format!(
            "## Dates\n\n{BEFORE} {} {AFTER}\n",
            marked("the end of March")
        );
        let other = "## People\n\nThe team is five people, spread over two sites.\n";
        let old = format!("{INTRO}\n\n{section}\n{other}");
        let new = unmarked(&format!("{INTRO}\n\n{other}\n{section}"));
        let (state, _, text) = placed(&old, &new);
        assert_eq!(
            (state, text.as_str()),
            (State::OnThisText, "the end of March")
        );
    }

    #[test]
    fn a_repeated_quote_is_told_apart_by_its_surroundings() {
        let old = format!(
            "Alpha releases ship on {} without further review.\n\n\
             Beta releases ship on Friday after a long soak.\n",
            marked("Friday")
        );
        let new = "Beta releases ship on Friday after a long soak.\n\n\
                   Alpha releases ship on Friday without further review.\n";
        let found = placed(&old, new);
        assert_eq!(found.0, State::OnThisText);
        let new_doc = doc(new);
        let reading = page_reading(&new_doc);
        let place = place(
            &anchor(&old),
            Some(1),
            &[page_reading(&doc(&old))],
            &reading,
        );
        assert_eq!(
            place.range.unwrap().start,
            reading.text.rfind("Friday").unwrap()
        );
    }

    #[test]
    fn a_deleted_line_is_not_moved_to_its_twin() {
        let old = format!(
            "Alpha releases ship on {} without further review.\n\n\
             Beta releases ship on Friday after a long soak.\n",
            marked("Friday")
        );
        let new = "Beta releases ship on Friday after a long soak.\n";
        assert_ne!(placed(&old, new).0, State::OnThisText);
    }

    #[test]
    fn identical_blocks_are_not_guessed_between() {
        let block =
            |quote: &str| format!("Check the {quote} before every release of the service.\n\n");
        let same = format!(
            "{}{}",
            block("logs"),
            "Unrelated words sit between them.\n\n"
        );
        let old = format!(
            "{same}{}Unrelated words sit between them.\n",
            block(&marked("logs"))
        );
        // Both are there: the diff says which is which.
        assert_eq!(placed(&old, &unmarked(&old)).0, State::OnThisText);
        // One is gone: it cannot be told whether it was the commented one.
        assert_eq!(placed(&old, &same).0, State::Uncertain);
    }

    #[test]
    fn a_table_cell_is_followed() {
        let table = |quote: &str, extra: &str| {
            format!(
                "| Name | Owner |\n|---|---|\n{extra}| Billing service | {quote} |\n| Search service | platform team |\n"
            )
        };
        let old = table(&marked("payments team"), "");
        let new = table("payments team", "| Audit service | security team |\n");
        assert_eq!(
            placed(&old, &new),
            (State::OnThisText, Reason::Diff, "payments team".into())
        );
        let new = table("finance team", "");
        let (state, _, text) = placed(&old, &new);
        assert_eq!((state, text.as_str()), (State::TextChanged, "finance team"));
    }

    #[test]
    fn a_highlight_on_something_other_than_text_is_followed() {
        let old = "Ask :mention[@Ada Lovelace]{id=abc annotation-id=\"m\"} about the launch plan first.\n";
        let parsed = doc(old);
        if anchor_context(&parsed, "m").is_some() {
            let new = "Ask :mention[@Ada Lovelace]{id=abc} about the launch plan first.\n";
            assert_eq!(placed(old, new).0, State::OnThisText);
        } else {
            // JFM cannot put a mark on a mention, so the anchor is given.
            let anchor = Anchor {
                marker_ref: "m".into(),
                quote: "@Ada Lovelace".into(),
                before: "Ask ".into(),
                after: " about the launch plan first.".into(),
                text_version: Some(1),
            };
            let new = "Ask :mention[@Ada Lovelace]{id=abc} about the launch plan first.\n";
            assert_eq!(
                placed_with(&anchor, Some(1), None, new),
                (State::OnThisText, Reason::Context, "@Ada Lovelace".into())
            );
        }
    }

    #[test]
    fn a_quote_read_later_is_never_on_this_text() {
        let old = page(&marked("the end of March"));
        let mut later = anchor(&old);
        later.text_version = Some(3);
        for new in [old.clone(), unmarked(&old), page("x"), "Nothing.\n".into()] {
            let (state, reason, _) = placed_with(&later, Some(1), Some(&old), &new);
            assert_eq!(
                (state, reason),
                (State::Uncertain, Reason::HighlightReadLater),
                "{new}"
            );
        }
        // Confluence's quote alone, with no words around it.
        let bare = Anchor {
            before: String::new(),
            after: String::new(),
            text_version: None,
            ..anchor(&old)
        };
        assert_eq!(
            placed_with(&bare, Some(1), None, &unmarked(&old)).0,
            State::Uncertain
        );
        assert_eq!(placed_with(&bare, None, None, &old).0, State::Uncertain);
    }

    #[test]
    fn without_the_old_text_only_the_surroundings_speak() {
        let old = page(&marked("the end of March"));
        let anchor = anchor(&old);
        assert_eq!(
            placed_with(&anchor, Some(1), None, &unmarked(&old)).1,
            Reason::Context
        );
        assert_eq!(
            placed_with(&anchor, Some(1), None, &page("the end of April")).0,
            State::Uncertain
        );
        assert_eq!(
            placed_with(&anchor, Some(1), None, "Nothing alike.\n").0,
            State::NotInThisVersion
        );
    }

    #[test]
    fn a_quote_rewritten_with_everything_around_it_is_not_guessed() {
        let old = page(&marked("the end of March"));
        let new = "Entirely different words, on another subject altogether.\n";
        assert_eq!(placed(&old, new).0, State::NotInThisVersion);
    }

    #[test]
    fn non_ascii_text_keeps_its_boundaries() {
        let old = format!(
            "発売は{}に予定されています。準備を進めてください。\n",
            marked("三月末")
        );
        assert_eq!(placed(&old, &unmarked(&old)).0, State::OnThisText);
        let (state, _, text) = placed(
            &old,
            "発売は四月末に予定されています。準備を進めてください。\n",
        );
        assert_eq!((state, text.as_str()), (State::TextChanged, "四月末"));
    }
}
