//! The in-place conversion of `ArchiveMut::open` and `Writer::open`
//! (FORMAT-v6.md §14.3, steps 1 to 8).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use super::hooks::{self, Point};
use super::temp;
use crate::archive::lock::{lock_path, WriterLock};
use crate::archive::registry;
use crate::archive::sqlite;
use crate::archive::store::Archive;
use crate::archive::types::Sniff;
use crate::archive::v5_header::CONVERTED_STAMP;
use crate::archive::v6::fault::{FaultPoint, Faults};
use crate::archive::v6::sys;
use crate::archive::v6::writer::{LayoutChoice, LogWriter};
use crate::error::{Error, ReadOnly, Result};

const TEMP_TAG: &str = "dendro-convert";

fn io(what: &Path, doing: &str) -> impl FnOnce(std::io::Error) -> Error {
    let what = what.display().to_string();
    let doing = doing.to_string();
    move |source| Error::Io {
        what,
        doing,
        source,
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(suffix);
    PathBuf::from(p)
}

/// Convert the v4 or v5 file at `path` to v6 in place and return a writer
/// on the result, holding the lock it took on the copy. `None` when the
/// path turned out to hold a v6 file already (a concurrent opener converted
/// it), which the caller opens as usual.
pub(crate) fn in_place(
    path: &Path,
    version: i64,
    faults: Faults,
    layout: LayoutChoice,
) -> Result<Option<LogWriter>> {
    // Step 1.
    let resolved = std::fs::canonicalize(path).map_err(io(path, "resolve"))?;
    let (dev, ino, meta) = {
        let counted = registry::enter(&resolved)?;
        check_writable(path, &resolved, &counted)?
    };

    // Step 2.
    let lock = WriterLock::acquire(&resolved, path)?;
    match crate::archive::store::sniff(&resolved)? {
        Sniff::Stamped { version: 6 } => {
            // Removing it is safe for the reason step 8 gives.
            let _ = std::fs::remove_file(lock_path(&resolved));
            drop(lock);
            return Ok(None);
        }
        Sniff::Stamped { version: 4 | 5 } => {}
        other => {
            return Err(Error::Message(format!(
                "{} changed while it was opened: {other:?}",
                path.display()
            )))
        }
    }

    // Step 3.
    remove_stale_copies(&resolved);

    let converting = registry::convert(&resolved)?;

    // Step 4.
    hooks::sqlite_opened(path);
    let db = sqlite::Archive::open_for_in_place(&resolved)?;
    db.execute_batch("BEGIN EXCLUSIVE")
        .map_err(|e| match e.sqlite_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Error::InUse {
                    what: path.display().to_string(),
                }
            }
            _ => e,
        })?;
    let wal = db.journal_mode()? == "wal";
    hooks::reach(Point::AfterStep4, path);
    still_one_link(path, &resolved, dev, ino)?;

    // Step 5.
    let tmp = temp::sibling(&resolved, TEMP_TAG)?;
    let result = (|| {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        // Owner-only until `give_ownership` copies the source's mode, so
        // a source other users cannot read is not readable through its copy.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&tmp).map_err(io(&tmp, "create"))?;
        if !sys::try_lock_os(&file).map_err(io(&tmp, "lock"))? {
            return Err(Error::InUse {
                what: tmp.display().to_string(),
            });
        }
        let ours = sys::os(file.try_clone().map_err(io(&tmp, "reopen"))?);
        let w = LogWriter::create_on_as(sys::os(file), &tmp, faults.clone(), true, layout)?
            .index_at_close_only()
            .without_cleaning();
        let what = path.display().to_string();
        let mut first = true;
        super::copy_and_compare(
            &db,
            w,
            &what,
            || {
                if std::mem::take(&mut first) {
                    hooks::reach(Point::AfterFirstSegment, path);
                }
            },
            |w| {
                let file = w.into_file().expect("a writer on a file");
                Ok((Archive::reader_of_file(what.clone(), file, None)?, ()))
            },
        )?;
        give_ownership(sys::os_ref(&ours), &meta, &tmp)?;
        sys::sync(&ours, &faults, sys::Durability::Full).map_err(io(&tmp, "sync"))?;
        hooks::reach(Point::AfterStep5, path);
        still_one_link(path, &resolved, dev, ino)?;

        // Step 6.
        db.execute_batch(&format!(
            "PRAGMA user_version = {}; COMMIT",
            CONVERTED_STAMP + version
        ))?;
        if wal && !db.checkpoint_truncate()? {
            return Err(Error::Message(format!(
                "{}: the checkpoint of the converted stamp did not complete",
                path.display()
            )));
        }

        // Step 7. On Windows the connection closes first (§14.3).
        #[cfg(windows)]
        drop(db);
        faults
            .check(FaultPoint::Rename)
            .and_then(|_| std::fs::rename(&tmp, &resolved))
            .map_err(|e| {
                #[cfg(windows)]
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    return Error::InUse {
                        what: path.display().to_string(),
                    };
                }
                io(&resolved, "rename over")(e)
            })?;
        sys::sync_dir(&resolved, &faults).map_err(io(&resolved, "sync the directory of"))?;
        #[cfg(not(windows))]
        drop(db);
        Ok(ours)
    })();
    let file = match result {
        Ok(f) => f,
        Err(e) => {
            // Through the fault hook, so a simulated crash leaves the copy
            // as a kill would, for the next conversion's step 3.
            let _ = sys::remove(&tmp, &faults);
            return Err(e);
        }
    };

    // Step 8.
    for suffix in ["-wal", "-shm", "-journal", "-lock"] {
        let _ = std::fs::remove_file(sidecar(&resolved, suffix));
    }
    drop(lock);
    drop(converting);
    super::cache::forget(dev, ino);
    let w = LogWriter::adopt_locked_as(file, path, faults, layout)?.ok_or_else(|| {
        Error::Message(format!(
            "{} was replaced while it was converted",
            path.display()
        ))
    })?;
    Ok(Some(w))
}

/// Step 1's checks: the mount and the file accept writes, and no other name
/// links to the file. Returns the file's `(dev, ino)` and metadata.
fn check_writable(
    path: &Path,
    resolved: &Path,
    counted: &registry::Counted,
) -> Result<(u64, u64, std::fs::Metadata)> {
    // Through the registry: an `Archive::open` conversion in another
    // thread may be reading the file, and this descriptor's close must not
    // release its lock. While it reads, a read-write descriptor an earlier
    // check opened is reused.
    let meta = counted
        .with_file(
            true,
            || {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(resolved)
                    .map(sys::os)
            },
            |f| sys::os_ref(f).metadata(),
        )
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                Error::ReadOnly(ReadOnly::Media)
            }
            _ => io(path, "open")(e),
        })?
        .map_err(io(path, "stat"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if super::source::read_only_mount(resolved) {
            return Err(Error::ReadOnly(ReadOnly::Media));
        }
        if meta.nlink() > 1 {
            return Err(Error::HardLinked {
                what: path.display().to_string(),
                links: meta.nlink(),
            });
        }
        Ok((meta.dev(), meta.ino(), meta))
    }
    #[cfg(not(unix))]
    Ok((0, 0, meta))
}

/// Step 1's link check again, after step 4 and before step 6's stamp
/// (FORMAT-v6.md §14.3): a name linked to the file since step 1 would keep
/// the stamped v4 or v5 file after the rename. By `stat` of the path, since
/// opening and closing a descriptor on the file would release the
/// conversion's locks; a path that no longer names step 1's file fails too.
fn still_one_link(path: &Path, resolved: &Path, dev: u64, ino: u64) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(resolved).map_err(io(path, "stat"))?;
        if (meta.dev(), meta.ino()) != (dev, ino) {
            return Err(Error::Message(format!(
                "{} was replaced while it was converted",
                path.display()
            )));
        }
        if meta.nlink() > 1 {
            return Err(Error::HardLinked {
                what: path.display().to_string(),
                links: meta.nlink(),
            });
        }
    }
    #[cfg(not(unix))]
    let _ = (path, resolved, dev, ino);
    Ok(())
}

/// Step 3: remove `<resolved>.dendro-convert-<16 hex>` files whose writer
/// lock can be taken, which a conversion killed before its rename left.
fn remove_stale_copies(resolved: &Path) {
    let (Some(dir), Some(name)) = (resolved.parent(), resolved.file_name()) else {
        return;
    };
    let prefix = format!("{}.{TEMP_TAG}-", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let n = entry.file_name();
        let n = n.to_string_lossy();
        let Some(hex) = n.strip_prefix(&prefix) else {
            continue;
        };
        if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        // Only a regular file: a FIFO or a symlink under the name could
        // block the open below while this process holds `-lock`.
        // `DirEntry::file_type` does not follow symlinks. For a name
        // replaced in between, `O_NOFOLLOW` refuses a symlink and
        // `O_NONBLOCK` keeps a FIFO's open from blocking; such a FIFO may
        // then be locked and removed like a copy.
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let p = entry.path();
        // Read-write, or read-only when this process may read the copy but
        // not write it; for example, a copy owned by someone else that step
        // 5 gave the source's mode (0644, say) before the source's mode or
        // owner changed. On a local filesystem a lock needs no write access; on
        // Linux NFS an exclusive `flock` does, hence read-write first.
        let open = |write: bool| {
            let mut o = OpenOptions::new();
            o.read(true).write(write);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            o.open(&p)
        };
        let f = match open(true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => match open(false) {
                Ok(f) => f,
                Err(_) => continue,
            },
            Err(_) => continue,
        };
        if sys::try_lock_os(&f).unwrap_or(false) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Give the copy the source's owner and group, then its mode bits (step
/// 5). The owner goes first so the copy is never readable under the
/// source's mode by the group it was created with, and so `fchown`, which
/// clears the setuid bit and a group-executable setgid bit, runs before
/// `fchmod` sets them. A refused `fchown` fails the conversion, so it
/// never changes who owns an archive. So does a refused `fchmod`, which a
/// process that may give a file away (`CAP_CHOWN`) but not change the mode
/// of a file it does not own (`CAP_FOWNER`) meets.
fn give_ownership(file: &File, meta: &std::fs::Metadata, tmp: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::AsRawFd;
        let mine = file.metadata().map_err(io(tmp, "stat"))?;
        if mine.uid() != meta.uid() || mine.gid() != meta.gid() {
            // SAFETY: a valid descriptor this function borrows.
            if unsafe { libc::fchown(file.as_raw_fd(), meta.uid(), meta.gid()) } != 0 {
                return Err(io(tmp, "give the source's owner to")(
                    std::io::Error::last_os_error(),
                ));
            }
        }
    }
    file.set_permissions(meta.permissions())
        .map_err(io(tmp, "set the mode of"))?;
    Ok(())
}
