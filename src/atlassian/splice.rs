//! Writes an edited ADF document back into the JFM it was read from, leaving
//! the source of everything that did not change byte for byte.
//!
//! Blocks are matched by what they parse to. A changed block is rewritten as
//! narrowly as can be shown to work: its children are spliced, or the change
//! between the two renderings is merged into the source, or the block is
//! rendered anew. The result is parsed and compared with the wanted ADF, so a
//! wrong guess costs source fidelity, never content.

use std::ops::Range;

use anyhow::{Context, Result};
use similar::{capture_diff_slices, Algorithm, DiffOp};

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::convert::{
    adf_to_markdown, find_container_end, markdown_to_adf, markdown_to_adf_spanned,
};
use crate::atlassian::directive::try_parse_container_open;
use crate::atlassian::document::{declares_jfm_frontmatter, markdown_body};

/// What [`splice`] did.
#[derive(Debug, Default)]
pub struct Spliced {
    /// The new document.
    pub jfm: String,
    /// Blocks rewritten by merging the change into their source.
    pub merged: usize,
    /// Blocks rendered anew.
    pub rendered: usize,
    /// Blocks inserted or deleted.
    pub added_or_removed: usize,
    /// Whether the whole body had to be rendered anew.
    pub full_rewrite: bool,
    /// Whether the new document reads as something other than the edited ADF,
    /// because JFM cannot say it exactly.
    pub lossy: bool,
}

impl Spliced {
    /// Counts what `other` counted too.
    fn add(&mut self, other: &Self) {
        self.merged += other.merged;
        self.rendered += other.rendered;
        self.added_or_removed += other.added_or_removed;
    }

    /// One line on what was rewritten.
    #[must_use]
    pub fn report(&self) -> String {
        format!(
            "merged={} rendered={} added_or_removed={} full_rewrite={} lossy={}",
            self.merged, self.rendered, self.added_or_removed, self.full_rewrite, self.lossy
        )
    }
}

fn key(node: &AdfNode) -> String {
    serde_json::to_value(node).map_or_else(|_| String::new(), |v| v.to_string())
}

fn keys(nodes: &[AdfNode]) -> Vec<String> {
    nodes.iter().map(key).collect()
}

fn render(nodes: &[AdfNode]) -> Result<String> {
    let mut doc = AdfDocument::new();
    doc.content = nodes.to_vec();
    adf_to_markdown(&doc)
}

fn says(jfm: &str, nodes: &[AdfNode]) -> bool {
    markdown_to_adf(jfm).is_ok_and(|doc| keys(&doc.content) == keys(nodes))
}

/// Splices `edited` into `original`.
///
/// Reading the result gives the content of `edited`, as far as JFM can say it
/// ([`Spliced::lossy`] says when it cannot). The frontmatter is kept as it is,
/// and when `edited` is what `original` already says, so is every byte.
///
/// # Errors
///
/// Fails when either document cannot be converted.
pub fn splice(original: &str, edited: &AdfDocument) -> Result<Spliced> {
    let body = markdown_body(original)?;
    let prefix = original
        .strip_suffix(body.as_str())
        .context("the body is not the end of the document")?;
    let old = keys(&markdown_to_adf(&body)?.content);
    if old == keys(&edited.content) {
        return Ok(Spliced {
            jfm: original.to_string(),
            ..Spliced::default()
        });
    }
    // Compare what JFM can say, not how the editor spelled the ADF.
    let canonical = adf_to_markdown(edited)?;
    let mut wanted = markdown_to_adf(&canonical)?.content;
    // A block the source already says stays as it is, even one that would not
    // survive being rendered and read again.
    if wanted.len() == edited.content.len() {
        for (w, e) in wanted.iter_mut().zip(&edited.content) {
            if old.contains(&key(e)) {
                w.clone_from(e);
            }
        }
    }
    let eol = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut stats = Spliced::default();
    let new_body = splice_blocks(&body, &wanted, eol, &mut stats)?;
    stats.jfm = join(prefix, new_body, eol);
    // Read the whole document back.
    if !markdown_body(&stats.jfm).is_ok_and(|body| says(&body, &wanted)) {
        stats.full_rewrite = true;
        // The blank lines under the frontmatter stay.
        let lead: String = lines(&body)
            .into_iter()
            .take_while(|line| line.trim().is_empty())
            .collect();
        let mut next = render(&wanted)?;
        if !says(&next, &wanted) {
            next.clone_from(&canonical);
        }
        stats.jfm = join(prefix, format!("{lead}{}", fit(&next, &body, eol)), eol);
    }
    let read = markdown_to_adf(&markdown_body(&stats.jfm)?)?;
    stats.lossy = keys(&read.content) != keys(&edited.content);
    Ok(stats)
}

/// The document made of `prefix`, the frontmatter, and `body`.
fn join(prefix: &str, mut body: String, eol: &str) -> String {
    // A rule that comes to be first must not be taken to open frontmatter.
    if !declares_jfm_frontmatter(prefix) && declares_jfm_frontmatter(&body) {
        body = body.replacen("---", "***", 1);
    }
    // The frontmatter's closing line may have had no ending of its own.
    let gap = if declares_jfm_frontmatter(prefix) && !prefix.ends_with('\n') && !body.is_empty() {
        eol
    } else {
        ""
    };
    format!("{prefix}{gap}{body}")
}

/// The lines of `text`, each with its ending.
fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// `jfm` with its lines ended by `eol`, the last one included only if
/// `like`'s is.
fn fit(jfm: &str, like: &str, eol: &str) -> String {
    let mut out = jfm.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    if like.ends_with('\n') {
        out.push('\n');
    }
    if eol != "\n" {
        out = out.replace('\n', eol);
    }
    out
}

/// Blocks of the old source to be written anew, and the blocks to write there.
#[derive(Clone)]
struct Hunk {
    old: Range<usize>,
    new: Range<usize>,
}

/// The maximal runs of changed blocks, each parted from the next by at least
/// one block that did not change.
fn hunks(old: &[String], new: &[String]) -> Vec<Hunk> {
    let mut out: Vec<Hunk> = Vec::new();
    let mut touching = false;
    for op in capture_diff_slices(Algorithm::Patience, old, new) {
        if matches!(op, DiffOp::Equal { .. }) {
            touching = false;
            continue;
        }
        let (old, new) = (op.old_range(), op.new_range());
        match out.last_mut() {
            Some(last) if touching => (last.old.end, last.new.end) = (old.end, new.end),
            _ => out.push(Hunk { old, new }),
        }
        touching = true;
    }
    out
}

/// A run of blocks and the lines it is written in.
struct Source<'a> {
    lines: Vec<&'a str>,
    old: Vec<(Range<usize>, AdfNode)>,
    eol: &'a str,
}

impl Source<'_> {
    fn joined(&self, lines: Range<usize>) -> String {
        self.lines[lines].concat()
    }

    /// The lines that writing `hunk` replaces.
    fn replaced(&self, hunk: &Hunk) -> Range<usize> {
        let (old, at) = (&self.old, &hunk.old);
        if at.is_empty() {
            let line = old.get(at.start).map_or_else(
                || old.last().map_or(self.lines.len(), |(r, _)| r.end),
                |(r, _)| r.start,
            );
            return line..line;
        }
        let mut lines = old[at.start].0.start..old[at.end - 1].0.end;
        // Deleted blocks take the blank lines on one side with them.
        if hunk.new.is_empty() {
            if let Some((next, _)) = old.get(at.end) {
                lines.end = next.start;
            } else if at.start > 0 {
                lines.start = old[at.start - 1].0.end;
            }
        }
        lines
    }

    /// The first way to write `hunk`: each block spliced where one takes the
    /// place of another, so that what lies between them stays.
    fn spliced(&self, hunk: &Hunk, new: &[AdfNode], stats: &mut Spliced) -> Result<String> {
        let lines = self.replaced(hunk);
        let (removed, added) = (hunk.old.len(), hunk.new.len());
        let new = &new[hunk.new.clone()];
        if removed == 0 {
            stats.added_or_removed += added;
            let next = fit(&render(new)?, "\n", self.eol);
            let at = lines.start;
            return Ok(if hunk.old.start < self.old.len() {
                format!("{next}{}", self.eol)
            } else if at == 0 {
                next
            } else if self.lines[at - 1].ends_with('\n') {
                format!("{}{next}", self.eol)
            } else {
                format!("{}{}{next}", self.eol, self.eol)
            });
        }
        if added == 0 {
            stats.added_or_removed += removed;
            return Ok(String::new());
        }
        if removed != added {
            stats.rendered += added;
            return Ok(fit(&render(new)?, &self.joined(lines), self.eol));
        }
        let mut out = String::new();
        let mut at = lines.start;
        for (i, want) in hunk.old.clone().zip(new) {
            let (range, node) = &self.old[i];
            out.push_str(&self.joined(at..range.start));
            let block = self.joined(range.clone());
            out.push_str(&splice_node(&block, node, want, self.eol, stats)?);
            at = range.end;
        }
        Ok(out)
    }

    /// `text`, put in place of `lines`, with a blank line wherever it would
    /// otherwise touch what is around it.
    fn apart(&self, lines: &Range<usize>, text: &str) -> String {
        let blank = |line: &&str| line.trim().is_empty();
        let before = lines.start == 0 || blank(&self.lines[lines.start - 1]);
        let after = self.lines.get(lines.end).is_none_or(blank);
        let mut out = text.to_string();
        if text.is_empty() {
            if !before && !after {
                out.push_str(self.eol);
            }
            return out;
        }
        if !before && !text.starts_with(self.eol) {
            out.insert_str(0, self.eol);
        }
        if !after
            && !text
                .split_inclusive('\n')
                .next_back()
                .is_some_and(|l| blank(&l))
        {
            out.push_str(self.eol);
        }
        out
    }

    /// Whether `text`, put in place of `lines`, reads as it should between
    /// the unchanged block on either side of it.
    fn reads(&self, hunk: &Hunk, lines: &Range<usize>, text: &str, new: &[AdfNode]) -> bool {
        let from = match hunk.old.start {
            0 => 0,
            i => self.old[i - 1].0.start,
        };
        let to = self
            .old
            .get(hunk.old.end)
            .map_or(self.lines.len(), |(r, _)| r.end);
        let window = format!(
            "{}{text}{}",
            self.joined(from..lines.start),
            self.joined(lines.end..to)
        );
        let want = hunk.new.start.saturating_sub(1)..(hunk.new.end + 1).min(new.len());
        says(&window, &new[want])
    }
}

/// Splices `new` into `text`, a run of blocks, ending new lines with `eol`.
///
/// Each run of changed blocks is written by itself. One that does not read as
/// it should beside its neighbours (two lists join, say) takes them in, one
/// more on each side, and then more, until it does.
fn splice_blocks(text: &str, new: &[AdfNode], eol: &str, stats: &mut Spliced) -> Result<String> {
    let (doc, spans) = markdown_to_adf_spanned(text)?;
    let source = Source {
        lines: lines(text),
        old: spans.into_iter().zip(doc.content).collect(),
        eol,
    };
    let old_keys: Vec<String> = source.old.iter().map(|(_, n)| key(n)).collect();
    let mut pending = hunks(&old_keys, &keys(new));
    pending.reverse();
    let mut done: Vec<(Hunk, Range<usize>, String)> = Vec::new();
    'hunks: while let Some(hunk) = pending.pop() {
        let (mut width, mut last) = (0, None);
        loop {
            let before = width.min(hunk.old.start).min(hunk.new.start);
            let after = width
                .min(source.old.len() - hunk.old.end)
                .min(new.len() - hunk.new.end);
            let wide = Hunk {
                old: hunk.old.start - before..hunk.old.end + after,
                new: hunk.new.start - before..hunk.new.end + after,
            };
            // A hunk that reaches another becomes one with it.
            if let Some((prev, ..)) = done.last() {
                if width > 0 && wide.old.start <= prev.old.end {
                    let (prev_old, prev_new) = (prev.old.start, prev.new.start);
                    done.pop();
                    pending.push(Hunk {
                        old: prev_old..hunk.old.end,
                        new: prev_new..hunk.new.end,
                    });
                    continue 'hunks;
                }
            }
            if let Some(next) = pending.last() {
                if width > 0 && wide.old.end >= next.old.start {
                    let (old_end, new_end) = (next.old.end, next.new.end);
                    pending.pop();
                    pending.push(Hunk {
                        old: hunk.old.start..old_end,
                        new: hunk.new.start..new_end,
                    });
                    continue 'hunks;
                }
            }
            let lines = source.replaced(&wide);
            let rendered = fit(
                &render(&new[wide.new.clone()])?,
                &source.joined(lines.clone()),
                eol,
            );
            let mut candidates = Vec::new();
            if width == 0 {
                let mut tried = Spliced::default();
                candidates.push((source.spliced(&wide, new, &mut tried)?, tried));
            }
            if !wide.old.is_empty() && !wide.new.is_empty() {
                let tried = Spliced {
                    rendered: wide.new.len(),
                    ..Spliced::default()
                };
                candidates.push((rendered, tried));
            }
            let found = candidates.iter().find_map(|(text, tried)| {
                [text.clone(), source.apart(&lines, text)]
                    .into_iter()
                    .find(|text| source.reads(&wide, &lines, text, new))
                    .map(|text| (text, tried))
            });
            if let Some((text, tried)) = found {
                stats.add(tried);
                done.push((wide, lines, text));
                break;
            }
            // As wide as it can be: the caller reads the whole and judges.
            let widest = (wide.old.clone(), wide.new.clone());
            if last.as_ref() == Some(&widest) {
                if let Some((text, tried)) = candidates.pop() {
                    stats.add(&tried);
                    done.push((wide, lines, text));
                }
                break;
            }
            last = Some(widest);
            width = (width * 2).max(1);
        }
    }
    let mut out = String::new();
    let mut at = 0;
    for (_, lines, next) in done {
        out.push_str(&source.joined(at..lines.start));
        out.push_str(&next);
        at = lines.end;
    }
    out.push_str(&source.joined(at..source.lines.len()));
    Ok(out)
}

/// The new source of one block.
fn splice_node(
    block: &str,
    old: &AdfNode,
    new: &AdfNode,
    eol: &str,
    stats: &mut Spliced,
) -> Result<String> {
    let want = std::slice::from_ref(new);
    let before = (stats.merged, stats.rendered, stats.added_or_removed);
    if let Some(out) = splice_children(block, old, new, eol, stats)? {
        if says(&out, want) {
            return Ok(out);
        }
    }
    (stats.merged, stats.rendered, stats.added_or_removed) = before;
    let base = render(std::slice::from_ref(old))?;
    let theirs = render(want)?;
    let eol_free = block.replace("\r\n", "\n");
    let trim = |s: &str| s.trim_end_matches('\n').to_string();
    let (base, ours, theirs) = (trim(&base), trim(&eol_free), trim(&theirs));
    // Write list markers as the source does.
    let (marked_base, marked_theirs) = match bullet(&ours) {
        Some(mark) => (restyle(&base, mark), restyle(&theirs, mark)),
        None => (base, theirs.clone()),
    };
    // A source that wraps its lines keeps wrapping them where that reads the
    // same: the renderer writes a newline in text as `\n`.
    let wraps = ours.contains('\n');
    // First taking a line's indentation as part of its line break, so that it
    // stays when what follows changes.
    for (unwrap, glue) in [(true, true), (true, false), (false, true), (false, false)] {
        if unwrap && !wraps {
            continue;
        }
        let merged = merge(&marked_base, &ours, &marked_theirs, unwrap, glue);
        let merged = fit(&merged, block, eol);
        if says(&merged, want) {
            stats.merged += 1;
            return Ok(merged);
        }
    }
    stats.rendered += 1;
    let unwrapped = fit(&merge("", "", &theirs, true, false), block, eol);
    if wraps && says(&unwrapped, want) {
        return Ok(unwrapped);
    }
    Ok(fit(&theirs, block, eol))
}

/// The `*` or `+` that `source` writes its bullets with, if it does.
fn bullet(source: &str) -> Option<char> {
    source.lines().find_map(|line| {
        let mut chars = line.trim_start().chars();
        match (chars.next(), chars.next()) {
            (Some(mark @ ('*' | '+')), Some(' ')) => Some(mark),
            _ => None,
        }
    })
}

/// `rendered`, with `mark` for the `-` of each bullet.
fn restyle(rendered: &str, mark: char) -> String {
    let lines: Vec<String> = rendered
        .split('\n')
        .map(|line| {
            let text = line.trim_start();
            let indent = &line[..line.len() - text.len()];
            text.strip_prefix("- ")
                .map_or_else(|| line.to_string(), |rest| format!("{indent}{mark} {rest}"))
        })
        .collect();
    lines.join("\n")
}

/// What a line that carries on from `line` starts with: its quote markers, and
/// blanks as wide as its indentation and list marker.
fn continuation(line: &str) -> String {
    let text = line.trim_start_matches([' ', '\t', '>']);
    let mut out = line[..line.len() - text.len()].to_string();
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let width = if digits > 0 && text[digits..].starts_with(". ") {
        digits + 2
    } else if ["- ", "* ", "+ "].iter().any(|m| text.starts_with(m)) {
        2
    } else {
        0
    };
    out.push_str(&" ".repeat(width));
    out
}

/// Splices inside a directive whose own line is unchanged. `None` when the
/// block is not written that way.
fn splice_children(
    block: &str,
    old: &AdfNode,
    new: &AdfNode,
    eol: &str,
    stats: &mut Spliced,
) -> Result<Option<String>> {
    if old.node_type != new.node_type || old.attrs != new.attrs || old.marks != new.marks {
        return Ok(None);
    }
    let src = lines(block);
    let bare: Vec<&str> = src
        .iter()
        .map(|l| l.trim_end_matches(['\n', '\r']))
        .collect();
    let Some((_, colons)) = bare.first().and_then(|l| try_parse_container_open(l)) else {
        return Ok(None);
    };
    let Some(close) = find_container_end(&bare, 1, colons) else {
        return Ok(None);
    };
    let inner = src[1..close].concat();
    let (Some(old_kids), Some(new_kids)) = (&old.content, &new.content) else {
        return Ok(None);
    };
    let next = match old.node_type.as_str() {
        // Its children are ordinary blocks.
        "panel" | "expand" | "nestedExpand" | "bodiedExtension" | "layoutColumn" | "tableCell"
        | "tableHeader" => splice_blocks(&inner, new_kids, eol, stats)?,
        // Its children are directives of their own.
        "layoutSection" | "table" | "tableRow" => {
            if old_kids.len() != new_kids.len() {
                return Ok(None);
            }
            let mut out = String::new();
            let mut at = 1;
            for (o, n) in old_kids.iter().zip(new_kids) {
                let Some(start) =
                    (at..close).find(|&i| try_parse_container_open(bare[i]).is_some())
                else {
                    return Ok(None);
                };
                let colons = try_parse_container_open(bare[start]).map_or(3, |(_, c)| c);
                let Some(end) = find_container_end(&bare[..close], start + 1, colons) else {
                    return Ok(None);
                };
                out.push_str(&src[at..start].concat());
                let child = src[start..=end].concat();
                if key(o) == key(n) {
                    out.push_str(&child);
                } else if let Some(next) = splice_children(&child, o, n, eol, stats)? {
                    out.push_str(&next);
                } else {
                    return Ok(None);
                }
                at = end + 1;
            }
            out.push_str(&src[at..close].concat());
            out
        }
        _ => return Ok(None),
    };
    // The close fence needs its own line.
    let gap = if next.is_empty() || next.ends_with('\n') {
        ""
    } else {
        eol
    };
    Ok(Some(format!(
        "{}{next}{gap}{}",
        src[0],
        src[close..].concat()
    )))
}

/// Words, runs of blanks, escapes, and single other characters. With `glue`, a
/// line break takes the indentation and quote markers after it.
fn tokens(text: &str, glue: bool) -> Vec<&str> {
    let class = |c: char| match c {
        c if c.is_alphanumeric() => 1,
        ' ' | '\t' => 2,
        _ => 0,
    };
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let mut end = start + c.len_utf8();
        if c == '\\' {
            // `\n` must not become part of the word after it.
            if let Some((i, next)) = chars.next_if(|&(_, n)| n == 'n' || n == '\\') {
                end = i + next.len_utf8();
            }
        } else if c == '\n' && glue {
            while let Some((i, next)) = chars.next_if(|&(_, n)| matches!(n, ' ' | '\t' | '>')) {
                end = i + next.len_utf8();
            }
        } else if class(c) != 0 {
            while let Some((i, next)) = chars.next_if(|&(_, n)| class(n) == class(c)) {
                end = i + next.len_utf8();
            }
        }
        out.push(&text[start..end]);
    }
    out
}

/// Three-way merge of tokens: what `theirs` changed from `base`, made in
/// `ours`. Where both changed, `theirs` wins. A line break and the `\n` escape
/// count as the same token; `unwrap` writes the escapes `theirs` adds as line
/// breaks. `glue` is as for [`tokens`].
fn merge(base: &str, ours: &str, theirs: &str, unwrap: bool, glue: bool) -> String {
    let same = |t: &&str| {
        if *t == "\\n" || t.starts_with('\n') {
            "\n"
        } else {
            *t
        }
        .to_string()
    };
    let (b, o, t) = (tokens(base, glue), tokens(ours, glue), tokens(theirs, glue));
    let keys = |v: &[&str]| v.iter().map(same).collect::<Vec<_>>();
    let (bk, ok, tk) = (keys(&b), keys(&o), keys(&t));
    // What each side changed: ranges of `base`, and what is there instead.
    let changes = |other: &[String]| {
        capture_diff_slices(Algorithm::Myers, &bk, other)
            .into_iter()
            .filter(|op| !matches!(op, DiffOp::Equal { .. }))
            .map(|op| (op.old_range(), op.new_range()))
            .collect::<Vec<_>>()
    };
    let theirs_changes = changes(&tk);
    // For each token of `base`, where it is in `ours`, if it is kept.
    let mut in_ours = vec![None; b.len()];
    for op in capture_diff_slices(Algorithm::Myers, &bk, &ok) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for i in 0..len {
                in_ours[old_index + i] = Some(new_index + i);
            }
        }
    }
    let overlaps = |a: &Range<usize>, b: &Range<usize>| {
        a.start == b.start || (a.start < b.end && b.start < a.end)
    };
    let mut all: Vec<(Range<usize>, Range<usize>, bool)> = changes(&ok)
        .into_iter()
        .filter(|(at, _)| !theirs_changes.iter().any(|(their, _)| overlaps(at, their)))
        .map(|(at, with)| (at, with, false))
        .collect();
    all.extend(
        theirs_changes
            .iter()
            .map(|(at, with)| (at.clone(), with.clone(), true)),
    );
    all.sort_by_key(|(at, ..)| (at.start, at.end));
    // Nothing changes at the end, to write what follows the last change.
    all.push((b.len()..b.len(), 0..0, false));
    let mut out = String::new();
    let mut done = 0;
    for (at, with, is_theirs) in all {
        for i in done..at.start {
            out.push_str(in_ours[i].map_or(b[i], |j| o[j]));
        }
        done = done.max(at.end);
        if !is_theirs {
            out.extend(o[with].iter().copied());
            continue;
        }
        for &token in &t[with] {
            if unwrap && token == "\\n" {
                let next = continuation(out.rsplit('\n').next().unwrap_or_default());
                out.push('\n');
                out.push_str(&next);
            } else {
                out.push_str(token);
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn read(jfm: &str) -> Value {
        let body = markdown_body(jfm).unwrap();
        serde_json::to_value(markdown_to_adf(&body).unwrap()).unwrap()
    }

    fn doc(value: Value) -> AdfDocument {
        serde_json::from_value(value).unwrap()
    }

    /// Splices `original`, edited by `edit`, and checks that the result reads
    /// as the edited document.
    fn edit(original: &str, edit: impl FnOnce(&mut Value)) -> Spliced {
        let mut value = read(original);
        edit(&mut value);
        let spliced = splice(original, &doc(value.clone())).unwrap();
        if !spliced.lossy {
            assert_eq!(
                read(&spliced.jfm),
                value,
                "{original:?} -> {:?}",
                spliced.jfm
            );
        }
        spliced
    }

    fn replace(original: &str, old: &str, new: &str) -> Spliced {
        fn walk(value: &mut Value, old: &str, new: &str) -> bool {
            match value {
                Value::Object(map) => {
                    if let Some(Value::String(text)) = map.get_mut("text") {
                        if text.contains(old) {
                            *text = text.replacen(old, new, 1);
                            return true;
                        }
                    }
                    map.values_mut().any(|v| walk(v, old, new))
                }
                Value::Array(items) => items.iter_mut().any(|v| walk(v, old, new)),
                _ => false,
            }
        }
        edit(original, |v| assert!(walk(v, old, new), "no {old:?}"))
    }

    fn paragraph(text: &str) -> Value {
        json!({"type": "paragraph", "content": [{"type": "text", "text": text}]})
    }

    fn blocks(value: &mut Value) -> &mut Vec<Value> {
        value["content"].as_array_mut().unwrap()
    }

    const PAGE: &str = "---\ntype: confluence\ntitle: T\n---\n\n\
# Title\n{localId=h1}\n\n\
Alpha beta\ngamma delta.\n\n\
* one two\n  three four\n* five\n\n\
> six seven\n> eight\n\n\
:::panel{type=info}\nin a\npanel\n:::\n\n\
::::table\n:::tr\n:::th\nhead\n:::\n:::\n:::tr\n:::td\ncell\n:::\n:::\n::::\n\n\
|a|b|\n|---|---|\n|nine|ten|\n\n\
```rust\nfn main() {}\n\n```\n\n\
1. first\n{list=separate}\n\n1. again\n\n\
Hello\n{align=center}\n\n\n\
---\n\n\
:::expand{title=\"More\"}\nhidden\n:::\n";

    #[test]
    fn no_edit_changes_no_byte() {
        let crlf = PAGE.replace('\n', "\r\n");
        let bom = format!("\u{feff}{PAGE}");
        for original in [
            PAGE,
            &crlf,
            &bom,
            "",
            "\n\n",
            "text",
            "---\n\nx\n",
            "a\n\n\n",
        ] {
            let spliced = edit(original, |_| {});
            assert_eq!(spliced.jfm, original);
            assert!(!spliced.lossy);
        }
    }

    #[test]
    fn an_edit_changes_only_what_was_edited() {
        for (old, new) in [
            ("Title", "Heading"),
            ("delta", "DELTA"),
            ("four", "FOUR"),
            ("three", "THREE"),
            ("five", "FIVE"),
            ("eight", "EIGHT"),
            ("in a", "IN A"),
            ("cell", "CELL"),
            ("nine", "NINE"),
            ("main", "other"),
            ("again", "AGAIN"),
            ("Hello", "Hi"),
            ("hidden", "shown"),
        ] {
            let spliced = replace(PAGE, old, new);
            assert_eq!(spliced.jfm, PAGE.replacen(old, new, 1), "{old}");
            assert!(!spliced.full_rewrite && !spliced.lossy, "{old}");
        }
    }

    #[test]
    fn crlf_endings_are_kept() {
        let original = PAGE.replace('\n', "\r\n");
        let spliced = replace(&original, "four", "FOUR");
        assert_eq!(spliced.jfm, original.replacen("four", "FOUR", 1));
    }

    #[test]
    fn a_list_item_written_on_adjacent_lines_stays_so() {
        // Each indented line is a paragraph of the item.
        for original in [
            "- one two\n  three four\n",
            "- [ ] one two\n  three four\n",
            "1. one two\n   three four\n",
            "- a\n  - one two\n    three four\n",
        ] {
            let spliced = replace(original, "three", "3");
            assert_eq!(spliced.jfm, original.replace("three", "3"));
        }
    }

    #[test]
    fn a_wrapped_line_that_is_rewritten_keeps_its_quote_and_indent() {
        assert_eq!(continuation("> - [ ] a"), ">   ");
        assert_eq!(continuation("  12. a"), "      ");
        assert_eq!(continuation("plain"), "");
    }

    #[test]
    fn a_new_item_takes_the_bullet_of_its_list() {
        let spliced = edit("* one\n* two\n", |v| {
            let items = v["content"][0]["content"].as_array_mut().unwrap();
            items.insert(
                1,
                json!({"type": "listItem", "content": [paragraph("mid")]}),
            );
        });
        assert_eq!(spliced.jfm, "* one\n* mid\n* two\n");
    }

    #[test]
    fn a_rule_that_comes_first_is_not_taken_for_frontmatter() {
        let original = "x\n\n---\n\ntype: jira\n\n---\n";
        let spliced = edit(original, |v| {
            blocks(v).remove(0);
        });
        assert_eq!(spliced.jfm, "***\n\ntype: jira\n\n---\n");
        assert!(!spliced.full_rewrite);
    }

    #[test]
    fn frontmatter_with_no_body_gets_a_line_of_its_own() {
        let original = "---\ntype: jira\n---";
        let spliced = edit(original, |v| {
            v["content"] = json!([paragraph("new")]);
        });
        assert_eq!(spliced.jfm, "---\ntype: jira\n---\nnew\n");
    }

    #[test]
    fn inserted_and_deleted_blocks_leave_the_rest_alone() {
        let original = "one\ntwo\n\nthree\n";
        let inserted = edit(original, |v| blocks(v).insert(1, paragraph("new")));
        assert_eq!(inserted.jfm, "one\ntwo\n\nnew\n\nthree\n");
        let appended = edit(original, |v| blocks(v).push(paragraph("new")));
        assert_eq!(appended.jfm, "one\ntwo\n\nthree\n\nnew\n");
        let deleted = edit(original, |v| {
            blocks(v).pop();
        });
        assert_eq!(deleted.jfm, "one\ntwo\n");
    }

    #[test]
    fn an_insert_and_a_change_apart_leave_what_is_between_alone() {
        let original = "__a__\n# H\n\n__keep__\n\nlast\n";
        let spliced = edit(original, |v| {
            blocks(v).insert(1, paragraph("new"));
            blocks(v)[4]["content"][0]["text"] = json!("LAST");
        });
        assert_eq!(spliced.jfm, "__a__\n\nnew\n\n# H\n\n__keep__\n\nLAST\n");
        assert_eq!(spliced.rendered, 0);
    }

    #[test]
    fn a_blank_line_parts_what_an_edit_brings_together() {
        let original = "<https://e.com>\n# h\nwrapped\nline\n";
        let deleted = edit(original, |v| {
            blocks(v).remove(1);
        });
        assert_eq!(deleted.jfm, "<https://e.com>\n\nwrapped\nline\n");
        assert_eq!(deleted.rendered, 0);

        let inserted = edit("a\n# H\nb\n", |v| blocks(v).insert(1, paragraph("new")));
        assert_eq!(inserted.jfm, "a\n\nnew\n\n# H\nb\n");
        assert_eq!(inserted.rendered, 0);
    }

    #[test]
    fn new_lines_end_as_those_of_the_whole_file_do() {
        let filled = edit("one\r\n\r\n:::panel{type=info}\r\n:::\r\n", |v| {
            blocks(v)[1]["content"] = json!([paragraph("x")]);
        });
        assert_eq!(filled.jfm, "one\r\n\r\n:::panel{type=info}\r\nx\r\n:::\r\n");

        let listed = edit("a\r\n\r\nb", |v| {
            let item = |text| json!({"type": "listItem", "content": [paragraph(text)]});
            blocks(v)[1] = json!({"type": "bulletList", "content": [item("c"), item("d")]});
        });
        assert_eq!(listed.jfm, "a\r\n\r\n- c\r\n- d");
    }

    #[test]
    fn lists_that_come_to_touch_stay_apart() {
        let spliced = edit("- a\n\ntext\n\n- b\n", |v| {
            blocks(v).remove(1);
        });
        assert_eq!(spliced.jfm, "- a\n{list=separate}\n\n- b\n");
    }

    #[test]
    fn what_jfm_cannot_say_is_reported() {
        // Two texts alike in their marks are one text in JFM.
        let spliced = edit("one\n", |v| {
            v["content"][0]["content"] =
                json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]);
        });
        assert_eq!(spliced.jfm, "ab\n");
        assert!(spliced.lossy);
        assert!(spliced.report().contains("lossy=true"));
    }

    /// Every edit of the kinds below, made at every place in a document that
    /// takes it, is read back as made.
    #[test]
    fn every_mutation_reads_back() {
        fn paths(value: &Value, path: &str, out: &mut Vec<String>) {
            out.push(path.to_string());
            for (i, child) in value["content"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                paths(child, &format!("{path}/content/{i}"), out);
            }
        }
        let original = read(PAGE);
        let mut all = Vec::new();
        paths(&original, "", &mut all);
        let mut mutants: Vec<Value> = Vec::new();
        for path in &all {
            let node = original.pointer(path).unwrap();
            let mut with = |f: &dyn Fn(&mut Value)| {
                let mut next = original.clone();
                f(next.pointer_mut(path).unwrap());
                mutants.push(next);
            };
            match node["type"].as_str() {
                Some("text") => {
                    with(&|n| n["text"] = json!(format!("{}X", n["text"].as_str().unwrap())));
                    with(&|n| n["text"] = json!(format!("new {}", n["text"].as_str().unwrap())));
                    with(&|n| n["marks"] = json!([{"type": "strong"}]));
                }
                Some("bulletList" | "orderedList") => with(&|n| {
                    let items = n["content"].as_array_mut().unwrap();
                    items.push(json!({"type": "listItem", "content": [paragraph("item")]}));
                }),
                _ => {}
            }
        }
        let count = original["content"].as_array().unwrap().len();
        for i in 0..=count {
            let mut next = original.clone();
            blocks(&mut next).insert(i, paragraph("Inserted."));
            mutants.push(next);
        }
        for i in 0..count {
            let mut next = original.clone();
            blocks(&mut next).remove(i);
            mutants.push(next);
            let mut next = original.clone();
            let copy = blocks(&mut next)[i].clone();
            blocks(&mut next).insert(i, copy);
            mutants.push(next);
            let mut next = original.clone();
            blocks(&mut next).swap(i, (i + 1) % count);
            mutants.push(next);
        }
        for value in mutants {
            let spliced = splice(PAGE, &doc(value.clone())).unwrap();
            // What a whole render of the edit reads as is what JFM can say.
            let rendered = adf_to_markdown(&doc(value.clone())).unwrap();
            assert_eq!(read(&spliced.jfm), read(&rendered), "{:?}", spliced.jfm);
            assert_eq!(spliced.lossy, read(&rendered) != value, "{:?}", spliced.jfm);
            assert!(spliced.jfm.starts_with("---\ntype: confluence\n"));
            assert!(!spliced.full_rewrite, "{:?}", spliced.jfm);
        }
    }
}
