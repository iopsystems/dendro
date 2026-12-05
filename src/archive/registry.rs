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
//! counts itself here for that time. A dendro descriptor opened on the file
//! meanwhile (a `sniff`, the conversion cache's read of the file's head,
//! step 1's `O_RDWR` check) is parked in the entry when its opener is done
//! with it, and closed when the count reaches zero, so that its close does
//! not release the reader's lock.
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
        /// Descriptors closed while the count was above zero, kept open
        /// until it reaches zero.
        pub(super) parked: Vec<std::fs::File>,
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
        if map.get(&key).is_some_and(|e| e.count == 0 && !e.converting) {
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
                if e.count == 0 {
                    // No dendro descriptor on the file is counted now, so no
                    // SQLite connection of this process's dendro holds a
                    // lock these closes would release. Closed under the
                    // table's lock, so that no opener can count itself and
                    // take a SQLite lock before they are closed.
                    e.parked.clear();
                }
            }
            table::tidy(&mut map, key);
            drop(map);
            t.changed.notify_all();
        }
    }
}

impl Counted {
    /// Close `file`, a descriptor this count was taken for, once no dendro
    /// descriptor on the file is counted. Closing it now would release
    /// every POSIX lock this process holds on the file, including those of
    /// a SQLite connection another thread's conversion reads through
    /// (FORMAT-v6.md §14.3, "In the same process").
    pub(crate) fn park(&self, file: std::fs::File) {
        #[cfg(unix)]
        if let Some(key) = self.key {
            let t = table::get();
            let mut map = table::lock(t);
            if let Some(e) = map.get_mut(&key) {
                e.parked.push(file);
                return;
            }
        }
        drop(file);
    }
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
