//! Writing bold, italic and strikethrough so that they read back.
//!
//! The writer notes each emphasis delimiter it writes
//! ([`super::escape::InlineBuf::emphasis`]).  Once a block's inline content is
//! complete and otherwise escaped, the delimiters are settled here against the
//! parser's own pairing rules ([`super::emphasis`]), by escaping the text
//! beside them and choosing between `*` and `_` (rust-works/jiraiya#492).
//! Strikethrough is always `~~` (rust-works/jiraiya#565).  Where no choice
//! reads as written, the nodes beside the misread delimiters are given back,
//! to be written another way (rust-works/jiraiya#566).

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::emphasis::{
    can_open_close, char_flank, pair_runs, tildes_can_part, Emphasis, Flank, Run,
};
use super::escape::{is_escaped, opens_link_or_span, reads_as_directive, ShortcodeRuns};
use super::shortcode_reads_as_emoji;
use crate::atlassian::directive::unescaped_brackets;

/// The scope of delimiters outside any brackets.
const ROOT_SCOPE: usize = 0;

/// An emphasis delimiter in rendered text.
#[derive(Debug, Clone)]
pub(super) struct Delimiter {
    range: Range<usize>,
    /// Whether it opens emphasis (or closes it).
    opens: bool,
    /// The index of the scope it is in among [`Rendered::scopes`].
    scope: usize,
    /// The place in the content of the node beside it, inside its pair.
    node: usize,
}

impl Delimiter {
    /// The delimiter at `range`, in the `scope`th of the buffer's scopes, if
    /// it is in one.
    pub(super) fn new(range: Range<usize>, opens: bool, scope: Option<usize>, node: usize) -> Self {
        Self {
            range,
            opens,
            scope: scope.map_or(ROOT_SCOPE, |scope| scope + 1),
            node,
        }
    }

    /// Where the delimiter starts, if it closes emphasis and ends at byte
    /// `end`.
    pub(super) fn closes_at(&self, end: usize) -> Option<usize> {
        (!self.opens && self.range.end == end).then_some(self.range.start)
    }
}

/// Rendered inline content which [`settle_emphasis`] can try changes on.
#[derive(Clone, Default)]
pub(super) struct Rendered {
    text: String,
    literal: Vec<bool>,
    delimiters: Vec<Delimiter>,
    /// The first is the whole text.
    scopes: Vec<Range<usize>>,
    /// Whether [`SEPARATOR`] may be written beside a delimiter run which no
    /// escape can let open or close.
    separate: bool,
}

impl Rendered {
    /// Rendered content with its emphasis delimiters, and the ranges the
    /// parser reads on their own.
    pub(super) fn new(
        text: String,
        literal: Vec<bool>,
        delimiters: Vec<Delimiter>,
        scopes: Vec<Range<usize>>,
    ) -> Self {
        // The whole text is the first scope.
        let root = 0..usize::MAX;
        Self {
            text,
            literal,
            delimiters,
            scopes: std::iter::once(root).chain(scopes).collect(),
            separate: false,
        }
    }

    /// The rendered text.
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// Which bytes of the text are document text; those added by
    /// [`Self::escape_at`] are not.
    pub(super) fn literal(&self) -> &[bool] {
        &self.literal
    }

    /// The text, with its delimiters made to read as written (see
    /// [`settle_emphasis`]), and the places of the nodes beside any which
    /// still would not.
    pub(super) fn settle(self) -> (String, Vec<usize>) {
        if self.delimiters.is_empty() {
            return (self.text, Vec::new());
        }
        let (settled, misread) = settle_emphasis(self);
        let mut nodes: Vec<usize> = misread
            .into_iter()
            .flat_map(<[usize; 2]>::from)
            .map(|k| settled.delimiters[k].node)
            .collect();
        nodes.sort_unstable();
        nodes.dedup();
        (settled.text, nodes)
    }

    /// Escapes the character at byte `at`, and any underscore beside it that
    /// was left bare inside a word and so is now at the word's end.
    pub(super) fn escape_at(&mut self, at: usize) {
        // Those still to be escaped, the last first: escaping one moves only
        // what follows it.
        let mut pending = vec![at];
        while let Some(at) = pending.pop() {
            self.insert_escape(at);
            if at > 0 && self.is_bare_underscore(at - 1) {
                pending.push(at - 1);
            }
            // The escaped character is the one after the backslash.
            let after = at + 1 + self.text[at + 1..].chars().next().map_or(0, char::len_utf8);
            if self.is_bare_underscore(after) {
                pending.push(after);
            }
        }
    }

    /// Whether byte `at` is an underscore of the document text with no escape.
    fn is_bare_underscore(&self, at: usize) -> bool {
        self.text.as_bytes().get(at) == Some(&b'_')
            && self.literal.get(at) == Some(&true)
            && !is_escaped(&self.text, at)
    }

    /// Inserts an escaping backslash at byte `at`, moving what follows.
    fn insert_escape(&mut self, at: usize) {
        self.text.insert(at, '\\');
        self.literal.insert(at, false);
        self.shift(|p| p > at, 1);
    }

    /// Inserts [`SEPARATOR`] at byte `at`, beside a delimiter run: before the
    /// run which starts there, or after the one which ends there.
    fn insert_separator(&mut self, at: usize, before_run: bool) {
        self.text.insert_str(at, SEPARATOR);
        self.literal
            .splice(at..at, std::iter::repeat_n(false, SEPARATOR.len()));
        // What starts at `at` moves along, but what ends there stays where it
        // is when the separator goes after it.
        self.shift(|p| p > at || (before_run && p == at), SEPARATOR.len());
    }

    /// Moves along by `by` bytes each delimiter and scope bound that `moves`.
    fn shift(&mut self, moves: impl Fn(usize) -> bool, by: usize) {
        let shift = |p: &mut usize| {
            if *p != usize::MAX && moves(*p) {
                *p += by;
            }
        };
        for delimiter in &mut self.delimiters {
            shift(&mut delimiter.range.start);
            shift(&mut delimiter.range.end);
        }
        for scope in &mut self.scopes {
            shift(&mut scope.start);
            shift(&mut scope.end);
        }
    }

    /// The bounds of scope `scope`.
    fn scope(&self, scope: usize) -> Range<usize> {
        let range = &self.scopes[scope];
        range.start..range.end.min(self.text.len())
    }

    /// The runs of delimiters as the parser sees them, each given by the
    /// indices of its delimiters: those that touch, with the same character,
    /// are one run, except `~~`, of which the parser makes two runs of four
    /// tildes.
    fn runs(&self) -> Vec<Vec<usize>> {
        let mut runs: Vec<Vec<usize>> = Vec::new();
        let bytes = self.text.as_bytes();
        for (k, delimiter) in self.delimiters.iter().enumerate() {
            let at = delimiter.range.start;
            match runs.last_mut() {
                Some(run)
                    if self.delimiters[k - 1].range.end == at
                        && bytes[at - 1] == bytes[at]
                        && bytes[at] != b'~' =>
                {
                    run.push(k);
                }
                _ => runs.push(vec![k]),
            }
        }
        runs
    }

    /// The bytes a run covers.
    fn run_range(&self, run: &[usize]) -> Range<usize> {
        self.delimiters[run[0]].range.start..self.delimiters[run[run.len() - 1]].range.end
    }

    /// Whether `run`, in scope `scope`, can open and can close emphasis as the
    /// parser reads it.
    fn roles(&self, run: &Range<usize>, scope: usize) -> (bool, bool) {
        let bytes = self.text.as_bytes();
        let ch = bytes[run.start];
        let (before, after) = self.flanks(run, scope);
        let (can_open, can_close) = can_open_close(ch, before, after);
        if ch != b'~' {
            return (can_open, can_close);
        }
        // One `~~` touching another: four tildes, which part into a run that
        // only closes and a run that only opens.
        let touches = |at: usize| {
            self.delimiters
                .binary_search_by_key(&at, |d| d.range.start)
                .is_ok_and(|k| self.text.as_bytes()[self.delimiters[k].range.start] == b'~')
        };
        if touches(run.end) {
            let after = self.flanks(&(run.start..run.end + 2), scope).1;
            (false, tildes_can_part(before, after))
        } else if run.start >= 2 && touches(run.start - 2) {
            let before = self.flanks(&(run.start - 2..run.end), scope).0;
            (tildes_can_part(before, after), false)
        } else {
            (can_open, can_close)
        }
    }

    /// What the parser takes for the characters either side of `run`, in
    /// scope `scope`.
    fn flanks(&self, run: &Range<usize>, scope: usize) -> (Flank, Flank) {
        let bounds = self.scope(scope);
        let before = if run.start == bounds.start {
            Flank::Space
        } else {
            flank_before(&self.text, &self.literal, run.start)
        };
        let after = if run.end == bounds.end {
            Flank::Space
        } else {
            flank_after(&self.text, &self.literal, run.end)
        };
        (before, after)
    }
}

impl Rendered {
    /// Escapes the characters beside delimiter runs that would otherwise stop
    /// them opening or closing as written: the document text just inside
    /// first, which is always enough for `*` and `~`, then for `_` the text
    /// outside.
    /// Only space and punctuation can be escaped: the parser keeps a backslash
    /// before a letter or digit as text.
    fn escape_edges(&mut self) {
        // Right to left, so that an escape moves no run still to be seen.
        for run in self.runs().iter().rev() {
            let scope = self.delimiters[run[0]].scope;
            let opens = run.iter().any(|&k| self.delimiters[k].opens);
            let closes = run.iter().any(|&k| !self.delimiters[k].opens);
            for outside in [false, true] {
                // Escapes move the run, so it is found afresh each time.
                let range = self.run_range(run);
                let ch = self.text.as_bytes()[range.start];
                let before_at = self.text[..range.start]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i);
                let (before, after) = self.flanks(&range, scope);
                let (can_open, can_close) = can_open_close(ch, before, after);
                // The side to escape for each role, inside then outside.
                let (before_side, after_side) = ((before_at, before), (Some(range.end), after));
                let (open_side, close_side) = if outside {
                    (before_side, after_side)
                } else {
                    (after_side, before_side)
                };
                let fix = |wanted: bool, (at, flank): (Option<usize>, Flank)| {
                    at.filter(|&at| wanted && self.escapable(at, flank))
                };
                let mut fixes: Vec<usize> = fix(opens && !can_open, open_side)
                    .into_iter()
                    .chain(fix(closes && !can_close, close_side))
                    .collect();
                // The later position first, so the earlier stays put.
                fixes.sort_unstable();
                fixes.dedup();
                for at in fixes.into_iter().rev() {
                    self.escape_at(at);
                }
            }
            if self.separate {
                self.separate_run(run);
            }
        }
        self.escape_colons();
    }

    /// Writes [`SEPARATOR`] on a side of `run` where the letter there stops it
    /// opening or closing.
    fn separate_run(&mut self, run: &[usize]) {
        let scope = self.delimiters[run[0]].scope;
        let opens = run.iter().any(|&k| self.delimiters[k].opens);
        let closes = run.iter().any(|&k| !self.delimiters[k].opens);
        for before_run in [false, true] {
            let range = self.run_range(run);
            let ch = self.text.as_bytes()[range.start];
            let (before, after) = self.flanks(&range, scope);
            let (can_open, can_close) = can_open_close(ch, before, after);
            // A letter before the run stops it opening, and one after it
            // stops it closing.
            let (stopped, flank, at) = if before_run {
                (opens && !can_open, before, range.start)
            } else {
                (closes && !can_close, after, range.end)
            };
            if stopped && flank == Flank::Other {
                self.insert_separator(at, before_run);
            }
        }
    }

    /// Escapes each `:` of the text which now starts an emoji shortcode or a
    /// directive: an underscore can be part of a shortcode's name, as in
    /// `:__:`, an escape after a `:name:` leaves it no longer glued to a word,
    /// and a [`SEPARATOR`] after `:mention` reads as its content.
    fn escape_colons(&mut self) {
        let mut runs = ShortcodeRuns::default();
        // Right to left, as `ShortcodeRuns` requires.
        for i in (0..self.literal.len()).rev() {
            if self.text.as_bytes()[i] != b':' {
                continue;
            }
            let run = runs.at(&self.text, i);
            if !self.literal[i] || is_escaped(&self.text, i) {
                continue;
            }
            let reads_as_syntax = run
                .is_some_and(|(end, named)| shortcode_reads_as_emoji(&self.text, i, end, named))
                || reads_as_directive(&self.text, i);
            if reads_as_syntax {
                self.escape_at(i);
            }
        }
    }

    /// Escapes each `[` of the text which now starts a link or a span: an
    /// escape added beside a delimiter can take the `]` that closed it, or a
    /// parenthesis of a destination, so that it pairs with what follows
    /// (rust-works/jiraiya#567).
    fn escape_brackets(&mut self) {
        if !self.text.contains("](") && !self.text.contains("]{") {
            return;
        }
        // Right to left, so that what follows a `[` is final when it is
        // considered, and an escape moves nothing still to be seen.  The `]`
        // not yet matched are kept by their distance from the end, which an
        // escape before them leaves as it is, so that a `[` whose own `]`
        // could make no link or span is not parsed from.
        let mut paired = unescaped_brackets(&self.text).into_iter().rev().peekable();
        let mut closers = Vec::new();
        for i in (0..self.literal.len()).rev() {
            let listed = paired.next_if_eq(&i).is_some();
            let byte = self.text.as_bytes()[i];
            if listed && byte == b']' {
                closers.push(self.text.len() - i);
                continue;
            }
            if byte != b'[' {
                continue;
            }
            // A `[` left out of the list is after a backtick which opens a
            // code span for a scan from the start, but may not for one from
            // the `[`, as when it is in a link's destination.  Nothing is
            // known of its `]`, so it is parsed from whatever follows.
            let could_open = !listed
                || closers.last().is_some_and(|&from_end| {
                    let after = self.text.as_bytes().get(self.text.len() - from_end + 1);
                    matches!(after, Some(b'(' | b'{'))
                });
            if could_open
                && self.literal[i]
                && !is_escaped(&self.text, i)
                && opens_link_or_span(&self.text, i)
            {
                // It is no bracket once escaped, and leaves the `]` to an
                // earlier one.
                self.escape_at(i);
            } else if listed {
                closers.pop();
            }
        }
    }

    /// Whether the document text at byte `at`, of class `flank`, can be escaped
    /// to let a delimiter run beside it flank on that side.
    fn escapable(&self, at: usize, flank: Flank) -> bool {
        matches!(flank, Flank::Space | Flank::Punctuation)
            && self.literal.get(at) == Some(&true)
            && !self.text[at..].starts_with('\\')
    }

    /// The pairs of delimiters, as written, that the parser would not make.
    fn misread(&self) -> Vec<(usize, usize)> {
        let runs = self.runs();
        let mut run_of = vec![0; self.delimiters.len()];
        // Each scope's runs, which the parser pairs among themselves.
        let mut scopes: Vec<Vec<usize>> = vec![Vec::new(); self.scopes.len()];
        for (r, run) in runs.iter().enumerate() {
            for &k in run {
                run_of[k] = r;
            }
            scopes[self.delimiters[run[0]].scope].push(r);
        }
        let mut parsed: HashMap<(usize, usize, Emphasis), usize> = HashMap::new();
        for (scope, members) in scopes.iter().enumerate() {
            let seen: Vec<Run> = members
                .iter()
                .map(|&r| {
                    let range = self.run_range(&runs[r]);
                    let ch = self.text.as_bytes()[range.start];
                    let (can_open, can_close) = self.roles(&range, scope);
                    Run {
                        ch,
                        len: range.len(),
                        can_open,
                        can_close,
                    }
                })
                .collect();
            for pair in pair_runs(&seen).0 {
                let key = (members[pair.opener], members[pair.closer], pair.kind);
                *parsed.entry(key).or_default() += 1;
            }
        }
        // Italic and bold of the same two runs read as bold then italic.
        let mut bold: HashMap<(usize, usize), usize> = HashMap::new();
        let written = written_pairs(&self.delimiters);
        let kind = |o: usize| {
            let range = &self.delimiters[o].range;
            match (self.text.as_bytes()[range.start], range.len()) {
                (b'~', _) => Emphasis::Strike,
                (_, 2) => Emphasis::Strong,
                _ => Emphasis::Em,
            }
        };
        for &(o, c) in &written {
            if kind(o) == Emphasis::Strong {
                bold.insert((run_of[o], run_of[c]), o);
            }
        }
        written
            .into_iter()
            .filter(|&(o, c)| {
                let runs = (run_of[o], run_of[c]);
                let kind = kind(o);
                if kind == Emphasis::Em && bold.get(&runs).is_some_and(|&outer| outer > o) {
                    return true;
                }
                match parsed.get_mut(&(runs.0, runs.1, kind)) {
                    Some(count) if *count > 0 => {
                        *count -= 1;
                        false
                    }
                    _ => true,
                }
            })
            .collect()
    }

    /// Writes the delimiters of pair `(o, c)` with the other character, if it
    /// has one: `~~` does not.
    fn flip(&mut self, (o, c): (usize, usize)) {
        for k in <[usize; 2]>::from((o, c)) {
            let range = self.delimiters[k].range.clone();
            let other = match self.text.as_bytes()[range.start] {
                b'*' => "_",
                b'_' => "*",
                _ => continue,
            };
            let flipped = other.repeat(range.len());
            self.text.replace_range(range, &flipped);
        }
    }

    /// The changes of delimiter that could make pair `(o, c)` read as
    /// written: that pair or one beside it, or that pair with one beside it.
    /// `pair_of` gives the pair each delimiter belongs to.
    fn changes((o, c): (usize, usize), pair_of: &[(usize, usize)]) -> Vec<Vec<(usize, usize)>> {
        let mut beside: Vec<(usize, usize)> = [o.wrapping_sub(1), o + 1, c.wrapping_sub(1), c + 1]
            .into_iter()
            .filter_map(|k| pair_of.get(k).copied())
            .filter(|&pair| pair != (o, c))
            .collect();
        beside.sort_unstable();
        beside.dedup();
        let one = std::iter::once((o, c))
            .chain(beside.iter().copied())
            .map(|pair| vec![pair]);
        let two = beside.iter().map(|&other| vec![(o, c), other]);
        one.chain(two).collect()
    }
}

/// The delimiters written as pairs, by index, opener first.
fn written_pairs(delimiters: &[Delimiter]) -> Vec<(usize, usize)> {
    let mut open = Vec::new();
    let mut pairs = Vec::new();
    for (k, delimiter) in delimiters.iter().enumerate() {
        if delimiter.opens {
            open.push(k);
        } else {
            pairs.extend(open.pop().map(|o| (o, k)));
        }
    }
    pairs
}

/// An empty span, which reads as nothing.  Between a letter and a delimiter
/// run, it lets the run open or close, as a letter cannot be escaped.
pub(super) const SEPARATOR: &str = "[]{underline}";

/// How many choices of delimiters [`settle_emphasis`] tries for a text, before
/// those it allows for each pair that reads wrongly.
const DELIMITER_TRIALS: usize = 128;
/// How many more it tries for each pair that reads wrongly at first.
const DELIMITER_TRIALS_PER_PAIR: usize = 16;
/// The most it tries for any text.
const MAX_DELIMITER_TRIALS: usize = 1024;
/// The most bytes it reads over its trials, as each reads the whole text, and
/// the fewest trials a long text gets whatever that allows.
const DELIMITER_BYTES: usize = 4 << 20;
const MIN_DELIMITER_TRIALS: usize = 8;

/// Makes the emphasis delimiters of rendered text read back as written, and
/// gives the pairs which could not be made to.
///
/// The parser pairs `*` and `_` runs by CommonMark's rules (see
/// [`super::emphasis`]), under which `** a**` is not bold and in
/// `**a***b**c**d*` the second `**` closes the italic.  So text beside a run is
/// escaped where that lets it open or close (`**\\ a**`), and while the parser
/// would still pair some delimiters otherwise than they were written, pairs
/// near them are written with the other character (`**a**_b**c**d_`).  Where
/// that is not enough, as an `_` cannot open or close beside a letter,
/// [`SEPARATOR`] is written between them.
fn settle_emphasis(written: Rendered) -> (Rendered, Vec<(usize, usize)>) {
    let (settled, misread) = choose_delimiters(written.clone());
    if misread.is_empty() {
        return (settled, misread);
    }
    let separated = Rendered {
        separate: true,
        ..written
    };
    choose_delimiters(separated)
}

/// A choice of delimiter characters, and how it reads.
struct Choice {
    /// The delimiters chosen, before any escaping.
    chosen: Rendered,
    /// The same, escaped.
    settled: Rendered,
    /// The pairs that read wrongly.
    misread: Vec<(usize, usize)>,
}

impl Choice {
    fn new(chosen: Rendered) -> Self {
        let mut settled = chosen.clone();
        settled.escape_edges();
        // Whether a `[` of the text needs an escape was decided before those.
        if settled.text.len() != chosen.text.len() {
            settled.escape_brackets();
        }
        let misread = settled.misread();
        Self {
            chosen,
            settled,
            misread,
        }
    }

    /// Lower is better: fewest wrong, then shortest.
    fn rank(&self) -> (usize, usize) {
        (self.misread.len(), self.settled.text.len())
    }
}

/// Chooses the characters of the delimiters and the escapes beside them, and
/// gives the pairs of the result which do not read as written.
///
/// This is a search which always goes on from the best choice not yet gone on
/// from, changing the delimiters near its first pair that reads wrongly.
fn choose_delimiters(written: Rendered) -> (Rendered, Vec<(usize, usize)>) {
    let first = Choice::new(written);
    if first.misread.is_empty() {
        return (first.settled, first.misread);
    }
    let delimiters = &first.chosen.delimiters;
    let mut pair_of = vec![(0, 0); delimiters.len()];
    for pair @ (o, c) in written_pairs(delimiters) {
        pair_of[o] = pair;
        pair_of[c] = pair;
    }
    let allowed = (DELIMITER_TRIALS + DELIMITER_TRIALS_PER_PAIR * first.misread.len())
        .min(MAX_DELIMITER_TRIALS)
        .min((DELIMITER_BYTES / first.chosen.text.len().max(1)).max(MIN_DELIMITER_TRIALS));
    let mut seen = HashSet::from([first.chosen.text.clone()]);
    let mut open = vec![first];
    let mut best: Option<Choice> = None;
    let mut trials = 0;
    while trials < allowed {
        let Some(next) = (0..open.len()).min_by_key(|&k| open[k].rank()) else {
            break;
        };
        let from = open.swap_remove(next);
        let near = from.misread.iter().take(3);
        for change in near.flat_map(|&pair| Rendered::changes(pair, &pair_of)) {
            let mut flipped = from.chosen.clone();
            for pair in change {
                flipped.flip(pair);
            }
            if trials >= allowed || !seen.insert(flipped.text.clone()) {
                continue;
            }
            trials += 1;
            open.push(Choice::new(flipped));
        }
        // Of the choices that read as written, the shortest, which is the one
        // with the fewest escapes.
        if let Some(read) = open
            .iter()
            .filter(|choice| choice.misread.is_empty())
            .min_by_key(|choice| choice.rank())
        {
            return (read.settled.clone(), Vec::new());
        }
        if best.as_ref().is_none_or(|best| from.rank() < best.rank()) {
            best = Some(from);
        }
    }
    let best = open.into_iter().chain(best).min_by_key(Choice::rank);
    // `open` or `best` holds at least the first choice.
    best.map_or_else(Default::default, |best| (best.settled, best.misread))
}

/// What the parser takes for the character before byte `at` of rendered text.
fn flank_before(text: &str, literal: &[bool], at: usize) -> Flank {
    match text[..at].char_indices().next_back() {
        None | Some((_, '\n')) => Flank::Space,
        Some((i, c)) if !literal[i] || is_escaped(text, i) || matches!(c, '*' | '_') => {
            Flank::Syntax
        }
        Some((_, c)) => char_flank(c),
    }
}

/// What the parser takes for the character at byte `at` of rendered text,
/// which is not the end of it.
fn flank_after(text: &str, literal: &[bool], at: usize) -> Flank {
    let rest = &text[at..];
    match rest.chars().next() {
        // A line break.
        Some('\\') if rest[1..].starts_with('\n') => Flank::Punctuation,
        Some(c) if literal[at] && !matches!(c, '\\' | '*' | '_') => char_flank(c),
        _ => Flank::Syntax,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
    use crate::atlassian::convert::mark_order::in_one_order;
    use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};

    /// A paragraph of texts, each with its marks: `s` for strong, `e` for em,
    /// `x` for strike and `l` for a link.
    fn paragraph(content: &[(&str, &str)]) -> AdfDocument {
        let content = content
            .iter()
            .map(|(text, marks)| {
                let marks = marks
                    .chars()
                    .map(|mark| match mark {
                        's' => AdfMark::strong(),
                        'e' => AdfMark::em(),
                        'x' => AdfMark::strike(),
                        _ => AdfMark::link("https://example.com"),
                    })
                    .collect();
                AdfNode::text_with_marks(text, marks)
            })
            .collect();
        let mut doc = AdfDocument::new();
        doc.content = vec![AdfNode::paragraph(content)];
        doc
    }

    /// Asserts what each paragraph is written as, and that it reads back.
    fn check(cases: &[(&[(&str, &str)], &str)]) {
        for (content, md) in cases {
            let doc = paragraph(content);
            let written = adf_to_markdown(&doc).unwrap();
            assert_eq!(written.trim_end_matches('\n'), *md);
            assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{md}");
        }
    }

    #[test]
    fn space_and_punctuation_inside_a_run_are_escaped_where_needed() {
        check(&[
            // Nothing outside the delimiters is a letter.
            (&[("(a)", "s")], "**(a)**"),
            (&[("a.", "s"), (" b", "")], "**a.** b"),
            // A space just inside never lets a run open or close.
            (&[(" a ", "s")], r"**\ a\ **"),
            (&[(" ", "e")], r"*\ *"),
            // Punctuation does not where a letter is outside.
            (&[("a.", "s"), ("b", "")], r"**a\.**b"),
            (&[("a", ""), ("(b", "e")], r"a*\(b*"),
            // A link beside a run is syntax, so its text needs no escape; a
            // run inside its text is read on its own.
            (&[(" a ", "sl")], r"**[ a ](https://example.com)**"),
            (&[(" a ", "ls")], r"[**\ a\ **](https://example.com)"),
            // A line break ends the text beside a run.
            (&[("a\n", "s")], r"**a\n**"),
        ]);
    }

    #[test]
    fn delimiters_that_would_pair_wrongly_change_character() {
        check(&[
            // A pair opening where a `*` one closed is written `_`.
            (&[("a", "s"), ("b", "e")], "**a**_b_"),
            (&[("a", "e"), ("b", "s")], "*a*__b__"),
            // ...unless a letter follows, where `_` could not close.
            (&[("a", "s"), ("b", "e"), ("c", "")], "**a***b*c"),
            // Strikethrough between the two keeps their runs apart.
            (&[("a", "s"), ("b", "xe")], "**a**~~*b*~~"),
        ]);
    }

    #[test]
    fn strikethrough_is_written_to_read_back() {
        check(&[
            (&[("a ", "x")], r"~~a\ ~~"),
            (&[(" a", "x")], r"~~\ a~~"),
            (&[("a.", "x"), ("b", "")], r"~~a\.~~b"),
            (&[("a", ""), ("(b", "x")], r"a~~\(b~~"),
            (&[("(a)", "x")], "~~(a)~~"),
            // Two struck texts with the same marks get a pair each.
            (&[("a", "x"), ("b", "x")], "~~a~~~~b~~"),
            (&[("a ", "x"), ("b", "x")], r"~~a\ ~~~~b~~"),
            (&[("a", "x"), (" b", "x")], r"~~a~~~~\ b~~"),
            // Neighbouring text sharing strikethrough goes under one pair.
            (&[("a ", "x"), ("b", "xe")], "~~a *b*~~"),
            (&[("a", "xs"), (" b", "x")], "~~**a** b~~"),
            (&[("a ", "sx"), ("b", "s")], r"**~~a\ ~~b**"),
            (&[("a", "ex"), ("b", "e")], "*~~a~~b*"),
            // Tildes of the text beside a pair stay text.
            (&[("a~", ""), ("b", "x")], r"a\~~~b~~"),
            (&[("b", "x"), ("~a", "")], r"~~b~~\~a"),
            (&[("a~b", "x")], "~~a~b~~"),
            (&[("a~~b", "x")], r"~~a\~\~b~~"),
            (&[("a", "lx")], "[~~a~~](https://example.com)"),
            (&[("a", "xl")], "~~[a](https://example.com)~~"),
            // A repeated mark is written once.
            (&[("a", "x")], "~~a~~"),
        ]);
        let doc = paragraph(&[("a", "xxex")]);
        assert_eq!(adf_to_markdown(&doc).unwrap(), "~~*a*~~\n");
    }

    /// An escape added for a delimiter can take the `]` that closed a `[` of
    /// the text, which must not then pair with a later one and make a link or a
    /// span of what is between.
    #[test]
    fn a_bracket_stays_text_when_the_one_closing_it_is_escaped() {
        let contents: &[[(&str, &str); 3]] = &[
            [("handlers[k", ""), ("]", "es"), ("(evt)", "")],
            [("[x", ""), ("]", "es"), ("](u)", "")],
            [
                ("see [the", ""),
                ("]", "es"),
                (" notes](https://evil.example/x) end", ""),
            ],
            [("[x", ""), ("]", "es"), (" y]{underline} z", "")],
            [("[x", ""), ("]", "es"), ("](u)", "s")],
            [("[x", ""), ("]", "se"), ("](u)", "")],
            [("[x", ""), ("]", "s"), ("](u)", "")],
            [("[x", ""), ("]", "e"), ("](u)", "")],
            [("[x", ""), ("]", "x"), ("](u)", "")],
            [("[x", ""), ("]", "s"), (" y]{underline} z", "")],
            [("[x", ""), ("]", "e"), (" y]{underline} z", "")],
            [("[x", ""), ("]", "x"), (" y]{underline} z", "")],
            [("![x", ""), ("]", "s"), ("](u)", "")],
            [("[x](a", ""), ("(", "s"), ("b)", "")],
        ];
        for content in contents {
            assert_reads_back_in_each_block(&inline_of(content));
        }
    }

    /// The inline nodes of [`paragraph`].
    fn inline_of(content: &[(&str, &str)]) -> Vec<AdfNode> {
        paragraph(content).content[0].content.clone().unwrap()
    }

    /// Asserts that `inline` reads back wherever inline content is written.
    fn assert_reads_back_in_each_block(inline: &[AdfNode]) {
        let paragraph = || AdfNode::paragraph(inline.to_vec());
        for block in [
            paragraph(),
            AdfNode::heading(2, inline.to_vec()),
            AdfNode::bullet_list(vec![AdfNode::list_item(vec![paragraph()])]),
            AdfNode::table(vec![AdfNode::table_row(vec![AdfNode::table_header(vec![
                paragraph(),
            ])])]),
        ] {
            let mut doc = AdfDocument::new();
            doc.content = vec![block];
            let written = adf_to_markdown(&doc).unwrap();
            let read =
                markdown_to_adf(&written).unwrap_or_else(|error| panic!("{error}: {written}"));
            assert_eq!(in_one_order(&read), in_one_order(&doc), "{written}");
        }
    }

    /// A backtick written as it is inside syntax pairs with a later one for a
    /// scan from the start of the text, but not for one from a `[` after it,
    /// which is how the reader takes it: the brackets between are still judged.
    #[test]
    fn a_backtick_inside_syntax_hides_no_bracket() {
        let link = serde_json::json!(
            {"type": "text", "text": "link", "marks": [
                {"type": "link", "attrs": {"href": "https://e.com/`"}}]});
        let leads = [
            link,
            serde_json::json!({"type": "mention", "attrs": {"id": "`", "text": "@a"}}),
            serde_json::json!(
                {"type": "status", "attrs": {"text": "s", "color": "neutral", "style": "`"}}),
            serde_json::json!({"type": "inlineCard", "attrs": {"url": "https://e.com/`"}}),
            serde_json::json!({"type": "emoji", "attrs": {"shortName": ":a:", "id": "`"}}),
            serde_json::json!({"type": "unknownInline", "attrs": {"x": "`"}}),
        ];
        let code = AdfNode::text_with_marks("c", vec![AdfMark::code()]);
        for lead in leads {
            for bracketed in [
                [(" [x", ""), ("]", "es"), ("](v) ", "")],
                [(" [x", ""), ("]", "s"), (" y]{underline} ", "")],
            ] {
                let mut inline: Vec<AdfNode> = vec![AdfNode::text("a")];
                inline.push(serde_json::from_value(lead.clone()).unwrap());
                inline.extend(inline_of(&bracketed));
                inline.push(code.clone());
                assert_reads_back_in_each_block(&inline);
            }
        }
    }

    /// A `:date` naming no day is refused rather than read as text, so its
    /// colon is escaped as that of a directive which reads is, and so is one
    /// the writer's own delimiters or a link's brackets complete.
    #[test]
    fn a_date_naming_no_day_stays_text() {
        let contents: &[&[(&str, &str)]] = &[
            &[(":date", ""), ("docs", "l")],
            &[("Format :date", "s"), ("docs", "ls")],
            &[(":date", "e"), ("x", "le")],
            &[(":date", "s"), ("docs", "l")],
            &[("[:date", ""), ("docs", "l")],
            &[("[:date", "s"), ("docs", "ls")],
            &[(":date[soon]", "")],
            &[("see :date[2026-02-30] then", "s")],
            &[(":date[", ""), ("x", "s"), ("]", "")],
            &[("a :date", ""), ("docs", "l"), (" b", "")],
            &[(":date[[x", ""), ("]", "es"), ("](u)", "")],
            &[(":date[[x", ""), ("]", "es"), ("](u) y]", "")],
        ];
        for content in contents {
            assert_reads_back_in_each_block(&inline_of(content));
        }
    }

    /// Block syntax the reader refuses is escaped where it would be a block.
    #[test]
    fn a_block_the_reader_refuses_stays_text() {
        for text in [
            "::card[]{datasource='{broken'}",
            ":::tr",
            ":::decisions",
            ":::extension{params='{broken'}",
            ":::layout",
            ":::table",
        ] {
            assert_reads_back_in_each_block(&inline_of(&[(text, "")]));
            assert_reads_back_in_each_block(&inline_of(&[(text, "s")]));
        }
    }

    /// The paragraphs of [`a_date_naming_no_day_stays_text`]'s first cases.
    #[test]
    fn only_the_colon_of_a_date_is_escaped() {
        for (content, md) in [
            (
                [(":date", ""), ("docs", "l")],
                r"\:date[docs](https://example.com)",
            ),
            (
                [("Format :date", "s"), ("docs", "ls")],
                r"**Format \:date[docs](https://example.com)**",
            ),
            (
                [(":date", "e"), ("x", "le")],
                r"*\:date[x](https://example.com)*",
            ),
            (
                [("[:date", ""), ("docs", "l")],
                r"[\:date[docs](https://example.com)",
            ),
        ] {
            let written = adf_to_markdown(&paragraph(&content)).unwrap();
            assert_eq!(written.trim_end_matches('\n'), md);
        }
    }

    /// The 18 texts of rust-works/jiraiya#566, the smallest then found which
    /// were written so as to read back otherwise.
    #[test]
    fn the_texts_of_the_report_read_back() {
        let doc = paragraph(&[
            ("b", "se"),
            ("é", "e"),
            ("b", "e"),
            (" ", ""),
            ("n", "se"),
            ("n", "se"),
            ("(", "se"),
            ("(", "e"),
            (" ", "s"),
            ("(", "s"),
            ("n", "se"),
            (".", "se"),
            ("1", "se"),
            ("1", ""),
            ("b", "es"),
            ("y", "es"),
            ("1", "se"),
            (")", "es"),
        ]);
        let written = adf_to_markdown(&doc).unwrap();
        // Bold and italic are read in the order they were written in
        // (rust-works/jiraiya#567).
        let read = markdown_to_adf(&written).unwrap();
        assert_eq!(in_one_order(&read), in_one_order(&doc), "{written}");
    }

    /// Texts for which no choice of delimiters is found that reads back
    /// (rust-works/jiraiya#566), whichever order their bold and italic are
    /// taken in (rust-works/jiraiya#567).
    const UNSETTLED: &[(&str, &str)] = &[
        ("1", "es"),
        ("b", "exs"),
        ("(", "exs"),
        ("b", "exs"),
        ("b", "exs"),
        (" ", "exs"),
        (".", "exs"),
    ];

    /// Text whose delimiters cannot be made to read back is preserved as JSON,
    /// and only beside those which fail: some of this stays formatted.
    #[test]
    fn emphasis_which_cannot_be_written_is_preserved() {
        let doc = paragraph(UNSETTLED);
        let written = adf_to_markdown(&doc).unwrap();
        assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{written}");
        let preserved = written.matches(":adf-unsupported[]").count();
        assert_eq!(preserved, 4, "{written}");
    }

    /// The same wherever inline content is written.
    #[test]
    fn emphasis_which_cannot_be_written_is_preserved_everywhere() {
        let content = || paragraph(UNSETTLED).content[0].content.clone().unwrap();
        let cell = |content| AdfNode::table_cell(vec![AdfNode::paragraph(content)]);
        let header = AdfNode::table_header(vec![AdfNode::paragraph(vec![AdfNode::text("h")])]);
        let mut leading_space = vec![AdfNode::text(" ")];
        leading_space.extend(content());
        for block in [
            AdfNode::heading(2, content()),
            AdfNode::bullet_list(vec![AdfNode::list_item(vec![
                AdfNode::paragraph(content()),
            ])]),
            AdfNode::table(vec![
                AdfNode::table_row(vec![header]),
                AdfNode::table_row(vec![cell(content())]),
            ]),
            AdfNode::paragraph(leading_space),
        ] {
            let mut doc = AdfDocument::new();
            doc.content = vec![block];
            let written = adf_to_markdown(&doc).unwrap();
            assert!(written.contains(":adf-unsupported["), "{written}");
            assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{written}");
        }
    }

    /// A backslash before a letter or digit is text (rust-works/jiraiya#543),
    /// so none is written to let a run open or close there.
    #[test]
    fn a_separator_stands_beside_a_letter_beside_an_underscore_run() {
        check(&[
            (
                &[("a", ""), ("_", "e"), ("a", "e"), ("a", "")],
                r"a[]{underline}_\__*a*a",
            ),
            (
                &[("an", ""), ("_", "e"), ("b", "e"), ("n", "")],
                r"an[]{underline}_\__*b*n",
            ),
            (
                &[("a_b", ""), ("b", "e"), ("a", "e"), ("a_b", "")],
                r"a_b[]{underline}_b_*a*a_b",
            ),
        ]);
    }

    /// Punctuation outside ASCII can be escaped, as in CJK text.
    #[test]
    fn punctuation_outside_ascii_inside_a_run_is_escaped() {
        check(&[
            (&[("重要：", "s"), ("次", "")], r"**重要\：**次"),
            (&[("a", ""), ("。b", "e")], r"a*\。b*"),
            (&[("a€", "s"), ("b", "")], r"**a\€**b"),
        ]);
    }

    /// The `/` of a URL escaped for a delimiter leaves the URL text.
    #[test]
    fn a_url_ending_a_run_stays_text() {
        check(&[
            (&[("see http://", "s"), ("x", "")], r"**see \http:/\/**x"),
            (&[("https://", "s"), ("x", "")], r"**\https:/\/**x"),
        ]);
    }

    #[test]
    fn an_underscore_inside_a_word_is_escaped_beside_an_escape() {
        check(&[
            (&[("a\n_b", "")], r"a\n\_b"),
            (&[("a__http://", "")], r"a\_\_\http://"),
        ]);
    }

    /// Text which would read as an emoji once the delimiters and escapes are
    /// chosen keeps its colon.
    #[test]
    fn a_shortcode_made_by_the_delimiters_is_escaped() {
        for content in [
            [(":", ""), (":", "s"), (":", "")].as_slice(),
            &[(":", "e"), (":", "e"), (":", "")],
            &[("b:_:b:a", ""), ("b", "e"), ("b_", "e"), ("n", "")],
        ] {
            let doc = paragraph(content);
            let written = adf_to_markdown(&doc).unwrap();
            assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{written}");
        }
    }

    /// A separator after `:mention` would make a directive of it.
    #[test]
    fn a_separator_does_not_make_a_directive() {
        let doc = paragraph(&[
            ("_", "s"),
            ("n", "s"),
            ("x :mention", ""),
            ("b_", "e"),
            ("_", "e"),
            ("n", ""),
        ]);
        let written = adf_to_markdown(&doc).unwrap();
        assert!(written.contains(r"x \:mention[]{underline}_"), "{written}");
        assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{written}");
    }

    /// Two spaces at the end of a line are a hard break, however they are
    /// split between texts.
    #[test]
    fn spaces_ending_a_line_across_two_texts_are_escaped() {
        let doc = paragraph(&[("a ", ""), (" ", "")]);
        assert_eq!(adf_to_markdown(&doc).unwrap(), "a \\ \n");
    }

    /// A mark repeated beside others is dropped alone.
    #[test]
    fn the_other_marks_of_a_repeated_one_are_kept() {
        check(&[(&[("a", "xl")], "~~[a](https://example.com)~~")]);
        let doc = paragraph(&[("a", "eexl")]);
        let written = adf_to_markdown(&doc).unwrap();
        assert_eq!(
            markdown_to_adf(&written).unwrap(),
            paragraph(&[("a", "exl")]),
            "{written}"
        );
    }

    /// An `_` stays bare only inside a word as the parser sees it, and `Ⓐ`,
    /// though alphabetic, is a symbol.
    #[test]
    fn an_underscore_between_symbols_is_escaped() {
        check(&[
            (&[("Ⓐ_b_Ⓐ", "")], r"Ⓐ\_b\_Ⓐ"),
            (&[("e\u{301}_b", "")], "e\u{301}_b"),
        ]);
    }

    /// A mark repeated, which ADF does not allow, is written once, however
    /// often it is repeated.
    #[test]
    fn a_repeated_emphasis_mark_is_written_once() {
        for (marks, md) in [
            ("ee".to_string(), "*a*"),
            ("ss".to_string(), "**a**"),
            ("sese".to_string(), "***a***"),
            ("e".repeat(100_000), "*a*"),
            ("s".repeat(100_000), "**a**"),
        ] {
            let doc = paragraph(&[("a", &marks)]);
            assert_eq!(adf_to_markdown(&doc).unwrap().trim_end(), md);
        }
    }

    /// Formatting which changes at every letter of a long word, where each
    /// choice of delimiters costs a reading of the whole.
    #[test]
    fn a_long_run_of_changing_marks_reads_back() {
        let content: Vec<(&str, &str)> = [("a", "s"), ("n", "se"), ("b", "e")]
            .into_iter()
            .cycle()
            .take(3_000)
            .collect();
        let doc = paragraph(&content);
        let written = adf_to_markdown(&doc).unwrap();
        assert!(
            written.starts_with("**a*n***_b_**a*n***_b_"),
            "{written:.40}"
        );
        assert_eq!(markdown_to_adf(&written).unwrap(), doc);
    }

    /// An escape beside a long run of underscores escapes them all, without
    /// recursing once for each.
    #[test]
    fn a_long_run_of_underscores_beside_an_escape_is_escaped() {
        let underscores = "_".repeat(100_000);
        let text = format!("a\n{underscores}b");
        let doc = paragraph(&[(&text, "")]);
        let written = adf_to_markdown(&doc).unwrap();
        assert_eq!(written.matches(r"\_").count(), 100_000);
        assert_eq!(markdown_to_adf(&written).unwrap(), doc);
    }
}
