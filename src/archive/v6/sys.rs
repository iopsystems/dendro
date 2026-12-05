//! The platform calls of FORMAT-v6.md §7 (syncs), §8.1 (the writer lock and
//! the identity check) and §9 (a rename that does not replace), each behind
//! the fault hook.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

use super::fault::{injected, Allow, FaultPoint, Faults};

/// How strong a sync (§7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Durability {
    /// Per commit: survives a process kill and a kernel panic, and orders
    /// this record's write before the next one's. `fdatasync` on Linux,
    /// `F_BARRIERFSYNC` on macOS, `FlushFileBuffers` on Windows.
    Commit,
    /// At create, close, finalize and every `DURABLE_INTERVAL`: also out of
    /// the drive's cache. `F_FULLFSYNC` on macOS; the same call as `Commit`
    /// elsewhere.
    Full,
}

/// Write all of `buf` at `offset`.
pub(crate) fn write_at(file: &File, faults: &Faults, buf: &[u8], offset: u64) -> io::Result<()> {
    match faults.check(FaultPoint::Write)? {
        Allow::All => write_all_at(file, buf, offset),
        Allow::Short(n) => {
            write_all_at(file, &buf[..n.min(buf.len())], offset)?;
            Err(injected(FaultPoint::Write))
        }
    }
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = file;
    f.seek(SeekFrom::Start(offset))?;
    f.write_all(buf)
}

/// Sync `file` (§7).
pub(crate) fn sync(file: &File, faults: &Faults, how: Durability) -> io::Result<()> {
    faults.check(FaultPoint::Sync)?;
    sync_file(file, how)
}

#[cfg(target_vendor = "apple")]
fn sync_file(file: &File, how: Durability) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fcntl = |cmd| {
        // SAFETY: `fcntl` with `F_BARRIERFSYNC` or `F_FULLFSYNC` takes no
        // argument and reads no memory; the descriptor is open for the life
        // of `file`.
        if unsafe { libc::fcntl(file.as_raw_fd(), cmd) } == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    let refused =
        |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::EINVAL));
    // §7: a filesystem that refuses `F_FULLFSYNC` gets `fsync`. SQLite's
    // `full_fsync` (`os_unix.c`) falls back on any failure; this falls back
    // only on these two codes, so an I/O error is still reported.
    let full =
        || fcntl(libc::F_FULLFSYNC).or_else(|e| if refused(&e) { file.sync_all() } else { Err(e) });
    match how {
        // A filesystem without barrier support refuses `F_BARRIERFSYNC`;
        // `F_FULLFSYNC` is stronger and keeps the ordering §2.4 needs.
        Durability::Commit => {
            fcntl(libc::F_BARRIERFSYNC).or_else(|e| if refused(&e) { full() } else { Err(e) })
        }
        Durability::Full => full(),
    }
}

// Linux: `fdatasync` for both. Windows: `FlushFileBuffers` for both. Other
// targets: the platform's data sync, the closest std offers.
#[cfg(not(target_vendor = "apple"))]
fn sync_file(file: &File, _how: Durability) -> io::Result<()> {
    file.sync_data()
}

/// Sync the directory holding `path`, so a rename in it is durable.
pub(crate) fn sync_dir(path: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::SyncDir)?;
    sync_dir_of(path)
}

#[cfg(unix)]
fn sync_dir_of(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    sync_file(&File::open(dir)?, Durability::Full)
}

// Windows opens a directory only with backup semantics, which std does not
// expose, and NTFS journals the rename's metadata itself.
#[cfg(not(unix))]
fn sync_dir_of(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Truncate `file` to `len`.
pub(crate) fn truncate(file: &File, faults: &Faults, len: u64) -> io::Result<()> {
    faults.check(FaultPoint::Truncate)?;
    file.set_len(len)
}

/// Remove a temporary file. Refused after a crash fault.
pub(crate) fn remove(path: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::Remove)?;
    std::fs::remove_file(path)
}

/// Rename `from` to `to` without replacing an existing `to` (§9). An
/// existing `to` is `AlreadyExists`.
pub(crate) fn rename_noreplace(from: &Path, to: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::Rename)?;
    match rename_excl(from, to) {
        Err(e) if unsupported(&e) => link_then_unlink(from, to),
        other => other,
    }
}

fn unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        return code == libc::EINVAL || code == libc::ENOSYS || code == libc::ENOTSUP;
    }
    e.kind() == io::ErrorKind::Unsupported
}

/// The fallback where the filesystem has no exclusive rename: `link` refuses
/// an existing name.
fn link_then_unlink(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

#[cfg(unix)]
fn cpath(p: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (cpath(from)?, cpath(to)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE as _,
        )
    };
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_vendor = "apple")]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (cpath(from)?, cpath(to)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    let rc = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// Windows' `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` is not in std,
// whose `rename` replaces; the link fallback refuses an existing name the
// same way. Other targets have no exclusive rename either.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn rename_excl(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Take the writer lock on `file` without waiting (§8.1). `Ok(false)` when
/// another descriptor holds it.
///
/// On unix std's `try_lock` is `flock(LOCK_EX | LOCK_NB)`, which belongs to
/// the open file description, so closing another descriptor on the archive
/// releases nothing. On Windows std locks the whole file, where §8.1 asks
/// for the one byte at `0x7fff_ffff_ffff_fffe` so readers are not blocked:
/// §8.1's Windows byte lock is not implemented, and no CI runs Windows.
pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `file` is the file now at `path` (§8.1): device and inode on
/// unix. Elsewhere this reports `true`; the check needs a file index std
/// does not expose on stable.
pub(crate) fn is_file_at(file: &File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = file.metadata()?;
        let named = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(held.dev() == named.dev() && held.ino() == named.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        Ok(true)
    }
}

/// Remove the `-wal`, `-shm`, `-journal` and `-lock` an in-place conversion
/// of a v4 or v5 file can leave beside the v6 file at `path` (§8.1, §14.3),
/// beside its symlink-resolved path as SQLite names them. Only once
/// `flock(LOCK_EX | LOCK_NB)` on `-lock` succeeds, held while removing, or
/// at once when there is no `-lock`: a held `-lock` is an older writer's,
/// and everything is left, as it is when `-lock` is not a regular file.
/// Failures are ignored; the next writer's open tries again.
///
/// `file` is the writer's locked descriptor; on unix nothing is removed
/// unless the resolved path still names it (elsewhere [`is_file_at`]
/// reports a match), so a symlink retargeted since the
/// writer's identity check cannot point the removal at another file.
pub(crate) fn remove_v5_sidecars(path: &Path, file: &File) {
    let Ok(resolved) = std::fs::canonicalize(path) else {
        return;
    };
    if !is_file_at(file, &resolved).unwrap_or(false) {
        return;
    }
    let beside = |suffix: &str| {
        let mut p = resolved.as_os_str().to_os_string();
        p.push(suffix);
        std::path::PathBuf::from(p)
    };
    let lock = beside("-lock");
    // Read-write first: on Linux NFS an exclusive `flock` needs it. Without
    // following a symlink, and without blocking on a FIFO someone put
    // under the name; anything but a regular file leaves everything.
    let open = |write: bool| {
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(write);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        o.open(&lock)
    };
    let held = match open(true).or_else(|_| open(false)) {
        Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => match try_lock(&f) {
            Ok(true) => Some(f),
            _ => return,
        },
        Ok(_) => return,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(beside(suffix));
    }
    if held.is_some() {
        let _ = std::fs::remove_file(&lock);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A symlink retargeted after the writer's identity check, from the
    /// writer's file to another file with sidecars beside it: nothing
    /// beside the other file is removed. Removing the `is_file_at` check
    /// turns this red: the other file's sidecars are deleted.
    #[test]
    fn a_retargeted_symlink_removes_nothing_beside_its_new_target() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("a.dendro");
        let other = dir.path().join("b.dendro");
        std::fs::write(&ours, b"the writer's file").unwrap();
        std::fs::write(&other, b"another file").unwrap();
        let link = dir.path().join("link.dendro");
        std::os::unix::fs::symlink(&ours, &link).unwrap();
        let locked = File::open(&link).unwrap();

        // Retargeted between the writer's check and the removal.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let beside = |suffix: &str| {
            let mut p = other.as_os_str().to_os_string();
            p.push(suffix);
            std::path::PathBuf::from(p)
        };
        for s in ["-wal", "-shm", "-journal"] {
            std::fs::write(beside(s), b"live").unwrap();
        }

        remove_v5_sidecars(&link, &locked);
        for s in ["-wal", "-shm", "-journal"] {
            assert!(beside(s).exists(), "{s} beside the other file was removed");
        }
        // The same call through the writer's own path removes them.
        remove_v5_sidecars(&other, &File::open(&other).unwrap());
        for s in ["-wal", "-shm", "-journal"] {
            assert!(
                !beside(s).exists(),
                "{s} was not removed (positive control)"
            );
        }
    }
}
