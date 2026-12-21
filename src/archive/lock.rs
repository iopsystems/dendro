//! One writing handle per archive file, across processes and within one.
//!
//! A [`WriterLock`] is an advisory exclusive lock (`flock` on unix,
//! `LockFileEx` on Windows) on a file named after the archive with `-lock`
//! appended, held for the life of an [`ArchiveMut`](super::ArchiveMut): the
//! handle [`Writer`](crate::writer::Writer)'s thread writes through, and the
//! one `ArchiveMut::create` and `ArchiveMut::open` return. A second one on the
//! same archive is refused as [`Error::InUse`], whether it is in this process
//! or another: each lock is taken through its own descriptor, and the
//! operating system refuses the second. The lock goes when its process does,
//! so a killed writer leaves nothing to clear. A child process forked while
//! the lock is held shares it until the child execs or exits, so a drop in
//! that window does not release it.
//!
//! A separate file, not the archive, because on unix SQLite locks the archive
//! with POSIX (`fcntl`) locks. On macOS `flock` conflicts with those, so a
//! lock on the archive would block SQLite's readers, and on any unix, closing
//! a descriptor on the archive releases every POSIX lock the process holds on
//! it, SQLite connections' included.
//!
//! The file sits beside the archive SQLite opened, so on unix a path through
//! a symlink takes the target's lock; a hard link does not, as SQLite's own
//! `-wal` does not. It is created on first use and never
//! removed, not even by a create or open that fails: removing it would let a
//! writer that opened the old file and one that created a new one both hold a
//! lock. A refused write open of a file that is not an archive may therefore
//! leave an empty `-lock` beside it, which is harmless.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Held for the life of a writing handle; released when dropped.
#[derive(Debug)]
pub(crate) struct WriterLock {
    _file: File,
}

/// The lock file beside the archive at `path`.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push("-lock");
    PathBuf::from(p)
}

impl WriterLock {
    /// Lock the archive at `path` for writing, or refuse as [`Error::InUse`]
    /// while another handle holds it.
    ///
    /// `path` locates the lock; `named` is the archive as the caller named
    /// it, for the error.
    pub(crate) fn acquire(path: &Path, named: &Path) -> Result<Self> {
        Self::acquire_inner(path, named, false)
    }

    /// [`acquire`](Self::acquire) for a write open of an existing archive:
    /// when the `-lock` does not exist and cannot be created (read-only
    /// directory or filesystem) the open is refused as
    /// [`ReadOnly::Media`](crate::error::ReadOnly::Media), as it always was.
    pub(crate) fn acquire_for_open(path: &Path, named: &Path) -> Result<Self> {
        Self::acquire_inner(path, named, true)
    }

    fn acquire_inner(path: &Path, named: &Path, media_refusal: bool) -> Result<Self> {
        let lock = lock_path(path);
        let io =
            |e: std::io::Error| Error::Message(format!("failed to lock {}: {e}", lock.display()));
        // Read-write so the file can be created; read-only when it exists and
        // this process may not write it (another user made it). A lock needs
        // only a descriptor, not write access.
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && lock.exists() => {
                File::open(&lock).map_err(io)?
            }
            // A `-lock` that does not exist and cannot be created, because the
            // directory or filesystem is read-only. Only the write opens ask
            // for this (`media_refusal`); `create` reports the I/O error.
            Err(e) if media_refusal && !lock.exists() && is_read_only_error(&e) => {
                // Safe to refuse: any writer would have had to create this
                // file, so none holds it, and nothing is touched.
                return Err(Error::ReadOnly(crate::error::ReadOnly::Media));
            }
            Err(e) => return Err(io(e)),
        };
        match file.try_lock() {
            Ok(()) => Ok(WriterLock { _file: file }),
            Err(TryLockError::WouldBlock) => Err(Error::InUse {
                what: named.display().to_string(),
            }),
            Err(TryLockError::Error(e)) => Err(io(e)),
        }
    }
}

/// Whether creating a file failed because the media does not allow it:
/// permission denied, or a read-only filesystem (`EROFS`).
fn is_read_only_error(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    const EROFS: i32 = 30;
    e.kind() == std::io::ErrorKind::PermissionDenied
        || e.kind() == std::io::ErrorKind::ReadOnlyFilesystem
        || (cfg!(unix) && e.raw_os_error() == Some(EROFS))
}
