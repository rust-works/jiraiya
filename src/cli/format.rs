//! Shared output-format types for the CLI.
//!
//! One `-o/--output <format>` convention is used across the whole CLI surface
//! (issue #1125). This module owns the [`OutputFormat`] enum and the rendering
//! machinery (`write_output` and the [`JsonlSerialize`] trait); command
//! modules bind `-o/--output` to this enum and delegate here. The formats that
//! serialize the data are written here; the ones that show rows and columns
//! ([`Columnar`]) are handed to the renderer the caller passes.
//!
//! The serialized data is kept as it is into a pipe or a file. For a terminal,
//! the characters one acts on are written as escapes, which say the same
//! (rust-works/jiraiya#618).
//!
//! Atlassian-specific `JsonlSerialize` impls for its collection wrapper types,
//! and the shared `table`, `csv` and `plain` renderer, live in
//! `crate::cli::atlassian::format` (they need the wrapper types); this module
//! carries only the trait, the blanket `Vec<T>` impl, and the generic helpers.

use std::io::Write;

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;

use crate::utils::terminal;

/// Display format for list/table commands.
#[derive(Clone, Debug, Default, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable table.
    #[default]
    Table,
    /// JSON.
    Json,
    /// YAML (single document).
    Yaml,
    /// YAML stream (`---`-separated multi-document).
    Yamls,
    /// JSON Lines: one compact JSON object per line, streaming-friendly.
    Jsonl,
    /// CSV (RFC 4180): a header row, then the table's columns.
    Csv,
    /// The table's columns separated by tabs, without a header.
    Plain,
}

/// The formats that show data as rows and columns, which the caller of
/// `write_output` renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Columnar {
    /// Human-readable table.
    Table,
    /// CSV (RFC 4180).
    Csv,
    /// Tab-separated values.
    Plain,
}

/// Writes a value as newline-terminated JSON Lines.
///
/// For collection-like types, implementations emit one JSON object per
/// contained item. For scalar types, implementations emit the value as a
/// single JSON line.
pub trait JsonlSerialize {
    /// Writes the value as JSONL to `out`, newline-terminated.
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()>;
}

/// Writes each item in an iterator as a single compact JSON line.
pub fn write_items_jsonl<'a, I, T>(items: I, out: &mut dyn Write) -> Result<()>
where
    I: IntoIterator<Item = &'a T>,
    T: Serialize + 'a,
{
    for item in items {
        let line = serde_json::to_string(item).context("Failed to serialize as JSON")?;
        writeln!(out, "{line}").context("Failed to write JSONL line")?;
    }
    Ok(())
}

/// Writes a single serializable value as one compact JSON line.
pub fn write_scalar_jsonl<T: Serialize>(item: &T, out: &mut dyn Write) -> Result<()> {
    let line = serde_json::to_string(item).context("Failed to serialize as JSON")?;
    writeln!(out, "{line}").context("Failed to write JSONL line")?;
    Ok(())
}

impl<T: Serialize> JsonlSerialize for Vec<T> {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.iter(), out)
    }
}

/// Writes `data` to `out` in the requested format.
///
/// `json`, `yaml`, `yamls` and `jsonl` serialize `data`, and `for_terminal`
/// has them write what a terminal acts on as escapes
/// ([`crate::utils::terminal`]). For `table`, `csv` and `plain`, `columns`
/// writes the rows to `out` instead.
pub(crate) fn write_output<T: Serialize + JsonlSerialize>(
    data: &T,
    format: &OutputFormat,
    for_terminal: bool,
    out: &mut dyn Write,
    columns: impl FnOnce(Columnar, &mut dyn Write) -> Result<()>,
) -> Result<()> {
    match format {
        OutputFormat::Table => columns(Columnar::Table, out),
        OutputFormat::Csv => columns(Columnar::Csv, out),
        OutputFormat::Plain => columns(Columnar::Plain, out),
        OutputFormat::Json => {
            let mut rendered =
                serde_json::to_string_pretty(data).context("Failed to serialize as JSON")?;
            if for_terminal {
                rendered = terminal::json(&rendered);
            }
            writeln!(out, "{rendered}").context("Failed to write JSON output")
        }
        OutputFormat::Yaml => {
            let rendered =
                terminal::yaml(data, for_terminal).context("Failed to serialize as YAML")?;
            write!(out, "{rendered}").context("Failed to write YAML output")
        }
        OutputFormat::Yamls => {
            let rendered = format_yaml_stream(data, for_terminal)?;
            write!(out, "{rendered}").context("Failed to write YAML stream output")
        }
        OutputFormat::Jsonl if for_terminal => write_terminal_jsonl(data, out),
        OutputFormat::Jsonl => data.write_jsonl(out),
    }
}

/// Writes `data` as JSON Lines for a terminal.
fn write_terminal_jsonl(data: &dyn JsonlSerialize, out: &mut dyn Write) -> Result<()> {
    let mut lines = Vec::new();
    data.write_jsonl(&mut lines)?;
    let lines = String::from_utf8(lines).context("JSON Lines output was not valid UTF-8")?;
    let shown = terminal::json(&lines);
    write!(out, "{shown}").context("Failed to write JSONL output")
}

/// Serializes a single YAML value as one `---`-prefixed document.
fn yaml_stream_doc(value: &serde_norway::Value, for_terminal: bool) -> Result<String> {
    let s = terminal::yaml(value, for_terminal).context("Failed to serialize YAML stream item")?;
    Ok(format!("---\n{s}"))
}

/// Serializes data as a YAML multi-document stream.
///
/// If the serialized value is a sequence, each element is emitted as its own
/// `---`-prefixed YAML document. Otherwise the whole value is emitted as a
/// single `---`-prefixed document. The result always ends with a newline.
fn format_yaml_stream<T: Serialize>(data: &T, for_terminal: bool) -> Result<String> {
    match serde_norway::to_value(data).context("Failed to serialize as YAML stream")? {
        serde_norway::Value::Sequence(items) => items
            .iter()
            .map(|item| yaml_stream_doc(item, for_terminal))
            .collect(),
        other => yaml_stream_doc(&other, for_terminal),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn output_default_is_table() {
        assert!(matches!(OutputFormat::default(), OutputFormat::Table));
    }

    #[test]
    fn output_json_variant() {
        assert!(matches!(OutputFormat::Json, OutputFormat::Json));
    }

    #[test]
    fn output_yaml_variant() {
        assert!(matches!(OutputFormat::Yaml, OutputFormat::Yaml));
    }

    #[test]
    fn output_yamls_variant() {
        assert!(matches!(OutputFormat::Yamls, OutputFormat::Yamls));
    }

    #[test]
    fn output_jsonl_variant() {
        assert!(matches!(OutputFormat::Jsonl, OutputFormat::Jsonl));
    }

    #[test]
    fn output_debug_format() {
        assert_eq!(format!("{:?}", OutputFormat::Jsonl), "Jsonl");
    }

    #[test]
    fn output_clone() {
        let format = OutputFormat::Jsonl;
        let cloned = format;
        assert!(matches!(cloned, OutputFormat::Jsonl));
    }

    // ── write_items_jsonl / Vec impl ───────────────────────────────

    #[test]
    fn vec_jsonl_empty_emits_nothing() {
        let data: Vec<i32> = vec![];
        let mut buf = Vec::new();
        data.write_jsonl(&mut buf).unwrap();
        assert_eq!(buf, b"");
    }

    #[test]
    fn vec_jsonl_emits_one_line_per_item() {
        let data = vec![1_i32, 2, 3];
        let mut buf = Vec::new();
        data.write_jsonl(&mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "1\n2\n3\n");
    }

    #[test]
    fn vec_jsonl_emits_compact_objects() {
        #[derive(Serialize)]
        struct Item {
            key: &'static str,
            val: u32,
        }
        let data = vec![Item { key: "a", val: 1 }, Item { key: "b", val: 2 }];
        let mut buf = Vec::new();
        data.write_jsonl(&mut buf).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert_eq!(
            out,
            "{\"key\":\"a\",\"val\":1}\n{\"key\":\"b\",\"val\":2}\n"
        );
    }

    #[test]
    fn write_items_jsonl_over_slice() {
        let data = [10_i32, 20];
        let mut buf = Vec::new();
        write_items_jsonl(data.iter(), &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "10\n20\n");
    }

    #[test]
    fn write_scalar_jsonl_emits_one_line() {
        #[derive(Serialize)]
        struct Scalar {
            name: &'static str,
        }
        let item = Scalar { name: "solo" };
        let mut buf = Vec::new();
        write_scalar_jsonl(&item, &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "{\"name\":\"solo\"}\n");
    }

    // ── format_yaml_stream ─────────────────────────────────────────

    #[derive(serde::Serialize)]
    struct Issue {
        key: &'static str,
        summary: &'static str,
    }

    #[test]
    fn yaml_stream_emits_one_doc_per_sequence_item() {
        let data = vec![
            Issue {
                key: "PROJ-1",
                summary: "Fix login",
            },
            Issue {
                key: "PROJ-2",
                summary: "Add feature",
            },
        ];
        let out = format_yaml_stream(&data, false).unwrap();
        assert_eq!(
            out,
            "---\nkey: PROJ-1\nsummary: Fix login\n---\nkey: PROJ-2\nsummary: Add feature\n"
        );
    }

    #[test]
    fn yaml_stream_empty_sequence_emits_nothing() {
        let data: Vec<Issue> = vec![];
        let out = format_yaml_stream(&data, false).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn yaml_stream_single_item_sequence() {
        let data = vec![Issue {
            key: "PROJ-1",
            summary: "Fix login",
        }];
        let out = format_yaml_stream(&data, false).unwrap();
        assert_eq!(out, "---\nkey: PROJ-1\nsummary: Fix login\n");
    }

    #[test]
    fn yaml_stream_non_sequence_emits_single_doc() {
        let data = Issue {
            key: "PROJ-1",
            summary: "Fix login",
        };
        let out = format_yaml_stream(&data, false).unwrap();
        assert_eq!(out, "---\nkey: PROJ-1\nsummary: Fix login\n");
    }

    #[test]
    fn yaml_stream_scalar_emits_single_doc() {
        let data: i32 = 42;
        let out = format_yaml_stream(&data, false).unwrap();
        assert_eq!(out, "---\n42\n");
    }

    #[test]
    fn yaml_stream_nested_sequences_treat_outer_only() {
        let data = vec![vec![1, 2], vec![3, 4]];
        let out = format_yaml_stream(&data, false).unwrap();
        assert_eq!(out, "---\n- 1\n- 2\n---\n- 3\n- 4\n");
    }

    #[test]
    fn yaml_stream_round_trips_via_safe_load_all() {
        use serde::Deserialize;

        let data = vec![
            Issue {
                key: "PROJ-1",
                summary: "Fix login",
            },
            Issue {
                key: "PROJ-2",
                summary: "Add feature",
            },
        ];
        let out = format_yaml_stream(&data, false).unwrap();

        let docs: Vec<serde_norway::Value> = serde_norway::Deserializer::from_str(&out)
            .map(serde_norway::Value::deserialize)
            .collect::<Result<_, _>>()
            .unwrap();

        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0]["key"], serde_norway::Value::from("PROJ-1"));
        assert_eq!(docs[1]["key"], serde_norway::Value::from("PROJ-2"));
    }

    // ── write_output ───────────────────────────────────────────────

    /// A renderer of columns that writes which ones it was asked for.
    fn name_columns(columns: Columnar, out: &mut dyn Write) -> Result<()> {
        Ok(writeln!(out, "{columns:?}")?)
    }

    /// What `write_output` writes for `data`.
    fn serialized<T: Serialize + JsonlSerialize>(data: &T, format: &OutputFormat) -> String {
        let mut buf = Vec::new();
        write_output(data, format, false, &mut buf, name_columns).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn write_output_hands_the_column_formats_to_the_caller() {
        let data = vec![1_i32, 2];
        for (format, expected) in [
            (OutputFormat::Table, "Table\n"),
            (OutputFormat::Csv, "Csv\n"),
            (OutputFormat::Plain, "Plain\n"),
        ] {
            assert_eq!(serialized(&data, &format), expected, "{format:?}");
        }
    }

    #[test]
    fn write_output_json_emits_pretty_array() {
        let out = serialized(&vec![1_i32, 2, 3], &OutputFormat::Json);
        assert!(out.starts_with('['));
        assert!(out.contains("  1,\n"));
        assert!(out.ends_with("]\n"));
    }

    #[test]
    fn write_output_yaml_emits_list() {
        let out = serialized(&vec![1_i32, 2], &OutputFormat::Yaml);
        assert_eq!(out, "- 1\n- 2\n");
    }

    #[test]
    fn write_output_yamls_emits_yaml_stream() {
        let out = serialized(&vec![1_i32, 2], &OutputFormat::Yamls);
        assert_eq!(out, "---\n1\n---\n2\n");
    }

    #[test]
    fn write_output_jsonl_emits_one_line_per_item() {
        let out = serialized(&vec![1_i32, 2, 3], &OutputFormat::Jsonl);
        assert_eq!(out, "1\n2\n3\n");
    }

    #[test]
    fn serialized_formats_for_a_terminal_say_the_same_without_what_one_acts_on() {
        // Controls and bidirectional marks, which a site can put in any text.
        let hostile = "a\u{1b}\u{7f}\u{9b}\u{202e}\u{2066}b\nc";
        let data = vec![hostile.to_string(), "plain".to_string()];
        let acted_on = |c: char| c != '\n' && crate::utils::terminal::is_removed_from_block(c);
        let written = |format: &OutputFormat, for_terminal: bool| {
            let mut buf = Vec::new();
            write_output(&data, format, for_terminal, &mut buf, name_columns).unwrap();
            String::from_utf8(buf).unwrap()
        };
        for format in [
            OutputFormat::Json,
            OutputFormat::Jsonl,
            OutputFormat::Yaml,
            OutputFormat::Yamls,
        ] {
            let kept = written(&format, false);
            let shown = written(&format, true);
            assert!(kept.contains('\u{202e}'), "{format:?}: {kept:?}");
            assert!(!shown.chars().any(acted_on), "{format:?}: {shown:?}");
            let read: Vec<String> = match format {
                OutputFormat::Jsonl => shown
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect(),
                OutputFormat::Yamls => serde_norway::Deserializer::from_str(&shown)
                    .map(|doc| serde::Deserialize::deserialize(doc).unwrap())
                    .collect(),
                _ => serde_norway::from_str(&shown).unwrap(),
            };
            assert_eq!(read, data, "{format:?}: {shown:?}");
        }
        // The column formats have rules of their own.
        assert_eq!(written(&OutputFormat::Table, true), "Table\n");
    }

    #[test]
    fn write_output_for_a_terminal_propagates_errors() {
        struct FailingJsonl;
        impl Serialize for FailingJsonl {
            fn serialize<S: serde::Serializer>(
                &self,
                s: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                s.serialize_unit()
            }
        }
        impl JsonlSerialize for FailingJsonl {
            fn write_jsonl(&self, _out: &mut dyn Write) -> Result<()> {
                anyhow::bail!("no lines")
            }
        }
        let mut buf = Vec::new();
        let err = write_output(
            &FailingJsonl,
            &OutputFormat::Jsonl,
            true,
            &mut buf,
            name_columns,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "no lines");
        assert!(serialized(&FailingJsonl, &OutputFormat::Json).starts_with("null"));
        for format in [OutputFormat::Jsonl, OutputFormat::Yaml] {
            let result = write_output(
                &vec![1_i32],
                &format,
                true,
                &mut FailingWriter,
                name_columns,
            );
            assert!(result.is_err(), "{format:?}");
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("boom"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("boom"))
        }
    }

    #[test]
    fn write_output_propagates_write_errors() {
        let data = vec![1_i32];
        let mut writer = FailingWriter;

        for format in [
            OutputFormat::Json,
            OutputFormat::Yaml,
            OutputFormat::Yamls,
            OutputFormat::Jsonl,
        ] {
            let result = write_output(&data, &format, false, &mut writer, name_columns);
            assert!(result.is_err(), "{format:?}");
        }
        assert!(writer.write(b"x").is_err());
        assert!(writer.flush().is_err());
    }

    struct FailingSerialize;

    impl Serialize for FailingSerialize {
        fn serialize<S>(&self, _serializer: S) -> std::result::Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(serde::ser::Error::custom("serialize failed"))
        }
    }

    impl JsonlSerialize for FailingSerialize {
        fn write_jsonl(&self, _out: &mut dyn Write) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_output_propagates_json_serialize_errors() {
        let mut buf = Vec::new();
        let err = write_output(
            &FailingSerialize,
            &OutputFormat::Json,
            false,
            &mut buf,
            name_columns,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Failed to serialize as JSON"));
    }

    #[test]
    fn write_output_propagates_yaml_serialize_errors() {
        let mut buf = Vec::new();
        let err = write_output(
            &FailingSerialize,
            &OutputFormat::Yaml,
            false,
            &mut buf,
            name_columns,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Failed to serialize as YAML"));
    }

    #[test]
    fn failing_serialize_jsonl_impl_is_a_noop() {
        let mut buf = Vec::new();
        FailingSerialize.write_jsonl(&mut buf).unwrap();
        assert!(buf.is_empty());
    }
}
