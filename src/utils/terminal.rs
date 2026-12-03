//! Text on its way to a terminal (rust-works/jiraiya#561).
//!
//! Much of what jiraiya prints was written by other people: titles, names,
//! comments, error messages from the site. A terminal acts on the control
//! characters in it, so an escape sequence kept in a summary could clear the
//! screen, retitle the window or rewrite a confirmation prompt. Everything a
//! person reads goes through [`line()`] or [`block`], which remove:
//!
//! - every control character: C0, DEL and C1. [`block`] keeps tab and newline,
//!   and [`line()`] turns them into spaces;
//! - the bidirectional controls (Unicode `Bidi_Control`), which can show text
//!   in another order than it has. Right-to-left letters keep their own
//!   direction without them.
//!
//! Data is not text to read, so it is left as it is: `json`, `yaml` and
//! `jsonl` output, the content of downloaded files and MCP results (but for the
//! wording they share with the CLI). `csv`, which is data too, has the listing
//! renderer's own rule. A document (JFM, ADF, a template's storage format) is
//! data into a pipe or a file and text to read on a terminal, so
//! [`print_document`] keeps it byte for byte only where standard output is not
//! a terminal (rust-works/jiraiya#586).
//!
//! The name of a downloaded file and a line of `download.log` are read too, so
//! they go through [`line()`] (rust-works/jiraiya#587).
//!
//! The CLI prints through the `safe_*!` macros defined here, which pass the
//! whole formatted text through [`block`]. A value that belongs on one line
//! goes through [`line()`] first, so that it cannot add lines of its own. A
//! test below fails on a print that does neither.

use std::borrow::Cow;
use std::fmt;
use std::io::{IsTerminal as _, Write as _};

use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::{DefaultFields, FormatFields, Writer};

/// Whether `c` is one of Unicode's bidirectional controls: the marks,
/// embeddings, overrides and isolates.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Whether [`block`] leaves `c` out: a control character other than a tab or a
/// newline, or a bidirectional control.
pub(crate) fn is_removed_from_block(c: char) -> bool {
    (c.is_control() && !matches!(c, '\t' | '\n')) || is_bidi_control(c)
}

/// `text` on one line, without tabs: for a table cell, and for any value that
/// belongs on one line.
///
/// Each tab or line break (CRLF counting as one) becomes a space, and every
/// other control character and bidirectional control is removed.
pub fn line(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter_map(|c| match c {
            '\t' | '\n' | '\r' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if is_removed_from_block(c) => None,
            c => Some(c),
        })
        .collect()
}

/// `text` of any number of lines, with its tabs and newlines.
///
/// CRLF and a lone CR (which would have what follows overwrite the line) become
/// a newline, and every other control character and bidirectional control is
/// removed.
pub fn block(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !is_removed_from_block(*c))
        .collect()
}

/// [`block`] of a value that follows a label, with each later line indented by
/// `indent` spaces, so that none of them reads as another label.
pub(crate) fn indented(text: &str, indent: usize) -> String {
    block(text).replace('\n', &format!("\n{:indent$}", ""))
}

/// Serialized `json` as a preview shows it: what [`block`] would remove is
/// written as a `\u` escape instead, so the preview is both safe to print and
/// the same JSON.
///
/// JSON escapes the C0 controls itself, which leaves DEL, C1 and the
/// bidirectional controls, and those are only ever found inside a string.
pub(crate) fn json(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        if is_removed_from_block(c) {
            // Each of them is in the basic plane, so one escape names it.
            escaped.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// How the `tracing` subscribers of both binaries write the fields of an event
/// or a span: formatted as by default, though without the styling of field
/// names, then through [`block`].
///
/// A field can hold text from the site, such as a response body, and the
/// default writes most fields as they are. The colours of the level and the
/// target are not fields, so they are kept.
#[derive(Debug, Default)]
pub struct LogFields;

impl<'writer> FormatFields<'writer> for LogFields {
    fn format_fields<R: RecordFields>(
        &self,
        mut writer: Writer<'writer>,
        fields: R,
    ) -> fmt::Result {
        let mut text = String::new();
        DefaultFields::new().format_fields(Writer::new(&mut text), fields)?;
        writer.write_str(&block(&text))
    }
}

/// [`print!`] of text a person reads, passed through [`block`].
macro_rules! safe_print {
    ($($arg:tt)+) => {
        ::std::print!("{}", $crate::utils::terminal::block(&::std::format!($($arg)+)))
    };
}

/// [`println!`] of text a person reads, passed through [`block`].
macro_rules! safe_println {
    ($($arg:tt)+) => {
        ::std::println!("{}", $crate::utils::terminal::block(&::std::format!($($arg)+)))
    };
}

/// [`eprintln!`] of text a person reads, passed through [`block`].
macro_rules! safe_eprintln {
    ($($arg:tt)+) => {
        ::std::eprintln!("{}", $crate::utils::terminal::block(&::std::format!($($arg)+)))
    };
}

/// [`write!`] of text a person reads, passed through [`block`].
macro_rules! safe_write {
    ($out:expr, $($arg:tt)+) => {
        ::std::write!($out, "{}", $crate::utils::terminal::block(&::std::format!($($arg)+)))
    };
}

/// [`writeln!`] of text a person reads, passed through [`block`].
macro_rules! safe_writeln {
    ($out:expr, $($arg:tt)+) => {
        ::std::writeln!($out, "{}", $crate::utils::terminal::block(&::std::format!($($arg)+)))
    };
}

pub(crate) use {safe_eprintln, safe_print, safe_println, safe_write, safe_writeln};

/// What a document given to [`print_document`] is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Document {
    /// Markup read as text: JFM, or a template's storage format.
    Text,
    /// Serialized JSON, such as ADF.
    Json,
}

/// Prints a document, read or converted, to standard output
/// (rust-works/jiraiya#586).
///
/// Into a pipe or a file it is written byte for byte. A terminal is shown JSON
/// with what [`block`] removes written as `\u` escapes, which is the same JSON,
/// and text through [`block`], with a warning on standard error when that
/// leaves something out.
pub fn print_document(text: &str, document: Document) {
    let (shown, warning) = for_stdout(text, document, std::io::stdout().is_terminal());
    ::std::print!("{shown}");
    if let Some(warning) = warning {
        // The warning follows the whole document, not all but its last line.
        let _ = std::io::stdout().flush();
        safe_eprintln!("{warning}");
    }
}

/// What [`print_document`] writes to standard output, and the warning that
/// goes with it, if any.
fn for_stdout(text: &str, document: Document, is_terminal: bool) -> (Cow<'_, str>, Option<String>) {
    if !is_terminal {
        return (Cow::Borrowed(text), None);
    }
    match document {
        Document::Json => (Cow::Owned(json(text)), None),
        Document::Text => {
            // A CRLF is shown as the line break it is, so it is not counted.
            let hidden = text
                .replace("\r\n", "\n")
                .chars()
                .filter(|c| is_removed_from_block(*c))
                .count();
            let warning = (hidden > 0).then(|| {
                let start = if text.ends_with('\n') { "" } else { "\n" };
                format!(
                    "{start}warning: {hidden} control or bidirectional character(s) of the \
                     document are not shown as they are on a terminal. Redirect or pipe \
                     standard output to get the document unchanged."
                )
            });
            (Cow::Owned(block(text)), warning)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::utils::secret_env::tests::production_sources;
    use std::io;

    /// Every C0 and C1 control character, DEL and every bidirectional control.
    fn unsafe_characters() -> Vec<char> {
        ('\0'..='\u{1f}')
            .chain('\u{7f}'..='\u{9f}')
            .chain(['\u{061c}', '\u{200e}', '\u{200f}'])
            .chain('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
            .collect()
    }

    #[test]
    fn line_removes_every_character_a_terminal_acts_on() {
        for c in unsafe_characters() {
            let expected = if matches!(c, '\t' | '\n' | '\r') {
                "a b"
            } else {
                "ab"
            };
            assert_eq!(line(&format!("a{c}b")), expected, "{c:?}");
        }
    }

    #[test]
    fn line_makes_one_line_of_any_text() {
        for (text, expected) in [
            ("a\r\nb", "a b"),
            ("a\n\nb", "a  b"),
            ("a\u{2028}b\u{2029}c", "a b c"),
            ("\u{1b}]0;title\u{7}x", "]0;titlex"),
        ] {
            assert_eq!(line(text), expected, "{text:?}");
        }
    }

    #[test]
    fn block_keeps_only_tabs_and_line_breaks() {
        for c in unsafe_characters() {
            let expected = match c {
                '\t' => "a\tb",
                '\n' | '\r' => "a\nb",
                _ => "ab",
            };
            assert_eq!(block(&format!("a{c}b")), expected, "{c:?}");
        }
        assert_eq!(block("a\r\nb\r\n"), "a\nb\n");
    }

    #[test]
    fn other_text_is_unchanged() {
        // Right-to-left letters, a joined emoji, a combining accent and a
        // no-break space are all text.
        let text = "Zoë שלום مرحبا e\u{301} \u{1f469}\u{200d}\u{1f680}\u{a0}\u{2713}";
        assert_eq!(line(text), text);
        assert_eq!(block(text), text);
    }

    #[test]
    fn a_subscriber_writes_no_control_character_of_a_field() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl io::Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        io::Write::flush(&mut Buffer::default()).unwrap();
        for ansi in [false, true] {
            let buffer = Buffer::default();
            let sink = buffer.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .with_ansi(ansi)
                .fmt_fields(LogFields)
                .without_time()
                .finish();
            let hostile = "x\u{1b}[2J\u{7}\u{7f}\u{9b}\r\u{202e}y";
            let source = io::Error::other(hostile);
            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::error_span!("span", name = %hostile);
                let _entered = span.enter();
                tracing::warn!(
                    field = %hostile,
                    text = hostile,
                    debug = ?hostile,
                    error = &source as &dyn std::error::Error,
                    "message {hostile}"
                );
            });
            let written = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
            assert!(written.contains("message x"), "{written:?}");
            assert!(written.contains("field=x[2J\ny"), "{written:?}");
            // The only escapes left are the subscriber's colours.
            assert!(!written.contains("\u{1b}[2J"), "{written:?}");
            let unsafe_left: Vec<char> = written
                .chars()
                .filter(|c| is_removed_from_block(*c) && !(ansi && *c == '\u{1b}'))
                .collect();
            assert!(unsafe_left.is_empty(), "{unsafe_left:?} in {written:?}");
        }
    }

    #[test]
    fn an_indented_value_cannot_start_a_line_of_its_own() {
        assert_eq!(
            indented("a\rReleased: yes\r\nb\u{1b}", 2),
            "a\n  Released: yes\n  b"
        );
    }

    #[test]
    fn a_json_preview_escapes_what_a_terminal_acts_on_and_keeps_the_value() {
        let value = serde_json::json!({"text": unsafe_characters().iter().collect::<String>()});
        let shown = json(&serde_json::to_string_pretty(&value).unwrap());
        assert_eq!(block(&shown), shown);
        assert!(shown.contains("\\u007f\\u0080"), "{shown}");
        assert!(shown.contains("\\u202e"), "{shown}");
        let read: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(read, value);
    }

    #[test]
    fn a_document_that_is_not_for_a_terminal_is_unchanged() {
        let hostile: String = unsafe_characters().iter().collect();
        let text = format!("a{hostile}\r\nb");
        for document in [Document::Text, Document::Json] {
            let (shown, warning) = for_stdout(&text, document, false);
            assert_eq!(shown, text);
            assert_eq!(warning, None);
        }
    }

    #[test]
    fn a_terminal_is_shown_no_character_it_acts_on_and_told_so() {
        for c in unsafe_characters() {
            if matches!(c, '\t' | '\n') {
                continue;
            }
            let text = format!("a{c}b\n");
            let (shown, warning) = for_stdout(&text, Document::Text, true);
            assert_eq!(shown, block(&text), "{c:?}");
            assert!(!shown.chars().any(is_removed_from_block), "{shown:?}");
            let warning = warning.unwrap();
            assert!(warning.starts_with("warning: 1 control"), "{warning:?}");
        }
    }

    #[test]
    fn a_terminal_is_not_warned_of_a_document_it_shows_whole() {
        for text in ["", "# Title\n\n\tשלום\n", "a\r\nb\r\n"] {
            let (shown, warning) = for_stdout(text, Document::Text, true);
            assert_eq!(shown, block(text));
            assert_eq!(warning, None, "{text:?}");
        }
    }

    #[test]
    fn the_warning_starts_a_line_of_its_own() {
        let (_, warning) = for_stdout("a\u{1b}\u{7}", Document::Text, true);
        let warning = warning.unwrap();
        assert!(warning.starts_with("\nwarning: 2 control"), "{warning:?}");
    }

    #[test]
    fn a_terminal_is_shown_the_same_json() {
        let value = serde_json::json!({"text": unsafe_characters().iter().collect::<String>()});
        let text = serde_json::to_string_pretty(&value).unwrap();
        let (shown, warning) = for_stdout(&text, Document::Json, true);
        assert_eq!(warning, None);
        assert!(!shown.chars().any(is_removed_from_block), "{shown:?}");
        let read: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(read, value);
    }

    #[test]
    fn print_document_writes_either_kind() {
        // These write to the test's captured output. The integration test
        // `document_terminal_test` runs them against a terminal and a pipe.
        print_document("a\u{1b}b\n", Document::Text);
        print_document("{}", Document::Json);
    }

    #[test]
    fn the_macros_pass_all_they_write_through_block() {
        let name = "a\u{1b}[2J\rb";
        let mut out = Vec::new();
        safe_write!(out, "{name}").unwrap();
        safe_writeln!(out, " {}", name).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a[2J\nb a[2J\nb\n");
        // These write to the test's captured output.
        safe_print!("{name}");
        safe_println!("{name}");
        safe_eprintln!("{name}");
    }

    // ── Guard (rust-works/jiraiya#561) ──

    /// Prints that interpolate without a `safe_*!` macro, and why each may:
    /// the file, a part of its arguments and the reason.
    const RAW_PRINTS: &[(&str, &str, &str)] = &[
        ("cli/format.rs", "out,", "serialized data"),
        (
            "cli/atlassian/format.rs",
            "{line}{end}",
            "a csv or plain record, each field sanitised",
        ),
        (
            "cli/atlassian/format.rs",
            "terminal::block(&text)",
            "the table form, sanitised here",
        ),
        (
            "cli/atlassian/confluence/move_page.rs",
            "\"{yaml}\"",
            "YAML data",
        ),
        (
            "cli/atlassian/confluence/restriction.rs",
            "\"{yaml}\"",
            "YAML data",
        ),
        ("cli/atlassian/jira/comment.rs", "\"{yaml}\"", "YAML data"),
        ("cli/atlassian/jira/clone.rs", "\"{yaml}\"", "YAML data"),
        ("cli/atlassian/jira/clone.rs", "\"{out}\"", "YAML data"),
        (
            "cli/atlassian/jira/bulk.rs",
            "serde_norway::to_string(&report)",
            "YAML data",
        ),
        (
            "cli/atlassian/confluence/download.rs",
            "f, \"Download cancelled",
            "an error's text, which main prints sanitised",
        ),
        (
            "cli/log/stream.rs",
            "\"{rendered}\"",
            "a record as `render` made it",
        ),
        (
            "cli/resources.rs",
            "r.content",
            "a document built into the binary",
        ),
        ("cli/completions.rs", "&script", "a shell completion script"),
        (
            "main.rs",
            "failed to start the tokio runtime",
            "an error of the operating system",
        ),
        ("main.rs", "error_report(e)", "sanitised by `error_report`"),
    ];

    /// The text between the parenthesis `code` starts with and the one that
    /// closes it, skipping string literals.
    fn arguments(code: &str) -> &str {
        let mut depth = 0;
        let mut chars = code.char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => {
                    while let Some((_, c)) = chars.next() {
                        match c {
                            '\\' => drop(chars.next()),
                            '"' => break,
                            _ => {}
                        }
                    }
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &code[1..at];
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced call: {code:.80}");
    }

    /// Whether `text` is one string literal with nothing to fill in, or
    /// nothing at all.
    fn is_literal(text: &str) -> bool {
        let text = text.trim().trim_end_matches(',').trim_end();
        let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) else {
            return text.is_empty();
        };
        let unescaped_quote = inner.replace("\\\\", "").replace("\\\"", "").contains('"');
        !unescaped_quote && !inner.replace("{{", "").contains('{')
    }

    /// The arguments, on one line, of each call in `code` that prints more
    /// than a literal without a `safe_*!` macro. `writers` also checks the
    /// calls that print to a writer they are given.
    fn raw_prints(code: &str, writers: bool) -> Vec<String> {
        let mut calls = vec!["print!(", "println!(", "eprint!(", "eprintln!("];
        if writers {
            calls.extend(["write!(", "writeln!(", ".write_all("]);
        }
        let mut found = Vec::new();
        for call in calls {
            for (at, _) in code.match_indices(call) {
                let before = code[..at].chars().next_back();
                // Part of a longer name, such as `safe_println!`.
                if !call.starts_with('.') && before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let args = arguments(&code[at + call.len() - 1..]);
                // `write!` names its writer first.
                let printed = if call.starts_with("write") && call.ends_with("!(") {
                    args.split_once(',').map_or("", |(_, rest)| rest)
                } else {
                    args
                };
                if !is_literal(printed) {
                    found.push(args.split_whitespace().collect::<Vec<_>>().join(" "));
                }
            }
        }
        found
    }

    /// What the guard finds in `sources`, each a path under `src/` and its
    /// code: the raw prints `RAW_PRINTS` does not list, and its entries that
    /// list nothing.
    fn audit<'a>(
        sources: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (Vec<String>, Vec<String>) {
        let mut used = vec![false; RAW_PRINTS.len()];
        let mut offenders = Vec::new();
        for (rel, code) in sources {
            // The tools under `bin/` print the published schema, and the
            // macros themselves are here.
            if rel.starts_with("bin/") || rel == "utils/terminal.rs" {
                continue;
            }
            // The files whose writers lead to a terminal.
            let writers = rel.starts_with("cli/")
                || matches!(
                    rel,
                    "main.rs" | "mcp_server.rs" | "mcp/runtime.rs" | "atlassian/warnings.rs"
                );
            for args in raw_prints(code, writers) {
                let allowed = RAW_PRINTS
                    .iter()
                    .position(|(file, part, _)| *file == rel && args.contains(part));
                match allowed {
                    Some(entry) => used[entry] = true,
                    None => offenders.push(format!("{rel}: {args}")),
                }
            }
        }
        let stale = RAW_PRINTS
            .iter()
            .zip(&used)
            .filter(|(_, used)| !**used)
            .map(|((file, part, _), _)| format!("{file}: {part}"))
            .collect();
        (offenders, stale)
    }

    /// Text from the site reaches a terminal only through [`line()`] and
    /// [`block`]. A table or a listing does that itself, and a document goes
    /// through [`print_document`]; anything else prints with a `safe_*!`
    /// macro.
    #[test]
    fn every_print_is_sanitised_or_listed() {
        let sources = production_sources();
        let (offenders, stale) = audit(
            sources
                .iter()
                .map(|source| (source.rel.as_str(), source.code.as_str())),
        );
        assert!(
            offenders.is_empty(),
            "output that may carry text from the site must go through a `Listing`, or a \
             `safe_*!` macro of `crate::utils::terminal` (with `terminal::line` for a value \
             that belongs on one line). If it is data to keep byte for byte, add it to \
             RAW_PRINTS with the reason (rust-works/jiraiya#561):\n{}",
            offenders.join("\n")
        );
        assert!(
            stale.is_empty(),
            "RAW_PRINTS entries nothing uses: {stale:?}"
        );
    }

    #[test]
    fn the_guard_names_what_is_not_listed_and_what_lists_nothing() {
        let (offenders, stale) = audit([
            (
                "cli/new.rs",
                r#"println!("{title}"); writeln!(out, "{title}")?;"#,
            ),
            ("atlassian/new.rs", r#"write!(f, "{title}")?;"#),
            ("cli/resources.rs", r#"print!("{}", r.content);"#),
            ("bin/tool.rs", r#"println!("{title}");"#),
        ]);
        assert_eq!(
            offenders,
            ["cli/new.rs: \"{title}\"", "cli/new.rs: out, \"{title}\""]
        );
        assert_eq!(stale.len(), RAW_PRINTS.len() - 1);
    }

    #[test]
    #[should_panic(expected = "unbalanced call")]
    fn the_guard_refuses_a_call_that_does_not_close() {
        arguments("(\"{title}\"");
    }

    #[test]
    fn the_guard_finds_raw_prints() {
        for code in [
            r#"println!("{title}");"#,
            r#"eprint!("{}", title)"#,
            r#"std::println!("a {b}");"#,
            r#"writeln!(out, "Deleted {}.", self.key)?;"#,
            r#"write!(out, "{}", f(a, ")"))?;"#,
            "out.write_all(text.as_bytes())?;",
            "println!(message);",
        ] {
            assert_eq!(raw_prints(code, true).len(), 1, "{code}");
        }
        for code in [
            r#"println!("Cancelled.");"#,
            "println!();",
            r#"println!("a {{literal}} \"quoted\"");"#,
            r#"writeln!(writer, "Cancelled.")?;"#,
            "writeln!(writer)?;",
            r#"safe_println!("{title}");"#,
            r#"safe_writeln!(out, "{title}")?;"#,
        ] {
            assert!(raw_prints(code, true).is_empty(), "{code}");
        }
        // Without the writers, only the standard streams are checked.
        assert!(raw_prints(r#"write!(f, "{x}")"#, false).is_empty());
    }
}
