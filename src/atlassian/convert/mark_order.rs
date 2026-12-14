//! The order in which the writer takes bold, italic and link marks.
//!
//! The order of a text node's `strong`, `em` and `link` marks says nothing of
//! the document, as [`crate::atlassian::adf_compare`] has it, and Confluence
//! stores them in an order of its own.  Written in that order, bold `a ` then
//! bold italic `b` is `**a\ **_**b**_`; with bold taken first it is
//! `**a *b***` (rust-works/jiraiya#567).
//!
//! Only these three change places, and only among neighbouring ones: no mark
//! moves past one of another type, such as `strike`, `underline` or a colour.

use std::borrow::Cow;

use super::{writes_as_text, Inline};
use crate::atlassian::adf::{AdfMark, AdfNode};

/// Whether a mark of this type can change places with others of its kind.
fn can_move(mark: &AdfMark) -> bool {
    matches!(mark.mark_type.as_str(), "strong" | "em" | "link")
}

/// Whether a mark is bold.
fn is_strong(mark: &AdfMark) -> bool {
    mark.mark_type == "strong"
}

/// Whether a mark is written with delimiters that neighbouring text can share.
fn is_emphasis(mark: &AdfMark) -> bool {
    matches!(mark.mark_type.as_str(), "strong" | "em" | "strike")
}

/// `inlines` with the marks of their text in the order that reads tidiest, or
/// `None` where that is the order they have.
pub(super) fn tidied<'a>(inlines: &'a [Inline<'_>]) -> Option<Vec<Inline<'a>>> {
    let mut marks: Vec<Option<Vec<AdfMark>>> = inlines
        .iter()
        .map(|inline| {
            // Anything else keeps its marks as they are, as they are not
            // written as delimiters.
            writes_as_text(&inline.node).then(|| inline.node.marks.clone().unwrap_or_default())
        })
        .collect();
    for marks in marks.iter_mut().flatten() {
        put_bold_first(marks);
    }
    share(&mut marks, 0);

    let mut changed = false;
    let tidied = inlines
        .iter()
        .zip(marks)
        .map(|(inline, marks)| {
            let node: &AdfNode = &inline.node;
            let node = match marks {
                Some(marks) if marks != node.marks.as_deref().unwrap_or_default() => {
                    changed = true;
                    Cow::Owned(AdfNode {
                        marks: Some(marks),
                        ..node.clone()
                    })
                }
                _ => Cow::Borrowed(node),
            };
            Inline {
                node,
                at: inline.at,
                preserved: inline.preserved,
            }
        })
        .collect();
    changed.then_some(tidied)
}

/// Puts `strong` before `em` where the two are next to each other, so that
/// bold italic is `***a***`.
fn put_bold_first(marks: &mut [AdfMark]) {
    let em_first = marks
        .windows(2)
        .position(|pair| pair[0].mark_type == "em" && pair[1].mark_type == "strong");
    if let Some(at) = em_first {
        marks.swap(at, at + 1);
    }
}

/// Where `mark` is among `marks`, if it can be taken as the mark at `depth`,
/// those before it having been taken already.
fn place(marks: &[AdfMark], mark: &AdfMark, depth: usize) -> Option<usize> {
    let rest = marks.get(depth..)?;
    let at = rest.iter().position(|other| other == mark)?;
    (at == 0 || rest[..=at].iter().all(can_move)).then_some(depth + at)
}

/// Moves to `depth` in each node the bold, italic or strikethrough mark that
/// the most neighbouring text can share there, then does the same within each
/// run of text sharing one.  `None` stands for a node which shares nothing.
fn share(nodes: &mut [Option<Vec<AdfMark>>], depth: usize) {
    let mut i = 0;
    while i < nodes.len() {
        // The mark most of the text from here on has, and how much of it.  Of
        // marks equally common, bold, whatever order this node has them in, so
        // that what is read back is written the same way again.
        let mut most: Option<(usize, AdfMark)> = None;
        for mark in nodes[i].iter().flat_map(|marks| marks.iter().skip(depth)) {
            if is_emphasis(mark)
                && nodes[i]
                    .as_deref()
                    .is_some_and(|marks| place(marks, mark, depth).is_some())
            {
                let count = nodes[i..]
                    .iter()
                    .take_while(|node| {
                        node.as_deref()
                            .is_some_and(|marks| place(marks, mark, depth).is_some())
                    })
                    .count();
                if most.as_ref().is_none_or(|(most, other)| {
                    count > *most || (count == *most && is_strong(mark) && !is_strong(other))
                }) {
                    most = Some((count, mark.clone()));
                }
            }
        }
        // Text which shares nothing keeps its order, so that a link stays
        // around or inside its formatting.
        let Some((count, mark)) = most.filter(|(count, _)| *count > 1) else {
            i += 1;
            continue;
        };
        let moved: Vec<Vec<AdfMark>> = nodes[i..i + count]
            .iter()
            .flatten()
            .map(|marks| {
                let mut marks = marks.clone();
                // Each of these was counted as having the mark to move.
                let at = place(&marks, &mark, depth).unwrap_or(depth);
                marks[depth..=at].rotate_right(1);
                marks
            })
            .collect();
        // The writer gives a pair each to two texts with the same marks and no
        // further emphasis, so they gain nothing from being moved.
        let apart = |k: usize| {
            moved[k] == moved[k - 1] && !moved[k].get(depth + 1).is_some_and(is_emphasis)
        };
        let mut start = 0;
        let mut alone = false;
        while start < count {
            let end = (start + 1..count).find(|&k| apart(k)).unwrap_or(count);
            alone = end - start == 1;
            if !alone {
                for (node, marks) in nodes[i + start..i + end].iter_mut().zip(&moved[start..end]) {
                    *node = Some(marks.clone());
                }
                share(&mut nodes[i + start..i + end], depth + 1);
            }
            start = end;
        }
        // A last text left as it was may yet share another mark with what
        // follows.
        i += if alone { count - 1 } else { count };
    }
}

/// `doc` with each run of marks that can change places in one order, for
/// tests: what JFM reads back to need agree with what was written only in this.
#[cfg(test)]
pub(super) fn in_one_order(
    doc: &crate::atlassian::adf::AdfDocument,
) -> crate::atlassian::adf::AdfDocument {
    fn visit(node: &mut AdfNode) {
        if let Some(marks) = node.marks.as_mut().filter(|_| node.text.is_some()) {
            for run in marks.split_mut(|mark| !can_move(mark)) {
                run.sort_by(|a, b| a.mark_type.cmp(&b.mark_type));
            }
        }
        node.content.iter_mut().flatten().for_each(visit);
    }
    let mut doc = doc.clone();
    doc.content.iter_mut().for_each(visit);
    doc
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::in_one_order;
    use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
    use crate::atlassian::adf_compare::{content_digest, same_body};
    use crate::atlassian::adf_patch::jfm_diff;
    use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
    use crate::atlassian::diff::{diff_documents, ChangeKind, DiffOptions};

    const URL: &str = "https://example.com";

    /// A text's marks: `s` strong, `e` em, `x` strike, `u` underline, `c` a
    /// colour, `a` a comment's highlight, `l` a link and `k` code.
    fn marks(codes: &str) -> Vec<AdfMark> {
        codes
            .chars()
            .map(|code| match code {
                's' => AdfMark::strong(),
                'e' => AdfMark::em(),
                'x' => AdfMark::strike(),
                'u' => AdfMark::underline(),
                'c' => AdfMark::text_color("#ff0000"),
                'a' => AdfMark::annotation("id-1", "inlineComment"),
                'k' => AdfMark::code(),
                _ => AdfMark::link(URL),
            })
            .collect()
    }

    fn paragraph(content: &[(&str, &str)]) -> AdfDocument {
        let content = content
            .iter()
            .map(|(text, codes)| {
                let mut node = AdfNode::text(text);
                node.marks = (!codes.is_empty()).then(|| marks(codes));
                node
            })
            .collect();
        let mut doc = AdfDocument::new();
        doc.content = vec![AdfNode::paragraph(content)];
        doc
    }

    /// Asserts that nothing which compares a body with the stored one, `doc`,
    /// takes what was read back from its JFM for a change.
    fn assert_no_change(doc: &AdfDocument, read: &AdfDocument) {
        let stored = serde_json::to_value(doc).unwrap();
        assert!(same_body(read, &stored), "{doc:?}");
        assert_eq!(
            content_digest(&read.content).unwrap(),
            content_digest(&doc.content).unwrap()
        );
        let diff = diff_documents(doc, read, &DiffOptions::default());
        assert!(
            diff.sections
                .iter()
                .all(|section| section.change == ChangeKind::Unchanged),
            "{:?}",
            diff.sections
        );
        assert_eq!(jfm_diff(doc, read).unwrap(), "");
    }

    /// Asserts what each paragraph is written as, and that it reads back as
    /// it was but for the order of those marks.
    fn check(cases: &[(&[(&str, &str)], &str)]) {
        for (content, md) in cases {
            let doc = paragraph(content);
            let written = adf_to_markdown(&doc).unwrap();
            assert_eq!(written.trim_end_matches('\n'), *md, "{content:?}");
            let read = markdown_to_adf(&written).unwrap();
            assert_eq!(in_one_order(&read), in_one_order(&doc), "{md}");
            assert_no_change(&doc, &read);
            // Writing what was read changes nothing further.
            assert_eq!(adf_to_markdown(&read).unwrap(), written, "{md}");
        }
    }

    /// The cases of rust-works/jiraiya#567, in the order Confluence stores.
    #[test]
    fn neighbouring_bold_text_goes_under_one_pair() {
        check(&[
            (&[("a ", "s"), ("b", "es")], "**a *b***"),
            (&[("a", "es"), (" b", "s")], "***a* b**"),
            (&[("a ", "e"), ("b", "es")], "*a **b***"),
            (
                &[("see ", "s"), ("docs", "ls"), (" now", "s")],
                "**see [docs](https://example.com) now**",
            ),
            (
                &[("see ", "s"), ("docs", "les"), (" now", "s")],
                "**see [*docs*](https://example.com) now**",
            ),
            (
                &[("see ", "e"), ("docs", "les"), (" now", "e")],
                "*see [**docs**](https://example.com) now*",
            ),
            (
                &[("see ", "es"), ("docs", "les"), (" now", "es")],
                "***see [docs](https://example.com) now***",
            ),
        ]);
    }

    #[test]
    fn bold_italic_is_written_bold_first() {
        check(&[
            (&[("a", "es")], "***a***"),
            (&[("a", "se")], "***a***"),
            (&[("x", ""), ("a", "es"), ("y", "")], "x***a***y"),
            (&[("a", "les")], "[***a***](https://example.com)"),
            (&[("a", "esl")], "***[a](https://example.com)***"),
            (&[("a", "els")], "*[**a**](https://example.com)*"),
            (&[("a", "esx")], "***~~a~~***"),
            (&[("a", "esu")], "***[a]{underline}***"),
        ]);
    }

    /// A link with nothing to share formatting with stays where it is.
    #[test]
    fn a_link_alone_keeps_its_place() {
        check(&[
            (&[("a", "ls")], "[**a**](https://example.com)"),
            (&[("a", "sl")], "**[a](https://example.com)**"),
            (&[("a", "le")], "[*a*](https://example.com)"),
            (&[("a", "el")], "*[a](https://example.com)*"),
            (&[("a", ""), ("b", "ls")], "a[**b**](https://example.com)"),
        ]);
    }

    /// Two texts which would get a pair each keep their order, as moving a
    /// mark would gain nothing.
    #[test]
    fn marks_stay_where_no_pair_would_be_shared() {
        check(&[
            (
                &[("x ", "ls"), ("y", "ls")],
                r"[**x\ **](https://example.com)[**y**](https://example.com)",
            ),
            (
                &[("x", "ls"), ("y", "ls"), ("z", "s")],
                "[**x**](https://example.com)**[y](https://example.com)z**",
            ),
        ]);
    }

    /// No mark changes places with one of another type, so these read back
    /// exactly.
    #[test]
    fn no_mark_moves_past_one_of_another_type() {
        for content in [
            [("a ", "s"), ("b", "xs")],
            [("a ", "s"), ("b", "us")],
            [("a ", "s"), ("b", "as")],
            [("a ", "s"), ("b", "lcs")],
            [("a ", "s"), ("b", "lus")],
            [("a ", "x"), ("b", "sx")],
            [("a", "exs"), ("b", "")],
            [("a", "eus"), ("b", "")],
        ] {
            let doc = paragraph(&content);
            let written = adf_to_markdown(&doc).unwrap();
            assert_eq!(markdown_to_adf(&written).unwrap(), doc, "{written}");
        }
    }

    /// The highlight of an inline comment stays on the text it was on, in and
    /// around formatting whose order changes.
    #[test]
    fn a_comment_on_formatted_text_stays_on_it() {
        for content in [
            [("see ", "s"), ("docs", "lesa"), (" now", "s")],
            [("see ", "s"), ("docs", "als"), (" now", "s")],
            [("see ", "as"), ("docs", "aes"), (" now", "s")],
            [("see ", "sa"), ("docs", "esa"), (" now", "s")],
        ] {
            let doc = paragraph(&content);
            let read = markdown_to_adf(&adf_to_markdown(&doc).unwrap()).unwrap();
            assert_eq!(in_one_order(&read), in_one_order(&doc), "{content:?}");
            assert_no_change(&doc, &read);
        }
    }

    /// Where the tidy order finds no delimiters that read back, the marks are
    /// written as they are given rather than preserved as JSON.
    #[test]
    fn the_given_order_stands_where_the_tidy_one_does_not_read() {
        let marks = ["", "s", "e", "es", "se", "ls", "les", "x", "xs"];
        let texts = ["b", " ", "("];
        // Unmarked neighbours would be read as one text.
        let apart = |a: &str, b: &str| !a.is_empty() || !b.is_empty();
        for a in marks {
            for b in marks {
                for c in marks.into_iter().filter(|c| apart(a, b) && apart(b, c)) {
                    for text in texts {
                        let doc = paragraph(&[("a", a), (text, b), ("c", c)]);
                        let written = adf_to_markdown(&doc).unwrap();
                        let read = markdown_to_adf(&written).unwrap();
                        assert_eq!(in_one_order(&read), in_one_order(&doc), "{written}");
                        assert!(!written.contains(":adf-unsupported"), "{written}");
                    }
                }
            }
        }
    }

    /// Every ordering of up to three marks beside every other loses no text
    /// and no mark.  Code takes no bold, italic or strikethrough in ADF, and
    /// is read as the innermost mark.
    #[test]
    fn every_nesting_reads_back_with_all_its_marks() {
        let kinds = ['s', 'e', 'x', 'u', 'c', 'a', 'l', 'k'];
        let mut lists = vec![String::new()];
        let mut last = lists.clone();
        for _ in 0..3 {
            last = last
                .iter()
                .flat_map(|list| {
                    kinds
                        .iter()
                        .filter(|kind| !list.contains(**kind))
                        .map(move |kind| format!("{list}{kind}"))
                })
                .filter(|list| !list.contains('k') || !list.contains(['s', 'e', 'x']))
                .filter(|list| !list.trim_end_matches('k').contains('k'))
                .collect();
            lists.extend(last.clone());
        }
        let beside = ["s", "es", "les", "sl", "x", "u", "ae"];
        for list in &lists {
            for other in beside {
                for content in [
                    [("one ", other), ("two", list.as_str()), (" six", other)],
                    [
                        ("one", list.as_str()),
                        (" two ", other),
                        ("six", list.as_str()),
                    ],
                ] {
                    let doc = paragraph(&content);
                    let written = adf_to_markdown(&doc).unwrap();
                    let read = markdown_to_adf(&written).unwrap();
                    assert_eq!(
                        in_one_order(&read),
                        in_one_order(&doc),
                        "{content:?}: {written}"
                    );
                }
            }
        }
    }
}
