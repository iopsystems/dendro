//! The process-wide table of in-place conversions (FORMAT-v6.md §14.3, "In
//! the same process").
//!
//! An in-place conversion holds POSIX locks on the v4 or v5 file from step 4
//! to step 8, and closing any other descriptor this process has on that
//! file releases them. So each dendro open counts the descriptor it opens
//! on a file here, keyed by `(st_dev, st_ino)` from `stat` (which opens no
//! descriptor), and a conversion waits for the count to reach zero and then
//! sets a flag that makes every later opener wait. The flag check and the
//! increment happen under one lock, as do the zero check and the setting of
//! the flag.
//!
//! An `Archive::open` conversion holds the same kind of lock through its
//! SQLite read connection, from its open until the copy is compared, and
//! marks itself as a reader of the entry for that time
//! ([`Counted::reading`]). A dendro open that is done with its descriptor
//! goes through [`Counted::with_file`]: while the file has a reader, the
//! descriptor is kept in the entry (one read-only and one read-write, each
//! reused by later calls) and closed when the last reader leaves; with no
//! reader it is closed at once, and a reader that starts meanwhile waits for
//! that close before its SQLite open. So no dendro close releases a
//! reader's lock, and at most two descriptors per file stay open while it
//! has a reader, plus one for each opener that opened its mode's first
//! descriptor at the same moment as another.
//!
//! What this cannot see: descriptors that code other than this dendro opens
//! on the file, and a dendro open whose path is retargeted between its
//! `stat` and its open (§14.3).
//!
//! Only on unix, where std exposes the inode. Elsewhere [`enter`] and
//! [`convert`] count nothing.

use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use crate::error::Error;
use crate::error::Result;

/// How long an opener waits for a conversion, and a conversion for the
/// openers, before [`Error::InUse`].
#[cfg(unix)]
const WAIT: Duration = Duration::from_secs(5);

#[cfg(unix)]
mod table {
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex, MutexGuard};

    pub(super) type Key = (u64, u64);

    #[derive(Default)]
    pub(super) struct Entry {
        pub(super) count: usize,
        pub(super) converting: bool,
        /// SQLite read connections open on the file ([`super::Reading`]).
        pub(super) readers: usize,
        /// Openers using a descriptor they will close, with no reader.
        pub(super) transient: usize,
        /// The read-only and the read-write descriptor kept while there
        /// are readers.
        pub(super) kept: [Option<std::fs::File>; 2],
        /// Descriptors two openers opened at once for one mode while there
        /// were readers, kept with `kept`.
        pub(super) extra: Vec<std::fs::File>,
    }

    pub(super) struct Table {
        pub(super) map: Mutex<HashMap<Key, Entry>>,
        pub(super) changed: Condvar,
    }

    pub(super) fn get() -> &'static Table {
        static TABLE: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
        TABLE.get_or_init(|| Table {
            map: Mutex::new(HashMap::new()),
            changed: Condvar::new(),
        })
    }

    pub(super) fn lock(t: &Table) -> MutexGuard<'_, HashMap<Key, Entry>> {
        t.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Drop an entry that no longer counts anything.
    pub(super) fn tidy(map: &mut HashMap<Key, Entry>, key: Key) {
        if map
            .get(&key)
            .is_some_and(|e| e.count == 0 && !e.converting && e.readers == 0 && e.transient == 0)
        {
            map.remove(&key);
        }
    }
}

#[cfg(unix)]
fn key_of(path: &Path) -> Option<table::Key> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// One dendro descriptor counted on a file; the count drops with it.
#[must_use]
pub(crate) struct Counted {
    #[cfg(unix)]
    key: Option<table::Key>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(key) = self.key {
            let t = table::get();
            let mut map = table::lock(t);
            if let Some(e) = map.get_mut(&key) {
                e.count = e.count.saturating_sub(1);
            }
            table::tidy(&mut map, key);
            drop(map);
            t.changed.notify_all();
        }
    }
}

/// A SQLite read connection counted on a file; see [`Counted::reading`].
#[cfg_attr(
    any(
        not(feature = "read-v5"),
        all(target_family = "wasm", target_os = "unknown")
    ),
    allow(dead_code)
)]
#[must_use]
pub(crate) struct Reading<'a> {
    #[cfg(unix)]
    key: Option<table::Key>,
    /// Borrows the [`Counted`] it was taken from, so it drops first.
    _counted: std::marker::PhantomData<&'a Counted>,
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(key) = self.key {
            let t = table::get();
            let mut map = table::lock(t);
            if let Some(e) = map.get_mut(&key) {
                e.readers = e.readers.saturating_sub(1);
                if e.readers == 0 {
                    // Closed under the table's lock, so that no reader can
                    // start and take a SQLite lock before they are closed.
                    e.kept = [None, None];
                    e.extra.clear();
                }
            }
            drop(map);
            t.changed.notify_all();
        }
    }
}

impl Counted {
    #[cfg_attr(
        any(
            not(feature = "read-v5"),
            all(target_family = "wasm", target_os = "unknown")
        ),
        allow(dead_code)
    )]
    /// Mark a SQLite read connection about to be opened on the file, until
    /// the guard drops, which must be after the connection closes. Waits
    /// for openers with a descriptor they are about to close.
    pub(crate) fn reading(&self) -> Reading<'_> {
        #[cfg(unix)]
        {
            let Some(key) = self.key else {
                return Reading {
                    key: None,
                    _counted: std::marker::PhantomData,
                };
            };
            let t = table::get();
            let map = table::lock(t);
            let mut map = t
                .changed
                .wait_while(map, |m| m.get(&key).is_some_and(|e| e.transient > 0))
                .unwrap_or_else(|p| p.into_inner());
            map.entry(key).or_default().readers += 1;
            Reading {
                key: Some(key),
                _counted: std::marker::PhantomData,
            }
        }
        #[cfg(not(unix))]
        Reading {
            _counted: std::marker::PhantomData,
        }
    }

    /// Run `f` on a descriptor on the file, opened by `open` (read-write
    /// when `write`). While the file has a reader, the descriptor is the
    /// one kept for that mode, opened by `open` (without the table's lock)
    /// if there is none yet, or, when another opener kept one first, the
    /// one this call opened, which is then kept in `extra`; `f` runs under
    /// the table's lock. Such a descriptor stays open until the last reader
    /// leaves, since closing it would release the reader's SQLite lock
    /// (FORMAT-v6.md §14.3, "In the same process"). With no reader, the
    /// descriptor is closed after `f`. `f` reads with positioned reads, as
    /// a kept descriptor is shared.
    pub(crate) fn with_file<R>(
        &self,
        write: bool,
        open: impl FnOnce() -> std::io::Result<std::fs::File>,
        f: impl FnOnce(&std::fs::File) -> R,
    ) -> std::io::Result<R> {
        #[cfg(unix)]
        if let Some(key) = self.key {
            let t = table::get();
            let mut map = table::lock(t);
            let e = map.entry(key).or_default();
            let i = usize::from(write);
            if e.readers > 0 {
                if let Some(file) = &e.kept[i] {
                    return Ok(f(file));
                }
                // Opened without the table's lock, which a stalled open
                // would otherwise hold for every file in the process.
                drop(map);
                let file = open()?;
                let mut map = table::lock(t);
                let e = map.entry(key).or_default();
                if e.readers == 0 {
                    // The last reader left meanwhile; closed under the
                    // lock, before any new reader can count itself.
                    let r = f(&file);
                    drop(file);
                    return Ok(r);
                }
                // Stored before `f` runs, so that a panic in `f` cannot
                // close it while there is a reader.
                let kept = if e.kept[i].is_none() {
                    e.kept[i].insert(file)
                } else {
                    // Another opener kept one first; this one cannot be
                    // closed while there is a reader.
                    e.extra.push(file);
                    e.extra.last().expect("pushed above")
                };
                return Ok(f(kept));
            }
            e.transient += 1;
            drop(map);
            /// Undoes the increment even if `open` or `f` panics, which
            /// would otherwise leave every later reader waiting.
            struct Transient(table::Key);
            impl Drop for Transient {
                fn drop(&mut self) {
                    let t = table::get();
                    let mut map = table::lock(t);
                    if let Some(e) = map.get_mut(&self.0) {
                        e.transient -= 1;
                    }
                    table::tidy(&mut map, self.0);
                    drop(map);
                    t.changed.notify_all();
                }
            }
            let _transient = Transient(key);
            return open().map(|file| f(&file));
        }
        #[cfg(not(unix))]
        let _ = write;
        open().map(|file| f(&file))
    }
}

/// Up to the first `n` bytes of `file`, by positioned reads where the
/// platform has them, so that a descriptor [`Counted::with_file`] keeps is
/// read from the start each time.
pub(crate) fn read_head(file: &std::fs::File, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        #[cfg(unix)]
        let k = std::os::unix::fs::FileExt::read_at(file, &mut buf[got..], got as u64);
        #[cfg(not(unix))]
        let k = std::io::Read::read(&mut &*file, &mut buf[got..]);
        match k {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

/// Count a descriptor about to be opened on `path`, waiting up to 5 s while
/// an in-place conversion of that file runs, then [`Error::InUse`]. Hold
/// the guard until the descriptor is closed. A path that does not exist
/// counts nothing; the open then fails on its own.
pub(crate) fn enter(path: &Path) -> Result<Counted> {
    #[cfg(unix)]
    {
        let Some(key) = key_of(path) else {
            return Ok(Counted { key: None });
        };
        let t = table::get();
        let map = table::lock(t);
        let (mut map, timeout) = t
            .changed
            .wait_timeout_while(map, WAIT, |m| m.get(&key).is_some_and(|e| e.converting))
            .unwrap_or_else(|p| p.into_inner());
        if timeout.timed_out() && map.get(&key).is_some_and(|e| e.converting) {
            return Err(Error::InUse {
                what: path.display().to_string(),
            });
        }
        map.entry(key).or_default().count += 1;
        Ok(Counted { key: Some(key) })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(Counted {})
    }
}

/// An in-place conversion's flag on a file; cleared when dropped.
#[cfg_attr(
    any(
        not(feature = "read-v5"),
        all(target_family = "wasm", target_os = "unknown")
    ),
    allow(dead_code)
)]
#[must_use]
pub(crate) struct Converting {
    #[cfg(unix)]
    key: Option<table::Key>,
}

impl Drop for Converting {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(key) = self.key {
            let t = table::get();
            let mut map = table::lock(t);
            if let Some(e) = map.get_mut(&key) {
                e.converting = false;
            }
            table::tidy(&mut map, key);
            drop(map);
            t.changed.notify_all();
        }
    }
}

/// Wait up to 5 s for no dendro descriptor to be open on `path`, then set
/// the conversion flag (FORMAT-v6.md §14.3, before step 4). Another
/// conversion's flag, or descriptors still open after the wait, are
/// [`Error::InUse`].
#[cfg_attr(
    any(
        not(feature = "read-v5"),
        all(target_family = "wasm", target_os = "unknown")
    ),
    allow(dead_code)
)]
pub(crate) fn convert(path: &Path) -> Result<Converting> {
    #[cfg(unix)]
    {
        let Some(key) = key_of(path) else {
            return Err(Error::Message(format!("failed to stat {}", path.display())));
        };
        let t = table::get();
        let map = table::lock(t);
        let busy = |m: &mut std::collections::HashMap<table::Key, table::Entry>| {
            m.get(&key).is_some_and(|e| e.count > 0 || e.converting)
        };
        let (mut map, _) = t
            .changed
            .wait_timeout_while(map, WAIT, busy)
            .unwrap_or_else(|p| p.into_inner());
        if busy(&mut map) {
            return Err(Error::InUse {
                what: path.display().to_string(),
            });
        }
        map.entry(key).or_default().converting = true;
        Ok(Converting { key: Some(key) })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(Converting {})
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// An opener waits while a conversion holds the flag and proceeds once
    /// it clears; a conversion waits for the count to reach zero.
    #[test]
    fn openers_and_a_conversion_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();

        let counted = enter(&path).unwrap();
        let p = path.clone();
        let t = std::thread::spawn(move || convert(&p).map(drop));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !t.is_finished(),
            "the conversion did not wait for the opener"
        );
        drop(counted);
        t.join().unwrap().unwrap();

        let flag = convert(&path).unwrap();
        let p = path.clone();
        let t = std::thread::spawn(move || enter(&p).map(drop));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !t.is_finished(),
            "the opener did not wait for the conversion"
        );
        drop(flag);
        t.join().unwrap().unwrap();
    }
}
