//! The conversion cache (FORMAT-v6.md §14.3): within a process, and not on
//! Windows, `Archive::open` reuses a copy it made earlier when the source
//! has not changed since.
//!
//! The key is the file's `(st_dev, st_ino)` and the size, `st_mtime` and
//! `st_ctime` in nanoseconds of the file, `<resolved>-wal` and
//! `<resolved>-journal`, an empty or absent sidecar counting as absent.
//! It is observed before the source's SQLite open, and the entry is kept
//! only when a second observation after the connection closes equals it.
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
            // creates an empty `-wal` beside a file that had none.
            stamp(Path::new(&p)).filter(|s| s.size > 0)
        };
        Some(Key {
            stamps: [Some(file), sidecar("-wal"), sidecar("-journal")],
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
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
