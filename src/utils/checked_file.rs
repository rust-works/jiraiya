//! Reads the file that was checked, not whatever its path leads to later.
//!
//! A command that sends a file it found in a directory, or that a document
//! names, resolves the path ([`std::fs::canonicalize`]), checks where that is,
//! and only then reads the file. Whatever can write in the directory can, in
//! between, put a link, a pipe or another file at the path or at one of its
//! parent directories. `read_resolved` and `read_resolved_to_string` therefore
//! open the file at exactly the resolved path, following no link on the way,
//! and read from that one handle.
//!
//! A hard link, or a file system mounted inside the directory, is not told
//! apart from any other file there: it is at the path it was checked at.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bytes::Bytes;

/// The content of a file that passed its checks, read from that file.
///
/// What is uploaded is its content: the file system is not looked at again.
/// Only this crate makes one, so that holding one means the checks were made.
#[derive(Debug, Clone)]
pub struct CheckedFile {
    path: PathBuf,
    content: Bytes,
}

impl CheckedFile {
    /// `content`, read from the file that was checked at `path`.
    pub(crate) fn new(path: PathBuf, content: Vec<u8>) -> Self {
        Self {
            path,
            content: content.into(),
        }
    }

    /// The resolved path the content was read from, which names the file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes to send.
    #[must_use]
    pub fn content(&self) -> &Bytes {
        &self.content
    }
}

/// The content of the regular file at `resolved`, a path
/// [`std::fs::canonicalize`] returned: `None` when it holds more than `limit`
/// bytes, of which no more than `limit + 1` are read.
///
/// # Errors
///
/// When the file cannot be opened or read, or `resolved` no longer leads
/// straight to a regular file: a link is on the way, or something else is at
/// the end of it.
pub(crate) fn read_resolved(resolved: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = open_resolved(resolved)?;
    let size = file.metadata()?.len().min(limit);
    let mut content = Vec::with_capacity(usize::try_from(size).unwrap_or_default());
    // The size the file has now is no bound: it may be growing.
    file.take(limit.saturating_add(1))
        .read_to_end(&mut content)?;
    Ok((content.len() as u64 <= limit).then_some(content))
}

/// The text of the regular file at `resolved`, a path
/// [`std::fs::canonicalize`] returned, however much it holds.
///
/// # Errors
///
/// As [`read_resolved`], and when the file is not UTF-8.
pub(crate) fn read_resolved_to_string(resolved: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_resolved(resolved)?.read_to_string(&mut text)?;
    Ok(text)
}

/// The error for a path that no longer leads to the file that was checked.
fn changed() -> io::Error {
    io::Error::other(
        "it changed after it was checked: a link, or something other than a file, is there now",
    )
}

/// Opens for reading the regular file at `resolved`, one name at a time from
/// the root, following no symbolic link. A pipe or a device found there is
/// refused without waiting on it.
#[cfg(unix)]
fn open_resolved(resolved: &Path) -> io::Result<File> {
    use std::os::fd::OwnedFd;
    use std::path::Component;

    use nix::errno::Errno;
    use nix::fcntl::{fcntl, open, openat, FcntlArg, OFlag};
    use nix::sys::stat::Mode;

    // A directory is opened only to look the next name up in it, which asks
    // for no permission that opening the whole path does not.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    const SEARCH: OFlag = OFlag::O_PATH;
    #[cfg(target_vendor = "apple")]
    const SEARCH: OFlag = OFlag::from_bits_retain(nix::libc::O_SEARCH);
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_vendor = "apple"
    )))]
    const SEARCH: OFlag = OFlag::O_RDONLY;

    // A link where a name is opened, as each system says it.
    let failed = |errno: Errno| match errno {
        Errno::ELOOP | Errno::ENOTDIR | Errno::EMLINK => changed(),
        other => io::Error::from(other),
    };
    // Nonblocking, so that opening a pipe does not wait for a writer.
    let always = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let directory = SEARCH | OFlag::O_DIRECTORY | always;

    let mut components = resolved.components();
    if components.next() != Some(Component::RootDir) {
        return Err(changed());
    }
    let mut names = components.peekable();
    let mut dir: OwnedFd = open("/", directory, Mode::empty()).map_err(failed)?;
    while let Some(component) = names.next() {
        // A resolved path has no `.` or `..` in it.
        let Component::Normal(name) = component else {
            break;
        };
        if names.peek().is_some() {
            dir = openat(&dir, name, directory, Mode::empty()).map_err(failed)?;
            continue;
        }
        let flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | always;
        let file = File::from(openat(&dir, name, flags, Mode::empty()).map_err(failed)?);
        if !file.metadata()?.is_file() {
            break;
        }
        fcntl(&file, FcntlArg::F_SETFL(OFlag::empty()))?;
        return Ok(file);
    }
    Err(changed())
}

/// Opens for reading the regular file at `resolved`, and then asks Windows
/// where the file it opened is: any link followed on the way, a junction
/// included, makes that another path.
#[cfg(windows)]
fn open_resolved(resolved: &Path) -> io::Result<File> {
    let file = File::open(resolved)?;
    // `std::fs::canonicalize` asks the same of its own handle, so the two
    // spell one file alike.
    if final_path::of(&file)? != resolved || !file.metadata()?.is_file() {
        return Err(changed());
    }
    Ok(file)
}

/// The one Windows call std does not offer on an open file (ADR-0011).
#[cfg(windows)]
mod final_path {
    use std::ffi::OsString;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;

    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };

    /// The resolved path of the file `file` is open on.
    #[allow(unsafe_code)]
    pub(super) fn of(file: &File) -> io::Result<PathBuf> {
        let mut buffer = vec![0_u16; 512];
        loop {
            let capacity = u32::try_from(buffer.len()).map_err(io::Error::other)?;
            // SAFETY: the handle is borrowed from `file`, so it stays open
            // for the call, and `buffer` is a live, writable array of
            // `capacity` UTF-16 units, which the call writes no further than.
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buffer.as_mut_ptr(),
                    capacity,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            } as usize;
            if length == 0 {
                return Err(io::Error::last_os_error());
            }
            // Short of the capacity, it is the length written; otherwise the
            // capacity the path needs.
            if length < buffer.len() {
                return Ok(PathBuf::from(OsString::from_wide(&buffer[..length])));
            }
            buffer.resize(length + 1, 0);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A temporary directory by its resolved path, as [`read_resolved`] takes
    /// paths.
    fn resolved_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        (dir, path)
    }

    /// `inside/a.png`, and `outside/a.png` holding a secret.
    fn inside_and_outside(root: &Path) -> PathBuf {
        for (dir, content) in [("inside", "image"), ("outside", "secret")] {
            std::fs::create_dir(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("a.png"), content).unwrap();
        }
        root.join("inside").join("a.png")
    }

    fn assert_changed(path: &Path) {
        let error = read_resolved(path, 100).unwrap_err();
        assert!(
            error.to_string().contains("changed after it was checked"),
            "{error}"
        );
    }

    #[test]
    fn reads_the_file_at_the_resolved_path() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        assert_eq!(read_resolved(&path, 100).unwrap().unwrap(), b"image");
    }

    #[test]
    fn reads_no_file_holding_more_than_the_limit() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        assert_eq!(read_resolved(&path, 5).unwrap().unwrap(), b"image");
        assert!(read_resolved(&path, 4).unwrap().is_none());
    }

    #[test]
    fn reads_the_text_of_the_file_at_the_resolved_path() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        assert_eq!(read_resolved_to_string(&path).unwrap(), "image");

        std::fs::write(&path, [0xff]).unwrap();
        let error = read_resolved_to_string(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn says_a_missing_file_is_missing() {
        let (_dir, root) = resolved_tempdir();
        let error = read_resolved(&root.join("a.png"), 100).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_link_put_where_the_file_was() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(root.join("outside/a.png"), &path).unwrap();
        assert_changed(&path);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_link_put_where_a_parent_directory_was() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        std::fs::rename(root.join("inside"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("inside")).unwrap();
        assert_changed(&path);
    }

    /// A junction needs no privilege to make, unlike a symbolic link.
    #[cfg(windows)]
    #[test]
    fn refuses_a_junction_put_where_a_parent_directory_was() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        std::fs::rename(root.join("inside"), root.join("moved")).unwrap();
        // `mklink` takes no `\\?\` path.
        let shown = |dir: &str| crate::utils::path::display_path(&root.join(dir));
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", &shown("inside"), &shown("outside")])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        assert_changed(&path);
    }

    #[cfg(windows)]
    #[test]
    fn reads_a_file_whose_path_is_longer_than_the_first_buffer() {
        let (_dir, root) = resolved_tempdir();
        let deep = (0..4).fold(root, |dir, _| dir.join("d".repeat(200)));
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("a.png"), b"image").unwrap();
        let read = read_resolved(&deep.join("a.png"), 100).unwrap();
        assert_eq!(read.unwrap(), b"image");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_directory_put_where_the_file_was() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_changed(&path);
    }

    /// Nothing opens the other end of the pipe, so a read that waited on it
    /// would never return.
    #[cfg(unix)]
    #[test]
    fn refuses_a_pipe_without_waiting_for_a_writer() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        std::fs::remove_file(&path).unwrap();
        make_fifo(&path);
        assert_changed(&path);

        // Nor where a parent directory was.
        std::fs::remove_dir_all(root.join("inside")).unwrap();
        make_fifo(&root.join("inside"));
        assert_changed(&path);
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_path_that_is_not_resolved() {
        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        assert_changed(Path::new("inside/a.png"));
        assert_changed(&root.join("outside/../inside/a.png"));
        assert_changed(Path::new("/"));
        assert!(read_resolved(&path, 100).is_ok());
    }

    /// Passing through a directory needs no permission to list it, as when the
    /// whole path is opened at once.
    #[cfg(unix)]
    #[test]
    fn reads_through_a_directory_that_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = resolved_tempdir();
        let path = inside_and_outside(&root);
        let set = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(root.join("inside"), permissions).unwrap();
        };
        set(0o111);
        let read = read_resolved(&path, 100);
        set(0o755);
        assert_eq!(read.unwrap().unwrap(), b"image");
    }
}
