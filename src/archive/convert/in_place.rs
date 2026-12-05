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
use crate::archive::v6::fault::Faults;
use crate::archive::v6::sys;
use crate::archive::v6::writer::LogWriter;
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
pub(crate) fn in_place(path: &Path, version: i64, faults: Faults) -> Result<Option<LogWriter>> {
    // Step 1.
    let resolved = std::fs::canonicalize(path).map_err(io(path, "resolve"))?;
    let (dev, ino, meta) = {
        let _counted = registry::enter(&resolved)?;
        check_writable(path, &resolved)?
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
        if !sys::try_lock(&file).map_err(io(&tmp, "lock"))? {
            return Err(Error::InUse {
                what: tmp.display().to_string(),
            });
        }
        let ours = file.try_clone().map_err(io(&tmp, "reopen"))?;
        let w = LogWriter::create_on(file, &tmp, faults.clone(), true)?;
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
        give_ownership(&ours, &meta, &tmp)?;
        sys::sync(&ours, &faults, sys::Durability::Full).map_err(io(&tmp, "sync"))?;
        hooks::reach(Point::AfterStep5, path);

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
        std::fs::rename(&tmp, &resolved).map_err(|e| {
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
            let _ = std::fs::remove_file(&tmp);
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
    let w = LogWriter::adopt_locked(file, path, faults)?.ok_or_else(|| {
        Error::Message(format!(
            "{} was replaced while it was converted",
            path.display()
        ))
    })?;
    Ok(Some(w))
}

/// Step 1's checks: the mount and the file accept writes, and no other name
/// links to the file. Returns the file's `(dev, ino)` and metadata.
fn check_writable(path: &Path, resolved: &Path) -> Result<(u64, u64, std::fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(resolved)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                Error::ReadOnly(ReadOnly::Media)
            }
            _ => io(path, "open")(e),
        })?;
    let meta = file.metadata().map_err(io(path, "stat"))?;
    drop(file);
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
        let p = entry.path();
        let Ok(f) = OpenOptions::new().read(true).write(true).open(&p) else {
            continue;
        };
        if sys::try_lock(&f).unwrap_or(false) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Give the copy the source's mode bits, owner and group (step 5). A
/// refused `fchown` fails the conversion, so it never changes who owns an
/// archive.
fn give_ownership(file: &File, meta: &std::fs::Metadata, tmp: &Path) -> Result<()> {
    file.set_permissions(meta.permissions())
        .map_err(io(tmp, "set the mode of"))?;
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
    Ok(())
}
