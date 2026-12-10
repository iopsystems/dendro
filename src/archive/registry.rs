//! The process-wide table of in-place conversions (FORMAT-v6.md §14.3, "In
//! the same process").
//!
//! An in-place conversion holds POSIX locks on the v4 or v5 file from step 4
//! to step 8, and closing any other descriptor this process has on that
//! file releases them. So each dendro open counts the descriptor it opens
//! on a file here, keyed by `(st_dev, st_ino)` from `stat` (which opens no
//! descriptor), and a conversion waits for the count to reach zero and then
//! sets a flag that makes every later opener wait, except a reader's refresh,
//! which passes a zero bound to [`enter_within`] and stays on its file. The
//! flag check and the increment happen under one lock, as do the zero check
//! and the setting of the flag.
//!
//! An `Archive::open` conversion holds the same kind of lock through its
//! SQLite read connection, from its open until the copy is compared, and
//! marks itself as a reader of the entry for that time
//! ([`Counted::reading`]). A dendro open that is done with its descriptor
//! goes through [`Counted::with_file`]: while the file has a reader, or a
//! reader waiting to start, the descriptor is kept in the entry (one
//! read-only and one read-write, each reused by later calls) and closed
//! when the last reader leaves and no call is using it; otherwise it is
//! closed at once, and a reader that starts meanwhile waits for that close
//! before its SQLite open. Openers that arrive while a reader waits keep
//! their descriptors, so the wait ends once the openers already in flight
//! close theirs. So no dendro close releases a reader's lock, and at most
//! two descriptors per file stay open while it has a reader, plus one for
//! each opener that opened its mode's first descriptor at the same moment
//! as another. The caller's read runs without the table's lock, as does
//! the open.
//!
//! What this cannot see: descriptors that code other than this dendro opens
//! on the file, and a dendro open whose path is retargeted between its
//! `stat` and its open (§14.3).
//!
//! Only on unix, where std exposes the inode. Elsewhere [`enter`],
//! [`enter_within`] and [`convert`] count nothing.

use std::path::Path;
use std::time::Duration;

use super::v6::sys::Handle;

#[cfg(unix)]
use crate::error::Error;
use crate::error::Result;

/// How long an opener waits for a conversion, and a conversion for the
/// openers, before [`Error::InUse`].
const WAIT: Duration = Duration::from_secs(5);

#[cfg(unix)]
mod table {
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};

    pub(super) type Key = (u64, u64);

    #[derive(Default)]
    pub(super) struct Entry {
        pub(super) count: usize,
        pub(super) converting: bool,
        /// SQLite read connections open on the file ([`super::Reading`]).
        pub(super) readers: usize,
        /// Threads in [`super::Counted::reading`] waiting for `transient`
        /// to reach zero. While there are any, openers keep their
        /// descriptors as they do for a reader, so `transient` only falls.
        pub(super) waiting: usize,
        /// Openers using a descriptor they will close, with no reader and
        /// no waiting reader.
        pub(super) transient: usize,
        /// The read-only and the read-write descriptor kept while there
        /// are readers or waiting readers.
        pub(super) kept: [Option<Arc<super::Handle>>; 2],
        /// Descriptors two openers opened at once for one mode, kept with
        /// `kept`.
        pub(super) extra: Vec<Arc<super::Handle>>,
    }

    impl Entry {
        /// Whether a reader is open or about to open.
        pub(super) fn protects(&self) -> bool {
            self.readers > 0 || self.waiting > 0
        }

        /// Close the kept descriptors once no reader is open or waiting
        /// and no opener is using one. Called under the table's lock, so
        /// that no reader can count itself and open its SQLite connection
        /// before the close.
        pub(super) fn release(&mut self) {
            let in_use = self
                .kept
                .iter()
                .flatten()
                .chain(&self.extra)
                .any(|f| Arc::strong_count(f) > 1);
            if !self.protects() && !in_use {
                self.kept = [None, None];
                self.extra.clear();
            }
        }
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

    /// Drop an entry that no longer counts or keeps anything.
    pub(super) fn tidy(map: &mut HashMap<Key, Entry>, key: Key) {
        if map.get(&key).is_some_and(|e| {
            e.count == 0
                && !e.converting
                && e.readers == 0
                && e.waiting == 0
                && e.transient == 0
                && e.kept.iter().all(Option::is_none)
                && e.extra.is_empty()
        }) {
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
    /// For [`super::convert::hooks::Point::TransientDescriptor`].
    #[cfg(all(unix, feature = "test-support", feature = "read-v5"))]
    path: std::path::PathBuf,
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
                e.release();
            }
            table::tidy(&mut map, key);
            drop(map);
            t.changed.notify_all();
        }
    }
}

/// A kept descriptor lent to one [`Counted::with_file`] call. Dropped under
/// the table's lock, even when `f` panics, so that the last clone's close
/// cannot race a reader's start.
#[cfg(unix)]
struct Lent {
    key: table::Key,
    file: Option<std::sync::Arc<Handle>>,
}

#[cfg(unix)]
impl Drop for Lent {
    fn drop(&mut self) {
        let t = table::get();
        let mut map = table::lock(t);
        drop(self.file.take());
        if let Some(e) = map.get_mut(&self.key) {
            e.release();
        }
        table::tidy(&mut map, self.key);
        drop(map);
        t.changed.notify_all();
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
    /// for openers with a descriptor they are about to close; while it
    /// waits, new openers keep theirs, so the wait ends within one such
    /// opener's open, read and close.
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
            let mut map = table::lock(t);
            map.entry(key).or_default().waiting += 1;
            let mut map = t
                .changed
                .wait_while(map, |m| m.get(&key).is_some_and(|e| e.transient > 0))
                .unwrap_or_else(|p| p.into_inner());
            let e = map.entry(key).or_default();
            e.waiting -= 1;
            e.readers += 1;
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
    /// when `write`). While the file has a reader, or a reader waiting to
    /// start, the descriptor is the one kept for that mode, opened by
    /// `open` if there is none yet, or, when another opener kept one first,
    /// the one this call opened, which is then kept in `extra`. Such a
    /// descriptor stays open until the last reader leaves and no call is
    /// using it, since closing it would release the reader's SQLite lock
    /// (FORMAT-v6.md §14.3, "In the same process"). Otherwise the
    /// descriptor is closed after `f`. `open` and `f` run without the
    /// table's lock, which a stalled open or read would otherwise hold for
    /// every file in the process. `f` reads with positioned reads, as a
    /// kept descriptor is shared.
    pub(crate) fn with_file<R>(
        &self,
        write: bool,
        open: impl FnOnce() -> std::io::Result<Handle>,
        f: impl FnOnce(&Handle) -> R,
    ) -> std::io::Result<R> {
        #[cfg(unix)]
        if let Some(key) = self.key {
            use std::sync::Arc;
            let t = table::get();
            let mut map = table::lock(t);
            let e = map.entry(key).or_default();
            let i = usize::from(write);
            if e.protects() {
                if let Some(file) = &e.kept[i] {
                    let lent = Lent {
                        key,
                        file: Some(file.clone()),
                    };
                    drop(map);
                    return Ok(f(lent.file.as_ref().expect("set above")));
                }
                drop(map);
                let file = Arc::new(open()?);
                let mut map = table::lock(t);
                let e = map.entry(key).or_default();
                // Kept even if the last reader left meanwhile: `Lent`'s drop
                // closes it under the lock, once nothing protects it.
                let lent = Lent {
                    key,
                    file: Some(file.clone()),
                };
                if e.kept[i].is_none() {
                    e.kept[i] = Some(file);
                } else {
                    // Another opener kept one first; this one cannot be
                    // closed while there is a reader.
                    e.extra.push(file);
                }
                drop(map);
                return Ok(f(lent.file.as_ref().expect("set above")));
            }
            e.transient += 1;
            drop(map);
            /// Undoes the increment even if `open` or `f` panics, which
            /// would otherwise leave every later reader waiting. Declared
            /// before the descriptor, so it drops after the close.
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
            let file = open()?;
            #[cfg(all(feature = "test-support", feature = "read-v5"))]
            super::convert::hooks::reach(
                super::convert::hooks::Point::TransientDescriptor,
                &self.path,
            );
            return Ok(f(&file));
        }
        #[cfg(not(unix))]
        let _ = write;
        open().map(|file| f(&file))
    }
}

/// Up to the first `n` bytes of `file`, by positioned reads where the
/// platform has them, so that a descriptor [`Counted::with_file`] keeps is
/// read from the start each time.
pub(crate) fn read_head(file: &Handle, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        #[cfg(any(unix, test, feature = "test-support"))]
        let k = super::v6::sys::read_at(file, &mut buf[got..], got as u64);
        #[cfg(not(any(unix, test, feature = "test-support")))]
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
    enter_within(path, WAIT)
}

/// [`enter`] with its wait for an in-place conversion bounded by `wait`
/// rather than 5 s. A reader's refresh passes zero: while the flag is set
/// the file at the path is v4 or v5, which it would not follow anyway.
pub(crate) fn enter_within(path: &Path, wait: Duration) -> Result<Counted> {
    #[cfg(unix)]
    {
        let Some(key) = key_of(path) else {
            return Ok(Counted {
                key: None,
                #[cfg(all(feature = "test-support", feature = "read-v5"))]
                path: path.to_path_buf(),
            });
        };
        let t = table::get();
        let map = table::lock(t);
        let (mut map, timeout) = t
            .changed
            .wait_timeout_while(map, wait, |m| m.get(&key).is_some_and(|e| e.converting))
            .unwrap_or_else(|p| p.into_inner());
        if timeout.timed_out() && map.get(&key).is_some_and(|e| e.converting) {
            return Err(Error::InUse {
                what: path.display().to_string(),
            });
        }
        map.entry(key).or_default().count += 1;
        Ok(Counted {
            key: Some(key),
            #[cfg(all(feature = "test-support", feature = "read-v5"))]
            path: path.to_path_buf(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (path, wait);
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

    /// The descriptor `fd` is open on the file whose inode is `ino`.
    fn open_on(fd: i32, ino: u64) -> bool {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes a `stat` into `st` and reads nothing else.
        let r = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
        // SAFETY: initialised by the successful fstat.
        r == 0 && unsafe { st.assume_init() }.st_ino == ino
    }

    /// While a file has a reader, the caller's `f` runs without the table's
    /// lock, so an `f` that blocks (a read on a hung mount) does not stop
    /// an open of another file. Running `f` under the lock turns this red.
    #[test]
    fn a_blocked_read_on_one_file_does_not_block_another() {
        use std::sync::{mpsc, Arc, Barrier};
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let reader = enter(&a).unwrap();
        let reading = reader.reading();

        for kept_first in [false, true] {
            if kept_first {
                // A kept descriptor for the read-only mode exists now.
                enter(&a)
                    .unwrap()
                    .with_file(
                        false,
                        || std::fs::File::open(&a).map(crate::archive::v6::sys::os),
                        |_| (),
                    )
                    .unwrap();
            }
            let started = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let (s1, r1, p) = (started.clone(), release.clone(), a.clone());
            let blocked = std::thread::spawn(move || {
                enter(&p)
                    .unwrap()
                    .with_file(
                        false,
                        || std::fs::File::open(&p).map(crate::archive::v6::sys::os),
                        |_| {
                            s1.wait();
                            r1.wait();
                        },
                    )
                    .unwrap();
            });
            started.wait();
            let (tx, rx) = mpsc::channel();
            let p = b.clone();
            let other = std::thread::spawn(move || {
                let c = enter(&p).unwrap();
                c.with_file(
                    false,
                    || std::fs::File::open(&p).map(crate::archive::v6::sys::os),
                    |_| (),
                )
                .unwrap();
                tx.send(()).unwrap();
            });
            let done = rx.recv_timeout(Duration::from_secs(2));
            release.wait();
            blocked.join().unwrap();
            other.join().unwrap();
            assert!(
                done.is_ok(),
                "an open of another file waited for a read (kept first: {kept_first})"
            );
        }
        drop(reading);
    }

    /// A panic in `f` while the file has a reader leaves the descriptor
    /// open and kept until the reader leaves, whether `f` ran on a kept
    /// descriptor or on one this call opened. Storing the new descriptor
    /// only after `f` returns turns the first half red: the panic closes it
    /// under the reader.
    #[test]
    fn a_panic_in_a_read_closes_no_descriptor_under_a_reader() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        let ino = std::fs::metadata(&path).unwrap().ino();
        let reader = enter(&path).unwrap();
        let reading = reader.reading();

        let mut fds = Vec::new();
        for _ in 0..2 {
            let c = enter(&path).unwrap();
            let fd = std::cell::Cell::new(-1);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                c.with_file(
                    false,
                    || std::fs::File::open(&path).map(crate::archive::v6::sys::os),
                    |f| {
                        fd.set(crate::archive::v6::sys::os_ref(f).as_raw_fd());
                        panic!("a read failed");
                    },
                )
            }));
            assert!(r.is_err());
            assert!(open_on(fd.get(), ino), "the panic closed the descriptor");
            fds.push(fd.get());
        }
        assert_eq!(fds[0], fds[1], "the second call did not reuse the kept one");
        drop(reading);
        drop(reader);
        assert!(
            !open_on(fds[0], ino),
            "the descriptor outlived the last reader"
        );
    }
}
