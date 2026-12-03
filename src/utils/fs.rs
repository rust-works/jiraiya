//! Filesystem-permission helpers that keep runtime state owner-private.
//!
//! Forked from omni-dev's `daemon::paths`, keeping only the helpers the
//! settings writer and the request log use.

use std::path::Path;

use anyhow::{Context, Result};

/// Creates `dir` (and ancestors) if absent and tightens it to owner-only
/// (`0700`) on Unix.
///
/// On Unix the mode is passed to `mkdir(2)` itself, so no directory is ever
/// looser than `0700` even for an instant (the umask can only clear bits); the
/// follow-up `chmod` re-tightens pre-existing directories and guarantees the
/// exact mode under exotic umasks (#1139).
pub fn ensure_dir_0700(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("failed to create directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 on {}", dir.display()))?;
    }
    Ok(())
}

/// Tightens an open file to owner read/write only (`0600`) on Unix if its
/// current mode is any looser.
///
/// Operates on the handle (`fchmod(2)`), so there is no path race and the
/// umask does not apply. No-op on non-Unix platforms.
pub fn ensure_handle_0600(file: &std::fs::File) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file
            .metadata()
            .context("failed to read file metadata")?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .context("failed to set 0600 on open file")?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
    Ok(())
}

/// An exclusive advisory lock on a file, held until it is dropped.
///
/// The lock belongs to the open file, so another process (or another handle
/// in this one) that asks for it waits, and it is released when the holder
/// exits, even by a crash.
#[derive(Debug)]
pub struct FileLock {
    // Closing the file releases the lock.
    _file: std::fs::File,
}

/// How often [`lock_exclusive`] asks again while another holder has the lock.
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Takes an exclusive advisory lock on `path`, creating it (owner-only) when
/// it is missing, and waits up to `wait` for another holder to let go.
///
/// The lock file is a companion that is never read or written, so the file
/// it guards can be replaced under it (see [`write_atomic_0600`]).
///
/// This blocks the thread while it waits: call it from a blocking context.
///
/// # Errors
///
/// The file cannot be created or locked, or the lock was not free in time.
pub fn lock_exclusive(path: &Path, wait: std::time::Duration) -> Result<FileLock> {
    use std::fs::TryLockError;

    // Only a missing directory is made here: tightening an existing one is the
    // writer's business, and a reader of the file it guards must still get its
    // own error for a directory it cannot read.
    if let Some(parent) = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && !p.exists())
    {
        ensure_dir_0700(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("failed to open the lock file {}", path.display()))?;
    ensure_handle_0600(&file)?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLock { _file: file }),
            Err(TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(TryLockError::WouldBlock) => anyhow::bail!(
                "another jiraiya process has held the lock {} for {}s; try again",
                path.display(),
                wait.as_secs()
            ),
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("failed to lock {}", path.display()));
            }
        }
    }
}

/// Replaces the contents of `path` with `contents` in one step, owner-only.
///
/// The text is written (`0600`) to a new file in the same directory and
/// renamed over `path`, so a failure or a crash leaves the old file whole.
///
/// A symbolic link at `path` is followed, and the file it points to is
/// replaced, so the link survives.
///
/// # Errors
///
/// The directory cannot be written, or the new file cannot be written or
/// renamed. The old file is then untouched and the new one removed.
pub fn write_atomic_0600(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;

    let target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::canonicalize(path)
            .with_context(|| format!("failed to follow the link {}", path.display()))?,
        _ => path.to_path_buf(),
    };
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
    let temp = dir.join(format!(".{name}.{:016x}.tmp", rand::random::<u64>()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| -> Result<()> {
        let mut file = options
            .open(&temp)
            .with_context(|| format!("failed to create {}", temp.display()))?;
        file.write_all(contents)
            .with_context(|| format!("failed to write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to flush {}", temp.display()))?;
        std::fs::rename(&temp, &target).with_context(|| {
            format!(
                "failed to replace {} with {}",
                target.display(),
                temp.display()
            )
        })
    })();
    if written.is_err() {
        // Best effort: nothing more can be done if the cleanup fails too.
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Tightens an existing file to owner read/write only (`0600`) on Unix.
pub fn set_file_0600(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn ensure_dir_and_file_perms() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("run");
        ensure_dir_0700(&sub).unwrap();
        assert!(sub.is_dir());
        let file = sub.join("k");
        std::fs::write(&file, "x").unwrap();
        set_file_0600(&file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&sub).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn write_atomic_replaces_the_file_owner_only_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "old").unwrap();
        write_atomic_0600(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["settings.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_failed_write_leaves_the_old_file_whole_and_removes_the_temporary() {
        let dir = tempfile::tempdir().unwrap();
        // A directory in the way makes the final rename fail.
        let path = dir.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "x").unwrap();
        let error = write_atomic_0600(&path, b"new").unwrap_err();
        assert!(
            format!("{error:#}").contains("failed to replace"),
            "{error:#}"
        );
        assert!(path.join("keep").exists());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["settings.json"]);
    }

    #[test]
    fn writing_into_a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = write_atomic_0600(&dir.path().join("no/such/file"), b"x").unwrap_err();
        assert!(
            format!("{error:#}").contains("failed to create"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn writing_through_a_symbolic_link_replaces_its_target_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles");
        std::fs::create_dir(&real).unwrap();
        let target = real.join("settings.json");
        std::fs::write(&target, "old").unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_atomic_0600(&link, b"new").unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symbolic_link_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        let error = write_atomic_0600(&link, b"x").unwrap_err();
        assert!(
            format!("{error:#}").contains("failed to follow the link"),
            "{error:#}"
        );
    }

    #[test]
    fn a_second_lock_waits_for_the_first_and_then_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("settings.json.lock");
        let first = lock_exclusive(&path, std::time::Duration::from_secs(1)).unwrap();
        let error = lock_exclusive(&path, std::time::Duration::from_millis(60)).unwrap_err();
        assert!(
            error.to_string().contains("another jiraiya process"),
            "{error:#}"
        );
        drop(first);
        lock_exclusive(&path, std::time::Duration::from_millis(60)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_lock_is_taken_once_the_holder_lets_go_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l.lock");
        let first = lock_exclusive(&path, std::time::Duration::from_secs(1)).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            drop(first);
        });
        lock_exclusive(&path, std::time::Duration::from_secs(10)).unwrap();
        release.join().unwrap();
    }

    #[test]
    fn ensure_handle_0600_tightens_a_loose_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loose");
        std::fs::write(&path, "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        ensure_handle_0600(&file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
