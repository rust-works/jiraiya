//! Filesystem path helpers: the home directory, and sanitising names from
//! the server.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The current user's home directory, as [`dirs::home_dir`] finds it.
///
/// A Windows test build reads a non-empty `HOME` first. On Unix
/// `dirs::home_dir` already does that, but on Windows it asks the system for
/// the profile folder, so the tests that point `HOME` at a temporary directory
/// would otherwise read and write the real `~\.jiraiya`
/// (rust-works/jiraiya#331).
pub(crate) fn home_dir() -> Option<PathBuf> {
    #[cfg(all(test, windows))]
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    dirs::home_dir()
}

/// Returns a safe, single-component filename for an attachment.
///
/// Attachment titles are remote-controlled, so strip everything but the final
/// path component to prevent a malicious title (e.g. `../../etc/passwd`) from
/// escaping the destination directory. Falls back to the attachment ID when
/// the title has no usable file name.
pub(crate) fn attachment_filename(title: &str, id: &str) -> String {
    Path::new(title)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .unwrap_or_else(|| format!("attachment-{}", id_component(id)))
}

/// A server-supplied ID made safe to use inside a file name: anything but ASCII
/// letters, digits, `-` and `_` becomes `_`.
pub(crate) fn id_component(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() => c,
            '-' | '_' => c,
            _ => '_',
        })
        .collect()
}

/// Where each `(title, id)` attachment of one download goes in `dir`, in order.
///
/// Attachments whose [`attachment_filename`] is the same, even if only when
/// case is ignored, as some filesystems do, each get their ID in the name, so
/// none replaces another.
pub(crate) fn attachment_destinations<'a>(
    dir: &Path,
    attachments: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<PathBuf> {
    let named: Vec<(String, &str)> = attachments
        .into_iter()
        .map(|(title, id)| (attachment_filename(title, id), id))
        .collect();
    let mut uses: HashMap<String, usize> = HashMap::new();
    for (name, _) in &named {
        *uses.entry(name.to_lowercase()).or_default() += 1;
    }
    // The names that stay as they are, which a renamed one must avoid.
    let mut taken: HashSet<String> = uses
        .iter()
        .filter(|(_, count)| **count == 1)
        .map(|(name, _)| name.clone())
        .collect();

    named
        .into_iter()
        .map(|(name, id)| {
            if uses[&name.to_lowercase()] == 1 {
                return dir.join(name);
            }
            let mut renamed = filename_with_suffix(&name, &id_component(id));
            let mut attempt = 1;
            while !taken.insert(renamed.to_lowercase()) {
                attempt += 1;
                renamed = filename_with_suffix(&name, &format!("{}-{attempt}", id_component(id)));
            }
            dir.join(renamed)
        })
        .collect()
}

/// `name` with `-suffix` before its extension.
pub(crate) fn filename_with_suffix(name: &str, suffix: &str) -> String {
    match name.rfind('.') {
        // A leading dot starts a hidden file's name, not an extension.
        Some(dot) if dot > 0 => format!("{}-{suffix}{}", &name[..dot], &name[dot..]),
        _ => format!("{name}-{suffix}"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn attachment_filename_keeps_plain_name() {
        assert_eq!(attachment_filename("diagram.png", "att-1"), "diagram.png");
    }

    #[test]
    fn attachment_filename_strips_path_traversal() {
        assert_eq!(attachment_filename("../../etc/passwd", "att-1"), "passwd");
    }

    #[test]
    fn attachment_filename_strips_absolute_path() {
        assert_eq!(attachment_filename("/etc/passwd", "att-1"), "passwd");
    }

    #[test]
    fn attachment_filename_falls_back_to_id() {
        assert_eq!(attachment_filename("", "att-1"), "attachment-att-1");
        assert_eq!(attachment_filename("..", "att-9"), "attachment-att-9");
    }

    #[test]
    fn no_server_value_names_a_file_outside_the_directory() {
        let hostile = [
            "",
            ".",
            "..",
            "/",
            "../x",
            "a/../..",
            "/etc/passwd",
            "x/",
            "./.",
        ];
        for title in hostile {
            for id in ["1", "../../up", "/abs", ".."] {
                let name = attachment_filename(title, id);
                assert_eq!(
                    Path::new("out").join(&name).parent(),
                    Some(Path::new("out")),
                    "{title:?} {id:?} -> {name:?}"
                );
                assert!(
                    !matches!(name.as_str(), "" | "." | ".."),
                    "{title:?} {id:?} -> {name:?}"
                );
            }
        }
        assert_eq!(id_component("../a b/1_2-c"), "___a_b_1_2-c");
    }

    fn names(attachments: &[(&str, &str)]) -> Vec<String> {
        attachment_destinations(Path::new("d"), attachments.iter().copied())
            .into_iter()
            .map(|path| path.strip_prefix("d").unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn destinations_keep_distinct_names() {
        assert_eq!(names(&[("a.txt", "1"), ("b.txt", "2")]), ["a.txt", "b.txt"]);
    }

    #[test]
    fn destinations_tell_shared_names_apart_by_id() {
        assert_eq!(
            names(&[
                ("image.png", "10"),
                ("Image.PNG", "11"),
                (".env", "12"),
                (".env", "13"),
                ("notes", "14"),
                ("x/notes", "15"),
                ("other.txt", "16"),
            ]),
            [
                "image-10.png",
                "Image-11.PNG",
                ".env-12",
                ".env-13",
                "notes-14",
                "notes-15",
                "other.txt",
            ]
        );
    }

    #[test]
    fn destinations_avoid_a_name_another_attachment_already_has() {
        assert_eq!(
            names(&[("a.txt", "1"), ("a.txt", "2"), ("a-1.txt", "3")]),
            ["a-1-2.txt", "a-2.txt", "a-1.txt"]
        );
    }
}
