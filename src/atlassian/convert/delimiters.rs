//! Writing bold and italic so that they read back.
//!
//! The writer notes each emphasis delimiter it writes
//! ([`super::escape::InlineBuf::emphasis`]).  Once a block's inline content is
//! complete and otherwise escaped, the delimiters are settled here against the
//! parser's own pairing rules ([`super::emphasis`]), by escaping the text
//! beside them and choosing between `*` and `_` (rust-works/jiraiya#492).

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::emphasis::{can_open_close, char_flank, pair_runs, Flank, Run};
use super::escape::{is_escaped, ShortcodeRuns};
use super::{shortcode_reads_as_emoji, try_dispatch_inline_directive, MAX_NESTING_DEPTH};
use crate::atlassian::warnings;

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
}

impl Delimiter {
    /// The delimiter at `range`, in the `scope`th of the buffer's scopes, if
    /// it is in one.
    pub(super) fn new(range: Range<usize>, opens: bool, scope: Option<usize>) -> Self {
        Self {
            range,
            opens,
            scope: scope.map_or(ROOT_SCOPE, |scope| scope + 1),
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
    /// [`settle_emphasis`]).
    pub(super) fn settle(self) -> String {
        if self.delimiters.is_empty() {
            self.text
        } else {
            settle_emphasis(self).text
        }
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
    /// are one run.
    fn runs(&self) -> Vec<Vec<usize>> {
        let mut runs: Vec<Vec<usize>> = Vec::new();
        let bytes = self.text.as_bytes();
        for (k, delimiter) in self.delimiters.iter().enumerate() {
            let at = delimiter.range.start;
            match runs.last_mut() {
                Some(run)
                    if self.delimiters[k - 1].range.end == at && bytes[at - 1] == bytes[at] =>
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
    /// first, which is always enough for `*`, then for `_` the text outside.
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
                || warnings::discard(|| {
                    try_dispatch_inline_directive(&self.text, i, MAX_NESTING_DEPTH).is_some()
                });
            if reads_as_syntax {
                self.escape_at(i);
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
        let mut parsed: HashMap<(usize, usize, bool), usize> = HashMap::new();
        for (scope, members) in scopes.iter().enumerate() {
            let seen: Vec<Run> = members
                .iter()
                .map(|&r| {
                    let range = self.run_range(&runs[r]);
                    let ch = self.text.as_bytes()[range.start];
                    let (before, after) = self.flanks(&range, scope);
                    let (can_open, can_close) = can_open_close(ch, before, after);
                    Run {
                        ch,
                        len: range.len(),
                        can_open,
                        can_close,
                    }
                })
                .collect();
            for pair in pair_runs(&seen).0 {
                let key = (members[pair.opener], members[pair.closer], pair.strong);
                *parsed.entry(key).or_default() += 1;
            }
        }
        // Italic and bold of the same two runs read as bold then italic.
        let mut bold: HashMap<(usize, usize), usize> = HashMap::new();
        let written = written_pairs(&self.delimiters);
        let strong = |o: usize| self.delimiters[o].range.len() == 2;
        for &(o, c) in &written {
            if strong(o) {
                bold.insert((run_of[o], run_of[c]), o);
            }
        }
        written
            .into_iter()
            .filter(|&(o, c)| {
                let runs = (run_of[o], run_of[c]);
                if !strong(o) && bold.get(&runs).is_some_and(|&outer| outer > o) {
                    return true;
                }
                match parsed.get_mut(&(runs.0, runs.1, strong(o))) {
                    Some(count) if *count > 0 => {
                        *count -= 1;
                        false
                    }
                    _ => true,
                }
            })
            .collect()
    }

    /// Writes the delimiters of pair `(o, c)` with the other character.
    fn flip(&mut self, (o, c): (usize, usize)) {
        for k in <[usize; 2]>::from((o, c)) {
            let range = self.delimiters[k].range.clone();
            let other = if self.text[range.clone()].starts_with('*') {
                "_"
            } else {
                "*"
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
const SEPARATOR: &str = "[]{underline}";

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

/// Makes the emphasis delimiters of rendered text read back as written.
///
/// The parser pairs `*` and `_` runs by CommonMark's rules (see
/// [`super::emphasis`]), under which `** a**` is not bold and in
/// `**a***b**c**d*` the second `**` closes the italic.  So text beside a run is
/// escaped where that lets it open or close (`**\\ a**`), and while the parser
/// would still pair some delimiters otherwise than they were written, pairs
/// near them are written with the other character (`**a**_b**c**d_`).  Where
/// that is not enough, as an `_` cannot open or close beside a letter,
/// [`SEPARATOR`] is written between them.
fn settle_emphasis(written: Rendered) -> Rendered {
    let (settled, read) = choose_delimiters(written.clone());
    if read {
        return settled;
    }
    let separated = Rendered {
        separate: true,
        ..written
    };
    choose_delimiters(separated).0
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
/// says whether the result reads as written.
///
/// This is a search which always goes on from the best choice not yet gone on
/// from, changing the delimiters near its first pair that reads wrongly.
fn choose_delimiters(written: Rendered) -> (Rendered, bool) {
    let first = Choice::new(written);
    if first.misread.is_empty() {
        return (first.settled, true);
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
            return (read.settled.clone(), true);
        }
        if best.as_ref().is_none_or(|best| from.rank() < best.rank()) {
            best = Some(from);
        }
    }
    let best = open.into_iter().chain(best).min_by_key(Choice::rank);
    // `open` or `best` holds at least the first choice.
    (
        best.map_or_else(Rendered::default, |best| best.settled),
        false,
    )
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
