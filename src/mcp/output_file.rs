//! Shared helper for MCP read-style tools that optionally write to disk.
//!
//! Large pages returned inline by MCP tools can blow past the assistant's
//! context window. When a caller supplies an `output_file`, the rendered
//! content is written to disk and the tool returns a short YAML summary
//! pointing at the file so the assistant can page through it via its
//! filesystem read tool. See issue #631 for the motivating use case.
//!
//! The destination is resolved and checked by [`OutputFile::prepare`] before
//! anything is fetched:
//!
//! - A leading `~` names the home directory, and a relative path resolves
//!   against the server's working directory, which the client chose and the
//!   assistant cannot see. The summary therefore reports the absolute,
//!   canonical path that was written.
//! - An existing file is replaced only with `overwrite`, as the download tools
//!   do, so a name already in use does not destroy what is there. The new
//!   file is renamed into place, so a symbolic link there is replaced rather
//!   than written through.
//! - The server's own streams are refused: its standard output carries the
//!   MCP protocol, which the content would corrupt.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::utils::download::{ensure_not_overwritten, names_a_stream, save_download};

/// Summary returned to the assistant when a read tool wrote its output to a
/// file rather than returning the content inline.
#[derive(Debug, Serialize)]
pub struct WriteFileSummary {
    /// Absolute, canonical path the content was written to.
    pub path: String,
    /// Number of bytes written.
    pub bytes: usize,
    /// Output format identifier (e.g. `"jfm"`, `"adf"`).
    pub format: String,
}

/// A resolved `output_file` destination, checked before the content is fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFile {
    path: PathBuf,
    overwrite: bool,
}

impl OutputFile {
    /// Resolves `path` (see the module docs) and fails if a file is already
    /// there, unless `overwrite`.
    pub fn prepare(path: &str, overwrite: bool) -> Result<Self> {
        let path = resolve_output_path(path, dirs::home_dir().as_deref())?;
        if names_a_stream(&path) {
            anyhow::bail!(
                "output_file {} names one of the MCP server's own streams, which carry the \
                 protocol. Choose a file.",
                path.display()
            );
        }
        ensure_not_overwritten(&path, overwrite)?;
        Ok(Self { path, overwrite })
    }

    /// Writes `content` and returns a YAML-encoded [`WriteFileSummary`].
    ///
    /// The write itself refuses a file that appeared since [`Self::prepare`],
    /// unless `overwrite`, and replaces one without ever leaving it half
    /// written.
    pub fn write_yaml(&self, content: &str, format: &str) -> Result<String> {
        save_download(&self.path, content.as_bytes(), self.overwrite)?;
        let written = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let summary = WriteFileSummary {
            path: written.to_string_lossy().into_owned(),
            bytes: content.len(),
            format: format.to_string(),
        };
        serde_norway::to_string(&summary).context("Failed to serialize write summary as YAML")
    }
}

/// Resolves a read tool's optional `output_file` parameter with
/// [`OutputFile::prepare`]; `overwrite` defaults to false.
pub fn prepare_output_file(
    output_file: Option<&str>,
    overwrite: Option<bool>,
) -> Result<Option<OutputFile>> {
    output_file
        .map(|path| OutputFile::prepare(path, overwrite.unwrap_or(false)))
        .transpose()
}

/// Expands a leading `~` to `home` and makes `path` absolute against the
/// current directory.
fn resolve_output_path(path: &str, home: Option<&Path>) -> Result<PathBuf> {
    let rest = path
        .strip_prefix('~')
        .filter(|rest| rest.chars().next().is_none_or(std::path::is_separator));
    let expanded = match rest {
        Some(rest) => home
            .context("Cannot expand `~` in output_file: no home directory is known")?
            .join(rest.trim_start_matches(std::path::is_separator)),
        None => PathBuf::from(path),
    };
    std::path::absolute(&expanded).with_context(|| format!("Invalid output_file {path:?}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str, overwrite: bool) -> Result<String> {
        OutputFile::prepare(path.to_str().unwrap(), overwrite)?.write_yaml(content, "jfm")
    }

    fn canonical(path: &Path) -> String {
        std::fs::canonicalize(path)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn writes_content_and_summarises() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.md");

        let yaml = write(&path, "hello world", false).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello world");
        assert!(
            yaml.contains(&format!("path: {}", canonical(&path))),
            "{yaml}"
        );
        assert!(yaml.contains("bytes: 11"));
        assert!(yaml.contains("format: jfm"));
    }

    #[test]
    fn an_existing_file_is_kept_without_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.md");
        std::fs::write(&path, "old").unwrap();

        let error = write(&path, "new", false).unwrap_err().to_string();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert!(error.contains("Refusing to overwrite"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("overwrite: true"), "{error}");
    }

    #[test]
    fn a_file_that_appears_after_prepare_is_kept_without_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.md");
        let output = OutputFile::prepare(path.to_str().unwrap(), false).unwrap();
        std::fs::write(&path, "old").unwrap();

        output.write_yaml("new", "jfm").unwrap_err();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }

    #[test]
    fn an_existing_file_is_replaced_with_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.md");
        std::fs::write(&path, "old").unwrap();

        write(&path, "new", true).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn the_summary_reports_the_canonical_path() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        let path = tmp.path().join("sub").join("..").join("out.md");

        let yaml = write(&path, "x", false).unwrap();

        let expected = canonical(&tmp.path().join("out.md"));
        assert!(yaml.contains(&format!("path: {expected}")), "{yaml}");
    }

    #[test]
    fn a_relative_path_resolves_against_the_current_directory() {
        let resolved = resolve_output_path("notes.md", None).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, std::env::current_dir().unwrap().join("notes.md"));
    }

    #[test]
    fn a_leading_tilde_names_the_home_directory() {
        let home = Path::new("/home/someone");
        assert_eq!(
            resolve_output_path("~/notes/a.md", Some(home)).unwrap(),
            home.join("notes/a.md")
        );
        assert_eq!(resolve_output_path("~", Some(home)).unwrap(), home);
        // Only the current user's home: `~user` and an inner `~` are literal.
        assert!(resolve_output_path("~other/a.md", Some(home))
            .unwrap()
            .ends_with("~other/a.md"));
        assert_eq!(
            resolve_output_path("/tmp/~/a.md", Some(home)).unwrap(),
            Path::new("/tmp/~/a.md")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_servers_own_streams_are_refused() {
        for path in ["/dev/stdout", "/dev/stderr", "/dev/fd/1"] {
            let error = OutputFile::prepare(path, true).unwrap_err();
            assert!(error.to_string().contains("own streams"), "{path}: {error}");
        }
    }

    #[test]
    fn a_tilde_without_a_home_directory_is_an_error() {
        let error = resolve_output_path("~/a.md", None).unwrap_err();
        assert!(error.to_string().contains("home directory"), "{error}");
    }

    #[test]
    fn an_empty_path_is_an_error() {
        let error = OutputFile::prepare("", false).unwrap_err();
        assert!(error.to_string().contains("Invalid output_file"), "{error}");
    }

    #[test]
    fn reports_byte_count_for_unicode() {
        let tmp = tempfile::tempdir().unwrap();
        // "héllo" = 6 bytes (é is 2 bytes in UTF-8).
        let yaml = write(&tmp.path().join("out.md"), "héllo", false).unwrap();
        assert!(yaml.contains("bytes: 6"));
    }

    #[test]
    fn errors_on_invalid_path() {
        let err = write(Path::new("/nonexistent_dir_zxq/file.txt"), "data", false).unwrap_err();
        assert!(err.to_string().contains("Failed to write"), "{err}");
    }

    #[test]
    fn uses_supplied_format_label() {
        let tmp = tempfile::tempdir().unwrap();
        let output = OutputFile::prepare(tmp.path().join("out.json").to_str().unwrap(), false);
        let yaml = output.unwrap().write_yaml("{}", "adf").unwrap();
        assert!(yaml.contains("format: adf"));
    }
}
