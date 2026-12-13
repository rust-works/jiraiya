//! Filesystem path helpers: the home directory, sanitising names from the
//! server, and showing paths in messages.
//!
//! The rules for a Windows file name are chosen by a parameter, so that they
//! are tested on every platform.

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

/// `path` as a message shows it: without the `\\?\` prefix of the canonical
/// paths Windows gives, so `\\?\C:\dir` reads `C:\dir` and
/// `\\?\UNC\server\share` reads `\\server\share`. Any other path is shown as it
/// is; on other platforms no canonical path starts with the prefix.
///
/// For messages only. The result names every component as it is, but Windows
/// may read it as another file (it drops a dot or a space from the end of a
/// name), so open and compare `path` itself. A path a caller may open is
/// reported with [`openable_path`].
pub(crate) fn display_path(path: &Path) -> String {
    let shown = path.display().to_string();
    if let Some(share) = shown.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    match shown.strip_prefix(r"\\?\") {
        // Only a drive: `\\?\Volume{…}\` means nothing without the prefix.
        Some(rest) if starts_with_a_drive(rest) => rest.to_string(),
        _ => shown,
    }
}

/// Whether `path` starts at the root of a drive, as `C:\` does.
fn starts_with_a_drive(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
}

/// Windows' `MAX_PATH`: the UTF-16 units a path may take, the terminating NUL
/// among them, without long path support.
const WINDOWS_MAX_PATH: usize = 260;

/// `path` as a result reports it to a caller that may open it: as
/// [`display_path`] shows it, or in full where that short form may not open the
/// same file. Windows takes a `\\?\` path as it is. In any other it drops a
/// dot or a space from the end of a name and reads a device's name as the
/// device, and a program without long path support cannot open one of
/// [`WINDOWS_MAX_PATH`] UTF-16 units or more.
// Only the MCP server's results report such a path so far.
#[cfg_attr(not(feature = "mcp"), allow(dead_code))]
pub(crate) fn openable_path(path: &Path) -> String {
    let shown = display_path(path);
    // Without the prefix to drop, both forms are the same.
    let opens_the_same_file = shown.encode_utf16().count() < WINDOWS_MAX_PATH
        && shown
            .split('\\')
            .all(|name| !name.ends_with([' ', '.']) && !names_a_windows_device(name));
    if opens_the_same_file {
        shown
    } else {
        path.display().to_string()
    }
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
///
/// On Windows the name is also one that a file can have there, so that the
/// content goes to a file of that name (rust-works/jiraiya#619):
/// [`WINDOWS_RESERVED`] characters become `_`, no name ends in a space or a
/// dot, and a device's name gets `_` in front.
pub(crate) fn attachment_filename(title: &str, id: &str) -> String {
    attachment_filename_on(title, id, cfg!(windows))
}

/// [`attachment_filename`] on Windows if `windows`, and elsewhere if not.
fn attachment_filename_on(title: &str, id: &str, windows: bool) -> String {
    // Sanitised first, since removing a character can leave `..`.
    let line = terminal::line(title);
    let name = if windows {
        windows_filename(&line)
    } else {
        let sanitised = line != title;
        final_component(&line, &['/']).map(|name| {
            // Windows drops these from the end of a name, which would make one
            // file of this attachment and one named without them.
            if sanitised {
                without_trailing_dots_and_spaces(name).to_string()
            } else {
                name.to_string()
            }
        })
    };
    name.filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback_filename(id))
}

/// The characters, besides control characters and the separators `/` and `\`,
/// that Windows does not allow in a file name. After a name, `:` addresses
/// another stream of that file on NTFS.
const WINDOWS_RESERVED: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

/// The final component of `line` as the name of a Windows file, possibly
/// empty, if there is one.
fn windows_filename(line: &str) -> Option<String> {
    // Replaced before the path is split: Windows reads a leading `a:` as a
    // drive, which would cut it off the name.
    let line = line.replace(|c| WINDOWS_RESERVED.contains(&c), "_");
    let name = without_trailing_dots_and_spaces(final_component(&line, &['/', '\\'])?);
    Some(if names_a_windows_device(name) {
        format!("_{name}")
    } else {
        name.to_string()
    })
}

/// `name` as Windows would store it, which drops these from its end.
fn without_trailing_dots_and_spaces(name: &str) -> &str {
    name.trim_end_matches([' ', '.'])
}

/// Whether Windows may open a device rather than a file for `name`: what comes
/// before its first dot, less trailing spaces, is a device's name, in any case.
fn names_a_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    port.is_some_and(|number| {
        let mut digits = number.chars();
        matches!(
            digits.next(),
            Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
        ) && digits.next().is_none()
    })
}

/// The name to give the copy of an attachment on the site: the title's
/// characters are kept as the site holds them, less any path before a `/`. It
/// need not name a local file.
pub(crate) fn upload_filename(title: &str, id: &str) -> String {
    final_component(title, &['/']).map_or_else(|| fallback_filename(id), str::to_string)
}

/// The last component of `title` as a path divided by `separators`, if it can
/// name a file.
fn final_component<'a>(title: &'a str, separators: &[char]) -> Option<&'a str> {
    title
        .split(|c| separators.contains(&c))
        .rfind(|part| !matches!(*part, "" | "."))
        .filter(|part| *part != "..")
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
    attachment_destinations_on(dir, attachments, cfg!(windows))
}

/// [`attachment_destinations`] on Windows if `windows`, and elsewhere if not.
fn attachment_destinations_on<'a>(
    dir: &Path,
    attachments: impl IntoIterator<Item = (&'a str, &'a str)>,
    windows: bool,
) -> Vec<PathBuf> {
    let named: Vec<(String, &str)> = attachments
        .into_iter()
        .map(|(title, id)| (attachment_filename_on(title, id, windows), id))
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
    fn display_path_drops_the_verbatim_prefix_of_a_drive_or_a_share() {
        for (path, shown) in [
            (r"\\?\C:\Users\me\img\a.png", r"C:\Users\me\img\a.png"),
            (r"\\?\z:\", r"z:\"),
            (r"\\?\UNC\server\share\a.png", r"\\server\share\a.png"),
            // Every component is kept as it is.
            (r"\\?\C:\dir. \a.png", r"C:\dir. \a.png"),
        ] {
            assert_eq!(display_path(Path::new(path)), shown, "{path:?}");
        }
    }

    #[test]
    fn display_path_keeps_any_other_path() {
        for path in [
            "/tmp/a.png",
            "img/a.png",
            r"C:\img\a.png",
            r"\\server\share\a.png",
            r"\\?\Volume{6b0c2b2c-0000-0000-0000-100000000000}\a.png",
            r"\\?\GLOBALROOT\Device\a.png",
            r"\\?\C:",
            r"a\\?\C:\a.png",
        ] {
            assert_eq!(display_path(Path::new(path)), path);
        }
    }

    #[test]
    fn openable_path_drops_the_prefix_where_the_short_form_names_the_same_file() {
        for (path, reported) in [
            (r"\\?\C:\Users\me\out.md", r"C:\Users\me\out.md"),
            (r"\\?\z:\", r"z:\"),
            (r"\\?\UNC\server\share\out.md", r"\\server\share\out.md"),
            // A dot or a space elsewhere in a name is kept by Windows.
            (r"\\?\C:\ .dir\ out v2.md", r"C:\ .dir\ out v2.md"),
            (r"\\?\C:\console\com10.txt", r"C:\console\com10.txt"),
        ] {
            assert_eq!(openable_path(Path::new(path)), reported, "{path:?}");
        }
    }

    #[test]
    fn openable_path_keeps_the_full_form_where_the_short_one_names_another_file() {
        for path in [
            r"\\?\C:\dir\out.md.",
            r"\\?\C:\dir\out.md ",
            r"\\?\C:\dir.\out.md",
            r"\\?\C:\dir \out.md",
            r"\\?\UNC\server\share\dir.\out.md",
            r"\\?\C:\dir\NUL",
            r"\\?\C:\dir\con.md",
            r"\\?\C:\com1\out.md",
        ] {
            assert_eq!(openable_path(Path::new(path)), path);
        }
    }

    #[test]
    fn openable_path_keeps_the_full_form_of_a_path_too_long_for_windows_without_it() {
        // A path under `root` of `units` UTF-16 units, mostly of `letter`.
        let path_of = |root: &str, letter: &str, units: usize| {
            let mut path = format!(r"{root}\dir\");
            while path.encode_utf16().count() + letter.encode_utf16().count() <= units {
                path.push_str(letter);
            }
            while path.encode_utf16().count() < units {
                path.push('a');
            }
            assert_eq!(path.encode_utf16().count(), units);
            path
        };
        // One byte and one unit, two bytes and one unit, four bytes and two.
        for letter in ["a", "\u{e9}", "\u{1f600}"] {
            for (root, verbatim_root) in [
                (r"C:", r"\\?\C:"),
                (r"\\server\share", r"\\?\UNC\server\share"),
            ] {
                // 259 units and the NUL fill `MAX_PATH`.
                let short = path_of(root, letter, 259);
                let verbatim = short.replacen(root, verbatim_root, 1);
                assert_eq!(openable_path(Path::new(&verbatim)), short);

                let short = path_of(root, letter, 260);
                let verbatim = short.replacen(root, verbatim_root, 1);
                assert_eq!(openable_path(Path::new(&verbatim)), verbatim);
            }
        }
    }

    #[test]
    fn openable_path_keeps_a_path_without_the_prefix() {
        for path in [
            "/tmp/out.md",
            "/tmp/dir./out.md ",
            r"C:\dir\out.md",
            r"C:\dir.\NUL",
            r"\\?\Volume{6b0c2b2c-0000-0000-0000-100000000000}\out.md",
        ] {
            assert_eq!(openable_path(Path::new(path)), path);
        }
    }

    #[cfg(windows)]
    #[test]
    fn display_path_of_a_canonical_path_names_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.png");
        std::fs::write(&file, b"png").unwrap();

        let canonical = std::fs::canonicalize(&file).unwrap();
        assert!(canonical.display().to_string().starts_with(r"\\?\"));
        let shown = display_path(&canonical);
        assert!(!shown.contains(r"\\?\"), "{shown}");
        assert_eq!(std::fs::canonicalize(&shown).unwrap(), canonical);
    }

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
        // Off Windows, a title with nothing to remove is kept as it is.
        for title in ["a.txt ", "a.txt.", "..."] {
            assert_eq!(attachment_filename_on(title, "7", false), title);
        }
    }

    #[test]
    fn names_off_windows_keep_what_only_windows_refuses() {
        for title in [
            "a:b.txt",
            "C:x",
            "a<b>c\"d|e?f*g",
            "a\\b.txt",
            "NUL",
            "con.txt",
            " a. ",
        ] {
            assert_eq!(attachment_filename_on(title, "7", false), title);
        }
    }

    #[test]
    fn a_windows_name_has_no_reserved_character() {
        for (title, expected) in [
            ("a:b.txt", "a_b.txt"),
            // Not a drive, which would cut the first two characters off.
            ("C:x", "C_x"),
            ("notes.txt::$DATA", "notes.txt__$DATA"),
            ("a<b>c\"d|e?f*g", "a_b_c_d_e_f_g"),
            ("what? (v2).png", "what_ (v2).png"),
            ("..\\..\\x.txt", "x.txt"),
            ("\\\\server\\share\\x/", "x"),
            ("C:\\Windows\\win.ini", "win.ini"),
            ("dir/.\\a.txt\\.", "a.txt"),
            ("diagram.png", "diagram.png"),
            (".env", ".env"),
            ("Zoë שלום.png", "Zoë שלום.png"),
        ] {
            assert_eq!(
                attachment_filename_on(title, "7", true),
                expected,
                "{title:?}"
            );
        }
    }

    #[test]
    fn a_windows_name_does_not_end_in_a_space_or_a_dot() {
        for (title, expected) in [
            ("a.txt.", "a.txt"),
            ("a.txt ", "a.txt"),
            ("a.txt . ..", "a.txt"),
            (" a", " a"),
            ("...", "attachment-7"),
            (".. ", "attachment-7"),
            (" . ", "attachment-7"),
            ("..", "attachment-7"),
            ("x\\..", "attachment-7"),
            ("dir/...", "attachment-7"),
            ("", "attachment-7"),
        ] {
            assert_eq!(
                attachment_filename_on(title, "7", true),
                expected,
                "{title:?}"
            );
        }
    }

    #[test]
    fn a_windows_name_is_not_a_devices() {
        for device in [
            "CON",
            "prn",
            "Aux",
            "NUL",
            "NUL.txt",
            "nul.tar.gz",
            "NUL .txt",
            "CONIN$",
            "conout$",
            "COM0",
            "com9.log",
            "LPT1",
            "COM\u{b9}",
            "lpt\u{b3}.txt",
        ] {
            assert_eq!(
                attachment_filename_on(device, "7", true),
                format!("_{device}"),
                "{device:?}"
            );
        }
        assert_eq!(attachment_filename_on("x/NUL. ", "7", true), "_NUL");
        for name in [
            "CONSOLE", "NULL.txt", "a.NUL", " NUL", ".NUL", "_NUL", "COM", "COM10", "LPTx",
            "COMa.txt",
        ] {
            assert_eq!(attachment_filename_on(name, "7", true), name, "{name:?}");
        }
    }

    /// Titles that Windows would not store under their own names.
    const AWKWARD_ON_WINDOWS: [&str; 14] = [
        "a.txt.",
        "b.txt ",
        "c:d.txt",
        "E:f",
        "notes::$DATA",
        "g<h>i\"j|k?l*m",
        "NUL",
        "nul.txt",
        "CON .log",
        "AUX",
        "COM1",
        "LPT\u{b9}",
        "CONOUT$",
        "...",
    ];

    #[test]
    fn a_windows_name_is_the_name_of_the_file_written() {
        // On Windows this is the check itself; elsewhere it shows the names
        // can be written.
        for title in AWKWARD_ON_WINDOWS {
            let dir = tempfile::tempdir().unwrap();
            let name = attachment_filename_on(title, "7", true);
            std::fs::write(dir.path().join(&name), title).unwrap();

            let listed: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(listed, [name.as_str()], "{title:?}");
            assert_eq!(
                std::fs::read_to_string(dir.path().join(&name)).unwrap(),
                title
            );
        }
    }

    /// Why Windows needs rules of its own (rust-works/jiraiya#619).
    #[cfg(windows)]
    #[test]
    fn windows_stores_these_names_as_something_else() {
        for (name, stored) in [
            ("a.txt.", &["a.txt"][..]),
            ("a.txt ", &["a.txt"]),
            ("ab:c", &["ab"]),
            ("NUL", &[]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(name), "x").unwrap();
            let listed: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(listed, stored, "{name:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a?b"), "x").unwrap_err();
    }

    #[test]
    fn upload_filename_keeps_the_characters_of_the_title() {
        // On Windows too, whose rules are for local files only.
        for title in [
            "a\u{200f}b.txt",
            "a\u{1b}b",
            "  ",
            "a:b?.txt",
            "NUL",
            "a.txt.",
            "a\\b",
        ] {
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
    fn destinations_tell_apart_names_that_windows_would_store_as_one() {
        let attachments = [
            ("a.txt", "1"),
            ("a.txt.", "2"),
            ("A.TXT ", "3"),
            ("b:c", "4"),
            ("b?c", "5"),
            ("nul", "6"),
            ("_NUL", "8"),
        ];
        let names: Vec<String> =
            attachment_destinations_on(Path::new("d"), attachments.iter().copied(), true)
                .into_iter()
                .map(|path| path.strip_prefix("d").unwrap().display().to_string())
                .collect();
        assert_eq!(
            names,
            ["a-1.txt", "a-2.txt", "A-3.TXT", "b_c-4", "b_c-5", "_nul-6", "_NUL-8"]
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
