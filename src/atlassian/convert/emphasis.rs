//! Bold and italic text: which runs of `*` and `_` open and close emphasis.
//!
//! Inline text is read in two passes, as CommonMark reads it. The first
//! (`parse_inline_impl`) reads code spans, links, spans, directives, escapes
//! and the like, and notes each run of `*` or `_` it meets without deciding
//! what it is. The second, [`resolve_emphasis`], is CommonMark's "process
//! emphasis" over those runs: a run may open or close by what is on either
//! side of it (left- and right-flanking), a closer pairs with the nearest
//! opener of its kind, two delimiters make bold and one italic, and the
//! "multiple of 3" rule keeps `*a**b**c*` from pairing the wrong ones. So
//! `**a *b***` is bold `a ` and bold italic `b`, where reading up to the next
//! `**` gave bold `a *b` and a stray `*` (rust-works/jiraiya#492).
//!
//! JFM departs from CommonMark in what counts as the character beside a run,
//! so that the writer can put any text under any marks and read it back:
//!
//! - An escaped character, or syntax that the first pass read (a link, a
//!   span, a code span, a directive, …), or a run of the other delimiter
//!   character, is [`Flank::Syntax`]: it neither stops a run from opening
//!   or closing nor makes it intraword. `**a\ **` is bold `a `, and in
//!   `x*__y__*z` the underscores make bold.
//! - When bold and italic open and close at the same two runs, as in
//!   `***a***`, the text is bold then italic (`[strong, em]`), the order the
//!   writer writes `***` for.
//!
//! Delimiters that pair with nothing are text, as in CommonMark.  Where they
//! look meant as formatting, as in `**Note: **`, a conversion warning says so, of the
//! first such place in each stretch of text ([`meant_as_formatting`],
//! rust-works/jiraiya#564).

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use super::{takes_mark, AdfMark, AdfNode};
use crate::atlassian::warnings;

/// A run of `*` or `_` in a text, found by the first pass.
#[derive(Debug)]
pub(super) struct DelimiterRun {
    /// `b'*'` or `b'_'`.
    pub(super) ch: u8,
    /// The byte offset of the run's first character.
    pub(super) start: usize,
    /// The byte offset just past the run.
    pub(super) end: usize,
    /// The number of nodes read before the run: it sits just before that node.
    pub(super) node_index: usize,
}

/// Where syntax other than emphasis starts and ends in a text, by byte offset.
pub(super) struct SyntaxBounds {
    starts: Vec<bool>,
    ends: Vec<bool>,
}

impl SyntaxBounds {
    /// No syntax yet in a text of `len` bytes.
    pub(super) fn new(len: usize) -> Self {
        Self {
            starts: vec![false; len + 1],
            ends: vec![false; len + 1],
        }
    }

    /// Notes syntax from byte `start` up to `end`, neither past the end of
    /// the text.
    pub(super) fn mark(&mut self, start: usize, end: usize) {
        self.starts[start] = true;
        self.ends[end] = true;
    }
}

/// What is beside a delimiter run, for deciding whether it is flanking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flank {
    /// Whitespace, or the start or end of the text.
    Space,
    /// Punctuation or a symbol.
    Punctuation,
    /// Anything else: a letter or a digit.
    Other,
    /// An escaped character, other syntax, or a run of the other delimiter.
    Syntax,
}

/// A punctuation character or symbol, as CommonMark counts them.
#[allow(clippy::unwrap_used)] // Compile-time constant regex pattern
static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{P}\p{S}]").unwrap());

/// The class of a character beside a delimiter run.
pub(super) fn char_flank(c: char) -> Flank {
    if c.is_whitespace() {
        Flank::Space
    } else if c.is_ascii_punctuation()
        || (!c.is_ascii() && PUNCTUATION.is_match(c.encode_utf8(&mut [0; 4])))
    {
        Flank::Punctuation
    } else {
        Flank::Other
    }
}

/// Whether a run of `ch` with `before` and `after` beside it can open and
/// can close emphasis, by CommonMark's flanking rules.
pub(super) fn can_open_close(ch: u8, before: Flank, after: Flank) -> (bool, bool) {
    // Syntax is not punctuation that stops a run flanking on its side, and
    // counts as punctuation where punctuation lets it flank on the other.
    let left = after != Flank::Space && (after != Flank::Punctuation || before != Flank::Other);
    let right = before != Flank::Space && (before != Flank::Punctuation || after != Flank::Other);
    if ch == b'*' {
        (left, right)
    } else {
        let punct_like = |f: Flank| matches!(f, Flank::Punctuation | Flank::Syntax);
        (
            left && (!right || punct_like(before)),
            right && (!left || punct_like(after)),
        )
    }
}

/// What is beside the run from `start` to `end` of `text`.
fn flanks(text: &str, start: usize, end: usize, ch: u8, bounds: &SyntaxBounds) -> (Flank, Flank) {
    let other = if ch == b'*' { '_' } else { '*' };
    let before = match text[..start].chars().next_back() {
        None => Flank::Space,
        Some(_) if bounds.ends[start] => Flank::Syntax,
        Some(c) if c == other => Flank::Syntax,
        Some(c) => char_flank(c),
    };
    let after = match text[end..].chars().next() {
        None => Flank::Space,
        Some(_) if bounds.starts[end] => Flank::Syntax,
        Some(c) if c == other => Flank::Syntax,
        Some(c) => char_flank(c),
    };
    (before, after)
}

/// The delimiter stack of CommonMark's "process emphasis": the runs still in
/// play, as a doubly linked list over their indices.
struct Stack {
    prev: Vec<Option<usize>>,
    next: Vec<Option<usize>>,
}

impl Stack {
    fn new(len: usize) -> Self {
        Self {
            prev: (0..len).map(|k| k.checked_sub(1)).collect(),
            next: (0..len).map(|k| (k + 1 < len).then_some(k + 1)).collect(),
        }
    }

    fn remove(&mut self, k: usize) {
        let (prev, next) = (self.prev[k], self.next[k]);
        if let Some(p) = prev {
            self.next[p] = next;
        }
        if let Some(n) = next {
            self.prev[n] = prev;
        }
    }
}

/// A delimiter run as "process emphasis" sees it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Run {
    /// `b'*'` or `b'_'`.
    pub(super) ch: u8,
    /// The number of delimiters in the run.
    pub(super) len: usize,
    pub(super) can_open: bool,
    pub(super) can_close: bool,
}

/// Two runs that make emphasis: what lies between them is bold (two
/// delimiters from each) or italic (one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Pair {
    pub(super) opener: usize,
    pub(super) closer: usize,
    pub(super) strong: bool,
}

/// CommonMark's "process emphasis": pairs the runs, in the order the pairs
/// are made (inner before outer), and gives what is left of each run.
pub(super) fn pair_runs(runs: &[Run]) -> (Vec<Pair>, Vec<usize>) {
    let count = runs.len();
    let mut remaining: Vec<usize> = runs.iter().map(|r| r.len).collect();
    let mut pairs = Vec::new();
    let mut stack = Stack::new(count);
    // The lowest opener worth looking at, for a closer of each delimiter
    // character, whether it can open, and its length modulo 3: openers below
    // have already failed such a closer.
    let mut bottom = [[[0usize; 3]; 2]; 2];

    let mut current = (count > 0).then_some(0);
    while let Some(closer) = current {
        let run = runs[closer];
        if !run.can_close {
            current = stack.next[closer];
            continue;
        }
        let key = (
            usize::from(run.ch == b'_'),
            usize::from(run.can_open),
            run.len % 3,
        );
        let floor = bottom[key.0][key.1][key.2];
        let mut candidate = stack.prev[closer];
        let mut opener = None;
        while let Some(o) = candidate {
            if o < floor {
                break;
            }
            let open = runs[o];
            if open.ch == run.ch && open.can_open {
                // The "multiple of 3" rule.
                let odd = (open.can_close || run.can_open)
                    && (open.len + run.len).is_multiple_of(3)
                    && !(open.len.is_multiple_of(3) && run.len.is_multiple_of(3));
                if !odd {
                    opener = Some(o);
                    break;
                }
            }
            candidate = stack.prev[o];
        }
        let Some(opener) = opener else {
            bottom[key.0][key.1][key.2] = closer;
            let next = stack.next[closer];
            if !run.can_open {
                stack.remove(closer);
            }
            current = next;
            continue;
        };

        let strong = remaining[opener] >= 2 && remaining[closer] >= 2;
        let used = if strong { 2 } else { 1 };
        remaining[opener] -= used;
        remaining[closer] -= used;
        pairs.push(Pair {
            opener,
            closer,
            strong,
        });
        // The runs between the pair can no longer pair with anything.
        let mut between = stack.next[opener];
        while let Some(k) = between {
            if k == closer {
                break;
            }
            between = stack.next[k];
            stack.remove(k);
        }
        if remaining[opener] == 0 {
            stack.remove(opener);
        }
        if remaining[closer] == 0 {
            current = stack.next[closer];
            stack.remove(closer);
        }
    }
    (pairs, remaining)
}

/// A delimiter run once paired, as [`meant_as_formatting`] judges it.
struct Judged<'a> {
    run: &'a DelimiterRun,
    /// How many of its delimiters are left as text.
    left: usize,
    /// Whether it is between the two runs of a pair.
    inside: bool,
    /// Whether any of its delimiters make bold.
    bold: bool,
}

/// Delimiters left as text where they look meant as formatting.
struct Meant<'a> {
    /// The first run which looks so.
    first: &'a Judged<'a>,
    /// The run it looks meant to pair with, if one in particular.
    last: Option<&'a Judged<'a>>,
    /// Whether it looks to be left over where bold or italic meets other bold
    /// or italic, rather than kept from pairing by what is just inside it.
    meeting: bool,
}

impl<'a> Meant<'a> {
    /// Delimiters left over where formatting meets.
    fn meeting(first: &'a Judged<'a>, last: Option<&'a Judged<'a>>) -> Self {
        Self {
            first,
            last,
            meeting: true,
        }
    }

    /// A run left with another it looks meant to pair with; runs of three or
    /// more are what meeting delimiters make.
    fn pair(first: &'a Judged<'a>, last: &'a Judged<'a>) -> Self {
        let long = |judged: &Judged| judged.run.end - judged.run.start >= 3;
        Self {
            first,
            last: Some(last),
            meeting: long(first) || long(last),
        }
    }
}

/// The first delimiters left as text where they look meant as formatting, as in
/// `**Note: **text` and `**Note:**text`, and in what earlier versions wrote for
/// bold beside other text, such as `**a****b**` or `**a **_**b**_`.
///
/// A run is ordinary text, and never counted, when it touches a `/`, as in the
/// path `**/*.md`, stands between a letter or digit and a digit, as in `2**10`,
/// or is an `__` inside a word.  Of the rest, these count:
///
/// - two or more delimiters left inside bold or italic;
/// - two runs of two or more of the same character, one with two or more left,
///   where the first has more than space after it or the second more than space
///   before it.  The other has some left too, or makes only italic
///   (`**b **a* c*`).  So one stray run (`**kwargs`), and runs between spaces
///   (`a ** b ** c`), do not count;
/// - two or more left where two single ones of the same character, not both
///   between spaces, are left too (`*b **b *`);
/// - two or more left at the start or end of a word, where a run of three or
///   more of the same character made emphasis (`**a****a***a*`); and
/// - two `_` left, each touching a run of two or more `*`, as an earlier
///   version wrote italic around bold (`**a **_**b**_`).  A single `*` beside
///   an `_` is a wildcard, as in `log_*`.
///
/// An `__` touching a `*`, but no run of two or more, is part of a pattern too,
/// as in `*__*.py`.
fn meant_as_formatting<'a>(text: &str, runs: &'a [Judged<'a>]) -> Option<Meant<'a>> {
    // The latest run of `*`, and of `_`, still waiting for another.
    let mut waiting: [Option<&Judged>; 2] = [None, None];
    // The first `_` left beside a `**`.
    let mut beside_asterisks: Option<&Judged> = None;
    // For each character: the first run with two or more left, the number of
    // single ones left and whether any of those has text beside it, the first
    // run left at the start or end of a word, and whether a run of three or more
    // made emphasis.
    let mut double: [Option<&Judged>; 2] = [None, None];
    let mut singles = [(0, false); 2];
    let mut word_edge: [Option<&Judged>; 2] = [None, None];
    let mut merged = [false; 2];
    let space = |c: Option<char>| c.is_none_or(char::is_whitespace);
    let in_word = |c: Option<char>| c.is_some_and(|c| char_flank(c) == Flank::Other);
    for (d, judged) in runs.iter().enumerate() {
        let DelimiterRun { ch, start, end, .. } = *judged.run;
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if before == Some('/')
            || after == Some('/')
            || (in_word(before) && after.is_some_and(|c| c.is_ascii_digit()))
        {
            continue;
        }
        if ch == b'_' {
            // Whether a run of two or more `*` touches this one.
            let asterisks = |other: Option<&Judged>| {
                other.is_some_and(|other| {
                    let DelimiterRun {
                        ch: it,
                        start: from,
                        end: to,
                        ..
                    } = *other.run;
                    it == b'*' && to - from >= 2 && (to == start || from == end)
                })
            };
            let previous = d.checked_sub(1).and_then(|p| runs.get(p));
            let beside = asterisks(previous) || asterisks(runs.get(d + 1));
            if judged.left > 0 && beside {
                if let Some(first) = beside_asterisks {
                    return Some(Meant::meeting(first, Some(judged)));
                }
                beside_asterisks = Some(judged);
            }
            let wildcard = !beside && (before == Some('*') || after == Some('*'));
            if (in_word(before) && in_word(after)) || (end - start >= 2 && wildcard) {
                continue;
            }
        }
        let kind = usize::from(ch == b'_');
        if end - start < 2 {
            if judged.left > 0 {
                singles[kind].0 += 1;
                singles[kind].1 |= !(space(before) && space(after));
            }
            continue;
        }
        merged[kind] |= end - start >= 3 && judged.left < end - start;
        if judged.left >= 2 {
            if judged.inside {
                return Some(Meant::meeting(judged, None));
            }
            double[kind].get_or_insert(judged);
            if space(before) != space(after) {
                word_edge[kind].get_or_insert(judged);
            }
        }
        // A run with none left which made bold paired as it was meant to; one
        // used for italic alone may be half of a bold pair.
        if judged.left == 0 && judged.bold {
            continue;
        }
        let paired = waiting[kind].filter(|first| {
            first.left.max(judged.left) >= 2
                && (!space(text[first.run.end..].chars().next()) || !space(before))
        });
        if let Some(first) = paired {
            return Some(Meant::pair(first, judged));
        }
        waiting[kind] = Some(judged);
    }
    (0..2).find_map(|kind| {
        let (count, beside_text) = singles[kind];
        let among_singles = double[kind].filter(|_| count >= 2 && beside_text);
        let among_merged = word_edge[kind].filter(|_| merged[kind]);
        let found = among_singles.or(among_merged);
        found.map(|first| Meant::meeting(first, None))
    })
}

/// The warning for the delimiters `meant` as formatting, quoting the text
/// around its runs.
fn literal_run_warning(text: &str, meant: &Meant) -> String {
    /// How much text is quoted either side of a run.
    const AROUND: usize = 15;
    /// The longest text between two runs quoted whole.
    const BETWEEN: usize = 40;

    let Meant {
        first,
        last,
        meeting,
    } = *meant;
    let delimiter = char::from(first.run.ch);
    // The run named is the one with the most delimiters left.
    let most = last.map_or(first.left, |last| last.left.max(first.left));
    let named = delimiter.to_string().repeat(most);
    let escaped = format!("\\{delimiter}").repeat(most);
    // The byte `count` characters before, or after, byte `at`.
    let back = |at: usize, count: usize| {
        let mut chars = text[..at].char_indices().rev();
        chars.nth(count - 1).map_or(0, |(i, _)| i)
    };
    let on = |at: usize, count: usize| {
        let mut chars = text[at..].char_indices();
        chars.nth(count).map_or(text.len(), |(i, _)| at + i)
    };
    let from = back(first.run.start, AROUND);
    let last = last.unwrap_or(first).run;
    let to = on(last.end, AROUND);
    let mut quoted = String::new();
    if from > 0 {
        quoted.push('…');
    }
    if text[first.run.start..last.start.max(first.run.start)]
        .chars()
        .count()
        > BETWEEN
    {
        quoted.push_str(&text[from..on(first.run.end, AROUND)]);
        quoted.push('…');
        quoted.push_str(&text[back(last.start, AROUND)..to]);
    } else {
        quoted.push_str(&text[from..to]);
    }
    if to < text.len() {
        quoted.push('…');
    }
    // A line break would split the warning.
    let quoted = quoted.replace(char::is_control, " ");
    let advice = if meeting {
        "as can happen where bold or italic meets other formatting, so put each stretch of it \
         under one pair, as in `**a b**`"
    } else {
        "which a space or punctuation just inside it can cause, so move those outside"
    };
    format!(
        "Left `{named}` as text in `{quoted}`, where it pairs with nothing, {advice}; read the \
         page again if an earlier version saved this file, or, if the `{named}` is meant as \
         text, write `{escaped}` or use a code span"
    )
}

/// Positions not yet given a mark, so that each is visited once however many
/// pairs cover it.
struct Unmarked {
    /// For each position, one at or after it that may still be unmarked.
    next: Vec<usize>,
}

impl Unmarked {
    fn new(len: usize) -> Self {
        Self {
            next: (0..=len).collect(),
        }
    }

    /// The first unmarked position at or after `at`.
    fn find(&mut self, mut at: usize) -> usize {
        while self.next[at] != at {
            self.next[at] = self.next[self.next[at]];
            at = self.next[at];
        }
        at
    }

    /// Marks every unmarked position in `range` as covered by pair `pair`.
    fn mark(&mut self, range: Range<usize>, pair: usize, covered: &mut [Option<usize>]) {
        let mut at = self.find(range.start);
        while at < range.end {
            covered[at] = Some(pair);
            self.next[at] = at + 1;
            at = self.find(at + 1);
        }
    }
}

/// The outermost bold and the outermost italic pair covering each of `len`
/// positions, where `span` gives the positions a pair covers.  As pairs are
/// made inner first, the later of two covering pairs is the outer.
fn outermost(
    pairs: &[Pair],
    len: usize,
    span: impl Fn(&Pair) -> Range<usize>,
) -> [Vec<Option<usize>>; 2] {
    let mut covered = [vec![None; len], vec![None; len]];
    let mut unmarked = [Unmarked::new(len), Unmarked::new(len)];
    for (k, pair) in pairs.iter().enumerate().rev() {
        let kind = usize::from(!pair.strong);
        unmarked[kind].mark(span(pair), k, &mut covered[kind]);
    }
    covered
}

/// The marks the outermost bold and italic pairs give, outermost first.
fn emphasis_marks(pairs: &[Pair], strong: Option<usize>, em: Option<usize>) -> Vec<AdfMark> {
    match (strong, em) {
        (Some(s), Some(e)) => {
            // `***a***` is bold then italic.
            let same_runs =
                pairs[s].opener == pairs[e].opener && pairs[s].closer == pairs[e].closer;
            if same_runs || s > e {
                vec![AdfMark::strong(), AdfMark::em()]
            } else {
                vec![AdfMark::em(), AdfMark::strong()]
            }
        }
        (Some(_), None) => vec![AdfMark::strong()],
        (None, Some(_)) => vec![AdfMark::em()],
        (None, None) => Vec::new(),
    }
}

/// Puts the emphasis marks outside those a node already has.  A mark the node
/// has moves out rather than being repeated: `_~~_a_~~_` is italic once.
fn add_marks(marks: &mut Option<Vec<AdfMark>>, emphasis: Vec<AdfMark>) {
    if emphasis.is_empty() {
        return;
    }
    let marks = marks.get_or_insert_with(Vec::new);
    marks.retain(|m| emphasis.iter().all(|e| e.mark_type != m.mark_type));
    marks.splice(0..0, emphasis);
}

/// How many `*` and how many `_` delimiters are open before a bare URL: a
/// running count, kept so that however many URLs a text has, each run before
/// them is looked at once.
#[derive(Default)]
pub(super) struct OpenEmphasis {
    /// How many runs have been counted.
    seen: usize,
    /// The delimiters open, `*` first.
    open: [usize; 2],
}

impl OpenEmphasis {
    /// Counts the runs not yet seen, each of which comes before the bare URL
    /// being read.
    fn count(&mut self, text: &str, delims: &[DelimiterRun], bounds: &SyntaxBounds) {
        for run in &delims[self.seen..] {
            let (before, after) = flanks(text, run.start, run.end, run.ch, bounds);
            let (can_open, can_close) = can_open_close(run.ch, before, after);
            let open = &mut self.open[usize::from(run.ch == b'_')];
            let len = run.end - run.start;
            if can_close && *open > 0 {
                *open = open.saturating_sub(len);
            } else if can_open {
                *open += len;
            }
        }
        self.seen = delims.len();
    }

    /// Where the bare URL `url`, found at byte `start` of `text`, ends: ahead
    /// of a run in it that closes emphasis still open before it, either the
    /// run at its end or a `**` within it.  Without this,
    /// `**https://example.com**` would link to a URL ending in `**`.  A URL
    /// with no emphasis open before it is kept whole, as one may well end in
    /// `_` or hold `__`.
    pub(super) fn bare_url_before_closer<'a>(
        &mut self,
        text: &str,
        start: usize,
        url: &'a str,
        delims: &[DelimiterRun],
        bounds: &SyntaxBounds,
    ) -> &'a str {
        self.count(text, delims, bounds);
        let bytes = url.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            let ch = bytes[at];
            if ch != b'*' && ch != b'_' {
                at += 1;
                continue;
            }
            let end = at + bytes[at..].iter().take_while(|&&b| b == ch).count();
            let needed = if end == bytes.len() {
                Some(1)
            } else {
                (ch == b'*' && end - at >= 2).then_some(2)
            };
            let open = self.open[usize::from(ch == b'_')];
            if needed.is_some_and(|needed| open >= needed) {
                let flank = |c: Option<char>| c.map_or(Flank::Space, char_flank);
                let before = flank(url[..at].chars().next_back());
                let after = flank(text[start + end..].chars().next());
                if can_open_close(ch, before, after).1 {
                    return url[..at].trim_end_matches(['.', ',', ';', '!', '?']);
                }
            }
            at = end;
        }
        url
    }
}

/// Applies emphasis to the nodes read by the first pass: pairs the delimiter
/// runs, marks what lies between each pair, and writes the unpaired
/// delimiters back as text.
///
/// `nodes` are the nodes read, each run in `delims` sits before
/// `nodes[run.node_index]`, `bounds` says where other syntax starts and ends,
/// and `bare_urls` lists, in order, the nodes that are cards made of bare URLs,
/// which are text where emphasis covers them (issue #553).
pub(super) fn resolve_emphasis(
    text: &str,
    nodes: Vec<AdfNode>,
    delims: &[DelimiterRun],
    bounds: &SyntaxBounds,
    bare_urls: &[usize],
) -> Vec<AdfNode> {
    if delims.is_empty() {
        return nodes;
    }
    let runs: Vec<Run> = delims
        .iter()
        .map(|run| {
            let (before, after) = flanks(text, run.start, run.end, run.ch, bounds);
            let (can_open, can_close) = can_open_close(run.ch, before, after);
            Run {
                ch: run.ch,
                len: run.end - run.start,
                can_open,
                can_close,
            }
        })
        .collect();
    let (pairs, remaining) = pair_runs(&runs);
    // The nodes between two runs, and the runs between them, whose leftover
    // delimiters are text inside the emphasis.
    let [node_strong, node_em] = outermost(&pairs, nodes.len(), |p| {
        delims[p.opener].node_index..delims[p.closer].node_index
    });
    let [run_strong, run_em] = outermost(&pairs, delims.len(), |p| p.opener + 1..p.closer);
    let mut judged: Vec<Judged> = delims
        .iter()
        .enumerate()
        .map(|(d, run)| Judged {
            run,
            left: remaining[d],
            inside: run_strong[d].is_some() || run_em[d].is_some(),
            bold: false,
        })
        .collect();
    for pair in pairs.iter().filter(|pair| pair.strong) {
        judged[pair.opener].bold = true;
        judged[pair.closer].bold = true;
    }
    if let Some(meant) = meant_as_formatting(text, &judged) {
        warnings::report(literal_run_warning(text, &meant));
    }

    // Write the result.  Text read as such joins its neighbours where the
    // same pairs cover both, but not where each has a pair of its own:
    // `**a**__b__` is two runs of bold text.
    let node_count = nodes.len();
    let mut out = Joined::with_capacity(node_count + delims.len());
    let mut runs = delims.iter().enumerate().peekable();
    let mut nodes = nodes.into_iter();
    for k in 0..=node_count {
        while let Some((d, run)) = runs.next_if(|(_, run)| run.node_index <= k) {
            if remaining[d] > 0 {
                let mut node = AdfNode::text(&char::from(run.ch).to_string().repeat(remaining[d]));
                let cover = (run_strong[d], run_em[d]);
                add_marks(&mut node.marks, emphasis_marks(&pairs, cover.0, cover.1));
                out.push(node, Some(cover));
            }
        }
        let Some(mut node) = nodes.next() else {
            continue;
        };
        let mut plain = node.node_type == "text" && node.marks.is_none();
        let cover = (node_strong[k], node_em[k]);
        let mut emphasis = emphasis_marks(&pairs, cover.0, cover.1);
        if !emphasis.is_empty() && bare_urls.binary_search(&k).is_ok() {
            let url = node.attrs.as_ref().and_then(|a| a["url"].as_str());
            node = AdfNode::text(url.unwrap_or_default());
            plain = true;
        }
        emphasis.retain(|mark| takes_mark(&node, mark));
        add_marks(&mut node.marks, emphasis);
        out.push(node, plain.then_some(cover));
    }
    out.nodes
}

/// The outermost bold and italic pairs covering a piece of text.
type Cover = (Option<usize>, Option<usize>);

/// Nodes being written out, with neighbouring plain text joined.
struct Joined {
    nodes: Vec<AdfNode>,
    /// What covers the last node, when it was read as text.
    last: Option<Cover>,
}

impl Joined {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            last: None,
        }
    }

    /// Appends `node`, giving what covers it when it was read as text.
    fn push(&mut self, node: AdfNode, cover: Option<Cover>) {
        let covered_alike = cover.is_some() && cover == self.last;
        match self.nodes.last_mut() {
            Some(last) if covered_alike && last.marks == node.marks => {
                last.text
                    .get_or_insert_with(String::new)
                    .push_str(node.text.as_deref().unwrap_or_default());
            }
            _ => {
                self.nodes.push(node);
                self.last = cover;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::AdfDocument;
    use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
    use crate::atlassian::warnings;

    /// The inline content of the paragraph `md` makes, as `"text"[marks]`.
    fn spans(md: &str) -> String {
        let doc = markdown_to_adf(md).unwrap();
        doc.content[0]
            .content
            .iter()
            .flatten()
            .map(|node| {
                let marks: Vec<&str> = node
                    .marks
                    .iter()
                    .flatten()
                    .map(|m| m.mark_type.as_str())
                    .collect();
                let text = node.text.as_deref().unwrap_or(&node.node_type);
                format!("{text:?}[{}]", marks.join(","))
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn check(cases: &[(&str, &str)]) {
        for (md, expected) in cases {
            assert_eq!(spans(md), *expected, "{md}");
        }
    }

    /// The closing runs of rust-works/jiraiya#492, their mirror images and
    /// their underscore forms.
    #[test]
    fn closing_runs_pair_by_commonmark() {
        check(&[
            ("**a *b***", r#""a "[strong] "b"[strong,em]"#),
            ("*a **b***", r#""a "[em] "b"[em,strong]"#),
            ("***a** b*", r#""a"[em,strong] " b"[em]"#),
            ("***a* b**", r#""a"[strong,em] " b"[strong]"#),
            ("***a *b**", r#""**"[] "a b"[em]"#),
            ("__a _b___", r#""a "[strong] "b"[strong,em]"#),
            ("_a __b___", r#""a "[em] "b"[em,strong]"#),
            ("___a__ b_", r#""a"[em,strong] " b"[em]"#),
            ("___a_ b__", r#""a"[strong,em] " b"[strong]"#),
            (
                "x **a *b*** y",
                r#""x "[] "a "[strong] "b"[strong,em] " y"[]"#,
            ),
        ]);
    }

    /// Forms that already read right still do.
    #[test]
    fn familiar_forms_are_unchanged() {
        check(&[
            ("***both***", r#""both"[strong,em]"#),
            ("___both___", r#""both"[strong,em]"#),
            ("**a *b* c**", r#""a "[strong] "b"[strong,em] " c"[strong]"#),
            ("*a **b** c*", r#""a "[em] "b"[em,strong] " c"[em]"#),
            ("_a_ and __b__", r#""a"[em] " and "[] "b"[strong]"#),
            ("snake_case_word", r#""snake_case_word"[]"#),
            ("`*a*` *b*", r#""*a*"[code] " "[] "b"[em]"#),
            ("[*a*](u) *b*", r#""a"[link,em] " "[] "b"[em]"#),
            (r"\*a* *b*", r#""*a* "[] "b"[em]"#),
            ("_*a*_", r#""a"[em]"#),
            ("**__a__**", r#""a"[strong]"#),
        ]);
    }

    /// Emphasis examples of the CommonMark specification (0.31.2, section
    /// 6.2), with each bold or italic nested in its own kind written once, as
    /// ADF holds a mark once, and `<em><strong>` as `[strong, em]`.
    #[test]
    fn commonmark_emphasis_examples() {
        check(&[
            ("*foo bar*", r#""foo bar"[em]"#),
            ("a * foo bar*", r#""a * foo bar*"[]"#),
            ("a*\"foo\"*", r#""a*\"foo\"*"[]"#),
            ("x * a *", r#""x * a *"[]"#),
            ("foo*bar*", r#""foo"[] "bar"[em]"#),
            ("5*6*78", r#""5"[] "6"[em] "78"[]"#),
            ("_foo bar_", r#""foo bar"[em]"#),
            ("_ foo bar_", r#""_ foo bar_"[]"#),
            ("a_\"foo\"_", r#""a_\"foo\"_"[]"#),
            ("foo_bar_", r#""foo_bar_"[]"#),
            ("5_6_78", r#""5_6_78"[]"#),
            ("пристаням_стремятся_", r#""пристаням_стремятся_"[]"#),
            ("aa_\"bb\"_cc", r#""aa_\"bb\"_cc"[]"#),
            ("foo-_(bar)_", r#""foo-"[] "(bar)"[em]"#),
            ("_foo*", r#""_foo*"[]"#),
            ("*foo bar *", r#""*foo bar *"[]"#),
            ("*(*foo)", r#""*(*foo)"[]"#),
            ("*(*foo*)*", r#""(foo)"[em]"#),
            ("*foo*bar", r#""foo"[em] "bar"[]"#),
            ("_foo bar _", r#""_foo bar _"[]"#),
            ("_(_foo)", r#""_(_foo)"[]"#),
            ("_(_foo_)_", r#""(foo)"[em]"#),
            ("_foo_bar", r#""_foo_bar"[]"#),
            ("_foo_bar_baz_", r#""foo_bar_baz"[em]"#),
            ("_(bar)_.", r#""(bar)"[em] "."[]"#),
            ("**foo bar**", r#""foo bar"[strong]"#),
            ("** foo bar**", r#""** foo bar**"[]"#),
            ("a**\"foo\"**", r#""a**\"foo\"**"[]"#),
            ("foo**bar**", r#""foo"[] "bar"[strong]"#),
            ("__foo bar__", r#""foo bar"[strong]"#),
            ("foo__bar__", r#""foo__bar__"[]"#),
            ("__foo, __bar__, baz__", r#""foo, bar, baz"[strong]"#),
            ("foo-__(bar)__", r#""foo-"[] "(bar)"[strong]"#),
            ("**foo bar **", r#""**foo bar **"[]"#),
            ("**(**foo)", r#""**(**foo)"[]"#),
            ("*(**foo**)*", r#""("[em] "foo"[em,strong] ")"[em]"#),
            (
                "**foo \"*bar*\" foo**",
                r#""foo \""[strong] "bar"[strong,em] "\" foo"[strong]"#,
            ),
            ("*foo**bar**baz*", r#""foo"[em] "bar"[em,strong] "baz"[em]"#),
            ("*foo**bar*", r#""foo**bar"[em]"#),
            ("***foo** bar*", r#""foo"[em,strong] " bar"[em]"#),
            ("*foo **bar***", r#""foo "[em] "bar"[em,strong]"#),
            ("*foo**bar***", r#""foo"[em] "bar"[em,strong]"#),
            ("foo***bar***baz", r#""foo"[] "bar"[strong,em] "baz"[]"#),
            (
                "foo******bar*********baz",
                r#""foo"[] "bar"[strong] "***baz"[]"#,
            ),
            (
                "*foo **bar *baz* bim** bop*",
                r#""foo "[em] "bar baz bim"[em,strong] " bop"[em]"#,
            ),
            (
                "** is not an empty emphasis",
                r#""** is not an empty emphasis"[]"#,
            ),
            ("foo ***", r#""foo ***"[]"#),
            (r"foo *\**", r#""foo "[] "*"[em]"#),
            ("foo *_*", r#""foo "[] "_"[em]"#),
            ("foo *****", r#""foo *****"[]"#),
            (r"foo **\***", r#""foo "[] "*"[strong]"#),
            ("foo **_**", r#""foo "[] "_"[strong]"#),
            ("**foo*", r#""*"[] "foo"[em]"#),
            ("*foo**", r#""foo"[em] "*"[]"#),
            ("***foo**", r#""*"[] "foo"[strong]"#),
            ("****foo*", r#""***"[] "foo"[em]"#),
            ("**foo***", r#""foo"[strong] "*"[]"#),
            ("*foo****", r#""foo"[em] "***"[]"#),
            ("__foo_", r#""_"[] "foo"[em]"#),
            ("_foo__", r#""foo"[em] "_"[]"#),
            ("*foo _bar* baz_", r#""foo _bar"[em] " baz_"[]"#),
            (
                "*foo __bar *baz bim__ bam*",
                r#""foo "[em] "bar *baz bim"[em,strong] " bam"[em]"#,
            ),
            ("**foo **bar baz**", r#""**foo "[] "bar baz"[strong]"#),
            ("*foo *bar baz*", r#""*foo "[] "bar baz"[em]"#),
            ("*[bar*](/url)", r#""*"[] "bar*"[link]"#),
            ("_foo [bar_](/url)", r#""_foo "[] "bar_"[link]"#),
            ("*a `*`*", r#""a "[em] "*"[code]"#),
            ("**foo**bar", r#""foo"[strong] "bar"[]"#),
            ("__foo__bar", r#""__foo__bar"[]"#),
        ]);
    }

    /// JFM's departures from CommonMark, which let the writer put any text
    /// under any marks: escaped characters, other syntax and a run of the
    /// other delimiter count as neither space nor punctuation beside a run.
    #[test]
    fn escapes_and_syntax_beside_a_run_let_it_flank() {
        check(&[
            (r"**a\ **b", r#""a "[strong] "b"[]"#),
            (r"x**\ a**", r#""x"[] " a"[strong]"#),
            (r"**a\.**b", r#""a."[strong] "b"[]"#),
            ("x**[a](u)**y", r#""x"[] "a"[strong,link] "y"[]"#),
            ("x*__a__*y", r#""x"[] "a"[em,strong] "y"[]"#),
        ]);
    }

    /// A bare URL under emphasis is the text it is written as, and the
    /// delimiters that close the emphasis are not part of it (issue #553).
    #[test]
    fn bare_url_under_emphasis_is_text() {
        check(&[
            (
                "**https://example.com/a**",
                r#""https://example.com/a"[strong]"#,
            ),
            (
                "_https://example.com/a_ x",
                r#""https://example.com/a"[em] " x"[]"#,
            ),
            (
                "_see https://example.com/a_b_",
                r#""see https://example.com/a_b"[em]"#,
            ),
            (
                "**https://example.com/a**b",
                r#""https://example.com/a"[strong] "b"[]"#,
            ),
            (
                "**see https://example.com/a.**",
                r#""see https://example.com/a."[strong]"#,
            ),
        ]);
    }

    /// A URL with no emphasis open before it, or none it could close, is kept
    /// whole.
    #[test]
    fn bare_url_with_nothing_to_close_is_whole() {
        for (md, url) in [
            ("https://example.com/a_", "https://example.com/a_"),
            (
                "see snake_case and https://youtu.be/abc_",
                "https://youtu.be/abc_",
            ),
            (
                "my__x https://example.com/pkg/__init__.py",
                "https://example.com/pkg/__init__.py",
            ),
            (
                "*note* https://web.archive.org/web/*/example.com",
                "https://web.archive.org/web/*/example.com",
            ),
            ("**a** https://example.com/b**", "https://example.com/b**"),
            // Open, but neither at the URL's end nor `**`.
            ("*a https://example.com/*/b", "https://example.com/*/b"),
            // Nor can `**` between punctuation and a letter.
            ("**a https://example.com/-**b", "https://example.com/-**b"),
            // `_` cannot close after punctuation and before a letter.
            (
                "__a https://example.com/__init__.py",
                "https://example.com/__init__.py",
            ),
        ] {
            let doc = markdown_to_adf(md).unwrap();
            let cards: Vec<&str> = doc.content[0]
                .content
                .iter()
                .flatten()
                .filter_map(|node| node.attrs.as_ref()?["url"].as_str())
                .collect();
            assert_eq!(cards, [url], "{md}");
        }
    }

    /// Strikethrough around text which is struck already adds nothing.
    #[test]
    fn strikethrough_is_carried_once() {
        let json = r#"{\"type\":\"text\",\"text\":\"a\",\"marks\":[{\"type\":\"strike\"}]}"#;
        let md = format!(r#"~~:adf-unsupported[]{{json="{json}"}}~~"#);
        assert_eq!(spans(&md), r#""a"[strike]"#);
    }

    /// The `!` of an inline image, which is dropped, is syntax beside a run.
    #[test]
    fn a_run_before_an_inline_image_can_open() {
        check(&[("a**![x](http://u)**", r#""a"[] "x"[strong,link]"#)]);
    }

    #[test]
    fn flanking_follows_commonmark() {
        use Flank::{Other, Punctuation as P, Space, Syntax};
        // (char, before, after) => (can open, can close)
        for (ch, before, after, expected) in [
            (b'*', Space, Other, (true, false)),
            (b'*', Other, Space, (false, true)),
            (b'*', Other, Other, (true, true)),
            (b'*', Space, Space, (false, false)),
            (b'*', Other, P, (false, true)),
            (b'*', P, Other, (true, false)),
            (b'_', Other, Other, (false, false)),
            (b'_', P, Other, (true, false)),
            (b'_', Other, P, (false, true)),
            (b'_', Syntax, Other, (true, false)),
            (b'_', Other, Syntax, (false, true)),
            (b'_', Syntax, Syntax, (true, true)),
            (b'*', Other, Syntax, (true, true)),
            (b'*', Syntax, Space, (false, true)),
        ] {
            assert_eq!(
                can_open_close(ch, before, after),
                expected,
                "{} {before:?} {after:?}",
                char::from(ch)
            );
        }
        assert_eq!(char_flank('é'), Flank::Other);
        assert_eq!(char_flank('“'), Flank::Punctuation);
        assert_eq!(char_flank('。'), Flank::Punctuation);
        assert_eq!(char_flank('€'), Flank::Punctuation);
        // A combining mark and a joiner are part of the word they are in.
        assert_eq!(char_flank('\u{94d}'), Flank::Other);
        assert_eq!(char_flank('\u{301}'), Flank::Other);
        assert_eq!(char_flank('\u{200d}'), Flank::Other);
        assert_eq!(char_flank('\u{a0}'), Flank::Space);
    }

    /// ADF with bold and italic starting and ending at the edges of runs is
    /// written in forms that read back as they were.
    #[test]
    fn nested_emphasis_at_run_boundaries_round_trips() {
        // Each text with its marks: `s` for strong, `e` for em.
        let cases: &[(&[(&str, &str)], &str)] = &[
            (&[("a ", "s"), ("b", "se")], "**a *b***"),
            (&[("a ", "e"), ("b", "es")], "*a **b***"),
            (&[("a", "es"), (" b", "e")], "***a** b*"),
            (&[("a", "se"), (" b", "s")], "***a* b**"),
            (&[("a", "se")], "***a***"),
            (&[("a", "es")], "_**a**_"),
            // Beside a letter an `_` cannot open or close.
            (&[("x", ""), ("a", "es")], "x*__a__*"),
            (&[("a", "es"), ("y", "")], "*__a__*y"),
            // As Confluence stores `**a *b***`, with italic outside bold.
            (&[("a ", "s"), ("b", "es")], r"**a\ **_**b**_"),
            (&[("x", ""), ("a", "es"), ("y", "")], "x*__a__*y"),
            (&[("indented", ""), (" bold", "s")], r"indented**\ bold**"),
            (&[("Note: ", "s"), ("text", "")], r"**Note:\ **text"),
            (&[("Note:", "s"), (" text", "")], "**Note:** text"),
            // The bold of `a` and the italic after it would make one run,
            // `***`, which the second `**` would close; one pair is written
            // with `_`.
            (
                &[("a", "s"), ("b", "e"), ("c", "es"), ("d", "e")],
                "**a**_b**c**d_",
            ),
            // An `_` cannot close before a letter, so another pair changes.
            (
                &[("a", "s"), ("b", "e"), ("c", "es"), ("d", "e"), ("n", "")],
                "__a__*b**c**d*n",
            ),
            // Two texts with the same marks stay two.
            (&[("a", "s"), ("b", "s")], "**a**__b__"),
            (&[("a", "e"), ("b", "e"), ("c", "e")], "*a*_b_*c*"),
            (&[("a", "es"), ("b", "es")], "***a**__b__*"),
        ];
        for (content, md) in cases {
            let content = content
                .iter()
                .map(|(text, marks)| {
                    let marks = marks
                        .chars()
                        .map(|mark| match mark {
                            's' => AdfMark::strong(),
                            _ => AdfMark::em(),
                        })
                        .collect();
                    AdfNode::text_with_marks(text, marks)
                })
                .collect();
            let mut doc = AdfDocument::new();
            doc.content = vec![AdfNode::paragraph(content)];
            let written = adf_to_markdown(&doc).unwrap();
            assert_eq!(written.trim_end(), *md);
            assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{md}");
        }
    }

    /// The issue's JFM reads and writes back unchanged.
    #[test]
    fn closing_runs_write_back_unchanged() {
        for md in [
            "**a *b***",
            "*a **b***",
            "***a** b*",
            "***a* b**",
            "**a *b* c**",
        ] {
            let doc = markdown_to_adf(md).unwrap();
            assert_eq!(adf_to_markdown(&doc).unwrap().trim_end(), md);
        }
    }

    /// The warnings converting `md` gives.
    fn warned(md: &str) -> Vec<String> {
        let (doc, warned) = warnings::collect_sync(|| markdown_to_adf(md));
        doc.unwrap();
        warned
    }

    /// Delimiters left as text which look meant as formatting: those of
    /// rust-works/jiraiya#564, what earlier versions wrote for bold beside
    /// other text, and what CommonMark leaves as text.
    #[test]
    fn delimiters_left_as_text_which_look_meant_as_formatting_warn() {
        for (md, named) in [
            ("**Note: **text", "**"),
            ("**Note:**text", "**"),
            ("**Note: **", "**"),
            ("**Note: ** text", "**"),
            ("** Note** text", "**"),
            ("x**Note: **text", "**"),
            ("a** c**", "**"),
            ("__Note: __text", "__"),
            ("**注意：**内容", "**"),
            ("***Note: ***text", "***"),
            // Bold beside bold, a link, strikethrough or italic.
            ("**see ****[docs](https://example.com)**", "**"),
            ("**a **~~**b**~~", "**"),
            ("**a ***b*", "**"),
            ("**b **a* c*", "**"),
            ("**a****b**", "****"),
            ("*a**[b](https://example.com)*", "**"),
            ("*b ** c*", "**"),
            // Italic beside bold and italic.
            ("*a**b *c *", "**"),
            ("**a****a***a*", "**"),
            ("*a**a***b**", "**"),
            ("*b **b *", "**"),
            // Italic around bold.
            ("**a **_**b**_", "_"),
            ("x_**a**_y", "_"),
            ("_**b **__**a**_", "__"),
        ] {
            let warned = warned(md);
            let start = format!("Left `{named}` as text in `");
            assert!(
                warned.first().is_some_and(|w| w.starts_with(&start)),
                "{md}: {warned:?} {}",
                spans(md)
            );
        }
    }

    /// Ordinary asterisks and underscores, escapes, code spans and emphasis
    /// that pairs.
    #[test]
    fn ordinary_delimiters_do_not_warn() {
        for md in [
            "a * b * c",
            "a ** b ** c",
            "a ** b",
            "2 ** 8 and 3 ** 4",
            "2**10",
            "2**10 and 5 ** 3",
            "x**2 + y**2",
            "**kwargs",
            "pass **kwargs to the **main** function",
            "see **/*.md and **/*.rs",
            "snake__case__name and foo__bar__",
            "__init__ and __name__",
            "price** and others",
            "*a* **b** ***c***",
            "**a *b***",
            "*a **b***",
            "*foo**bar**baz*",
            "**Note:** text",
            r"\*\*Note: \*\*text",
            r"**Note:\ **text",
            "`**Note: **text` and `a ** b`",
            "```\n**Note: **text\n```",
            "[**Note:** text](https://example.com/**a)",
            ":status[**x **]{color=blue}",
            "https://example.com/**a **b",
            "a *b c",
            "foo **_**",
            "*see _this* one_",
            "**** **** 1234",
            "***",
            // Wildcards, whose `_` touches a single or an escaped `*`.
            "Set JIRAIYA_* and ATLASSIAN_* variables",
            "*_test.go and *_spec.rb",
            "log_* and metric_*",
            "match *_id or *_key",
            "*__*.py and *__*.txt",
            "**/*_test.go and **/*_spec.rb",
            r"a\*_x and b\*_y",
            r"a\*\*_x and b\*\*_y",
            "x_**a** and _y",
        ] {
            assert_eq!(warned(md), Vec::<String>::new(), "{md}");
        }
    }

    /// The warning names the run, quotes the text around it, says what can
    /// have left it over, and gives as many escapes as it has delimiters.
    #[test]
    fn the_warning_quotes_the_text_around_the_runs() {
        const INSIDE: &str = "which a space or punctuation just inside it can cause, so move \
                              those outside";
        const MEETING: &str = "as can happen where bold or italic meets other formatting, so \
                               put each stretch of it under one pair, as in `**a b**`";
        for (md, named, quoted, advice, escaped) in [
            (
                "Some words before the **Note: **text and some words after it",
                "**",
                "…rds before the **Note: **text and some w…",
                INSIDE,
                r"\*\*",
            ),
            (
                "é __a long stretch of text which goes on and on and on __b",
                "__",
                "é __a long stretch … and on and on __b",
                INSIDE,
                r"\_\_",
            ),
            // A hard break is not allowed to break the warning's line.
            (
                "**Note:\\\n**text",
                "**",
                r"**Note:\ **text",
                INSIDE,
                r"\*\*",
            ),
            ("**a****b**", "****", "**a****b**", MEETING, r"\*\*\*\*"),
            ("***a: ***b", "***", "***a: ***b", MEETING, r"\*\*\*"),
            ("**a **_**b**_", "_", "**a **_**b**_", MEETING, r"\_"),
        ] {
            assert_eq!(
                warned(md),
                [format!(
                    "Left `{named}` as text in `{quoted}`, where it pairs with nothing, \
                     {advice}; read the page again if an earlier version saved this file, or, \
                     if the `{named}` is meant as text, write `{escaped}` or use a code span"
                )],
                "{md}"
            );
        }
    }

    /// Escaping the run as the warning says keeps the text and ends the
    /// warning.
    #[test]
    fn escaping_the_named_run_keeps_the_text() {
        for (md, escaped) in [
            ("a **b **c", r"a \*\*b \*\*c"),
            ("**a****b**", r"**a\*\*\*\*b**"),
        ] {
            assert_eq!(spans(escaped), spans(md), "{md}");
            assert_eq!(warned(escaped), Vec::<String>::new(), "{escaped}");
        }
    }

    /// Each stretch of text is warned of once.
    #[test]
    fn each_stretch_of_text_is_warned_of() {
        let warned = warned("**a: **b\n\n**c: **d\n\n**a: **b");
        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(warned[0].contains("`**a: **b`"), "{warned:?}");
        assert!(warned[1].contains("`**c: **d`"), "{warned:?}");
    }

    #[test]
    fn pairs_are_made_inner_first() {
        let run = |len, can_open, can_close| Run {
            ch: b'*',
            len,
            can_open,
            can_close,
        };
        // `**a *b***`
        let (pairs, remaining) = pair_runs(&[
            run(2, true, false),
            run(1, true, false),
            run(3, false, true),
        ]);
        assert_eq!(
            pairs,
            [
                Pair {
                    opener: 1,
                    closer: 2,
                    strong: false
                },
                Pair {
                    opener: 0,
                    closer: 2,
                    strong: true
                }
            ]
        );
        assert_eq!(remaining, [0, 0, 0]);
        // `*a**b*`: the middle run cannot close the first, by the rule of 3.
        let (pairs, remaining) =
            pair_runs(&[run(1, true, false), run(2, true, true), run(1, false, true)]);
        assert_eq!(
            pairs,
            [Pair {
                opener: 0,
                closer: 2,
                strong: false
            }]
        );
        assert_eq!(remaining, [0, 2, 0]);
    }
}
