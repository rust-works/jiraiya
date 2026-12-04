//! Filesystem path helpers: the home directory, and sanitising names from
//! the server.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::utils::terminal;

/// The current user's home directory, as [`dirs::home_dir`] finds it.
///
/// A Windows debug or test build reads a non-empty `HOME` first; a release
/// build does not. On Unix `dirs::home_dir` already does that, but on Windows
/// it asks the system for the profile folder, so a test that points `HOME` at
/// a temporary directory, for the library or for a binary it spawns, would
/// otherwise read and write the real `~\.jiraiya` (rust-works/jiraiya#331,
/// rust-works/jiraiya#604).
pub(crate) fn home_dir() -> Option<PathBuf> {
    #[cfg(all(windows, any(test, debug_assertions)))]
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    dirs::home_dir()
}

/// Returns a safe, single-component filename to save a download of an
/// attachment under.
///
/// Attachment titles are remote-controlled. A file name is read on a terminal,
/// so it goes through [`terminal::line`], which removes control and
/// bidirectional characters (rust-works/jiraiya#587), and then only its final
/// path component is kept, to prevent a malicious title (e.g.
/// `../../etc/passwd`) from escaping the destination directory. A name that had
/// to be sanitised does not end in a space or a dot. Falls back to the
/// attachment ID when this leaves no usable file name.
pub(crate) fn attachment_filename(title: &str, id: &str) -> String {
    // Sanitised first, since removing a character can leave `..`.
    let line = terminal::line(title);
    let sanitised = line != title;
    final_component(&line)
        .map(|name| {
            // Windows drops these from the end of a name, which would make one
            // file of this attachment and one named without them.
            if sanitised {
                name.trim_end_matches([' ', '.']).to_string()
            } else {
                name
            }
        })
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback_filename(id))
}

/// [`attachment_filename`] for a temporary file that only carries an
/// attachment to another upload, which names it after the file: the title's
/// characters are kept as the site holds them.
pub(crate) fn upload_filename(title: &str, id: &str) -> String {
    final_component(title).unwrap_or_else(|| fallback_filename(id))
}

/// The last component of `title` as a path, if it can name a file.
fn final_component(title: &str) -> Option<String> {
    Path::new(title)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
}

/// The name of an attachment whose title gives none.
fn fallback_filename(id: &str) -> String {
    format!("attachment-{}", id_component(id))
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
    fn attachment_filename_removes_control_and_bidirectional_characters() {
        for (title, expected) in [
            ("a\u{1b}[2J\u{7}.txt", "a[2J.txt"),
            ("a\0b\u{7f}\u{9b}c", "abc"),
            ("invoice\u{202e}gpj.exe", "invoicegpj.exe"),
            ("\u{2066}x\u{2069}\u{200f}.png", "x.png"),
            ("two\r\nlines\ttabbed", "two lines tabbed"),
            // Other text is kept.
            (
                "Zoë שלום \u{1f469}\u{200d}\u{1f680}.png",
                "Zoë שלום \u{1f469}\u{200d}\u{1f680}.png",
            ),
        ] {
            assert_eq!(attachment_filename(title, "att-1"), expected, "{title:?}");
        }
    }

    #[test]
    fn attachment_filename_falls_back_when_nothing_visible_is_left() {
        for title in [
            "\u{1b}",
            "\n\t",
            ".\u{1b}.",
            "\u{202e}..",
            "x/.\u{7}.",
            ".\u{200e}",
        ] {
            assert_eq!(attachment_filename(title, "7"), "attachment-7", "{title:?}");
        }
    }

    #[test]
    fn a_sanitised_name_does_not_end_in_a_space_or_a_dot() {
        for (title, expected) in [
            ("a.txt\n", "a.txt"),
            ("a.txt\t\r\n", "a.txt"),
            ("a.txt \u{1b}", "a.txt"),
            ("a.txt.\u{202e}", "a.txt"),
            (" \u{1b}.env", " .env"),
            ("...\u{7}", "attachment-7"),
        ] {
            assert_eq!(attachment_filename(title, "7"), expected, "{title:?}");
        }
        // A title with nothing to remove is kept as it is.
        for title in ["a.txt ", "a.txt.", "..."] {
            assert_eq!(attachment_filename(title, "7"), title);
        }
    }

    #[test]
    fn upload_filename_keeps_the_characters_of_the_title() {
        for title in ["a\u{200f}b.txt", "a\u{1b}b", "  "] {
            assert_eq!(upload_filename(title, "7"), title);
        }
        assert_eq!(upload_filename("../x\u{202e}", "7"), "x\u{202e}");
        assert_eq!(upload_filename("..", "7"), "attachment-7");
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
            ".\u{1b}.",
            "..\u{202e}/x\u{0}/.\u{9b}.",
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
    fn destinations_tell_apart_names_that_differ_only_in_removed_characters() {
        assert_eq!(
            names(&[
                ("a.txt", "1"),
                ("a\u{1b}.txt", "2"),
                ("A\u{202e}.TXT", "3"),
                ("\u{7}", "4"),
                ("attachment-4", "5"),
            ]),
            [
                "a-1.txt",
                "a-2.txt",
                "A-3.TXT",
                "attachment-4-4",
                "attachment-4-5",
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
