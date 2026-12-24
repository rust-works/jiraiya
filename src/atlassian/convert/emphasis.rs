//! Bold, italic and struck text: which runs of `*`, `_` and `~~` open and
//! close it.
//!
//! Inline text is read in two passes, as CommonMark reads it. The first
//! (`parse_inline_impl`) reads code spans, links, spans, directives, escapes
//! and the like, and notes each run of `*`, `_` or `~~` it meets without
//! deciding what it is. The second, [`resolve_emphasis`], is CommonMark's "process
//! emphasis" over those runs: a run may open or close by what is on either
//! side of it (left- and right-flanking), a closer pairs with the nearest
//! opener of its kind, two delimiters make bold and one italic, and the
//! "multiple of 3" rule keeps `*a**b**c*` from pairing the wrong ones. So
//! `**a *b***` is bold `a ` and bold italic `b`, where reading up to the next
//! `**` gave bold `a *b` and a stray `*` (rust-works/jiraiya#492).
//!
//! Strikethrough runs go on the same stack, as in GFM, so `a ~~ b ~~ c` is
//! text where reading up to the next `~~` struck ` b ` (rust-works/jiraiya#565).
//! Only two tildes make one ([`push_tilde_runs`]).
//!
//! JFM departs from CommonMark in what counts as the character beside a run,
//! so that the writer can put any text under any marks and read it back:
//!
//! - An escaped character, or syntax that the first pass read (a link, a
//!   span, a code span, a directive, …), or a run of another delimiter
//!   character, is [`Flank::Syntax`]: it neither stops a run from opening
//!   or closing nor makes it intraword. `**a\ **` is bold `a `, and in
//!   `x*__y__*z` the underscores make bold.
//! - When bold and italic open and close at the same two runs, as in
//!   `***a***`, the text is bold then italic (`[strong, em]`), the order the
//!   writer writes `***` for.
//! - A run of four tildes with other than space on both sides ends one
//!   strikethrough and starts another, so that two can touch (`~~a~~~~b~~`).
//!
//! Delimiters that pair with nothing are text, as in CommonMark.  Where they
//! look meant as formatting, as in `**Note: **` or `*Note: *text`, a conversion
//! warning says so, of the first such place in each stretch of text
//! ([`meant_as_formatting`], rust-works/jiraiya#564; [`meant_as_italic`],
//! rust-works/jiraiya#605).

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use super::{takes_mark, AdfMark, AdfNode};
use crate::atlassian::warnings;

/// A run of `*`, `_` or `~` in a text, found by the first pass.
#[derive(Debug)]
pub(super) struct DelimiterRun {
    /// `b'*'`, `b'_'` or `b'~'`.
    pub(super) ch: u8,
    /// The byte offset of the run's first character.
    pub(super) start: usize,
    /// The byte offset just past the run.
    pub(super) end: usize,
    /// The number of nodes read before the run: it sits just before that node.
    pub(super) node_index: usize,
    /// Whether the run may open, and may close, whatever is beside it.
    pub(super) roles: (bool, bool),
}

impl DelimiterRun {
    /// Whether the run can open and can close emphasis in `text`.
    fn can_open_close(&self, text: &str, bounds: &SyntaxBounds) -> (bool, bool) {
        let (before, after) = flanks(text, self.start, self.end, self.ch, bounds);
        let (can_open, can_close) = can_open_close(self.ch, before, after);
        (can_open && self.roles.0, can_close && self.roles.1)
    }
}

/// Notes the delimiter runs of the `len` tildes, two or four, at byte `start`
/// of `text`, ahead of node `node_index`.
///
/// Two tildes are a run.  Four are the run that closes one strikethrough and
/// the run that opens the next, unless there is a space or nothing on either
/// side of them, where they are text.
pub(super) fn push_tilde_runs(
    text: &str,
    start: usize,
    len: usize,
    node_index: usize,
    delims: &mut Vec<DelimiterRun>,
    bounds: &mut SyntaxBounds,
) {
    let parts: &[(usize, usize, (bool, bool))] = if len == 2 {
        &[(0, 2, (true, true))]
    } else {
        // What is beside the four.  An escape before them is not a space.
        let (before, after) = flanks(text, start, start + 4, b'~', bounds);
        if tildes_can_part(before, after) {
            &[(0, 2, (false, true)), (2, 2, (true, false))]
        } else {
            // One run which neither opens nor closes, noted so that a warning
            // can be given for it.
            &[(0, 4, (false, false))]
        }
    };
    for &(from, len, roles) in parts {
        let (start, end) = (start + from, start + from + len);
        // A `*` or `_` run beside it counts it as syntax.
        bounds.mark(start, end);
        delims.push(DelimiterRun {
            ch: b'~',
            start,
            end,
            node_index,
            roles,
        });
    }
}

/// Whether four tildes with `before` and `after` beside them are a
/// strikethrough closing and another opening.
pub(super) fn tildes_can_part(before: Flank, after: Flank) -> bool {
    before != Flank::Space && after != Flank::Space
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
    /// An escaped character, other syntax, or a run of another delimiter.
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
    if ch != b'_' {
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
    // Tildes which make a run are noted in `bounds`, as syntax.
    let other = |c: char| c != char::from(ch) && matches!(c, '*' | '_');
    let before = match text[..start].chars().next_back() {
        None => Flank::Space,
        Some(_) if bounds.ends[start] => Flank::Syntax,
        Some(c) if other(c) => Flank::Syntax,
        Some(c) => char_flank(c),
    };
    let after = match text[end..].chars().next() {
        None => Flank::Space,
        Some(_) if bounds.starts[end] => Flank::Syntax,
        Some(c) if other(c) => Flank::Syntax,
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
    /// `b'*'`, `b'_'` or `b'~'`.
    pub(super) ch: u8,
    /// The number of delimiters in the run.
    pub(super) len: usize,
    pub(super) can_open: bool,
    pub(super) can_close: bool,
}

/// What a pair of runs makes of the text between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Emphasis {
    /// Bold, from two `*` or `_` of each run.
    Strong,
    /// Italic, from one of each.
    Em,
    /// Strikethrough, from two `~` of each.
    Strike,
}

impl Emphasis {
    fn mark(self) -> AdfMark {
        match self {
            Self::Strong => AdfMark::strong(),
            Self::Em => AdfMark::em(),
            Self::Strike => AdfMark::strike(),
        }
    }
}

/// Two runs that make emphasis of what lies between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Pair {
    pub(super) opener: usize,
    pub(super) closer: usize,
    pub(super) kind: Emphasis,
}

/// The index of delimiter character `ch` among the three.
fn delimiter_index(ch: u8) -> usize {
    match ch {
        b'*' => 0,
        b'_' => 1,
        _ => 2,
    }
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
    let mut bottom = [[[0usize; 3]; 2]; 3];

    let mut current = (count > 0).then_some(0);
    while let Some(closer) = current {
        let run = runs[closer];
        if !run.can_close {
            current = stack.next[closer];
            continue;
        }
        let key = (
            delimiter_index(run.ch),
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

        let two = remaining[opener] >= 2 && remaining[closer] >= 2;
        let used = if two { 2 } else { 1 };
        let kind = match (run.ch, two) {
            (b'~', _) => Emphasis::Strike,
            (_, true) => Emphasis::Strong,
            (_, false) => Emphasis::Em,
        };
        remaining[opener] -= used;
        remaining[closer] -= used;
        pairs.push(Pair {
            opener,
            closer,
            kind,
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
    /// Whether any of its delimiters make bold or strikethrough, which take
    /// two from each run.
    doubled: bool,
}

/// Delimiters left as text where they look meant as formatting.
struct Meant<'a> {
    /// The first run which looks so.
    first: &'a Judged<'a>,
    /// The run it looks meant to pair with, if one in particular.
    last: Option<&'a Judged<'a>>,
    /// Whether it looks to be left over where formatting meets other
    /// formatting, rather than kept from pairing by what is just inside it.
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
/// `**Note: **text`, `**Note:**text` and `~~Note: ~~text`, and in what earlier
/// versions wrote for bold beside other text, such as `**a****b**` or
/// `**a **_**b**_`.
///
/// A run is ordinary text, and never counted, when it touches a `/`, as in the
/// path `**/*.md`, stands between a letter or digit and a digit, as in `2**10`,
/// or is an `__` inside a word.  Of the rest, these count:
///
/// - two or more delimiters left inside bold, italic or strikethrough;
/// - two runs of two or more of the same character, one with two or more left,
///   where the first has more than space after it or the second more than space
///   before it.  The other has some left too, or, for `*` and `_`, makes only
///   italic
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
    // The latest run of `*`, of `_` and of `~` still waiting for another.
    let mut waiting: [Option<&Judged>; 3] = [None; 3];
    // The first `_` left beside a `**`.
    let mut beside_asterisks: Option<&Judged> = None;
    // For each character: the first run with two or more left, the number of
    // single ones left and whether any of those has text beside it, the first
    // run left at the start or end of a word, and whether a run of three or more
    // made emphasis.
    let mut double: [Option<&Judged>; 3] = [None; 3];
    let mut singles = [(0, false); 3];
    let mut word_edge: [Option<&Judged>; 3] = [None; 3];
    let mut merged = [false; 3];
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
        let kind = delimiter_index(ch);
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
        // A run with none left which made bold or strikethrough paired as it
        // was meant to; one used for italic alone may be half of a bold pair.
        if judged.left == 0 && judged.doubled {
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
    (0..3).find_map(|kind| {
        let (count, beside_text) = singles[kind];
        let among_singles = double[kind].filter(|_| count >= 2 && beside_text);
        let among_merged = word_edge[kind].filter(|_| merged[kind]);
        let found = among_singles.or(among_merged);
        found.map(|first| Meant::meeting(first, None))
    })
}

/// Punctuation that ends a phrase.  Formatting that ends in it, a space after
/// it or not, was likely meant to close there.
const ENDS_PHRASE: &str = ".:!?)\"”’»。：！？）";

/// The first two single `*`, or `_`, left as text where they look meant as
/// italic, as in `*Note: *text`, `*Note:*text` and `a * note* b`, and in what
/// earlier versions wrote for italic ending in a space, `*b *a`.
///
/// Single asterisks and underscores are common in ordinary text, as globs,
/// pointers, footnote marks and names, so it takes two: one that looks to open
/// italic, with a space, a bracket, a quote or a letter beyond ASCII (or
/// nothing) before it and the start of a word after it, and a later one that
/// looks meant to close it but cannot:
///
/// - after a space and before a word, where the text ahead of the space ends a
///   phrase or, for `*`, a word other than `and` and `or`, which join names
///   such as `*args and *kwargs`;
/// - after a space at the end of the text, as above, or between spaces where
///   the text ahead ends a phrase; or
/// - between punctuation that ends a phrase, other than `.`, and a word.
///
/// A digit after such a closing run makes it a footnote mark instead.  Or the
/// opening one has a space just inside it, and the closing one ends the single
/// word beyond that, as in `a * note* b`: further apart, they are most likely a
/// lone asterisk and a mark of something else.  A run that touches a `/` is
/// part of a path, and a `_` inside a word is part of a name.
fn meant_as_italic<'a>(text: &str, runs: &'a [Judged<'a>]) -> Option<Meant<'a>> {
    // The latest run of `*` and of `_` that looks to open italic, and the
    // latest with a space just inside it.
    let mut opening: [Option<&Judged>; 2] = [None; 2];
    let mut spaced: [Option<&Judged>; 2] = [None; 2];
    let space = |c: Option<char>| c.is_none_or(char::is_whitespace);
    let word = |c: char| char_flank(c) == Flank::Other;
    let starts_word = |c: char| word(c) || "([\"'“‘«`".contains(c);
    let resumes_text = |c: char| starts_word(c) && !c.is_numeric();
    for judged in runs {
        let DelimiterRun { ch, start, end, .. } = *judged.run;
        if ch == b'~' || end - start != 1 || judged.left == 0 {
            continue;
        }
        let (head, tail) = (&text[..start], &text[end..]);
        let before = head.chars().next_back();
        let after = tail.chars().next();
        if before == Some('/')
            || after == Some('/')
            || (ch == b'_' && before.is_some_and(word) && after.is_some_and(word))
        {
            continue;
        }
        let kind = delimiter_index(ch);
        let closes = if space(before) {
            let ahead = head.trim_end();
            let phrase = ahead.ends_with(|c| ENDS_PHRASE.contains(c));
            let last = ahead.rsplit(char::is_whitespace).next().unwrap_or_default();
            let named = ch == b'*' && ahead.ends_with(word) && !matches!(last, "and" | "or");
            match after {
                None => phrase || named,
                Some(c) if c.is_whitespace() => phrase,
                Some(c) => resumes_text(c) && (phrase || named),
            }
        } else {
            before.is_some_and(|c| c != '.' && ENDS_PHRASE.contains(c))
                && after.is_some_and(|c| word(c) && !c.is_numeric())
        };
        let closes_spaced = before.is_some_and(|c| word(c) || ENDS_PHRASE.contains(c))
            && after.is_none_or(|c| c.is_whitespace() || ".,;:!?)".contains(c));
        let first = opening[kind].filter(|_| closes).or_else(|| {
            spaced[kind].filter(|first| {
                let inside = &text[first.run.end + 1..start];
                closes_spaced && !inside.contains(char::is_whitespace)
            })
        });
        if let Some(first) = first {
            return Some(Meant {
                first,
                last: Some(judged),
                meeting: false,
            });
        }
        let may_open = before.is_none_or(|c| {
            c.is_whitespace() || "([{\"'“‘«".contains(c) || (!c.is_ascii() && word(c))
        });
        if may_open && after.is_some_and(starts_word) {
            opening[kind] = Some(judged);
        }
        let inside = tail.strip_prefix(' ').and_then(|rest| rest.chars().next());
        if space(before) && inside.is_some_and(char::is_alphabetic) {
            spaced[kind] = Some(judged);
        }
    }
    None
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
    let advice = if meeting && first.run.ch == b'~' {
        "as can happen where strikethrough meets other formatting, so put each stretch of it \
         under one pair, as in `~~a b~~`"
    } else if meeting {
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

/// The outermost pair of each kind covering a piece of text, by index among
/// the pairs.
type Cover = [Option<usize>; 3];

/// The outermost pair of each kind covering each of `len` positions, where
/// `span` gives the positions a pair covers.  As pairs are made inner first,
/// the later of two covering pairs is the outer.
fn outermost(pairs: &[Pair], len: usize, span: impl Fn(&Pair) -> Range<usize>) -> Vec<Cover> {
    let mut covered: [Vec<Option<usize>>; 3] = std::array::from_fn(|_| vec![None; len]);
    let mut unmarked: [Unmarked; 3] = std::array::from_fn(|_| Unmarked::new(len));
    for (k, pair) in pairs.iter().enumerate().rev() {
        let kind = pair.kind as usize;
        unmarked[kind].mark(span(pair), k, &mut covered[kind]);
    }
    (0..len)
        .map(|at| std::array::from_fn(|kind| covered[kind][at]))
        .collect()
}

/// The marks the outermost pair of each kind gives, outermost first.
fn emphasis_marks(pairs: &[Pair], cover: Cover) -> Vec<AdfMark> {
    let mut covering: Vec<usize> = cover.into_iter().flatten().collect();
    covering.sort_unstable_by(|a, b| b.cmp(a));
    let mut marks: Vec<AdfMark> = covering.iter().map(|&k| pairs[k].kind.mark()).collect();
    // `***a***` is bold then italic.
    if let [Some(strong), Some(em), _] = cover {
        let runs = |k: usize| (pairs[k].opener, pairs[k].closer);
        if runs(strong) == runs(em) && em > strong {
            let at = |k: usize| covering.iter().position(|&other| other == k);
            if let (Some(strong), Some(em)) = (at(strong), at(em)) {
                marks.swap(strong, em);
            }
        }
    }
    marks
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

/// How many `*`, `_` and `~` delimiters are open before a bare URL: a
/// running count, kept so that however many URLs a text has, each run before
/// them is looked at once.
#[derive(Default)]
pub(super) struct OpenEmphasis {
    /// How many runs have been counted.
    seen: usize,
    /// The delimiters open, by [`delimiter_index`].
    open: [usize; 3],
    /// The latest run counted which opened some of each.
    opened_at: [usize; 3],
}

impl OpenEmphasis {
    /// Counts the runs not yet seen, each of which comes before the bare URL
    /// being read.
    fn count(&mut self, text: &str, delims: &[DelimiterRun], bounds: &SyntaxBounds) {
        for (k, run) in delims.iter().enumerate().skip(self.seen) {
            let (can_open, can_close) = run.can_open_close(text, bounds);
            let kind = delimiter_index(run.ch);
            let open = &mut self.open[kind];
            let len = run.end - run.start;
            if can_close && *open > 0 {
                *open = open.saturating_sub(len);
            } else if can_open {
                *open += len;
                self.opened_at[kind] = k;
            }
        }
        self.seen = delims.len();
    }

    /// Where the bare URL `url`, found at byte `start` of `text`, ends: ahead
    /// of a run in it that closes emphasis still open before it, either the
    /// run at its end, or a `**` or `~~` within it.  Without this,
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
        let Some((first, mut url)) = self.cut_at_closer(text, start, url, 0) else {
            return url;
        };
        // What is left may end in the closer of emphasis opened inside that,
        // as in `~~*https://example.com*~~`.
        while let Some(last @ ('*' | '_' | '~')) = url.chars().next_back() {
            let from = url.trim_end_matches(last).len();
            match self.cut_at_closer(text, start, url, from) {
                Some((kind, shorter)) if self.opened_at[kind] > self.opened_at[first] => {
                    url = shorter;
                }
                _ => break,
            }
        }
        url
    }

    /// `url` up to the first run in it, at or after byte `from`, that closes
    /// emphasis still open, with that run's [`delimiter_index`].
    fn cut_at_closer<'a>(
        &self,
        text: &str,
        start: usize,
        url: &'a str,
        from: usize,
    ) -> Option<(usize, &'a str)> {
        let bytes = url.as_bytes();
        let mut at = from;
        while at < bytes.len() {
            let ch = bytes[at];
            if !matches!(ch, b'*' | b'_' | b'~') {
                at += 1;
                continue;
            }
            let end = at + bytes[at..].iter().take_while(|&&b| b == ch).count();
            let flank = |c: Option<char>| c.map_or(Flank::Space, char_flank);
            let before = flank(url[..at].chars().next_back());
            let after = flank(text[start + end..].chars().next());
            let needed = match ch {
                // Only the tildes that make a run ([`push_tilde_runs`]).
                b'~' => (end - at == 2 || (end - at == 4 && tildes_can_part(before, after)))
                    .then_some(2),
                _ if end == bytes.len() => Some(1),
                b'*' if end - at >= 2 => Some(2),
                _ => None,
            };
            let kind = delimiter_index(ch);
            let open = needed.is_some_and(|needed| self.open[kind] >= needed);
            if open && can_open_close(ch, before, after).1 {
                let cut = url[..at].trim_end_matches(['.', ',', ';', '!', '?']);
                return Some((kind, cut));
            }
            at = end;
        }
        None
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
            let (can_open, can_close) = run.can_open_close(text, bounds);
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
    let node_cover = outermost(&pairs, nodes.len(), |p| {
        delims[p.opener].node_index..delims[p.closer].node_index
    });
    let run_cover = outermost(&pairs, delims.len(), |p| p.opener + 1..p.closer);
    let mut judged: Vec<Judged> = delims
        .iter()
        .enumerate()
        .map(|(d, run)| Judged {
            run,
            left: remaining[d],
            inside: run_cover[d].iter().any(Option::is_some),
            doubled: false,
        })
        .collect();
    for pair in pairs.iter().filter(|pair| pair.kind != Emphasis::Em) {
        judged[pair.opener].doubled = true;
        judged[pair.closer].doubled = true;
    }
    let meant = meant_as_formatting(text, &judged).or_else(|| meant_as_italic(text, &judged));
    if let Some(meant) = meant {
        warnings::report(literal_run_warning(text, &meant));
    }

    // Write the result.  Text read as such joins its neighbours where the
    // same pairs cover both, but not where each has a pair of its own:
    // `**a**__b__` is two runs of bold text.
    let node_count = nodes.len();
    let mut out = Joined::with_capacity(node_count + delims.len());
    let mut runs = delims.iter().enumerate().peekable();
    let mut nodes = nodes.into_iter().zip(node_cover);
    for k in 0..=node_count {
        while let Some((d, run)) = runs.next_if(|(_, run)| run.node_index <= k) {
            if remaining[d] > 0 {
                let mut node = AdfNode::text(&char::from(run.ch).to_string().repeat(remaining[d]));
                let cover = run_cover[d];
                add_marks(&mut node.marks, emphasis_marks(&pairs, cover));
                out.push(node, Some(cover));
            }
        }
        let Some((mut node, cover)) = nodes.next() else {
            continue;
        };
        let mut plain = node.node_type == "text" && node.marks.is_none();
        let mut emphasis = emphasis_marks(&pairs, cover);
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
    use crate::atlassian::convert::mark_order::in_one_order;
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

    /// The cases of rust-works/jiraiya#565, which reading up to the next `~~`
    /// struck, read as GFM reads them.
    #[test]
    fn strikethrough_follows_the_flanking_rules() {
        check(&[
            ("a ~~ b ~~ c", r#""a ~~ b ~~ c"[]"#),
            ("costs ~~5 and ~~6", r#""costs ~~5 and ~~6"[]"#),
            ("**a ~~b** c~~", r#""a ~~b"[strong] " c~~"[]"#),
            ("~~a **b~~ c**", r#""a **b"[strike] " c**"[]"#),
            ("~~ a~~", r#""~~ a~~"[]"#),
            ("~~a ~~", r#""~~a ~~"[]"#),
            ("a~~(b)~~c", r#""a~~(b)~~c"[]"#),
            ("a ~~(b)~~ c", r#""a "[] "(b)"[strike] " c"[]"#),
            ("a~~b~~c", r#""a"[] "b"[strike] "c"[]"#),
            // An escape is not a space, and an escaped tilde makes no run.
            (r"~~a\ ~~", r#""a "[strike]"#),
            (r"~~a\~~ b~~", r#""a~~ b"[strike]"#),
        ]);
    }

    #[test]
    fn strikethrough_nests_with_other_syntax() {
        check(&[
            ("~~**a**~~", r#""a"[strike,strong]"#),
            ("**~~a~~**", r#""a"[strong,strike]"#),
            ("*~~a~~*", r#""a"[em,strike]"#),
            ("***~~a~~***", r#""a"[strong,em,strike]"#),
            ("~~***a***~~", r#""a"[strike,strong,em]"#),
            ("~~a *b* c~~", r#""a "[strike] "b"[strike,em] " c"[strike]"#),
            // A pair does not cross another.
            ("*a ~~b* c~~", r#""a ~~b"[em] " c~~"[]"#),
            // Struck once, however often.
            ("~~a ~~b~~ c~~", r#""a b c"[strike]"#),
            ("[~~a~~](u)", r#""a"[link,strike]"#),
            ("~~[a](u)~~", r#""a"[strike,link]"#),
            ("~~[~~a~~](u)~~", r#""a"[strike,link]"#),
            ("`~~a~~`", r#""~~a~~"[code]"#),
            ("~~a `~~` b~~", r#""a "[strike] "~~"[code] " b"[strike]"#),
            // A hard break takes no mark.
            ("~~a\\\nb~~", r#""a"[strike] "hardBreak"[] "b"[strike]"#),
        ]);
    }

    /// Only two tildes strike; four between other than spaces are two runs.
    #[test]
    fn strikethrough_takes_two_tildes() {
        check(&[
            ("~a~", r#""~a~"[]"#),
            ("x ~~~a~~~", r#""x ~~~a~~~"[]"#),
            ("x ~~~~~a~~~~~", r#""x ~~~~~a~~~~~"[]"#),
            ("~~a~~~~b~~", r#""a"[strike] "b"[strike]"#),
            // The two nested examples of the specification.
            ("~~a ~~b~~ c~~", r#""a b c"[strike]"#),
            ("~~a ~~b~~~~", r#""~~a ~~b~~~~"[]"#),
            ("~~a.~~~~(b~~", r#""a."[strike] "(b"[strike]"#),
            (r"~~a\ ~~~~b~~", r#""a "[strike] "b"[strike]"#),
            (r"~~a~~~~\ b~~", r#""a"[strike] " b"[strike]"#),
            ("~~a ~~~~b~~", r#""a ~~~~b"[strike]"#),
            ("~~a~~~~ b~~", r#""a~~~~ b"[strike]"#),
            ("x ~~~~ y", r#""x ~~~~ y"[]"#),
            ("y ~~~~x", r#""y ~~~~x"[]"#),
        ]);
    }

    /// A bare URL ends before a run that closes emphasis open before it, and
    /// is text where emphasis covers it.
    #[test]
    fn a_bare_url_ends_before_a_closing_strikethrough() {
        check(&[
            ("~~https://x.com~~", r#""https://x.com"[strike]"#),
            ("~~https://x.com~~.", r#""https://x.com"[strike] "."[]"#),
            ("~~*https://x.com*~~", r#""https://x.com"[strike,em]"#),
            (
                "**~~_https://x.com_~~**",
                r#""https://x.com"[strong,strike,em]"#,
            ),
            (
                "~~_see https://x.com_~~",
                r#""see https://x.com"[strike,em]"#,
            ),
            // Emphasis opened outside the one cut off is not closed inside it.
            (
                "_a **https://x.com/y_**",
                r#""_a "[] "https://x.com/y_"[strong]"#,
            ),
            (
                "~~https://x.com~~~~b~~",
                r#""https://x.com"[strike] "b"[strike]"#,
            ),
            // With nothing open, or where the run cannot close, it is whole.
            ("https://x.com/~~", r#""inlineCard"[]"#),
            // Four tildes with a space or nothing after them make no run.
            (
                "~~see https://x.com/~~~~ y",
                r#""~~see "[] "inlineCard"[] " y"[]"#,
            ),
            ("~~https://x.com/a~~~~", r#""~~"[] "inlineCard"[]"#),
            ("~~a https://x.com/~~b", r#""~~a "[] "inlineCard"[]"#),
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
            // As Confluence stores them, with italic outside bold, which is
            // written the other way round (rust-works/jiraiya#567).
            (&[("a", "es")], "***a***"),
            (&[("x", ""), ("a", "es")], "x***a***"),
            (&[("a", "es"), ("y", "")], "***a***y"),
            (&[("a ", "s"), ("b", "es")], "**a *b***"),
            (&[("x", ""), ("a", "es"), ("y", "")], "x***a***y"),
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
            (&[("a", "es"), ("b", "es")], "***a*_b_**"),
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
            let read = markdown_to_adf(&written).unwrap();
            assert_eq!(in_one_order(&read), in_one_order(&doc), "{md}");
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
            // Here the `**` inside the strikethrough can close the one before.
            ("**a **~~**b**~~", "~~"),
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
            "a ~~ b ~~ c",
            "about ~~5",
            "x ~~~~ y",
            "~~/a and ~~/b",
            "~~struck~~ and ~~~three~~~",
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

    /// Single delimiters left as text which look meant as italic
    /// (rust-works/jiraiya#605), among them what earlier versions wrote for
    /// italic ending or starting in a space.
    #[test]
    fn single_delimiters_which_look_meant_as_italic_warn() {
        for (md, named) in [
            ("*Note: *text", "*"),
            ("*b *a", "*"),
            ("some *very *important words", "*"),
            ("*Note:*text", "*"),
            ("*Done!*Next", "*"),
            ("*(aside)*then", "*"),
            ("*注意：*内容", "*"),
            ("请*注意：*内容", "*"),
            ("*Note: *", "*"),
            ("*Note *", "*"),
            ("*Note: * text", "*"),
            ("a * note* b", "*"),
            ("see * docs*.", "*"),
            ("(*see: *below)", "*"),
            ("*see *[docs](https://example.com)", "*"),
            ("_Note: _text", "_"),
            ("_Note:_text", "_"),
            ("a _ note_ b", "_"),
            // Inside bold, too.
            ("**a _Note: _text here**", "_"),
        ] {
            let warned = warned(md);
            let start = format!("Left `{named}` as text in `");
            assert_eq!(warned.len(), 1, "{md}: {warned:?} {}", spans(md));
            assert!(warned[0].starts_with(&start), "{md}: {warned:?}");
            assert!(
                warned[0].contains("so move those outside")
                    && warned[0].contains(&format!("write `\\{named}` or use a code span")),
                "{md}: {warned:?}"
            );
        }
    }

    /// Single asterisks and underscores of ordinary text.
    #[test]
    fn ordinary_single_delimiters_do_not_warn() {
        for md in [
            "a * b * c",
            "x = a * b * (c + d)",
            "5 * 3 = 15 and 2 * 2 = 4",
            "*.md and *.rs files",
            "rm *.log *.tmp",
            "match *_test.go or *_spec.rb",
            "src/* and docs/*",
            "/* a comment */",
            "log_* and metric_*",
            "pass *args and *kwargs",
            "pass *args or *kwargs",
            "int *a, *b;",
            "x = *p + *q",
            "return *this; // *that",
            "call _init and _exit",
            "the _id field then _key",
            "snake_case_name and other_name_",
            "price* and tax* apply",
            "Prices* may vary. *Terms apply",
            "* required",
            "a single *stray",
            "a single stray* mark",
            "SELECT * FROM t WHERE a = b*c",
            "Fields marked * are required, such as Name* and Email*.",
            "Use * as a wildcard, as in foo*.",
            "Multiply with * or match a prefix with log*.",
            "The _ placeholder replaces name_ here",
            "価格*1。*2",
            "Model A *1 B *2",
            "a*b and c*d",
            "f(*x) = g(y*)",
            "*italic* and _italic_",
            r"\*Note: \*text",
            r"*Note:\ *text",
            "`*Note: *text`",
        ] {
            assert_eq!(warned(md), Vec::<String>::new(), "{md}");
        }
    }

    /// The warning for a single run quotes it and gives its escape, which
    /// keeps the text.
    #[test]
    fn escaping_a_single_run_keeps_the_text() {
        assert_eq!(
            warned("*Note: *text"),
            [
                r"Left `*` as text in `*Note: *text`, where it pairs with nothing, which a space or punctuation just inside it can cause, so move those outside; read the page again if an earlier version saved this file, or, if the `*` is meant as text, write `\*` or use a code span"
            ]
        );
        for (md, escaped) in [("*Note: *text", r"\*Note: \*text"), ("*b *a", r"\*b \*a")] {
            assert_eq!(spans(escaped), spans(md), "{md}");
            assert_eq!(warned(escaped), Vec::<String>::new(), "{escaped}");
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

    /// Tildes left as text are warned of as asterisks are
    /// (rust-works/jiraiya#565).
    #[test]
    fn tildes_left_as_text_are_warned_of() {
        for (md, named) in [
            ("costs ~~5 and ~~6", "~~"),
            // What earlier versions wrote for struck text ending in a space.
            ("~~Note: ~~text", "~~"),
            ("~~a ~~~~ b~~", "~~~~"),
        ] {
            let warnings = warned(md);
            assert_eq!(warnings.len(), 1, "{md}: {warnings:?}");
            assert!(
                warnings[0].starts_with(&format!("Left `{named}` as text in ")),
                "{md}: {warnings:?}"
            );
        }
        let meeting = warned("~~a ~~~~ b~~");
        assert!(
            meeting[0].contains("where strikethrough meets other formatting")
                && meeting[0].contains(r"write `\~\~\~\~`"),
            "{meeting:?}"
        );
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
                    kind: Emphasis::Em
                },
                Pair {
                    opener: 0,
                    closer: 2,
                    kind: Emphasis::Strong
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
                kind: Emphasis::Em
            }]
        );
        assert_eq!(remaining, [0, 2, 0]);
    }
}
