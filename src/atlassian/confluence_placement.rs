//! Where an inline comment stands in a given text
//! ([ADR-0014](../../docs/adrs/adr-0014.md)).
//!
//! A marker in the text is the comment's position. Without one, the line that
//! was highlighted is looked for, with the headings and table row it is under,
//! and, where that line is short or has a twin, the lines around it. An edited
//! line is followed by a diff from the version the quote was read from. Where
//! that does not settle it, the answer is [`State::Uncertain`]: a wrong place
//! is worse than none.

use std::collections::HashMap;
use std::ops::Range;

use serde::Serialize;
use similar::{capture_diff_slices, Algorithm, DiffOp};

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::confluence_store::Anchor;
use crate::atlassian::inline_comment::{lines, match_starts, page_reading, Line, PageReading};

/// How many characters of the words on one side must agree for that side to
/// hold.
const SIDE_CHARS: usize = 12;

/// A line with fewer characters than this is not told apart by its words
/// alone.
const LINE_CHARS: usize = 24;

/// How many characters a sync keeps on each side of a highlight.
const STORED_CHARS: usize = 80;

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

/// `text` around `range`: before it, and after it as a sync reads it.
fn around<'a>(text: &'a str, range: &Range<usize>) -> (&'a str, &'a str) {
    (
        &text[..range.start],
        text[range.end..].trim_end_matches('\n'),
    )
}

impl Sides<'_> {
    /// Whether each side of `range` of `text` has words that agree. A side
    /// that is short, or empty at the edge of the page, says nothing.
    fn agrees(&self, text: &str, range: &Range<usize>) -> (bool, bool) {
        let (before, after) = around(text, range);
        (
            common_end(self.before, before) >= SIDE_CHARS,
            common_start(self.after, after) >= SIDE_CHARS,
        )
    }

    /// Whether neither side contradicts: each agrees, or was short and is
    /// just the same.
    fn both(&self, text: &str, range: &Range<usize>) -> bool {
        let (before, after) = around(text, range);
        let (agrees_before, agrees_after) = self.agrees(text, range);
        let short = |stored: &str| stored.chars().count() < SIDE_CHARS;
        (agrees_before || (short(self.before) && self.before == before))
            && (agrees_after || (short(self.after) && self.after == after))
    }

    fn either(&self, text: &str, range: &Range<usize>) -> bool {
        self.agrees(text, range) != (false, false)
    }

    /// Whether everything stored is around `range`, and some of it says
    /// something. A side shorter than a sync keeps reached the edge of the
    /// page, and must again.
    fn whole(&self, text: &str, range: &Range<usize>) -> bool {
        let (before, after) = around(text, range);
        let cut = |stored: &str| stored.chars().count() >= STORED_CHARS;
        let before_fits = if cut(self.before) {
            before.ends_with(self.before)
        } else {
            before == self.before
        };
        let after_fits = if cut(self.after) {
            after.starts_with(self.after)
        } else {
            after == self.after
        };
        before_fits && after_fits && self.either(text, range)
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

/// A document's lines, with where each stands in its reading.
struct Page<'a> {
    text: &'a str,
    lines: Vec<Line<'a>>,
    /// The range of each line that has text.
    ranges: Vec<Option<Range<usize>>>,
    /// The lines with a range, by where they start.
    starts: Vec<(usize, usize)>,
    /// How many lines read each way.
    reads: HashMap<String, usize>,
}

impl<'a> Page<'a> {
    fn new(doc: &'a AdfDocument, reading: &'a PageReading<'a>) -> Self {
        let leaves: HashMap<*const AdfNode, (usize, usize)> = reading
            .leaves
            .iter()
            .map(|leaf| (std::ptr::from_ref(leaf.node), (leaf.start, leaf.end)))
            .collect();
        let lines = lines(doc);
        let ranges: Vec<Option<Range<usize>>> = lines
            .iter()
            .map(|line| {
                let mut held = line
                    .textblock?
                    .content
                    .iter()
                    .flatten()
                    .filter_map(|child| leaves.get(&std::ptr::from_ref(child)));
                let first = held.next()?;
                let end = held.next_back().map_or(first.1, |last| last.1);
                Some(first.0..end)
            })
            .collect();
        let starts = ranges
            .iter()
            .enumerate()
            .filter_map(|(line, range)| Some((range.as_ref()?.start, line)))
            .collect();
        let mut reads = HashMap::new();
        for line in &lines {
            *reads.entry(line.reads.clone()).or_insert(0) += 1;
        }
        Self {
            text: &reading.text,
            lines,
            ranges,
            starts,
            reads,
        }
    }

    /// The line `byte` is in or after.
    fn line_at(&self, byte: usize) -> Option<usize> {
        let after = self.starts.partition_point(|(start, _)| *start <= byte);
        Some(self.starts.get(after.checked_sub(1)?)?.1)
    }

    /// The first and last lines of `range`, and where in the first it starts.
    fn block(&self, range: &Range<usize>) -> Option<(usize, usize, usize)> {
        let first = self.line_at(range.start)?;
        let last = self.line_at(range.end.checked_sub(1)?)?;
        let at = range.start - self.ranges[first].as_ref()?.start;
        Some((first, last, at))
    }

    fn count(&self, reads: &str) -> usize {
        self.reads.get(reads).copied().unwrap_or(0)
    }
}

/// What is above a line, less the table row, which an edit of one of its cells
/// changes.
fn above<'a>(line: &'a Line<'_>) -> impl Iterator<Item = &'a String> {
    line.context
        .iter()
        .filter(|label| !label.starts_with("tableRow "))
}

/// Whether the lines of `new_range` read as those of `old_range`, under the
/// same things, the highlight at the same place in them.
fn same_lines(
    old: &Page<'_>,
    old_range: &Range<usize>,
    new: &Page<'_>,
    new_range: &Range<usize>,
) -> bool {
    let (Some((a, b, at)), Some((c, d, new_at))) = (old.block(old_range), new.block(new_range))
    else {
        return false;
    };
    at == new_at
        && b - a == d - c
        && old.lines[a..=b]
            .iter()
            .zip(&new.lines[c..=d])
            .all(|(x, y)| x.same_as(y))
}

/// Whether the one line reading as `old_range`'s does, at `new_range`, can be
/// taken for it rather than for a copy made before it was edited. The nearest
/// lines with text on both sides are the same (or neither page has one there);
/// or one of them is, and no line new to the page looks like an edit of it.
fn in_its_place(
    old: &Page<'_>,
    old_range: &Range<usize>,
    new: &Page<'_>,
    new_range: &Range<usize>,
) -> bool {
    let (Some((old_first, old_last, _)), Some((new_first, new_last, _))) =
        (old.block(old_range), new.block(new_range))
    else {
        return false;
    };
    let before =
        |page: &'_ Page<'_>, at: usize| (0..at).rev().find(|&index| page.lines[index].has_text());
    let after = |page: &'_ Page<'_>, at: usize| {
        (at + 1..page.lines.len()).find(|&index| page.lines[index].has_text())
    };
    let sides = [
        (before(old, old_first), before(new, new_first)),
        (after(old, old_last), after(new, new_last)),
    ];
    let same = |(x, y): &(Option<usize>, Option<usize>)| match (x, y) {
        (Some(x), Some(y)) => old.lines[*x].same_as(&new.lines[*y]),
        _ => false,
    };
    let unchanged = sides
        .iter()
        .all(|side| *side == (None, None) || matches!(side, (Some(_), Some(_))) && same(side));
    // The edge of a page is no evidence on its own.
    unchanged || (sides.iter().any(same) && !edited_elsewhere(old, old_first, old_last, new))
}

/// Whether `new` has a line that `old` had not, which starts and ends much as
/// one of the lines `first..=last` of `old` does.
fn edited_elsewhere(old: &Page<'_>, first: usize, last: usize, new: &Page<'_>) -> bool {
    old.lines[first..=last].iter().any(|line| {
        let length = line.reads.chars().count();
        let enough = SIDE_CHARS.max(length / 2);
        new.lines.iter().any(|other| {
            old.count(&other.reads) == 0
                && common_start(&line.reads, &other.reads) + common_end(&line.reads, &other.reads)
                    >= enough
        })
    })
}

/// Whether the lines around `new_range` are those around `old_range`: on each
/// side the same up to one that can be told apart from every other, or up to
/// the end of both (as a write tells a line, in `keep_added_highlights`).
fn same_surroundings(
    old: &Page<'_>,
    old_range: &Range<usize>,
    new: &Page<'_>,
    new_range: &Range<usize>,
) -> bool {
    let (Some((old_first, old_last, _)), Some((new_first, new_last, _))) =
        (old.block(old_range), new.block(new_range))
    else {
        return false;
    };
    let side = |from_old: usize, from_new: usize, step: isize| {
        for distance in 1.. {
            let at = |index: usize| index.checked_add_signed(step * distance);
            let before = at(from_old).and_then(|index| old.lines.get(index));
            let after = at(from_new).and_then(|index| new.lines.get(index));
            match (before, after) {
                (None, None) => return true,
                (Some(line), Some(other)) if line.same_as(other) => {
                    if line.has_text() && old.count(&line.reads) == 1 && new.count(&line.reads) == 1
                    {
                        return true;
                    }
                }
                _ => return false,
            }
        }
        false
    };
    side(old_first, new_first, -1) && side(old_last, new_last, 1)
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

/// The highlight in a copy of the text the quote was read from, and which
/// copy.
fn highlight_in(anchor: &Anchor, old: &[AdfDocument]) -> Option<(usize, Range<usize>)> {
    let sides = Sides {
        before: &anchor.before,
        after: &anchor.after,
    };
    let readings: Vec<PageReading<'_>> = old.iter().map(page_reading).collect();
    let marked = readings.iter().enumerate().find_map(|(index, copy)| {
        let range = copy.marked(&anchor.marker_ref)?;
        (copy.text[range.clone()] == anchor.quote).then_some((index, range))
    });
    marked.or_else(|| {
        readings.iter().enumerate().find_map(|(index, copy)| {
            let mut fits = occurrences(&copy.text, &anchor.quote)
                .into_iter()
                .filter(|range| sides.whole(&copy.text, range));
            let only = fits.next()?;
            fits.next().is_none().then_some((index, only))
        })
    })
}

/// Where the comment with `anchor` stands in `new`, whose reading is
/// `reading`. `old` is every held copy
/// of the text of the version the quote was read from
/// ([`Anchor::text_version`]), and `page_version` the version the comment was
/// made on.
pub(crate) fn place(
    anchor: &Anchor,
    page_version: Option<u32>,
    old: &[AdfDocument],
    new: &AdfDocument,
    reading: &PageReading<'_>,
) -> Placement {
    let as_made = anchor.text_version.is_some() && anchor.text_version == page_version;
    let found = match marker_place(anchor, reading) {
        Some(found) => found,
        None => quote_place(anchor, old, new, reading),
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
    // Runs of bearers with nothing unmarked between them, and, for a
    // highlight within one line, each on one line.
    let one_line = !anchor.quote.contains('\n');
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut joined = false;
    for leaf in &new.leaves {
        if !leaf.has_marker(&anchor.marker_ref) {
            joined = false;
            continue;
        }
        match runs.last_mut() {
            Some(run) if joined && !(one_line && new.text[run.end..leaf.start].contains('\n')) => {
                run.end = leaf.end;
            }
            _ => runs.push(leaf.start..leaf.end),
        }
        joined = true;
    }
    // Text typed inside a highlight leaves runs on one line. Runs on several
    // may be copies, with unrelated text between them.
    let apart = runs
        .windows(2)
        .any(|pair| new.text[pair[0].end..pair[1].start].contains('\n'));
    // Text typed inside a highlight splits it; copies of it add up to more.
    let marked: usize = runs.iter().map(ExactSizeIterator::len).sum();
    let copies = marked * 2 > anchor.quote.len() * 3;
    if runs.len() > 1
        && (apart || copies || runs.iter().any(|run| new.text[run.clone()] == anchor.quote))
    {
        return Some(Placement::unsure(Reason::MarkerRepeated, runs));
    }
    Some(Placement::at(
        State::TextChanged,
        Reason::MarkerTextDiffers,
        span,
    ))
}

/// The place the quote gives in a text without the marker.
fn quote_place(
    anchor: &Anchor,
    old: &[AdfDocument],
    new_doc: &AdfDocument,
    reading: &PageReading<'_>,
) -> Placement {
    let quote = anchor.quote.as_str();
    if quote.is_empty() {
        return Placement::nowhere(State::Uncertain, Reason::NoAnchor);
    }
    let sides = Sides {
        before: &anchor.before,
        after: &anchor.after,
    };
    let here = occurrences(&reading.text, quote);
    match highlight_in(anchor, old) {
        Some((copy, highlight)) => {
            let old_reading = page_reading(&old[copy]);
            follow_from(
                &sides,
                &Page::new(&old[copy], &old_reading),
                &highlight,
                &Page::new(new_doc, reading),
                here,
            )
        }
        None => unread_place(&sides, &reading.text, here),
    }
}

/// The place without the text the quote was read from: only one that has all
/// the words stored around it.
fn unread_place(sides: &Sides<'_>, new: &str, here: Vec<Range<usize>>) -> Placement {
    let mut fits: Vec<Range<usize>> = here
        .iter()
        .filter(|range| sides.whole(new, range))
        .cloned()
        .collect();
    match fits.len() {
        1 => Placement::at(State::OnThisText, Reason::Context, fits.remove(0)),
        0 if !here.is_empty() => Placement::unsure(Reason::WeakContext, here),
        0 if [sides.before, sides.after]
            .iter()
            .any(|side| side.trim().chars().count() >= SIDE_CHARS && new.contains(side.trim())) =>
        {
            Placement::nowhere(State::Uncertain, Reason::WeakContext)
        }
        0 => Placement::nowhere(State::NotInThisVersion, Reason::Absent),
        _ => Placement::unsure(Reason::RepeatedText, fits),
    }
}

/// The place in `new` of `highlight` of `old`, `here` being where its words
/// stand in `new`.
fn follow_from(
    sides: &Sides<'_>,
    old: &Page<'_>,
    highlight: &Range<usize>,
    new: &Page<'_>,
    here: Vec<Range<usize>>,
) -> Placement {
    let on = |reason, range: &Range<usize>| Placement::at(State::OnThisText, reason, range.clone());
    if old.text == new.text {
        return on(Reason::Diff, highlight);
    }
    let quote = &old.text[highlight.clone()];
    let followed = follow(old.text, new.text, highlight);
    let region = followed.region;
    let kept = followed.kept.then(|| region.clone());
    let reason = |range: &Range<usize>| {
        if kept.as_ref() == Some(range) {
            Reason::Diff
        } else {
            Reason::Context
        }
    };
    let there = occurrences(old.text, quote);
    let Some((first, last, _)) = old.block(highlight) else {
        return Placement::unsure(Reason::WeakContext, here);
    };
    // Lines the highlight's cannot be told from without their surroundings.
    let twins = there
        .iter()
        .filter(|range| same_lines(old, highlight, old, range))
        .count();

    // The highlighted line, as it was.
    let sames: Vec<Range<usize>> = here
        .iter()
        .filter(|range| same_lines(old, highlight, new, range))
        .cloned()
        .collect();
    if !sames.is_empty() {
        let long = old.lines[first..=last]
            .iter()
            .map(|line| line.reads.chars().count())
            .sum::<usize>()
            >= LINE_CHARS;
        let alone = long && twins == 1 && sames.len() == 1;
        let mut fits: Vec<Range<usize>> = if alone && in_its_place(old, highlight, new, &sames[0]) {
            sames.clone()
        } else {
            sames
                .iter()
                .filter(|range| same_surroundings(old, highlight, new, range))
                .cloned()
                .collect()
        };
        return if fits.len() == 1 {
            let found = fits.remove(0);
            on(reason(&found), &found)
        } else {
            Placement::unsure(Reason::RepeatedText, sames)
        };
    }

    // The line is not there as it was. If it has turned up under something
    // else, what is in its place now is not known to be it.
    let moved = old.lines[first..=last].iter().any(|line| {
        let others = old.count(&line.reads).saturating_sub(1);
        line.has_text() && new.count(&line.reads) > others
    });
    if moved {
        return Placement::unsure(Reason::WeakContext, here);
    }
    let under_the_same = |range: &Range<usize>| {
        new.line_at(range.start)
            .is_some_and(|line| above(&new.lines[line]).eq(above(&old.lines[first])))
    };

    if kept.is_none() && sides.both(new.text, &region) {
        if twins > 1 || !under_the_same(&region) {
            let mut candidates = here;
            candidates.extend(Some(region).filter(|r| !r.is_empty()));
            return Placement::unsure(Reason::RepeatedText, candidates);
        }
        if new.text[region.clone()].trim().is_empty() {
            return if here.is_empty() {
                Placement::nowhere(State::NotInThisVersion, Reason::Absent)
            } else {
                Placement::unsure(Reason::RepeatedText, here)
            };
        }
        if &new.text[region.clone()] != quote {
            return Placement::at(State::TextChanged, Reason::Changed, region);
        }
    }

    if here.is_empty() {
        let near = !new.text[region.clone()].trim().is_empty() && sides.either(new.text, &region);
        return if followed.survives || near {
            let candidates = Some(region).filter(|r| !r.is_empty()).into_iter().collect();
            Placement::unsure(Reason::WeakContext, candidates)
        } else {
            Placement::nowhere(State::NotInThisVersion, Reason::Absent)
        };
    }

    // An edited line: the words kept by the diff, or their only place.
    let candidate = kept.clone().filter(|kept| here.contains(kept)).or_else(|| {
        match (here.as_slice(), there.len()) {
            ([only], 1) => Some(only.clone()),
            _ => None,
        }
    });
    // Words beside it on its own line, under the same headings and row.
    let beside = |range: &Range<usize>| {
        let Some((line, end, _)) = new.block(range) else {
            return false;
        };
        let Some(bounds) = new.ranges[line].clone().filter(|_| line == end) else {
            return false;
        };
        let text = &new.text[bounds.clone()];
        let within = range.start - bounds.start..range.end - bounds.start;
        new.lines[line].context == old.lines[first].context
            // It is not some other line of the old text.
            && old.count(&new.lines[line].reads) == 0
            && sides.either(text, &within)
    };
    // A repeated quote is told from its twins by fitting better than any of
    // them did.
    let rival = there
        .iter()
        .filter(|range| *range != highlight)
        .map(|range| sides.score(old.text, range))
        .max();
    match candidate {
        Some(found)
            if first == last
                && twins == 1
                && beside(&found)
                && here.iter().filter(|range| beside(range)).count() == 1
                && rival.is_none_or(|rival| sides.score(new.text, &found) > rival) =>
        {
            on(reason(&found), &found)
        }
        _ => Placement::unsure(Reason::WeakContext, here),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::convert::markdown_to_adf;
    use crate::atlassian::inline_comment::anchor_context;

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
        let new_doc = doc(new);
        let new = page_reading(&new_doc);
        let found = place(anchor, page_version, &old, &new_doc, &new);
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
        // The two changed places, so neither has a line beside it to go by.
        assert_eq!(placed(&old, new).0, State::Uncertain);
        // Under a line that stays, the commented one is told from the other.
        let under = |lines: &str| format!("Release days for each channel.\n\n{lines}");
        let (first, second) = old.split_once("\n\n").unwrap();
        let new = under(&unmarked(&format!("{first}\n\nAnother line.\n\n{second}")));
        let old = under(&old);
        let new_doc = doc(&new);
        let reading = page_reading(&new_doc);
        let place = place(&anchor(&old), Some(1), &[doc(&old)], &new_doc, &reading);
        assert_eq!(place.state, State::OnThisText);
        assert_eq!(
            place.range.unwrap().start,
            reading.text.find("Friday").unwrap()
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

    /// Neither with the text the quote was read from nor without it is the
    /// comment said to be on words of `new`.
    #[track_caller]
    fn never_on(old: &str, new: &str) {
        for text in [Some(old), None] {
            let found = placed_with(&anchor(old), Some(1), text, new);
            assert_ne!(found.0, State::OnThisText, "{old:?} -> {new:?}: {found:?}");
        }
    }

    #[test]
    fn the_edge_of_the_page_is_no_evidence() {
        let yes = marked("yes");
        never_on(
            &format!("Intro about the launch.\n\nIs the budget approved? {yes}\n"),
            "Intro about the launch.\n\nShall we cancel the project? yes\n",
        );
        let overview = marked("Overview");
        let old = format!("{overview} of payments\n\nCards are charged.\n");
        never_on(&old, "Overview of hiring\n\nPeople are screened.\n");
        never_on(&old, "Summary\n\nx\n\nHiring Overview\n");
        never_on(
            &format!("Status:\n\n{}\n", marked("Done")),
            "Everything else here.\n\nNot yet Done\n",
        );
    }

    #[test]
    fn a_repeated_section_is_not_taken_for_the_commented_one() {
        let ask = "Ask the owner for approval.";
        let commented = format!("Ask the owner for {}.", marked("approval"));
        for heading in ["## ", ""] {
            let section = |name: &str, body: &str| format!("{heading}{name}\n\n{body}\n\n");
            let europe = section("Europe", &commented);
            let (america, asia) = (section("America", ask), section("Asia", ask));
            let old = format!("{europe}{america}");
            never_on(&old, &format!("{america}{asia}"));
            never_on(&old, &format!("{asia}{america}"));
            let old = format!(
                "{}{}",
                section("Europe", ask),
                section("America", &commented)
            );
            never_on(&old, &format!("{asia}{}", section("Europe", ask)));
        }
        // With headings, a section that moves takes its comment along.
        let section = |name: &str, body: &str| format!("## {name}\n\n{body}\n\n");
        let old = format!(
            "{}{}",
            section("Europe", &commented),
            section("America", ask)
        );
        let new = format!("{}{}", section("America", ask), section("Europe", ask));
        let new_doc = doc(&new);
        let reading = page_reading(&new_doc);
        let found = place(&anchor(&old), Some(1), &[doc(&old)], &new_doc, &reading);
        assert_eq!(found.state, State::OnThisText);
        assert_eq!(
            found.range.unwrap().start,
            reading.text.rfind("approval").unwrap()
        );
    }

    #[test]
    fn a_table_row_that_is_gone_is_not_found_in_another() {
        let table = |rows: &[(&str, &str)]| {
            let mut text = "| Region | Sign-off |\n|---|---|\n".to_string();
            for (name, value) in rows {
                text += &format!("| {name} | {value} |\n");
            }
            text
        };
        let q = "owner approval needed";
        let mq = marked(q);
        let old = table(&[("Europe", &mq), ("America", q), ("Africa", q)]);
        never_on(&old, &table(&[("America", q), ("Africa", q), ("Asia", q)]));
        let moved = table(&[("America", q), ("Africa", q), ("Europe", q)]);
        assert_ne!(placed(&old, &moved).0, State::TextChanged);
    }

    #[test]
    fn a_surviving_twin_is_not_the_comment() {
        let p = "The retry limit is five attempts for every request.";
        let old = format!(
            "## Reads\n\nThe retry limit is {} for every request.\n\n## Writes\n\n{p}\n",
            marked("five attempts")
        );
        never_on(&old, &format!("## Writes\n\n{p}\n"));
        never_on(&old, &format!("## Reads\n\nNothing.\n\n## Writes\n\n{p}\n"));
        let edited = format!(
            "## Reads\n\nThe retry limit is ten attempts for every request.\n\n## Writes\n\n{p}\n"
        );
        let (state, _, text) = placed(&old, &edited);
        assert_eq!((state, text.as_str()), (State::TextChanged, "ten attempts"));
    }

    #[test]
    fn words_taken_into_another_sentence_are_not_the_comment() {
        never_on(
            &format!(
                "Please do not {} under any circumstances.\n",
                marked("delete the database")
            ),
            "Please do not worry about it. Feel free to delete the database whenever you like.\n",
        );
    }

    #[test]
    fn an_edit_elsewhere_in_the_line_keeps_the_comment() {
        let old = page(&marked("the end of March"));
        let new = unmarked(&old).replace("told in advance", "told a week ahead");
        assert_eq!(placed(&old, &new).0, State::OnThisText);
    }

    #[test]
    fn copies_of_a_marked_line_are_not_one_highlight() {
        let old = page(&marked("the end of March"));
        let new = format!(
            "{}\nSomething unrelated.\n\n{}",
            page(&marked("the end of April")),
            page(&marked("the end of May"))
        );
        let found = placed(&old, &new);
        assert_eq!(
            (found.0, found.1),
            (State::Uncertain, Reason::MarkerRepeated)
        );
        // Text typed inside one highlight is still one.
        let new = page(&format!(
            "{} very {}",
            marked("the end"),
            marked("of March")
        ));
        assert_eq!(placed(&old, &new).0, State::TextChanged);
    }

    #[test]
    fn a_copy_of_the_line_before_it_was_edited_is_not_the_comment() {
        let line = |day: &str| format!("The release manager must approve the build by {day}.");
        let commented = line(&marked("Friday"));
        let (edited, copy) = (line("Monday"), line("Friday"));
        type Layout = fn(&[&str]) -> String;
        let plain: Layout = |lines| lines.join("\n\n") + "\n";
        let under_a_heading: Layout = |lines| format!("## Notes\n\n{}\n", lines.join("\n\n"));
        let bullets: Layout = |lines| {
            let items: Vec<String> = lines.iter().map(|line| format!("- {line}")).collect();
            items.join("\n") + "\n"
        };
        let (web, mobile) = ("Web team notes.", "Mobile team notes.");
        for (layout, web, mobile) in [
            (plain, web, mobile),
            (plain, "**Web team**", "**Mobile team**"),
            (under_a_heading, web, mobile),
            (bullets, web, mobile),
        ] {
            let old = layout(&[web, &commented, mobile]);
            for new in [
                layout(&[web, &edited, mobile, &copy]),
                layout(&[web, &edited, &copy, mobile]),
                layout(&[web, &copy, &edited, mobile]),
                layout(&[&copy, web, &edited, mobile]),
                layout(&[web, &edited, mobile, &copy, "Desktop team notes."]),
            ] {
                never_on(&old, &new);
            }
        }
        // The commented line at the end of the page, and so is the copy.
        never_on(
            &plain(&[web, &commented]),
            &plain(&[web, &edited, mobile, &copy]),
        );
    }

    #[test]
    fn a_lone_line_needs_a_neighbour_to_stay_on_this_text() {
        let commented = format!(
            "The release manager must approve the build by {}.",
            marked("Friday")
        );
        let old = format!("First note.\n\n{commented}\n\nSecond note.\n\nThird note.\n");
        let line = unmarked(&commented);
        for new in [
            format!("Added.\n\nFirst note.\n\n{line}\n\nAdded too.\n\nSecond note.\n"),
            format!("First note.\n\nSecond note.\n\n{line}\n\nSecond note.\n"),
        ] {
            assert_eq!(placed(&old, &new).0, State::OnThisText, "{new}");
        }
        let moved = format!("First note.\n\nSecond note.\n\nThird note.\n\n{line}\n");
        assert_eq!(placed(&old, &moved).0, State::Uncertain);
    }

    #[test]
    fn edited_copies_within_one_paragraph_are_not_one_highlight() {
        let sentence = |quote: &str| format!("We ship at {quote} without fail.");
        let old = sentence(&marked("the end of March"));
        let new = format!(
            "{} {}\n",
            sentence(&marked("the end of April")),
            sentence(&marked("the end of May"))
        );
        let found = placed(&old, &new);
        assert_eq!(
            (found.0, found.1),
            (State::Uncertain, Reason::MarkerRepeated)
        );
    }
}
