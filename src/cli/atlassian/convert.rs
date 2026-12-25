//! CLI commands for local JFM <-> ADF conversion.

use std::fs;
use std::io::{self, Read};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::validate_with_source;
use crate::atlassian::convert::{
    adf_to_markdown_with_options, markdown_to_adf, markdown_to_adf_spanned, RenderOptions,
};
use crate::atlassian::document::markdown_body;
use crate::atlassian::splice::splice;
use crate::atlassian::text_map::{text_runs, TextRun};
use crate::utils::terminal::{print_document, safe_eprintln, Document};

/// Converts between JFM markdown and ADF JSON.
#[derive(Parser)]
pub struct ConvertCommand {
    /// The conversion direction.
    #[command(subcommand)]
    pub command: ConvertSubcommands,
}

/// Conversion subcommands.
#[derive(Subcommand)]
pub enum ConvertSubcommands {
    /// Converts JFM markdown to ADF JSON (mirrors the `atlassian_convert` MCP tool).
    #[command(name = "to-adf")]
    ToAdf(ToAdfCommand),
    /// Converts ADF JSON to JFM markdown (mirrors the `atlassian_convert` MCP tool).
    #[command(name = "from-adf")]
    FromAdf(FromAdfCommand),
    /// Writes edited ADF back into its JFM source, changing only what differs.
    ///
    /// Every block that the edit leaves alone keeps its source byte for byte,
    /// as does the frontmatter. A changed block is rewritten as narrowly as
    /// possible. The new document goes to standard output, and one line saying
    /// what was rewritten goes to standard error: `splice: merged=N rendered=N
    /// added_or_removed=N full_rewrite=BOOL lossy=BOOL`. `lossy=true` means
    /// JFM cannot say the edited ADF exactly.
    #[command(name = "splice")]
    Splice(SpliceCommand),
}

impl ConvertCommand {
    /// Executes the convert command.
    pub fn execute(self) -> Result<()> {
        match self.command {
            ConvertSubcommands::ToAdf(cmd) => cmd.execute(),
            ConvertSubcommands::FromAdf(cmd) => cmd.execute(),
            ConvertSubcommands::Splice(cmd) => cmd.execute(),
        }
    }
}

/// Converts JFM markdown to ADF JSON.
#[derive(Parser)]
pub struct ToAdfCommand {
    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Outputs compact JSON instead of pretty-printed.
    #[arg(long)]
    pub compact: bool,

    /// Skips Confluence ADF nesting validation. By default, the converted
    /// document is checked against the known Confluence content-model rules
    /// (e.g., `expand` cannot appear inside `panel`); pass this flag to print
    /// invalid ADF anyway, for inspection or debugging.
    #[arg(long)]
    pub no_validate: bool,

    /// Prints `{"adf": …, "sourceMap": […]}`: the document, and for each of
    /// its top-level blocks, in order, the `startLine` and `endLine` in the
    /// input it was read from. Lines count from 1, frontmatter included, and
    /// `endLine` is the block's last line.
    #[arg(long)]
    pub source_map: bool,

    /// Adds `"textMap": […]` to what `--source-map` prints: for stretches of the
    /// document's text, the `line` and `column` in the input where each stands,
    /// so that an editor can carry a cursor between the two. Takes longer on a
    /// large document.
    #[arg(long, requires = "source_map")]
    pub text_map: bool,
}

impl ToAdfCommand {
    /// Reads markdown input and outputs ADF JSON.
    pub fn execute(self) -> Result<()> {
        let input = read_input(self.file.as_deref())?;
        let validate = !self.no_validate;
        let json = if self.source_map {
            jfm_to_mapped_adf_json(&input, self.compact, validate, self.text_map)?
        } else {
            jfm_to_adf_json(&input, self.compact, validate)?
        };
        print_document(&format!("{json}\n"), Document::Json);
        Ok(())
    }
}

/// Converts JFM to ADF JSON: what `convert to-adf` prints and the
/// `atlassian_convert` MCP tool returns for `to-adf`.
///
/// A whole document (as `read` produces it) loses its frontmatter first. With
/// `validate`, the result is checked against the ADF content model and any
/// violation is reported with its `line:column` in the body (counted after
/// the frontmatter, as by every surface that takes a body alone).
///
/// # Errors
///
/// Returns an error if the frontmatter is malformed, if `validate` is set and
/// the document violates the content model, or if serialisation fails.
pub fn jfm_to_adf_json(input: &str, compact: bool, validate: bool) -> Result<String> {
    let body = markdown_body(input)?;
    let doc = markdown_to_adf(&body)?;

    if validate {
        validate_with_source(&doc, Some(&body))?;
    }

    to_json(&doc, compact)
}

/// The lines of the input, counted from 1, that one top-level block was read
/// from.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceLines {
    start_line: usize,
    end_line: usize,
}

/// [`jfm_to_adf_json`], with the source lines of each top-level block and, with
/// `with_text`, the source positions of the text: what
/// `convert to-adf --source-map` prints.
fn jfm_to_mapped_adf_json(
    input: &str,
    compact: bool,
    validate: bool,
    with_text: bool,
) -> Result<String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Mapped {
        adf: AdfDocument,
        source_map: Vec<SourceLines>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text_map: Option<Vec<TextRun>>,
    }

    let body = markdown_body(input)?;
    let (adf, spans) = markdown_to_adf_spanned(&body)?;

    if validate {
        validate_with_source(&adf, Some(&body))?;
    }

    let mut text_map = with_text.then(|| text_runs(&body, &adf.content, &spans));

    // What `body` leaves out comes before it.
    let skipped = input[..input.len() - body.len()].matches('\n').count();
    let source_map = spans
        .into_iter()
        .map(|span| SourceLines {
            start_line: skipped + span.start + 1,
            end_line: skipped + span.end,
        })
        .collect();
    for run in text_map.iter_mut().flatten() {
        run.line += skipped;
    }
    to_json(
        &Mapped {
            adf,
            source_map,
            text_map,
        },
        compact,
    )
}

fn to_json(value: &impl Serialize, compact: bool) -> Result<String> {
    if compact {
        serde_json::to_string(value).context("Failed to serialize ADF JSON")
    } else {
        serde_json::to_string_pretty(value).context("Failed to serialize ADF JSON")
    }
}

/// Converts ADF JSON to JFM markdown.
#[derive(Parser)]
pub struct FromAdfCommand {
    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Omit localId attributes from output. For reading only — do NOT write
    /// stripped output back to Confluence, as localIds identify task items and
    /// other stateful nodes. Inline-comment annotation-id spans are kept.
    #[arg(long)]
    pub strip_local_ids: bool,
}

impl FromAdfCommand {
    /// Reads ADF JSON and outputs JFM markdown.
    pub fn execute(self) -> Result<()> {
        let input = read_input(self.file.as_deref())?;
        let markdown = adf_json_to_jfm(&input, self.strip_local_ids)?;
        print_document(&markdown, Document::Text);
        Ok(())
    }
}

/// Renders ADF JSON as JFM: what `convert from-adf` prints and the
/// `atlassian_convert` MCP tool returns for `from-adf`.
///
/// # Errors
///
/// Returns an error if `input` is not an ADF JSON document or cannot be
/// rendered.
pub fn adf_json_to_jfm(input: &str, strip_local_ids: bool) -> Result<String> {
    let doc = AdfDocument::from_json_str(input)?;
    let opts = RenderOptions { strip_local_ids };
    adf_to_markdown_with_options(&doc, &opts)
}

/// Writes edited ADF back into its JFM source.
#[derive(Parser)]
pub struct SpliceCommand {
    /// The JFM file the ADF was read from.
    pub original: String,

    /// The edited ADF JSON (reads from stdin if omitted or "-").
    pub edited: Option<String>,
}

impl SpliceCommand {
    /// Prints the new JFM, and on stderr how much had to be rewritten.
    pub fn execute(self) -> Result<()> {
        let original = read_input(Some(&self.original))?;
        let edited = AdfDocument::from_json_str(&read_input(self.edited.as_deref())?)?;
        let spliced = splice(&original, &edited)?;
        safe_eprintln!("splice: {}", spliced.report());
        print_document(&spliced.jfm, Document::Text);
        Ok(())
    }
}

/// Reads input from a file path or stdin.
fn read_input(file: Option<&str>) -> Result<String> {
    match file {
        Some("-") | None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("Failed to read from stdin")?;
            Ok(buf)
        }
        Some(path) => {
            fs::read_to_string(path).with_context(|| format!("Failed to read file: {path}"))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn read_input_from_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("input.md");
        fs::write(&file_path, "# Hello\n\nBody text").unwrap();

        let content = read_input(Some(file_path.to_str().unwrap())).unwrap();
        assert_eq!(content, "# Hello\n\nBody text");
    }

    #[test]
    fn read_input_missing_file() {
        let result = read_input(Some("/nonexistent/path/file.md"));
        assert!(result.is_err());
    }

    #[test]
    fn source_map_counts_the_lines_of_the_whole_input() {
        let input = "---\ntype: confluence\n---\n\n# T\n{localId=a}\n\nwrapped\ntext\n\n- a\n\n- b\n\n\n```\nx\n\ny\n```\n";
        let json: serde_json::Value =
            serde_json::from_str(&jfm_to_mapped_adf_json(input, true, true, false).unwrap())
                .unwrap();
        let ranges: Vec<(u64, u64)> = json["sourceMap"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["startLine"].as_u64().unwrap(),
                    r["endLine"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(ranges, [(5, 6), (8, 9), (11, 13), (16, 20)]);
        let plain: serde_json::Value =
            serde_json::from_str(&jfm_to_adf_json(input, true, true).unwrap()).unwrap();
        assert_eq!(json["adf"], plain);
    }

    #[test]
    fn text_map_counts_the_lines_of_the_whole_input() {
        let input = "---\ntype: confluence\n---\n\n- **hi**\n";
        let json: serde_json::Value =
            serde_json::from_str(&jfm_to_mapped_adf_json(input, true, true, true).unwrap())
                .unwrap();
        assert_eq!(
            json["textMap"],
            serde_json::json!([
                { "path": [0, 0, 0, 0], "offset": 0, "line": 5, "column": 5, "length": 2 }
            ])
        );
    }

    #[test]
    fn source_map_of_nothing_is_empty() {
        let json = jfm_to_mapped_adf_json("", true, true, false).unwrap();
        assert!(json.contains("\"sourceMap\":[]"), "{json}");
    }

    #[test]
    fn splice_and_source_map_run_from_files() {
        let temp_dir = tempfile::tempdir().unwrap();
        let original = temp_dir.path().join("page.md");
        let edited = temp_dir.path().join("page.json");
        fs::write(&original, "one\n").unwrap();
        fs::write(&edited, jfm_to_adf_json("two\n", true, true).unwrap()).unwrap();
        let path = |p: &std::path::Path| p.to_str().unwrap().to_string();

        let splice = SpliceCommand {
            original: path(&original),
            edited: Some(path(&edited)),
        };
        assert!(ConvertCommand {
            command: ConvertSubcommands::Splice(splice),
        }
        .execute()
        .is_ok());
        let to_adf = ToAdfCommand {
            file: Some(path(&original)),
            compact: true,
            no_validate: false,
            source_map: true,
            text_map: false,
        };
        assert!(to_adf.execute().is_ok());
    }

    #[test]
    fn to_adf_from_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("input.md");
        fs::write(&file_path, "# Title\n\nParagraph.").unwrap();

        let cmd = ToAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            compact: false,
            no_validate: false,
            source_map: false,
            text_map: false,
        };
        assert!(cmd.execute().is_ok());
    }

    #[test]
    fn to_adf_compact_from_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("input.md");
        fs::write(&file_path, "Hello world").unwrap();

        let cmd = ToAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            compact: true,
            no_validate: false,
            source_map: false,
            text_map: false,
        };
        assert!(cmd.execute().is_ok());
    }

    #[test]
    fn to_adf_rejects_invalid_nesting_by_default() {
        // Issue #714: default validation should refuse to print invalid ADF.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.md");
        fs::write(
            &file_path,
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::",
        )
        .unwrap();

        let cmd = ToAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            compact: true,
            no_validate: false,
            source_map: false,
            text_map: false,
        };
        let err = cmd.execute().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[test]
    fn to_adf_no_validate_prints_invalid_nesting() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.md");
        fs::write(
            &file_path,
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::",
        )
        .unwrap();

        let cmd = ToAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            compact: true,
            no_validate: true,
            source_map: false,
            text_map: false,
        };
        assert!(cmd.execute().is_ok());
    }

    #[test]
    fn jfm_to_adf_json_validates_unless_told_not_to() {
        let nested = "> > nested\n";
        let err = jfm_to_adf_json(nested, false, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`blockquote` cannot be a child of `blockquote`"),
            "{err}"
        );
        assert!(err.contains("at line 1, column 5"), "{err}");

        let out = jfm_to_adf_json(nested, true, false).unwrap();
        assert_eq!(out.matches(r#""type":"blockquote""#).count(), 2, "{out}");
    }

    #[test]
    fn jfm_to_adf_json_pretty_or_compact() {
        let pretty = jfm_to_adf_json("Hello", false, true).unwrap();
        let compact = jfm_to_adf_json("Hello", true, true).unwrap();
        assert!(pretty.contains('\n'));
        assert!(!compact.contains('\n'));
        let value = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap();
        assert_eq!(value(&pretty), value(&compact));
    }

    #[test]
    fn jfm_to_adf_json_drops_a_documents_frontmatter() {
        let document = "---\ntype: confluence\nid: '123456'\n---\n\nBody\n";
        assert_eq!(
            jfm_to_adf_json(document, true, true).unwrap(),
            jfm_to_adf_json("Body\n", true, true).unwrap()
        );
    }

    #[test]
    fn adf_json_to_jfm_keeps_or_strips_local_ids() {
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","attrs":{"localId":"abc-123"},"content":[{"type":"text","text":"Body"}]}]}"#;
        let kept = adf_json_to_jfm(adf, false).unwrap();
        let stripped = adf_json_to_jfm(adf, true).unwrap();
        assert!(kept.contains("abc-123"), "{kept}");
        assert!(!stripped.contains("abc-123"), "{stripped}");
        assert!(stripped.contains("Body"), "{stripped}");
        assert!(adf_json_to_jfm("not json", false).is_err());
    }

    #[test]
    fn from_adf_from_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("input.json");
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf).unwrap();

        let cmd = FromAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            strip_local_ids: false,
        };
        assert!(cmd.execute().is_ok());
    }

    #[test]
    fn from_adf_invalid_json() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.json");
        fs::write(&file_path, "not json").unwrap();

        let cmd = FromAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            strip_local_ids: false,
        };
        assert!(cmd.execute().is_err());
    }

    #[test]
    fn from_adf_null_input_succeeds() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("null.json");
        fs::write(&file_path, "null").unwrap();

        let cmd = FromAdfCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            strip_local_ids: false,
        };
        assert!(cmd.execute().is_ok());
    }

    #[test]
    fn convert_command_to_adf_dispatch() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("input.md");
        fs::write(&file_path, "# Test").unwrap();

        let cmd = ConvertCommand {
            command: ConvertSubcommands::ToAdf(ToAdfCommand {
                file: Some(file_path.to_str().unwrap().to_string()),
                compact: false,
                no_validate: false,
                source_map: false,
                text_map: false,
            }),
        };
        assert!(cmd.execute().is_ok());
    }

    #[test]
    fn convert_command_from_adf_dispatch() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("input.json");
        let adf = r#"{"version":1,"type":"doc","content":[]}"#;
        fs::write(&file_path, adf).unwrap();

        let cmd = ConvertCommand {
            command: ConvertSubcommands::FromAdf(FromAdfCommand {
                file: Some(file_path.to_str().unwrap().to_string()),
                strip_local_ids: false,
            }),
        };
        assert!(cmd.execute().is_ok());
    }
}
