//! The read open of a v4 or v5 file for `Archive::open`'s conversion and
//! `rewrite::copy_forward` (FORMAT-v6.md §14.2).
//!
//! One `SQLITE_OPEN_READ_ONLY` connection, with the close-time checkpoint
//! off for its whole life, so the source gains no byte. When that open
//! fails because SQLite cannot create or use a sidecar
//! (`SQLITE_READONLY`, `SQLITE_CANTOPEN`), the file is read with
//! `immutable=1` only on a read-only mount (`statvfs` reports `ST_RDONLY`),
//! with no `-wal` or `-journal` beside its symlink-resolved path, and with a
//! shared `flock` on its `-lock` when that exists, held until the copy has
//! been compared. Anywhere else the SQLite error is returned. Windows has
//! no fallback.

use std::path::Path;

use crate::archive::sqlite;
use crate::error::{Error, Result};

/// An open source: the connection, and the shared lock on `-lock` that the
/// `immutable=1` path holds while the copy reads.
pub(super) struct Source {
    pub(super) db: sqlite::Archive,
    _shared: Option<std::fs::File>,
}

/// Whether an open failed because SQLite could not create or use a
/// sidecar: `SQLITE_READONLY` when it cannot create `-shm`, or a hot
/// `-journal` it cannot roll back, and `SQLITE_CANTOPEN` when a `-wal`
/// exists beside a file whose `-shm` it cannot create.
fn is_readonly_media(e: &Error) -> bool {
    matches!(
        e.sqlite_code(),
        Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
    )
}

pub(super) fn open(path: &Path) -> Result<Source> {
    match sqlite::Archive::open_for_copy(path, None) {
        Ok(db) => Ok(Source { db, _shared: None }),
        Err(e) if is_readonly_media(&e) => fallback(path, e),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn fallback(_path: &Path, e: Error) -> Result<Source> {
    Err(e)
}

#[cfg(unix)]
fn fallback(path: &Path, e: Error) -> Result<Source> {
    let resolved = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) => return Err(e),
    };
    if !read_only_mount(&resolved) {
        return Err(e);
    }
    let shared = shared_lock(path, &resolved)?;
    let beside = |suffix: &str| {
        let mut p = resolved.as_os_str().to_os_string();
        p.push(suffix);
        std::path::PathBuf::from(p).symlink_metadata().is_ok()
    };
    // `immutable=1` ignores both, and would read the file short or torn.
    if beside("-wal") || beside("-journal") {
        return Err(e);
    }
    let Some(uri) = sqlite::immutable_uri(&resolved) else {
        return Err(e);
    };
    let db = sqlite::Archive::open_for_copy(path, Some(&uri))?;
    Ok(Source {
        db,
        _shared: shared,
    })
}

/// Whether `statvfs` reports the mount holding `path` read-only.
#[cfg(unix)]
pub(super) fn read_only_mount(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path and `st` a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    (st.f_flag & libc::ST_RDONLY) != 0
}

/// A shared `flock` on `<resolved>-lock` when that file exists, which a
/// dendro 0.8 writer or an in-place conversion holds exclusively: held,
/// [`Error::InUse`]; any other failure to open or lock it refuses the open.
#[cfg(unix)]
fn shared_lock(path: &Path, resolved: &Path) -> Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let lock = crate::archive::lock::lock_path(resolved);
    let file = match std::fs::File::open(&lock) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::Message(format!(
                "failed to open {} to read {} on read-only media: {e}",
                lock.display(),
                path.display()
            )))
        }
    };
    // SAFETY: a valid descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(Error::InUse {
                what: path.display().to_string(),
            });
        }
        return Err(Error::Message(format!(
            "failed to lock {} to read {} on read-only media: {err}",
            lock.display(),
            path.display()
        )));
    }
    Ok(Some(file))
}
