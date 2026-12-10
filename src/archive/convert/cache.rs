//! The conversion cache (FORMAT-v6.md §14.3): within a process, and not on
//! Windows, `Archive::open` reuses a copy it made earlier when the source
//! has not changed since.
//!
//! The key is the file's `(st_dev, st_ino)` and the size, `st_mtime` and
//! `st_ctime` in nanoseconds of the file, and the same without `st_ctime`
//! of `<resolved>-wal` and `<resolved>-journal`, an empty or absent sidecar
//! counting as absent. (SQLite running as root `fchown`s each sidecar it
//! opens, which sets its ctime.)
//! It also holds the first 100 bytes of the file, whose change counter
//! (bytes 24 to 27) a rollback-journal commit increments, and the first 32
//! bytes of `-wal`, whose salts change when a writer restarts the WAL. On a
//! filesystem whose timestamps are coarser than the interval between two
//! commits, those catch a rollback-journal commit and the first commit
//! after a WAL restart that leave every size and time as they were. Any
//! other WAL commit within one tick that does not extend the `-wal` (after
//! a restart, or over frames a rolled-back transaction left) is not
//! caught (FORMAT-v6.md §14.3 lists it). The directory the copy
//! is in, canonicalized, is part of the key, so
//! `Archive::open_converting_in` reuses only a copy in the directory it
//! names. The key is observed before the source's SQLite open, and the
//! entry is kept only when a second observation after the connection
//! closes equals it.
//! At most four copies are kept, least recently used evicted first. An
//! entry holds a descriptor on its unlinked copy; each handle reads through
//! its own, so a copy is gone once its entry is evicted and its handles
//! drop.

use std::fs::File;
use std::path::Path;

/// How many copies the cache keeps.
#[cfg(unix)]
const ENTRIES: usize = 4;

/// What the cache knows about a source: its identity and every size and
/// time that a commit or a replacement changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key {
    stamps: [Option<Stamp>; 3],
    /// The file's first 100 bytes and `-wal`'s first 32, as far as each
    /// file holds them.
    heads: [Vec<u8>; 2],
    /// The directory the copy is in: `None` for [`std::env::temp_dir`].
    dir: Option<std::path::PathBuf>,
}

impl Key {
    /// The key of a copy written to `dir` (`None` for the default).
    pub(super) fn in_dir(mut self, dir: Option<&Path>) -> Key {
        self.dir = dir.map(|d| std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()));
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// The key of the file at `path` now, or `None` where there is no cache
/// (not unix) or the file cannot be examined.
pub(super) fn observe(path: &Path) -> Option<Key> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let stamp = |p: &Path| {
            std::fs::metadata(p).ok().map(|m| Stamp {
                dev: m.dev(),
                ino: m.ino(),
                size: m.size(),
                mtime: (m.mtime(), m.mtime_nsec()),
                ctime: (m.ctime(), m.ctime_nsec()),
            })
        };
        let resolved = std::fs::canonicalize(path).ok()?;
        let file = stamp(&resolved)?;
        let sidecar = |suffix: &str| {
            let mut p = resolved.as_os_str().to_os_string();
            p.push(suffix);
            // An empty sidecar holds nothing: the read-only connection
            // creates an empty `-wal` beside a file that had none. A
            // sidecar's ctime is left out: SQLite running as root calls
            // `fchown` on each `-wal` and `-journal` it opens, which sets the
            // ctime, so every open by root, the source's own included, would
            // change the key.
            stamp(Path::new(&p))
                .filter(|s| s.size > 0)
                .map(|s| Stamp { ctime: (0, 0), ..s })
        };
        let wal = sidecar("-wal");
        let mut wal_path = resolved.as_os_str().to_os_string();
        wal_path.push("-wal");
        // The file's head is read through the registry, so that its close
        // releases no reader's lock (FORMAT-v6.md §14.3, "In the same
        // process"); `-wal` holds no lock.
        let counted = crate::archive::registry::enter(&resolved).ok()?;
        let file_head = counted
            .with_file(
                false,
                || std::fs::File::open(&resolved).map(crate::archive::v6::sys::os),
                |f| crate::archive::registry::read_head(f, 100),
            )
            .ok()?
            .ok()?;
        Some(Key {
            stamps: [Some(file), wal, sidecar("-journal")],
            heads: [
                file_head,
                if wal.is_some() {
                    head(Path::new(&wal_path), 32).unwrap_or_default()
                } else {
                    Vec::new()
                },
            ],
            dir: None,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Up to the first `n` bytes of the file at `path`.
#[cfg(unix)]
fn head(path: &Path, n: usize) -> Option<Vec<u8>> {
    crate::archive::registry::read_head(
        &crate::archive::v6::sys::os(std::fs::File::open(path).ok()?),
        n,
    )
    .ok()
}

#[cfg(unix)]
mod imp {
    use super::{Key, ENTRIES};
    use std::fs::File;
    use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

    struct Entry {
        key: Key,
        file: File,
    }

    #[derive(Default)]
    pub(super) struct State {
        /// Most recently used last.
        entries: Vec<Entry>,
        /// The `(dev, ino)` of sources being converted now.
        inflight: Vec<(u64, u64)>,
    }

    pub(super) struct Cache {
        state: Mutex<State>,
        done: Condvar,
    }

    pub(super) fn get() -> &'static Cache {
        static C: OnceLock<Cache> = OnceLock::new();
        C.get_or_init(|| Cache {
            state: Mutex::new(State::default()),
            done: Condvar::new(),
        })
    }

    fn lock(c: &Cache) -> MutexGuard<'_, State> {
        c.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn id(key: &Key) -> (u64, u64) {
        let s = key.stamps[0].expect("a key has the file's stamp");
        (s.dev, s.ino)
    }

    pub(super) fn lookup(key: &Key) -> Option<File> {
        let c = get();
        let mut st = lock(c);
        let i = st.entries.iter().position(|e| e.key == *key)?;
        let e = st.entries.remove(i);
        let file = e.file.try_clone().ok();
        st.entries.push(e);
        file
    }

    pub(super) fn insert(key: Key, file: File) {
        let c = get();
        let mut st = lock(c);
        let at = id(&key);
        st.entries
            .retain(|e| e.key.stamps[0].map(|s| (s.dev, s.ino)) != Some(at));
        st.entries.push(Entry { key, file });
        while st.entries.len() > ENTRIES {
            st.entries.remove(0);
        }
    }

    pub(super) fn forget(dev: u64, ino: u64) {
        let c = get();
        lock(c)
            .entries
            .retain(|e| e.key.stamps[0].map(|s| (s.dev, s.ino)) != Some((dev, ino)));
    }

    pub(super) fn clear() {
        lock(get()).entries.clear();
    }

    /// Wait while another thread converts the same source, then mark this
    /// one as converting it.
    pub(super) fn begin(key: &Key) -> (u64, u64) {
        let c = get();
        let at = id(key);
        let st = lock(c);
        let mut st = c
            .done
            .wait_while(st, |s| s.inflight.contains(&at))
            .unwrap_or_else(|p| p.into_inner());
        st.inflight.push(at);
        at
    }

    pub(super) fn end(at: (u64, u64)) {
        let c = get();
        lock(c).inflight.retain(|x| *x != at);
        c.done.notify_all();
    }
}

/// A copy of the source `key` names, through a new descriptor, if cached.
pub(super) fn lookup(key: &Key) -> Option<File> {
    #[cfg(unix)]
    return imp::lookup(key);
    #[cfg(not(unix))]
    {
        let _ = key;
        None
    }
}

/// Keep `file`, the copy of the source `key` names, replacing any entry
/// for the same file and evicting the least recently used past four.
pub(super) fn insert(key: Key, file: File) {
    #[cfg(unix)]
    imp::insert(key, file);
    #[cfg(not(unix))]
    let _ = (key, file);
}

/// Drop the entry for the file `(dev, ino)`: a writing open converted it.
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn forget(dev: u64, ino: u64) {
    #[cfg(unix)]
    imp::forget(dev, ino);
    #[cfg(not(unix))]
    let _ = (dev, ino);
}

/// Marks a source as being converted by this thread until dropped, so
/// that a concurrent miss on it waits and then finds the copy cached.
pub(super) struct Inflight {
    #[cfg(unix)]
    at: (u64, u64),
}

impl Drop for Inflight {
    fn drop(&mut self) {
        #[cfg(unix)]
        imp::end(self.at);
    }
}

/// Wait while another thread converts the source `key` names, then mark
/// this thread as converting it.
pub(super) fn begin(key: &Key) -> Inflight {
    #[cfg(unix)]
    return Inflight {
        at: imp::begin(key),
    };
    #[cfg(not(unix))]
    {
        let _ = key;
        Inflight {}
    }
}

/// Evict every copy `Archive::open` keeps of v4 and v5 files it converted
/// (FORMAT-v6.md §14.3). A copy's space is freed once no handle reads it.
pub fn clear_conversion_cache() {
    #[cfg(unix)]
    imp::clear();
}

#[cfg(all(test, unix))]
mod tests {
    use super::observe;

    /// A rollback-journal commit changes the file's head, and a writer
    /// that restarts the WAL changes `-wal`'s head, whatever the sizes and
    /// times do.
    #[test]
    fn the_key_holds_the_change_counter_and_the_wal_salts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.dendro");
        super::super::tests::v5_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        let before = observe(&path).unwrap();
        conn.execute("UPDATE sources SET heartbeat = 9 WHERE id = 2", [])
            .unwrap();
        let after = observe(&path).unwrap();
        assert_ne!(before.heads[0][24..28], after.heads[0][24..28]);

        let mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0").unwrap();
        conn.execute("UPDATE sources SET heartbeat = 10 WHERE id = 2", [])
            .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
            .unwrap();
        let before = observe(&path).unwrap();
        conn.execute("UPDATE sources SET heartbeat = 11 WHERE id = 2", [])
            .unwrap();
        let after = observe(&path).unwrap();
        assert_eq!(before.heads[1].len(), 32);
        assert_ne!(before.heads[1], after.heads[1]);
    }
}
