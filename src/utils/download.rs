//! Writing downloaded files without losing what is already on disk.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::utils::path::{filename_with_suffix, id_component};

/// How to get past a refusal to overwrite, for the CLI and for MCP.
const OVERWRITE_HINT: &str = "Pass `--overwrite` (MCP: `overwrite: true`) to replace it, or \
                              choose another destination.";

/// Whether writing to `path` would destroy something: it is a file, or a
/// symbolic link to a file or to nothing.
///
/// A directory is left for the write to report, and a device or pipe holds
/// nothing to lose. Neither does a standard stream named as a path, even when it
/// is redirected to a file.
pub(crate) fn holds_a_file(path: &Path) -> bool {
    if names_a_stream(path) {
        return false;
    }
    let Ok(entry) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if entry.is_symlink() {
        std::fs::metadata(path).map_or(true, |target| target.is_file())
    } else {
        entry.is_file()
    }
}

/// Whether `path` is how Unix names a process's own streams.
pub(crate) fn names_a_stream(path: &Path) -> bool {
    cfg!(unix)
        && (path == Path::new("/dev/stdout")
            || path == Path::new("/dev/stderr")
            || path.starts_with("/dev/fd")
            || path.starts_with("/proc/self/fd"))
}

/// Fails, before anything is downloaded, if any of `paths` holds a file.
pub(crate) fn ensure_nothing_overwritten(paths: &[PathBuf]) -> Result<()> {
    let existing: Vec<String> = paths
        .iter()
        .filter(|path| holds_a_file(path))
        .map(|path| path.display().to_string())
        .collect();
    if existing.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "Refusing to overwrite {}, which already exist{}. {OVERWRITE_HINT} Nothing was \
         downloaded.",
        existing.join(", "),
        if existing.len() == 1 { "s" } else { "" }
    );
}

/// Fails if `path` holds a file, unless `overwrite`.
pub(crate) fn ensure_not_overwritten(path: &Path, overwrite: bool) -> Result<()> {
    if overwrite || !holds_a_file(path) {
        return Ok(());
    }
    anyhow::bail!(
        "Refusing to overwrite {}, which already exists. {OVERWRITE_HINT}",
        path.display()
    );
}

/// Writes a downloaded file. A file already at `path` is replaced only with
/// `overwrite`.
pub(crate) fn save_download(path: &Path, bytes: &[u8], overwrite: bool) -> Result<()> {
    let context = || format!("Failed to write {}", path.display());
    if holds_a_file(path) {
        ensure_not_overwritten(path, overwrite)?;
        return replace_file(path, bytes).with_context(context);
    }
    if path.exists() {
        // A device or pipe takes the bytes; a directory reports an error.
        return std::fs::write(path, bytes).with_context(context);
    }
    // `create_new` also refuses a file that appeared since the check.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(context)?;
    if let Err(error) = file.write_all(bytes) {
        // Half a file would pass for a downloaded one.
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error).with_context(context);
    }
    Ok(())
}

/// Writes `bytes` to a new file beside `path`, then renames it over `path`.
///
/// The destination is therefore never half written, and a symbolic link there is
/// replaced rather than written through. A replaced file keeps its permissions,
/// and a read-only one is left alone.
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let replaced = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|metadata| metadata.permissions());
    // A rename would get past the protection a write respects.
    if replaced
        .as_ref()
        .is_some_and(std::fs::Permissions::readonly)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".jiraiya-").suffix(".part");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // What creating a file normally gets; the umask still applies.
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder.tempfile_in(dir)?;
    temporary.write_all(bytes)?;
    if let Some(permissions) = replaced {
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.persist(path).map_err(|failed| failed.error)?;
    Ok(())
}

/// Whether two paths name one file, as differently spelled names can on a
/// filesystem that ignores case or Unicode normalisation.
#[cfg(unix)]
fn is_same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Elsewhere (Windows), the paths are compared as the filesystem spells them,
/// which also sees through case and short (8.3) names. A symbolic link is not
/// followed, as on Unix.
#[cfg(not(unix))]
fn is_same_file(a: &Path, b: &Path) -> bool {
    let stored = |path: &Path| {
        if std::fs::symlink_metadata(path).ok()?.is_symlink() {
            return None;
        }
        std::fs::canonicalize(path).ok()
    };
    matches!((stored(a), stored(b)), (Some(a), Some(b)) if a == b)
}

/// `destination`, or the same name with the attachment's ID added if it is one
/// of the files this download has already `written`, and a number too if that
/// is one of them as well.
pub(crate) fn unwritten_destination(destination: &Path, id: &str, written: &[PathBuf]) -> PathBuf {
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let id = id_component(id);
    let mut candidate = destination.to_path_buf();
    let mut attempt = 0;
    // Most destinations hold nothing yet, which is no file written, so they are
    // not compared with each one.
    while std::fs::symlink_metadata(&candidate).is_ok()
        && written.iter().any(|path| is_same_file(path, &candidate))
    {
        attempt += 1;
        let suffix = if attempt == 1 {
            id.clone()
        } else {
            format!("{id}-{attempt}")
        };
        candidate = destination.with_file_name(filename_with_suffix(&name, &suffix));
    }
    candidate
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_new_file_is_written_either_way() {
        let dir = tempfile::tempdir().unwrap();
        for (name, overwrite) in [("a", false), ("b", true)] {
            let path = dir.path().join(name);
            save_download(&path, b"new", overwrite).unwrap();
            assert_eq!(read(&path), "new");
        }
    }

    #[test]
    fn an_existing_file_is_replaced_only_with_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "old").unwrap();

        let error = save_download(&path, b"new", false).unwrap_err();
        assert!(error.to_string().contains("--overwrite"), "{error}");
        assert_eq!(read(&path), "old");

        save_download(&path, b"new", true).unwrap();
        assert_eq!(read(&path), "new");
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_directory_is_reported_as_unwritable() {
        let dir = tempfile::tempdir().unwrap();
        for overwrite in [false, true] {
            let error = save_download(dir.path(), b"new", overwrite).unwrap_err();
            assert!(error.to_string().starts_with("Failed to write"), "{error}");
        }
    }

    #[test]
    fn every_existing_destination_is_named_before_downloading() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|name| dir.path().join(name));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&c, "").unwrap();

        let error = ensure_nothing_overwritten(&[a.clone(), b.clone(), c.clone()])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("{}, {}, which", a.display(), c.display())),
            "{error}"
        );
        assert!(error.ends_with("Nothing was downloaded."), "{error}");
        ensure_nothing_overwritten(&[b]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_never_written_through() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target");
        std::fs::write(&target, "untouched").unwrap();
        let missing = outside.path().join("missing");
        let dir = tempfile::tempdir().unwrap();

        for (name, points_to) in [("to-file", &target), ("dangling", &missing)] {
            let link = dir.path().join(name);
            symlink(points_to, &link).unwrap();
            assert!(holds_a_file(&link), "{name}");
            save_download(&link, b"new", false).unwrap_err();
            save_download(&link, b"new", true).unwrap();
            assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(read(&link), "new");
        }
        assert_eq!(read(&target), "untouched");
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_device_takes_the_bytes_without_overwrite() {
        assert!(!holds_a_file(Path::new("/dev/null")));
        save_download(Path::new("/dev/null"), b"new", false).unwrap();
        for stream in ["/dev/stdout", "/dev/stderr", "/dev/fd/1"] {
            assert!(!holds_a_file(Path::new(stream)), "{stream}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_permissions_and_a_new_one_gets_the_usual() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let dir = tempfile::tempdir().unwrap();
        let usual = dir.path().join("usual");
        std::fs::write(&usual, "").unwrap();
        let new = dir.path().join("new");
        replace_file(&new, b"x").unwrap();
        assert_eq!(mode(&new), mode(&usual));

        std::fs::set_permissions(&usual, std::fs::Permissions::from_mode(0o750)).unwrap();
        replace_file(&usual, b"x").unwrap();
        assert_eq!(mode(&usual), 0o750);
    }

    #[test]
    fn a_read_only_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "old").unwrap();
        let writable = std::fs::metadata(&path).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&path, read_only).unwrap();

        let error = save_download(&path, b"new", true).unwrap_err();

        assert!(format!("{error:#}").contains("read-only"), "{error:#}");
        assert_eq!(read(&path), "old");
        // Windows cannot remove the directory while the file is read-only.
        std::fs::set_permissions(&path, writable).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_this_download_wrote_gets_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.txt");
        std::fs::write(&first, "").unwrap();
        // A hard link stands in for a second spelling of the same name.
        let alias = dir.path().join("alias.txt");
        std::fs::hard_link(&first, &alias).unwrap();
        // A file removed since it was written is no destination's file.
        let written = [dir.path().join("removed.txt"), first];

        assert_eq!(
            unwritten_destination(&alias, "7", &written),
            dir.path().join("alias-7.txt")
        );
        let other = dir.path().join("other.txt");
        assert_eq!(unwritten_destination(&other, "7", &written), other);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_name_is_not_one_this_download_wrote_either() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.txt");
        std::fs::write(&first, "").unwrap();
        let [alias, with_id] = ["alias.txt", "alias-7.txt"].map(|name| dir.path().join(name));
        for link in [&alias, &with_id] {
            std::fs::hard_link(&first, link).unwrap();
        }

        assert_eq!(
            unwritten_destination(&alias, "7", &[first]),
            dir.path().join("alias-7-2.txt")
        );
    }

    #[cfg(windows)]
    #[test]
    fn another_spelling_of_a_name_this_download_wrote_gets_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.txt");
        std::fs::write(&first, "").unwrap();
        let written = [first];

        for (spelling, renamed) in [("a.txt", "a-7.txt"), ("A.TXT", "A-7.TXT")] {
            let destination = dir.path().join(spelling);
            assert_eq!(
                unwritten_destination(&destination, "7", &written),
                dir.path().join(renamed),
                "{spelling:?}"
            );
        }
        // No attachment's name ends so, but the file is the same one.
        for spelling in ["a.txt.", "a.txt "] {
            let destination = dir.path().join(spelling);
            assert_ne!(
                unwritten_destination(&destination, "7", &written),
                destination,
                "{spelling:?}"
            );
        }
        let other = dir.path().join("other.txt");
        assert_eq!(unwritten_destination(&other, "7", &written), other);
    }
}
