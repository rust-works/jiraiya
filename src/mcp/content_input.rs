//! Shared helper for MCP write-style tools that accept a body either inline
//! or as a filesystem path.
//!
//! AI callers pay an O(size) generation cost to emit a large body inline
//! through a tool call — the model has to write every byte through its output
//! stream. When the body is already on disk, a `*_path` parameter lets the
//! server read it directly, sidestepping that cost. This is the write-side
//! mirror of the read-side `output_file` parameter (see [`super::output_file`]).
//! See issue #1093 for the motivating case (a 70 KB Confluence page write that
//! took minutes to emit inline versus seconds from disk).
//!
//! The path resolves as `output_file`'s does ([`super::local_path`]): a
//! leading `~` names the home directory and a relative path resolves against
//! the server's working directory. A file that cannot be read is reported by
//! its resolved, absolute path.

use anyhow::{Context, Result};

use super::local_path::resolve_local_path;
use crate::atlassian::comment_body::BlankCommentBody;

/// Resolves a body parameter supplied either inline or via a filesystem path.
///
/// Exactly one of `inline` / `path` may be set:
/// - `Ok(Some(body))` — one source was provided (a `path` is resolved with
///   [`resolve_local_path`] and read from disk as UTF-8),
/// - `Ok(None)` — neither was provided; the caller decides whether that is an
///   error, since some bodies are optional (e.g. `jira_write` may update only
///   the assignee),
/// - `Err` — both were provided (they are mutually exclusive), or the file
///   could not be read.
///
/// `field` names the inline parameter (e.g. `"content"`); the path parameter is
/// assumed to be `"{field}_path"` for error messages.
pub fn resolve_content_input(
    inline: Option<&str>,
    path: Option<&str>,
    field: &str,
) -> Result<Option<String>> {
    match (inline, path) {
        (Some(_), Some(_)) => {
            anyhow::bail!("Provide either `{field}` or `{field}_path`, not both.")
        }
        (Some(inline), None) => Ok(Some(inline.to_string())),
        (None, Some(path)) => {
            let param = format!("{field}_path");
            let path = resolve_local_path(path, &param)?;
            let body = std::fs::read_to_string(&path)
                .with_context(|| format!("Failed to read `{param}` file {}", path.display()))?;
            Ok(Some(body))
        }
        (None, None) => Ok(None),
    }
}

/// Like [`resolve_content_input`] but for a body that must be present: returns
/// an error when neither `inline` nor `path` is supplied.
///
/// Used by tools whose body is mandatory (e.g. `confluence_write`,
/// `confluence_comment_add`).
pub fn require_content_input(
    inline: Option<&str>,
    path: Option<&str>,
    field: &str,
) -> Result<String> {
    resolve_content_input(inline, path, field)?
        .ok_or_else(|| anyhow::anyhow!("Provide either `{field}` or `{field}_path`."))
}

/// Names the file in the refusal of a blank comment body that was read from
/// one.
///
/// The refusal (see [`BlankCommentBody`]) names `field` alone. Any other
/// error, and one for an inline body, is returned as it is.
pub fn name_blank_comment_file(
    err: anyhow::Error,
    path: Option<&str>,
    field: &str,
) -> anyhow::Error {
    match path {
        Some(path) if err.is::<BlankCommentBody>() => BlankCommentBody {
            input: format!("the `{field}_path` file {path}"),
        }
        .into(),
        _ => err,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn resolve_returns_inline_when_only_inline_set() {
        let got = resolve_content_input(Some("hello"), None, "content").unwrap();
        assert_eq!(got.as_deref(), Some("hello"));
    }

    #[test]
    fn resolve_reads_file_when_only_path_set() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("body.md");
        std::fs::write(&path, "from disk").unwrap();

        let got = resolve_content_input(None, Some(path.to_str().unwrap()), "content").unwrap();
        assert_eq!(got.as_deref(), Some("from disk"));
    }

    #[test]
    fn resolve_returns_none_when_neither_set() {
        let got = resolve_content_input(None, None, "content").unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn resolve_errors_when_both_set() {
        let err = resolve_content_input(Some("a"), Some("/tmp/x"), "content").unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `content` or `content_path`, not both"));
    }

    #[test]
    fn resolve_errors_with_field_name_in_message() {
        let err = resolve_content_input(Some("a"), Some("/tmp/x"), "document").unwrap_err();
        assert!(err.to_string().contains("`document` or `document_path`"));
    }

    #[test]
    fn resolve_errors_when_path_missing() {
        let err =
            resolve_content_input(None, Some("/nonexistent_zxq/nope.md"), "content").unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to read `content_path` file"));
    }

    #[test]
    fn a_missing_relative_path_is_reported_by_its_absolute_path() {
        let err = resolve_content_input(None, Some("nonexistent_zxq/nope.md"), "body").unwrap_err();
        let expected = std::env::current_dir()
            .unwrap()
            .join("nonexistent_zxq")
            .join("nope.md");
        assert_eq!(
            err.to_string(),
            format!("Failed to read `body_path` file {}", expected.display())
        );
    }

    #[test]
    fn an_invalid_path_names_the_parameter() {
        let err = resolve_content_input(None, Some(""), "description").unwrap_err();
        assert!(
            err.to_string().contains("Invalid description_path"),
            "{err}"
        );
    }

    use crate::test_support::HomeGuard;

    #[test]
    fn a_tilde_path_reads_from_the_home_directory() {
        let guard = HomeGuard::new();
        std::fs::write(guard.path().join("p.md"), "from home").unwrap();

        let got = resolve_content_input(None, Some("~/p.md"), "content").unwrap();

        assert_eq!(got.as_deref(), Some("from home"));
    }

    #[test]
    fn a_missing_tilde_path_is_reported_under_the_home_directory() {
        let guard = HomeGuard::new();

        let err = require_content_input(None, Some("~/missing.md"), "content").unwrap_err();

        let expected = guard.path().join("missing.md");
        assert_eq!(
            err.to_string(),
            format!("Failed to read `content_path` file {}", expected.display())
        );
    }

    #[test]
    fn require_errors_when_neither_set() {
        let err = require_content_input(None, None, "content").unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `content` or `content_path`."));
    }

    #[test]
    fn require_returns_body_when_path_set() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("body.md");
        std::fs::write(&path, "required body").unwrap();

        let got = require_content_input(None, Some(path.to_str().unwrap()), "content").unwrap();
        assert_eq!(got, "required body");
    }

    #[test]
    fn only_a_blank_comment_read_from_a_file_is_renamed() {
        let blank = || {
            anyhow::Error::from(BlankCommentBody {
                input: "`body`".to_string(),
            })
        };
        let named = name_blank_comment_file(blank(), Some("n.md"), "body").to_string();
        assert!(
            named.starts_with("The comment body from the `body_path` file n.md is blank"),
            "{named}"
        );
        let inline = name_blank_comment_file(blank(), None, "body").to_string();
        assert!(
            inline.starts_with("The comment body from `body` is blank"),
            "{inline}"
        );
        let other = name_blank_comment_file(anyhow::anyhow!("other"), Some("n.md"), "body");
        assert_eq!(other.to_string(), "other");
    }
}
