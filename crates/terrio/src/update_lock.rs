//! The lock of an update that reads a file or a dataset and writes it back: two at once would each
//! start from the same content, and the one that ends last would drop what the other added.

use crate::{Error, Result};
use std::fs::File;
#[cfg(any(unix, windows))]
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

/// What the name of the lock file beside a file ends with.
pub(crate) const SUFFIX: &str = ".terrio-lock";

/// A lock held through a lock file, which is removed when the lock is dropped. The system releases
/// it when the process ends, so an interrupted update leaves no lock held (on Unix, it can leave
/// the lock file, which the next update takes).
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct UpdateLock {
    path: PathBuf,
    _file: File,
}

impl UpdateLock {
    /// Takes the lock through the file at `path`. Fails with [`io::ErrorKind::WouldBlock`] when
    /// another update holds it.
    #[cfg(unix)]
    pub(crate) fn take(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        // In a shared folder, someone else may have put a link or a pipe there.
        const FLAGS: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        for _ in 0..16 {
            let file = OpenOptions::new().write(true).create(true).truncate(false).custom_flags(FLAGS).open(&path)?;
            if let Err(e) = file.try_lock().map_err(io::Error::from) {
                // After any other error, another update may hold the lock on this file.
                if e.kind() == io::ErrorKind::Unsupported {
                    // No locks on this file system: no lock file left behind.
                    let _ = std::fs::remove_file(&path);
                }
                return Err(e);
            }
            // The file locked must still be the one at the path: an update finishing removes its
            // lock file, and a lock on the removed file would lock nothing.
            let held = file.metadata()?;
            if std::fs::metadata(&path).is_ok_and(|m| m.ino() == held.ino() && m.dev() == held.dev()) {
                return Ok(Self { path, _file: file });
            }
        }
        Err(io::ErrorKind::WouldBlock.into())
    }

    /// As on Unix, with a file that no one else can open while it is open here, and that the
    /// system removes when it is closed. A link there is opened, and removed, itself.
    #[cfg(windows)]
    pub(crate) fn take(path: PathBuf) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
        {
            Ok(file) => Ok(Self { path, _file: file }),
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Err(io::ErrorKind::WouldBlock.into()),
            Err(e) => Err(e),
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn take(_path: PathBuf) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Locks the file at `path`, there or about to be created, for an update, through a hidden
    /// file beside it. `None` where that file cannot be created or locked (a folder that cannot be
    /// written to, a file system without locks): the update then runs unlocked.
    pub(crate) fn beside(path: &str) -> Result<Option<Self>> {
        // Every symbolic link to a file shares its lock, also before that file is created.
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| {
            let mut target = PathBuf::from(path);
            for _ in 0..40 {
                let Ok(next) = std::fs::read_link(&target) else { break };
                target = target.with_file_name(next);
            }
            target
        });
        // Not beside a device or a pipe.
        if std::fs::metadata(&target).is_ok_and(|m| !m.is_file() && !m.is_dir()) {
            return Ok(None);
        }
        let Some(name) = Path::new(&target).file_name() else { return Ok(None) };
        let mut lock = std::ffi::OsString::from(".");
        lock.push(name);
        lock.push(SUFFIX);
        match Self::take(target.with_file_name(lock)) {
            Ok(lock) => Ok(Some(lock)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(Error::InvalidArgument(format!(
                "'{path}' is being updated by another append or overwrite: run this one again once it has finished"
            ))),
            Err(_) => Ok(None),
        }
    }
}

#[cfg(unix)]
impl Drop for UpdateLock {
    fn drop(&mut self) {
        // Removed while still locked, so that no other update locks it in between.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_not_created_yet_shares_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (link, file) = (dir.path().join("link.csv"), dir.path().join("a.csv"));
        std::os::unix::fs::symlink("a.csv", &link).unwrap();
        let held = UpdateLock::beside(link.to_str().unwrap()).unwrap();
        assert!(held.is_some());
        assert!(UpdateLock::beside(file.to_str().unwrap()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_link_at_the_lock_file_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (lock, elsewhere) = (dir.path().join("lock"), dir.path().join("elsewhere"));
        std::fs::write(&elsewhere, "keep me").unwrap();
        std::os::windows::fs::symlink_file(&elsewhere, &lock).unwrap();
        drop(UpdateLock::take(lock).unwrap());
        assert_eq!(std::fs::read_to_string(elsewhere).unwrap(), "keep me");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_lock_file_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (lock, elsewhere) = (dir.path().join("lock"), dir.path().join("elsewhere"));
        std::os::unix::fs::symlink(&elsewhere, &lock).unwrap();
        assert!(UpdateLock::take(lock).is_err());
        assert!(!elsewhere.exists());
    }
}
