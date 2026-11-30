//! Resolves a filesystem path an MCP caller passes to the server.
//!
//! The assistant cannot see the server's working directory (the client chose
//! it) and has no shell to expand `~` for it. A path resolved here therefore
//! follows one rule: a leading `~` (`~/` or, on Windows, `~\`) names the home
//! directory, and a relative path resolves against the server's working
//! directory. The result is absolute, so a message that names it tells the
//! assistant exactly which file was meant.
//!
//! Every MCP parameter that names a local file or directory goes through it:
//! `output_file` on read tools ([`super::output_file`]), the `*_path` body
//! parameters on write tools ([`super::content_input`]), and the attachment
//! upload and download paths (`file_paths` and `output_dir` in
//! [`super::jira_tools`]; `file_path`, `output_path` and `output_dir` in
//! [`super::confluence_tools`]).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Resolves `path`, the value of the parameter `param`, to an absolute path.
///
/// A leading `~` expands to the home directory and a relative path is joined
/// to the current directory. `param` names the parameter in errors.
///
/// Only the current user's home is expanded: `~user` and a `~` later in the
/// path are kept literally. The path is not canonicalised, so it need not
/// exist.
pub fn resolve_local_path(path: &str, param: &str) -> Result<PathBuf> {
    resolve_with_home(path, param, crate::utils::path::home_dir().as_deref())
}

/// [`resolve_local_path`] with the home directory supplied, so tests do not
/// depend on the real one.
fn resolve_with_home(path: &str, param: &str, home: Option<&Path>) -> Result<PathBuf> {
    let rest = path
        .strip_prefix('~')
        .filter(|rest| rest.chars().next().is_none_or(std::path::is_separator));
    let expanded = match rest {
        Some(rest) => {
            let home = home.with_context(|| {
                format!("Cannot expand `~` in {param}: no home directory is known")
            })?;
            // Joining an empty rest would add a trailing separator to `~`.
            match rest.trim_start_matches(std::path::is_separator) {
                "" => home.to_path_buf(),
                rest => home.join(rest),
            }
        }
        None => PathBuf::from(path),
    };
    std::path::absolute(&expanded).with_context(|| format!("Invalid {param} {path:?}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_resolves_against_the_current_directory() {
        let resolved = resolve_with_home("notes.md", "output_file", None).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, std::env::current_dir().unwrap().join("notes.md"));
    }

    #[test]
    fn an_absolute_path_is_kept() {
        let absolute = std::env::temp_dir().join("notes.md");
        let resolved = resolve_with_home(absolute.to_str().unwrap(), "content_path", None).unwrap();
        assert_eq!(resolved, absolute);
    }

    #[test]
    fn a_leading_tilde_names_the_home_directory() {
        // Absolute on every platform, so resolving it changes nothing.
        let home = std::env::temp_dir().join("someone");
        let home = home.as_path();
        let resolve = |path| resolve_with_home(path, "output_file", Some(home)).unwrap();
        assert_eq!(resolve("~/notes/a.md"), home.join("notes/a.md"));
        assert_eq!(resolve("~"), home);
        // `Path` equality ignores a trailing separator; the text does not.
        assert_eq!(resolve("~").as_os_str(), home.as_os_str());
        assert_eq!(resolve("~/").as_os_str(), home.as_os_str());
        // Only the current user's home: `~user` and an inner `~` are literal.
        assert!(resolve("~other/a.md").ends_with("~other/a.md"));
        let inner = home.join("~").join("a.md");
        assert_eq!(resolve(inner.to_str().unwrap()), inner);
    }

    #[cfg(windows)]
    #[test]
    fn a_leading_tilde_backslash_names_the_home_directory() {
        let home = Path::new(r"C:\Users\someone");
        assert_eq!(
            resolve_with_home(r"~\notes\a.md", "content_path", Some(home)).unwrap(),
            home.join(r"notes\a.md")
        );
    }

    #[test]
    fn the_entry_point_resolves_with_the_same_rule() {
        let resolved = resolve_local_path("notes.md", "content_path").unwrap();
        assert_eq!(resolved, std::env::current_dir().unwrap().join("notes.md"));
    }

    #[test]
    fn a_tilde_without_a_home_directory_is_an_error() {
        let error = resolve_with_home("~/a.md", "content_path", None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("home directory"), "{message}");
        assert!(message.contains("content_path"), "{message}");
    }

    #[test]
    fn an_empty_path_is_an_error_naming_the_parameter() {
        let error = resolve_with_home("", "body_path", None).unwrap_err();
        assert!(error.to_string().contains("Invalid body_path"), "{error}");
    }
}
