//! A simulated filesystem for the v6 log's file calls.
//!
//! One directory of files, each an inode with a length and a map of 4096-byte
//! blocks, each block holding data, allocated zeros, or nothing (a hole).
//! Every inode keeps two images: the current one, which every read sees (the
//! page cache), and the synced one, which a crash keeps for certain. The
//! calls since the last sync of an inode are kept in order as pending
//! operations. A sync of the inode applies them to the synced image.
//!
//! A crash ([`SimFs::crash`]) builds each inode's image from its synced
//! image plus the pending operations a [`CrashMode`] lets survive, chosen by
//! the scheduler's chooser, and the directory from its synced names plus the
//! surviving pending renames, creates and removals. Every open file
//! description is then dead.
//!
//! A path names a simulated file when it starts with `/dendro-sim/<id>/`
//! ([`lookup`]); the `sys` layer sends the calls on such paths and on the
//! handles they open here.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use super::sched::{self, Call};
use crate::archive::v6::sys::Durability;

/// The block size: what a punch covers whole and what `block_size` reports.
pub(crate) const BS: u64 = 4096;
/// The unit a torn write tears at.
pub(crate) const SECTOR: u64 = 512;

const ROOT: &str = "/dendro-sim";

const EIO: i32 = 5;
const ENOSPC: i32 = 28;
const ENOENT: i32 = 2;
const EEXIST: i32 = 17;
const EBADF: i32 = 9;

pub(crate) fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// What a crash keeps of the calls since the last sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashMode {
    /// ext4 with `data=ordered`. Metadata (a length change, a punch, a
    /// rename, a create, a removal) is journaled in call order, so a crash
    /// keeps a prefix of an inode's metadata operations, and a prefix of the
    /// directory's. A data write that allocated a block, or extended the
    /// file, lands before the journal commit that follows it, so it survives
    /// whenever a later metadata operation does. Other writes land per
    /// sector (see `crash_image`). A sync of a file with pending metadata
    /// commits the journal, so it makes every earlier directory operation
    /// durable too; a sync of a file whose pending calls are overwrites of
    /// allocated blocks does not.
    Ext4Ordered,
    /// xfs. Metadata is a prefix, as for ext4, and a sync of a file with
    /// pending metadata forces the log, making earlier directory operations
    /// durable. A length extended by a write is kept only if all of that
    /// write landed (the on-disk size moves at I/O completion), and a block
    /// allocated by a write that did not land reads as zeros (an unwritten
    /// extent), never as old bytes. Data lands per sector, with no ordering
    /// between writes beyond that.
    Xfs,
    /// What POSIX allows: each pending metadata operation survives or not on
    /// its own, data lands per sector, and a directory operation is durable
    /// only after a sync of the directory.
    Adversarial,
}

/// The volume's behaviour when full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullVolume {
    /// A write that needs a new block fails with `ENOSPC`; a length change
    /// needs no block and succeeds (ext4, xfs).
    Linux,
    /// As measured on a full APFS volume: a write into a hole or past the
    /// end fails, a growing and a shrinking truncate both fail, and a punch
    /// of allocated blocks succeeds and frees them.
    Apfs,
}

#[derive(Clone, Debug)]
enum Blk {
    Zero,
    Data(Arc<[u8]>),
}

#[derive(Clone, Debug, Default)]
struct Image {
    len: u64,
    blocks: BTreeMap<u64, Blk>,
    /// Blocks allocated past the length by a preallocation, up to this
    /// block index (exclusive).
    prealloc_to: u64,
}

impl Image {
    fn allocated(&self) -> u64 {
        let past = self.len.div_ceil(BS);
        self.blocks.len() as u64 + self.prealloc_to.saturating_sub(past)
    }

    fn read(&self, buf: &mut [u8], off: u64) {
        let mut at = 0usize;
        while at < buf.len() {
            let pos = off + at as u64;
            let b = pos / BS;
            let i = (pos % BS) as usize;
            let n = (BS as usize - i).min(buf.len() - at);
            match self.blocks.get(&b) {
                Some(Blk::Data(d)) => buf[at..at + n].copy_from_slice(&d[i..i + n]),
                _ => buf[at..at + n].fill(0),
            }
            at += n;
        }
    }

    /// Write `data` (or zeros) at `off`, sector by sector where `mask`
    /// says (`None`: all), extending the length past the end.
    fn write(&mut self, off: u64, data: &WData, mask: Option<&[bool]>) {
        let len = data.len();
        if len == 0 {
            return;
        }
        let mut at = 0u64;
        while at < len {
            let pos = off + at;
            let b = pos / BS;
            let i = pos % BS;
            let n = (BS - i).min(len - at);
            // The sectors this piece touches, by index from `off`'s sector.
            let keep = |p: u64| -> bool {
                match mask {
                    None => true,
                    Some(m) => {
                        let s = ((p / SECTOR) - (off / SECTOR)) as usize;
                        m.get(s).copied().unwrap_or(true)
                    }
                }
            };
            let mut blk: Vec<u8> = match self.blocks.get(&b) {
                Some(Blk::Data(d)) => d.to_vec(),
                _ => vec![0; BS as usize],
            };
            let mut touched = false;
            let mut p = pos;
            while p < pos + n {
                let e = ((p / SECTOR + 1) * SECTOR).min(pos + n);
                if keep(p) {
                    touched = true;
                    for q in p..e {
                        blk[(q % BS) as usize] = data.byte(q - off);
                    }
                }
                p = e;
            }
            if touched {
                let entry = if blk.iter().all(|&x| x == 0) {
                    Blk::Zero
                } else {
                    Blk::Data(blk.into())
                };
                self.blocks.insert(b, entry);
            }
            at += n;
        }
        if mask.is_none() {
            self.len = self.len.max(off + len);
        }
    }

    /// Zero every byte past the length. A crash can keep a write's
    /// sectors past the end while its length change is lost; the file
    /// then reads as zeros there once it grows again: POSIX requires an
    /// `ftruncate` that extends a file, and a write past its end, to leave
    /// the bytes between the old end and the new reading as zeros. The
    /// blocks stay allocated.
    fn zero_past_len(&mut self) {
        let first = self.len.div_ceil(BS);
        for (_, b) in self.blocks.range_mut(first..) {
            *b = Blk::Zero;
        }
        if !self.len.is_multiple_of(BS) {
            let b = self.len / BS;
            if let Some(Blk::Data(d)) = self.blocks.get(&b) {
                let mut v = d.to_vec();
                v[(self.len % BS) as usize..].fill(0);
                let e = if v.iter().all(|&x| x == 0) {
                    Blk::Zero
                } else {
                    Blk::Data(v.into())
                };
                self.blocks.insert(b, e);
            }
        }
    }

    fn set_len(&mut self, len: u64) {
        if len < self.len {
            let keep = len.div_ceil(BS);
            self.blocks.split_off(&keep);
            // Bytes past the new end inside its last block read as zeros
            // after a later grow.
            if !len.is_multiple_of(BS) {
                let b = len / BS;
                if let Some(Blk::Data(d)) = self.blocks.get(&b) {
                    let mut v = d.to_vec();
                    v[(len % BS) as usize..].fill(0);
                    let e = if v.iter().all(|&x| x == 0) {
                        Blk::Zero
                    } else {
                        Blk::Data(v.into())
                    };
                    self.blocks.insert(b, e);
                }
            }
            // A shrinking truncate frees every block past the end.
            self.prealloc_to = 0;
        }
        self.len = len;
    }

    fn punch(&mut self, off: u64, len: u64) {
        let lo = off.div_ceil(BS);
        let hi = (off + len) / BS;
        let doomed: Vec<u64> = self.blocks.range(lo..hi).map(|(&k, _)| k).collect();
        for k in doomed {
            self.blocks.remove(&k);
        }
        // Partial blocks at the edges read as zeros, as Linux does.
        for (s, e) in [
            (off, (lo * BS).min(off + len)),
            ((hi * BS).max(off), off + len),
        ] {
            if s < e && s < self.len {
                let e = e.min(self.len);
                self.write(s, &WData::Zeros(e - s), None);
            }
        }
        if self.prealloc_to > lo && self.prealloc_to <= hi {
            self.prealloc_to = lo;
        }
    }

    fn data_from(&self, off: u64) -> u64 {
        if off >= self.len {
            return self.len.max(off);
        }
        match self.blocks.range(off / BS..).next() {
            Some((&b, _)) if b * BS < self.len => (b * BS).max(off),
            _ => self.len,
        }
    }

    fn hole_from(&self, off: u64) -> u64 {
        if off >= self.len {
            return self.len.max(off);
        }
        let mut b = off / BS;
        while b * BS < self.len && self.blocks.contains_key(&b) {
            b += 1;
        }
        (b * BS).max(off).min(self.len)
    }

    /// Whether a write of `[off, off + len)` needs a block not yet
    /// allocated.
    fn needs_block(&self, off: u64, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let past = self.len.div_ceil(BS);
        (off / BS..=(off + len - 1) / BS)
            .any(|b| !self.blocks.contains_key(&b) && !(b >= past && b < self.prealloc_to))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum WData {
    Bytes(Arc<[u8]>),
    Zeros(u64),
}

impl WData {
    fn len(&self) -> u64 {
        match self {
            WData::Bytes(b) => b.len() as u64,
            WData::Zeros(n) => *n,
        }
    }
    fn byte(&self, i: u64) -> u8 {
        match self {
            WData::Bytes(b) => b[i as usize],
            WData::Zeros(_) => 0,
        }
    }
    fn prefix(&self, n: u64) -> WData {
        match self {
            WData::Bytes(b) => WData::Bytes(b[..n as usize].into()),
            WData::Zeros(_) => WData::Zeros(n),
        }
    }
}

/// A call made since the inode's last sync.
#[derive(Clone, Debug)]
enum Pend {
    /// `grew`: the write moved the length; `alloc`: it needed a new block;
    /// `ordered`: ext4 `data=ordered` adds it to the running transaction's
    /// ordered data although it neither allocates nor extends (a shrinking
    /// truncate's rewrite of the block it cuts into, which
    /// `ext4_block_zero_page_range` adds with `ext4_jbd2_inode_add_write`).
    Write {
        off: u64,
        data: WData,
        grew: bool,
        alloc: bool,
        ordered: bool,
    },
    SetLen(u64),
    Punch(u64, u64),
    Prealloc(u64),
}

impl Pend {
    fn is_meta(&self) -> bool {
        match self {
            Pend::Write { grew, .. } => *grew,
            _ => true,
        }
    }
}

/// A write of one whole sync marker (FORMAT-v6.md §2.4): 64 bytes whose
/// head is a `Commit`'s. A `Commit` with an operation is at least 72 bytes,
/// so no other record's write matches. A marker the writer writes again as
/// part of a longer write (its rewrite before a sync) is not matched; its
/// first write was.
fn is_marker_write(data: &WData) -> bool {
    use crate::archive::v6::log::MARKER_LEN;
    use crate::archive::v6::record::{Head, Kind, HEAD_LEN};
    let WData::Bytes(b) = data else {
        return false;
    };
    b.len() as u64 == MARKER_LEN
        && b[..HEAD_LEN as usize]
            .try_into()
            .ok()
            .and_then(Head::decode)
            .is_some_and(|h| h.kind == Kind::Commit as u8)
}

#[derive(Debug)]
struct Inode {
    cur: Image,
    dur: Image,
    pending: Vec<Pend>,
    /// Blocks holding bytes of a write a failed sync dropped. Their pages
    /// are clean and their bytes are not on disk; the next call that
    /// dirties such a block again makes writeback write the whole block
    /// (see [`Inode::redirty`]).
    dropped: BTreeSet<u64>,
}

impl Inode {
    /// Before a call that dirties the blocks `lo..=hi` of the page cache:
    /// ext4 and xfs write a dirty 4 KiB block back whole, so a block in
    /// `dropped` is written again from the page cache's content, up to the
    /// length, bytes a failed sync dropped included.
    fn redirty(&mut self, lo: u64, hi: u64) {
        for b in lo..=hi {
            if !self.dropped.remove(&b) {
                continue;
            }
            let s = b * BS;
            if s >= self.cur.len {
                continue;
            }
            let mut buf = vec![0u8; ((s + BS).min(self.cur.len) - s) as usize];
            self.cur.read(&mut buf, s);
            self.pending.push(Pend::Write {
                off: s,
                data: WData::Bytes(buf.into()),
                grew: false,
                alloc: false,
                ordered: false,
            });
        }
    }
}

#[derive(Clone, Debug)]
enum DirOp {
    Link(String, u64),
    Unlink(String),
    Rename(String, String),
}

#[derive(Debug)]
struct Ofd {
    ino: u64,
    pid: u64,
    locked: bool,
    dead: bool,
    /// The lengths read through this description, for the length history.
    reader: bool,
}

/// Counters a run reports.
#[derive(Debug, Default, Clone)]
pub struct FsStats {
    /// Shrinking length changes on a file while a writer description that
    /// had finished its open was open on it.
    pub len_decreases_in_life: u64,
    /// Shrinking length changes by a writer's open.
    pub len_decreases_at_open: u64,
    /// Times a file's length came back to a value a reader had read, with
    /// a punch of that file between the read and the return.
    pub len_returned_after_punch: u64,
    pub crashes: u64,
    pub eio: u64,
    pub enospc: u64,
    pub short_writes: u64,
    pub punches: u64,
    pub renames: u64,
    pub syncs: u64,
    /// Successful syncs requesting durability through the drive's cache.
    pub full_syncs: u64,
    pub dir_syncs: u64,
    pub shrinks: u64,
}

#[derive(Debug)]
struct State {
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    names: BTreeMap<String, u64>,
    durable_names: BTreeMap<String, u64>,
    dir_pending: Vec<DirOp>,
    ofds: BTreeMap<u64, Ofd>,
    next_ofd: u64,
    dead_pids: BTreeSet<u64>,
    /// Free blocks; `None` is unbounded.
    capacity: Option<u64>,
    full_mode: FullVolume,
    mode: CrashMode,
    /// Whether a crash may tear a write at sectors.
    torn: bool,
    /// Whether a crash keeps each inode's pending calls as a prefix in
    /// call order, the last one possibly torn, whatever the mode.
    in_order: bool,
    stats: FsStats,
    /// Per inode, the lengths a reader read since the last punch of it,
    /// and whether a punch followed each.
    seen_lens: BTreeMap<u64, BTreeMap<u64, bool>>,
    /// Per inode, the offsets at which a sync marker's write was issued
    /// (see [`is_marker_write`]), whether or not it succeeded or survived.
    markers: BTreeMap<u64, BTreeSet<u64>>,
    /// Writer descriptions whose open has finished, by ofd.
    settled_writers: BTreeSet<u64>,
}

/// One simulated directory.
#[derive(Debug)]
pub struct SimFs {
    id: u64,
    root: PathBuf,
    st: Mutex<State>,
    /// Directed tests' hooks on calls (see [`SimFs::before_call`]).
    #[cfg(test)]
    hooks: Mutex<Vec<Hook>>,
}

/// A call on a file, as a directed test's hook sees it.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SimCall {
    /// A read of `len` bytes at `off`.
    Read {
        off: u64,
        len: u64,
    },
    /// A read of the file's length.
    Len,
    /// A write of `len` bytes at `off` (one piece of a split write).
    Write {
        off: u64,
        len: u64,
    },
    Sync,
}

/// Who makes a call: a description opened for reading, or one opened to
/// write.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Who {
    Reader,
    Writer,
}

/// The trigger and the action of [`SimFs::before_call`].
#[cfg(test)]
struct Hook {
    trigger: Box<dyn FnMut(Who, SimCall) -> bool + Send>,
    action: Box<dyn FnOnce() + Send>,
    /// Fail the call with `EIO` as a simulated fault after the action
    /// (a sync and a read honour it; see [`SimFs::before_failed_sync`] and
    /// [`SimFs::fail_read`]).
    fail: bool,
}

#[cfg(test)]
impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hook")
    }
}

static NEXT_FS: AtomicU64 = AtomicU64::new(1);

fn registry() -> MutexGuard<'static, BTreeMap<u64, Weak<SimFs>>> {
    static R: Mutex<BTreeMap<u64, Weak<SimFs>>> = Mutex::new(BTreeMap::new());
    R.lock().unwrap_or_else(|e| e.into_inner())
}

/// The simulated directory and file name a path names, if it names one.
pub(crate) fn lookup(path: &Path) -> Option<(Arc<SimFs>, String)> {
    let s = path.to_str()?;
    let rest = s.strip_prefix(ROOT)?.strip_prefix('/')?;
    let (id, name) = rest.split_once('/')?;
    let id: u64 = id.parse().ok()?;
    let fs = registry().get(&id)?.upgrade()?;
    Some((fs, name.to_string()))
}

/// Whether `path` names a simulated file.
pub(crate) fn is_sim(path: &Path) -> bool {
    path.to_str()
        .and_then(|s| s.strip_prefix(ROOT))
        .is_some_and(|rest| rest.starts_with('/'))
}

impl SimFs {
    pub fn new(mode: CrashMode, full_mode: FullVolume) -> Arc<SimFs> {
        let id = NEXT_FS.fetch_add(1, Ordering::Relaxed);
        let fs = Arc::new(SimFs {
            id,
            root: PathBuf::from(format!("{ROOT}/{id}")),
            st: Mutex::new(State {
                inodes: BTreeMap::new(),
                next_ino: 1,
                names: BTreeMap::new(),
                durable_names: BTreeMap::new(),
                dir_pending: Vec::new(),
                ofds: BTreeMap::new(),
                next_ofd: 1,
                dead_pids: BTreeSet::new(),
                capacity: None,
                full_mode,
                mode,
                torn: true,
                in_order: false,
                stats: FsStats::default(),
                seen_lens: BTreeMap::new(),
                markers: BTreeMap::new(),
                settled_writers: BTreeSet::new(),
            }),
            #[cfg(test)]
            hooks: Mutex::new(Vec::new()),
        });
        let mut reg = registry();
        // Drop the entries of filesystems no run holds any more.
        reg.retain(|_, w| w.strong_count() > 0);
        reg.insert(id, Arc::downgrade(&fs));
        drop(reg);
        fs
    }

    /// The path of `name` in this directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a crash may tear a write at sectors.
    pub fn set_torn(&self, torn: bool) {
        self.lock().torn = torn;
    }

    /// Keep each inode's pending calls in call order at a crash.
    pub fn set_in_order(&self, on: bool) {
        self.lock().in_order = on;
    }

    /// Whether `pid` was killed.
    pub fn is_dead(&self, pid: u64) -> bool {
        pid != 0 && self.lock().dead_pids.contains(&pid)
    }

    pub fn stats(&self) -> FsStats {
        self.lock().stats.clone()
    }

    /// Bound the free blocks: `Some(0)` is a full volume.
    pub fn set_free_blocks(&self, free: Option<u64>) {
        self.lock().capacity = free;
    }

    /// Kill every description `pid` opened: each later call on it fails,
    /// and its locks are released. The files are as the process left them.
    pub fn kill(&self, pid: u64) {
        let mut st = self.lock();
        st.dead_pids.insert(pid);
        for o in st.ofds.values_mut() {
            if o.pid == pid {
                o.dead = true;
                o.locked = false;
            }
        }
    }

    /// The offsets in the file now at `name` at which a sync marker's
    /// write was issued, by any handle, since the file was created.
    pub fn markers_written(&self, name: &str) -> BTreeSet<u64> {
        let st = self.lock();
        st.names
            .get(name)
            .and_then(|ino| st.markers.get(ino))
            .cloned()
            .unwrap_or_default()
    }

    /// The current length of `name`, without a scheduling point.
    pub fn len_of(&self, name: &str) -> Option<u64> {
        let st = self.lock();
        let ino = st.names.get(name)?;
        Some(st.inodes[ino].cur.len)
    }

    /// Fill `buf` from `off` of `name` as it reads now, without a
    /// scheduling point; zeros past its length.
    #[cfg(test)]
    pub(crate) fn bytes_of(&self, name: &str, buf: &mut [u8], off: u64) {
        let st = self.lock();
        let ino = st.names.get(name).expect("a file");
        let img = &st.inodes[ino].cur;
        buf.fill(0);
        let n = img.len.saturating_sub(off).min(buf.len() as u64) as usize;
        img.read(&mut buf[..n], off);
    }

    /// Run `action` once, before the first call for which `trigger`
    /// returns true, outside every lock, so the action can drive another
    /// handle on this filesystem, or block until another thread does. The
    /// call then runs on the files as the action left them. For directed
    /// tests that put one task's step at one point of another's.
    #[cfg(test)]
    pub(crate) fn before_call(
        &self,
        trigger: impl FnMut(Who, SimCall) -> bool + Send + 'static,
        action: impl FnOnce() + Send + 'static,
    ) {
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Hook {
                trigger: Box::new(trigger),
                action: Box::new(action),
                fail: false,
            });
    }

    /// As [`before_call`](Self::before_call), on the first sync by `who`,
    /// which then fails as a writeback error does: the inode's pending
    /// writes are dropped (see [`SimFile::sync`]).
    #[cfg(test)]
    pub(crate) fn before_failed_sync(&self, who: Who, action: impl FnOnce() + Send + 'static) {
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Hook {
                trigger: Box::new(move |w, c| w == who && c == SimCall::Sync),
                action: Box::new(action),
                fail: true,
            });
    }

    /// Fail the `n`th sync by `who` from now (1 is the next) as a writeback
    /// error does: the inode's pending writes are dropped (see
    /// [`SimFile::sync`]).
    #[cfg(test)]
    pub(crate) fn fail_nth_sync(&self, who: Who, n: u64) {
        let mut seen = 0;
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Hook {
                trigger: Box::new(move |w, c| {
                    if w == who && c == SimCall::Sync {
                        seen += 1;
                    }
                    w == who && c == SimCall::Sync && seen == n
                }),
                action: Box::new(|| {}),
                fail: true,
            });
    }

    /// Fail with `EIO` the first read by `who` for which `trigger` holds,
    /// as a simulated fault.
    #[cfg(test)]
    pub(crate) fn fail_read(
        &self,
        who: Who,
        mut trigger: impl FnMut(u64, u64) -> bool + Send + 'static,
    ) {
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Hook {
                trigger: Box::new(move |w, c| match c {
                    SimCall::Read { off, len } => w == who && trigger(off, len),
                    _ => false,
                }),
                action: Box::new(|| {}),
                fail: true,
            });
    }

    /// Remove every hook that has not run.
    #[cfg(test)]
    pub(crate) fn clear_hooks(&self) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// How many hooks set by [`before_call`](Self::before_call) have not
    /// run.
    #[cfg(test)]
    pub(crate) fn hooks_pending(&self) -> usize {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The pending writes of `name`, as `(offset, length)` in call order.
    #[cfg(test)]
    pub(crate) fn pending_writes(&self, name: &str) -> Vec<(u64, u64)> {
        let st = self.lock();
        let Some(ino) = st.names.get(name) else {
            return Vec::new();
        };
        st.inodes[ino]
            .pending
            .iter()
            .filter_map(|p| match p {
                Pend::Write { off, data, .. } => Some((*off, data.len())),
                _ => None,
            })
            .collect()
    }

    /// Mark a writer's description settled: shrinks after this count as
    /// within the handle's life.
    pub(crate) fn settle_writer(&self, f: &SimFile) {
        self.lock().settled_writers.insert(f.0.ofd);
    }

    /// A power loss: every inode and the directory become what `mode` lets
    /// survive, chosen by `pick`, and every description is dead.
    pub fn crash(&self, pick: &mut dyn FnMut(usize) -> usize) {
        let mut st = self.lock();
        st.stats.crashes += 1;
        let mode = st.mode;
        let torn = st.torn;
        let in_order = st.in_order;
        // The directory first.
        let mut names = st.durable_names.clone();
        let ops = std::mem::take(&mut st.dir_pending);
        let keep: Vec<bool> = match mode {
            CrashMode::Adversarial => ops.iter().map(|_| pick(2) == 1).collect(),
            _ => {
                let k = pick(ops.len() + 1);
                (0..ops.len()).map(|i| i < k).collect()
            }
        };
        for (op, k) in ops.iter().zip(keep) {
            if k {
                apply_dir(&mut names, op);
            }
        }
        let live: BTreeSet<u64> = names.values().copied().collect();
        let inos: Vec<u64> = st.inodes.keys().copied().collect();
        for ino in inos {
            if !live.contains(&ino) {
                st.inodes.remove(&ino);
                continue;
            }
            let node = st.inodes.get_mut(&ino).expect("listed");
            let mut img = if in_order {
                crash_prefix(&node.dur, &node.pending, torn, pick)
            } else {
                crash_image(&node.dur, &node.pending, mode, torn, pick)
            };
            img.zero_past_len();
            node.cur = img.clone();
            node.dur = img;
            node.pending.clear();
            node.dropped.clear();
        }
        st.names = names.clone();
        st.durable_names = names;
        for o in st.ofds.values_mut() {
            o.dead = true;
            o.locked = false;
        }
        st.seen_lens.clear();
    }

    fn open_impl(&self, name: &str, how: OpenHow) -> io::Result<SimFile> {
        let pid = sched::pid();
        let mut st = self.lock();
        if st.dead_pids.contains(&pid) {
            return Err(errno(EIO));
        }
        let ino = match (st.names.get(name).copied(), how) {
            (Some(_), OpenHow::CreateNew) => return Err(errno(EEXIST)),
            (Some(i), _) => i,
            (None, OpenHow::CreateNew) => {
                let i = st.next_ino;
                st.next_ino += 1;
                st.inodes.insert(
                    i,
                    Inode {
                        cur: Image::default(),
                        dur: Image::default(),
                        pending: Vec::new(),
                        dropped: BTreeSet::new(),
                    },
                );
                st.names.insert(name.to_string(), i);
                st.dir_pending.push(DirOp::Link(name.to_string(), i));
                i
            }
            (None, _) => return Err(errno(ENOENT)),
        };
        let ofd = st.next_ofd;
        st.next_ofd += 1;
        st.ofds.insert(
            ofd,
            Ofd {
                ino,
                pid,
                locked: false,
                dead: false,
                reader: how == OpenHow::Read,
            },
        );
        drop(st);
        Ok(SimFile(Arc::new(OfdRef {
            fs: self.arc(),
            ofd,
        })))
    }

    fn arc(&self) -> Arc<SimFs> {
        registry()
            .get(&self.id)
            .and_then(Weak::upgrade)
            .expect("a live simulated filesystem")
    }

    fn rename_impl(&self, from: &str, to: &str, replace: bool) -> io::Result<()> {
        let mut st = self.lock();
        let Some(&ino) = st.names.get(from) else {
            return Err(errno(ENOENT));
        };
        if !replace && st.names.contains_key(to) {
            return Err(errno(EEXIST));
        }
        sched::trace(|| format!("rename {from} -> {to} (ino{ino})"));
        st.names.remove(from);
        st.names.insert(to.to_string(), ino);
        st.dir_pending
            .push(DirOp::Rename(from.to_string(), to.to_string()));
        st.stats.renames += 1;
        Ok(())
    }

    fn remove_impl(&self, name: &str) -> io::Result<()> {
        let mut st = self.lock();
        if st.names.remove(name).is_none() {
            return Err(errno(ENOENT));
        }
        st.dir_pending.push(DirOp::Unlink(name.to_string()));
        Ok(())
    }

    fn sync_dir_impl(&self) {
        let mut st = self.lock();
        st.stats.dir_syncs += 1;
        sched::trace(|| "sync dir".to_string());
        st.durable_names = st.names.clone();
        st.dir_pending.clear();
    }

    fn ino_of(&self, name: &str) -> Option<u64> {
        self.lock().names.get(name).copied()
    }
}

fn apply_dir(names: &mut BTreeMap<String, u64>, op: &DirOp) {
    match op {
        DirOp::Link(n, i) => {
            names.insert(n.clone(), *i);
        }
        DirOp::Unlink(n) => {
            names.remove(n);
        }
        DirOp::Rename(f, t) => {
            if let Some(i) = names.remove(f) {
                names.insert(t.clone(), i);
            }
        }
    }
}

/// The image a crash leaves of an inode synced as `dur` with `pending`
/// since.
///
/// Data survives per 512-byte sector: the device writes a sector whole,
/// from the page cache's content at some moment, so each sector keeps a
/// prefix, in call order, of the pending writes that touch it. A write can
/// therefore land in some of its sectors and not others (a tear), but a
/// later write never lands in a sector where an earlier one was lost.
/// [`sector_masks`] chooses the prefixes; the mode decides which writes
/// must land (ext4's ordered writes) and what happens to the length.
fn crash_image(
    dur: &Image,
    pending: &[Pend],
    mode: CrashMode,
    tear: bool,
    pick: &mut dyn FnMut(usize) -> usize,
) -> Image {
    let mut img = dur.clone();
    if pending.is_empty() {
        return img;
    }
    let metas: Vec<usize> = (0..pending.len())
        .filter(|&i| pending[i].is_meta())
        .collect();
    // For the journaled modes: the metadata prefix that survives, as the
    // index in `pending` before which metadata survives.
    let meta_cut = match mode {
        CrashMode::Adversarial => usize::MAX,
        _ => {
            let k = pick(metas.len() + 1);
            if k == 0 {
                0
            } else {
                metas[k - 1] + 1
            }
        }
    };
    // ext4 `data=ordered`: a write that allocated or extended, or that the
    // truncate after it ordered, lands before the journal commit that
    // follows it.
    let forced = |i: usize| match (mode, &pending[i]) {
        (
            CrashMode::Ext4Ordered,
            Pend::Write {
                grew,
                alloc,
                ordered,
                ..
            },
        ) => (*grew || *alloc || *ordered) && i < meta_cut,
        _ => false,
    };
    let masks = sector_masks(pending, &forced, tear, pick);
    for (i, p) in pending.iter().enumerate() {
        let Pend::Write {
            off,
            data,
            grew,
            alloc,
            ..
        } = p
        else {
            if mode == CrashMode::Adversarial {
                if pick(2) == 1 {
                    apply(&mut img, p);
                }
            } else if i < meta_cut {
                apply(&mut img, p);
            }
            continue;
        };
        let mask = masks.get(&i).map(Vec::as_slice).unwrap_or(&[]);
        let all = mask.iter().all(|&k| k);
        let any = mask.iter().any(|&k| k);
        match mode {
            CrashMode::Adversarial => {
                if all {
                    img.write(*off, data, None);
                } else {
                    img.write(*off, data, Some(mask));
                    // The length is metadata of its own.
                    if *grew && any && pick(2) == 1 {
                        img.len = img.len.max(off + data.len());
                    }
                }
            }
            CrashMode::Ext4Ordered => {
                if forced(i) {
                    img.write(*off, data, None);
                } else if *grew {
                    // Its size change did not commit: the data past the old
                    // length is not reachable. Sectors inside it may land.
                    let old = img.len;
                    if *off < old {
                        let n = (old - off).min(data.len());
                        img.write(*off, &data.prefix(n), Some(mask));
                    }
                } else {
                    img.write(*off, data, Some(mask));
                }
            }
            CrashMode::Xfs => {
                if all {
                    // The on-disk size moves at I/O completion.
                    img.write(*off, data, None);
                } else {
                    let old = img.len;
                    if *off < old {
                        let n = (old - off).min(data.len());
                        img.write(*off, &data.prefix(n), Some(mask));
                    }
                    if *alloc && !*grew && i < meta_cut {
                        // An unwritten extent: allocated, reads as zeros.
                        let unlanded: Vec<bool> = mask.iter().map(|&k| !k).collect();
                        img.write(*off, &WData::Zeros(data.len()), Some(&unlanded));
                    }
                }
            }
        }
    }
    img
}

/// Per pending write (by its index in `pending`), which of its sectors
/// land, indexed from the sector of its first byte. Each sector keeps a
/// prefix of the writes that touch it; a write `forced` lands in all of
/// its sectors, and so does every earlier write in any sector it shares.
///
/// The prefix is drawn per write first, as lost, whole or (when `tear`)
/// each sector on its own, then cut in each sector at the first write that
/// did not land there. Without `tear` a write cut in any sector is lost in
/// all of them, until no write is partly landed.
fn sector_masks(
    pending: &[Pend],
    forced: &dyn Fn(usize) -> bool,
    tear: bool,
    pick: &mut dyn FnMut(usize) -> usize,
) -> BTreeMap<usize, Vec<bool>> {
    // The writes, and per sector the writes that touch it in call order.
    let mut writes: Vec<(usize, u64, u64)> = Vec::new();
    let mut by_sector: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (i, p) in pending.iter().enumerate() {
        if let Pend::Write { off, data, .. } = p {
            if data.len() == 0 {
                continue;
            }
            let lo = off / SECTOR;
            let hi = (off + data.len() - 1) / SECTOR;
            writes.push((i, lo, hi));
            for sec in lo..=hi {
                by_sector.entry(sec).or_default().push(i);
            }
        }
    }
    let span = |i: usize| writes.iter().find(|w| w.0 == i).map(|w| (w.1, w.2));
    // The writes that must land: the forced ones and, closed under sharing
    // a sector, every earlier write.
    let mut must: BTreeSet<usize> = writes.iter().map(|w| w.0).filter(|&i| forced(i)).collect();
    loop {
        let mut more: Vec<usize> = Vec::new();
        for list in by_sector.values() {
            if let Some(last) = list.iter().rposition(|i| must.contains(i)) {
                more.extend(list[..last].iter().copied().filter(|i| !must.contains(i)));
            }
        }
        if more.is_empty() {
            break;
        }
        must.extend(more);
    }
    // The draw per write.
    let mut masks: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
    for &(i, lo, hi) in &writes {
        let n = (hi - lo + 1) as usize;
        let m = if must.contains(&i) {
            vec![true; n]
        } else {
            match pick(if tear { 3 } else { 2 }) {
                0 => vec![false; n],
                1 => vec![true; n],
                _ => (0..n).map(|_| pick(2) == 1).collect(),
            }
        };
        masks.insert(i, m);
    }
    // Cut each sector at its first write that did not land.
    loop {
        for (&sec, list) in &by_sector {
            let mut lost = false;
            for &i in list {
                let (lo, _) = span(i).expect("a write");
                let k = (sec - lo) as usize;
                let m = masks.get_mut(&i).expect("a mask");
                if lost {
                    m[k] = false;
                } else if !m[k] {
                    lost = true;
                }
            }
        }
        if tear {
            break;
        }
        let mut changed = false;
        for m in masks.values_mut() {
            if m.iter().any(|&k| k) && !m.iter().all(|&k| k) {
                m.iter_mut().for_each(|k| *k = false);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    masks
}

/// A crash that keeps a prefix of `pending` in call order, the call after
/// it torn at sectors when `tear`.
fn crash_prefix(
    dur: &Image,
    pending: &[Pend],
    tear: bool,
    pick: &mut dyn FnMut(usize) -> usize,
) -> Image {
    let mut img = dur.clone();
    let k = pick(pending.len() + 1);
    for p in &pending[..k] {
        apply(&mut img, p);
    }
    if tear {
        if let Some(Pend::Write { off, data, .. }) = pending.get(k) {
            if pick(2) == 1 {
                let n = data.len().div_ceil(SECTOR) as usize + 1;
                let m: Vec<bool> = (0..n).map(|_| pick(2) == 1).collect();
                img.write(*off, data, Some(&m));
            }
        }
    }
    img
}

fn apply(img: &mut Image, p: &Pend) {
    match p {
        Pend::Write { off, data, .. } => img.write(*off, data, None),
        Pend::SetLen(n) => img.set_len(*n),
        Pend::Punch(o, n) => img.punch(*o, *n),
        Pend::Prealloc(to) => img.prealloc_to = img.prealloc_to.max(*to),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenHow {
    Read,
    ReadWrite,
    CreateNew,
}

#[derive(Debug)]
pub(crate) struct OfdRef {
    fs: Arc<SimFs>,
    ofd: u64,
}

impl Drop for OfdRef {
    fn drop(&mut self) {
        let mut st = self.fs.lock();
        st.ofds.remove(&self.ofd);
        st.settled_writers.remove(&self.ofd);
    }
}

/// An open file description on a simulated file. Clones share it, as a
/// `dup` does.
#[derive(Debug, Clone)]
pub(crate) struct SimFile(Arc<OfdRef>);

/// What a space call did, as `sys::SpaceCall`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space {
    Done,
    Failed,
}

impl SimFile {
    fn fs(&self) -> &SimFs {
        &self.0.fs
    }

    /// The scheduling point and fault draw of one call, then the state.
    fn enter(&self, call: Call) -> io::Result<(MutexGuard<'_, State>, sched::Fault)> {
        let fault = sched::point(call);
        let st = self.fs().lock();
        let o = st.ofds.get(&self.0.ofd).ok_or_else(|| errno(EBADF))?;
        if o.dead || st.dead_pids.contains(&sched::pid()) || fault == sched::Fault::Dead {
            sched::mark_hit();
            return Err(errno(EIO));
        }
        Ok((st, fault))
    }

    fn ino(&self, st: &State) -> u64 {
        st.ofds[&self.0.ofd].ino
    }

    /// Run the first directed test's hook whose trigger fires on this call.
    /// Returns whether the hook fails the call.
    #[cfg(test)]
    fn hook(&self, call: SimCall) -> bool {
        let fs = self.fs();
        let Some(who) =
            fs.lock().ofds.get(&self.0.ofd).map(
                |o| {
                    if o.reader {
                        Who::Reader
                    } else {
                        Who::Writer
                    }
                },
            )
        else {
            return false;
        };
        let hook = {
            let mut hooks = fs.hooks.lock().unwrap_or_else(|e| e.into_inner());
            let i = hooks.iter_mut().position(|h| (h.trigger)(who, call));
            i.map(|i| hooks.remove(i))
        };
        match hook {
            Some(h) => {
                (h.action)();
                h.fail
            }
            None => false,
        }
    }

    pub(crate) fn len(&self) -> io::Result<u64> {
        #[cfg(test)]
        let _ = self.hook(SimCall::Len);
        let (mut st, fault) = self.enter(Call::Stat)?;
        if fault.fails() {
            st.stats.eio += 1;
            return Err(errno(EIO));
        }
        let ino = self.ino(&st);
        let len = st.inodes[&ino].cur.len;
        sched::trace(|| format!("len ino{ino} = {len}"));
        if st.ofds[&self.0.ofd].reader && sched::pid() != 0 {
            st.seen_lens
                .entry(ino)
                .or_default()
                .entry(len)
                .or_insert(false);
        }
        Ok(len)
    }

    pub(crate) fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        #[cfg(test)]
        let hooked = self.hook(SimCall::Read {
            off,
            len: buf.len() as u64,
        });
        #[cfg(not(test))]
        let hooked = false;
        let (mut st, fault) = self.enter(Call::Read)?;
        if fault.fails() || hooked {
            st.stats.eio += 1;
            return Err(errno(EIO));
        }
        let img = &st.inodes[&self.ino(&st)].cur;
        sched::trace(|| {
            format!(
                "read ino{} [{off}, {}) len {}",
                self.ino(&st),
                off + buf.len() as u64,
                img.len
            )
        });
        if off
            .checked_add(buf.len() as u64)
            .is_none_or(|e| e > img.len)
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        img.read(buf, off);
        Ok(())
    }

    /// A read that may return fewer bytes at the end of file.
    pub(crate) fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        #[cfg(test)]
        let hooked = self.hook(SimCall::Read {
            off,
            len: buf.len() as u64,
        });
        #[cfg(not(test))]
        let hooked = false;
        let (mut st, fault) = self.enter(Call::Read)?;
        if fault.fails() || hooked {
            st.stats.eio += 1;
            return Err(errno(EIO));
        }
        let img = &st.inodes[&self.ino(&st)].cur;
        if off >= img.len {
            return Ok(0);
        }
        let n = (img.len - off).min(buf.len() as u64) as usize;
        img.read(&mut buf[..n], off);
        Ok(n)
    }

    pub(crate) fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        self.write_data(WData::Bytes(buf.into()), off)
    }

    pub(crate) fn write_zeros_at(&self, n: u64, off: u64) -> io::Result<()> {
        self.write_data(WData::Zeros(n), off)
    }

    fn write_data(&self, data: WData, off: u64) -> io::Result<()> {
        if is_marker_write(&data) {
            let mut st = self.fs().lock();
            if let Some(ino) = st.ofds.get(&self.0.ofd).map(|o| o.ino) {
                st.markers.entry(ino).or_default().insert(off);
            }
        }
        // A large write is seen by readers in pieces: split it at a sector
        // boundary the chooser picks, each piece its own call.
        let len = data.len();
        let sectors = len / SECTOR;
        let cut = if sectors >= 2 {
            sched::split(sectors as usize).map(|s| s as u64 * SECTOR)
        } else {
            None
        };
        match cut {
            Some(c) if c > 0 && c < len => {
                let (a, b) = split_data(&data, c);
                self.write_piece(a, off)?;
                self.write_piece(b, off + c)
            }
            _ => self.write_piece(data, off),
        }
    }

    fn write_piece(&self, data: WData, off: u64) -> io::Result<()> {
        #[cfg(test)]
        let _ = self.hook(SimCall::Write {
            off,
            len: data.len(),
        });
        let (mut st, fault) = self.enter(Call::Write)?;
        let ino = self.ino(&st);
        let len = data.len();
        let full = st.capacity;
        let full_mode = st.full_mode;
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let need = node.cur.needs_block(off, len);
        let (data, err) = match fault {
            sched::Fault::Eio | sched::Fault::Dead => {
                st.stats.eio += 1;
                return Err(errno(EIO));
            }
            sched::Fault::Short(frac) => {
                let n = (len * u64::from(frac) / 256) / SECTOR * SECTOR;
                st.stats.short_writes += 1;
                (data.prefix(n), Some(errno(ENOSPC)))
            }
            sched::Fault::None => (data, None),
        };
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let blocks_needed = if need {
            let before = node.cur.allocated();
            let mut probe = node.cur.clone();
            probe.write(off, &data, None);
            probe.allocated().saturating_sub(before)
        } else {
            0
        };
        if let Some(free) = full {
            if blocks_needed > free {
                let _ = full_mode;
                st.stats.enospc += 1;
                return Err(errno(ENOSPC));
            }
        }
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let old_len = node.cur.len;
        sched::trace(|| {
            format!(
                "write ino{ino} [{off}, {}) {} len {old_len}{}",
                off + data.len(),
                if matches!(data, WData::Zeros(_)) {
                    "zeros"
                } else {
                    "data"
                },
                if err.is_some() { " SHORT" } else { "" }
            )
        });
        if data.len() > 0 {
            node.redirty(off / BS, (off + data.len() - 1) / BS);
        }
        node.cur.write(off, &data, None);
        let grew = node.cur.len > old_len;
        node.pending.push(Pend::Write {
            off,
            data,
            grew,
            alloc: need,
            ordered: false,
        });
        if let Some(free) = st.capacity.as_mut() {
            *free -= blocks_needed;
        }
        if grew {
            note_len(&mut st, ino);
        }
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub(crate) fn sync(&self, how: Durability) -> io::Result<()> {
        #[cfg(test)]
        let failed = self.hook(SimCall::Sync);
        #[cfg(not(test))]
        let failed = false;
        let (mut st, fault) = self.enter(Call::Sync)?;
        let ino = self.ino(&st);
        if fault.fails() || failed {
            st.stats.eio += 1;
            // Writeback marks the pages it failed to write clean and does
            // not retry them: a later sync does not make those writes
            // durable unless a later call dirties their blocks again
            // (`Inode::redirty`). The page cache keeps their bytes, so
            // reads still see them. Metadata stays pending. The error is
            // reported once, to this call: a later sync, on this
            // description or another, succeeds without writing them.
            let node = st.inodes.get_mut(&ino).expect("open inode");
            let mut dropped = 0;
            let mut kept = Vec::with_capacity(node.pending.len());
            for p in std::mem::take(&mut node.pending) {
                match p {
                    Pend::Write { off, ref data, .. } => {
                        dropped += 1;
                        if data.len() > 0 {
                            node.dropped.extend(off / BS..=(off + data.len() - 1) / BS);
                        }
                    }
                    p => kept.push(p),
                }
            }
            node.pending = kept;
            sched::trace(|| format!("sync ino{ino} failed, {dropped} writes dropped"));
            return Err(errno(EIO));
        }
        let mode = st.mode;
        st.stats.syncs += 1;
        if how == Durability::Full {
            st.stats.full_syncs += 1;
        }
        sched::trace(|| format!("sync ino{ino}"));
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let pending = std::mem::take(&mut node.pending);
        // An `fdatasync` commits the journal only when the inode has
        // metadata to make durable: a size change, an allocation, a punch
        // or a preallocation. ext4 waits on the inode's `i_datasync_tid`;
        // xfs forces the log only when the inode has dirty fsync fields.
        // A commit that overwrites blocks inside the file changes no
        // metadata, and its sync commits nothing else.
        let journal = pending.iter().any(|p| match p {
            Pend::Write { grew, alloc, .. } => *grew || *alloc,
            _ => true,
        });
        for p in pending {
            apply(&mut node.dur, &p);
        }
        // A journal commit makes the directory operations before it
        // durable too.
        if mode != CrashMode::Adversarial && journal {
            st.durable_names = st.names.clone();
            st.dir_pending.clear();
        }
        Ok(())
    }

    pub(crate) fn set_len(&self, len: u64) -> io::Result<()> {
        let (mut st, fault) = self.enter(Call::SetLen)?;
        if fault.fails() {
            st.stats.eio += 1;
            return Err(errno(EIO));
        }
        let ino = self.ino(&st);
        if st.full_mode == FullVolume::Apfs && st.capacity == Some(0) {
            st.stats.enospc += 1;
            return Err(errno(ENOSPC));
        }
        let ofd = self.0.ofd;
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let old = node.cur.len;
        sched::trace(|| format!("set_len ino{ino} {old} -> {len}"));
        let before = node.cur.allocated();
        // A shrink to inside an allocated block zeroes the rest of that
        // block in the page cache and marks the block dirty (ext4's
        // `ext4_block_truncate_page`, xfs's `xfs_truncate_page`): the next
        // writeback writes the whole block again, its bytes before the new
        // end included, even ones a failed sync dropped. The rewrite goes
        // before the length change, so that in ext4 it lands whenever the
        // truncate commits (`Pend::Write::ordered`); its bytes are the same
        // before and after the change.
        if len < old && !len.is_multiple_of(BS) {
            let b = len / BS;
            node.dropped.remove(&b);
            if node.cur.blocks.contains_key(&b) {
                let mut buf = vec![0u8; (len - b * BS) as usize];
                node.cur.read(&mut buf, b * BS);
                node.pending.push(Pend::Write {
                    off: b * BS,
                    data: WData::Bytes(buf.into()),
                    grew: false,
                    alloc: false,
                    ordered: true,
                });
            }
        }
        if len < old {
            // The blocks past the new end are freed.
            let keep = len.div_ceil(BS);
            node.dropped.retain(|&b| b < keep);
        }
        node.cur.set_len(len);
        let after = node.cur.allocated();
        node.pending.push(Pend::SetLen(len));
        if let Some(free) = st.capacity.as_mut() {
            *free += before.saturating_sub(after);
        }
        if len < old {
            st.stats.shrinks += 1;
            if st.settled_writers.contains(&ofd) {
                st.stats.len_decreases_in_life += 1;
            } else {
                st.stats.len_decreases_at_open += 1;
            }
        }
        if len != old {
            note_len(&mut st, ino);
        }
        Ok(())
    }

    pub(crate) fn punch(&self, off: u64, len: u64) -> Space {
        let Ok((mut st, fault)) = self.enter(Call::Punch) else {
            return Space::Failed;
        };
        if fault.fails() {
            st.stats.eio += 1;
            return Space::Failed;
        }
        let ino = self.ino(&st);
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let before = node.cur.allocated();
        node.cur.punch(off, len);
        let after = node.cur.allocated();
        sched::trace(|| format!("punch ino{ino} [{off}, {})", off + len));
        node.pending.push(Pend::Punch(off, len));
        if len > 0 {
            // Whole blocks are freed; a block the punch cuts into is zeroed
            // in part and dirtied, so writeback writes it whole again.
            let (lo, hi) = (off.div_ceil(BS), (off + len) / BS);
            node.dropped.retain(|&b| b < lo || b >= hi);
            if !off.is_multiple_of(BS) {
                node.redirty(off / BS, off / BS);
            }
            if !(off + len).is_multiple_of(BS) {
                node.redirty((off + len) / BS, (off + len) / BS);
            }
        }
        st.stats.punches += 1;
        if let Some(free) = st.capacity.as_mut() {
            *free += before.saturating_sub(after);
        }
        if let Some(seen) = st.seen_lens.get_mut(&ino) {
            for v in seen.values_mut() {
                *v = true;
            }
        }
        Space::Done
    }

    pub(crate) fn preallocate(&self, off: u64, len: u64) -> Space {
        let Ok((mut st, fault)) = self.enter(Call::Allocate) else {
            return Space::Failed;
        };
        if fault.fails() {
            return Space::Failed;
        }
        let ino = self.ino(&st);
        let to = (off + len).div_ceil(BS);
        let node = st.inodes.get_mut(&ino).expect("open inode");
        let past = node.cur.len.div_ceil(BS).max(node.cur.prealloc_to);
        let want = to.saturating_sub(past);
        if let Some(free) = st.capacity {
            if want > free {
                return Space::Failed;
            }
        }
        let node = st.inodes.get_mut(&ino).expect("open inode");
        node.cur.prealloc_to = node.cur.prealloc_to.max(to);
        node.pending.push(Pend::Prealloc(to));
        if let Some(free) = st.capacity.as_mut() {
            *free -= want;
        }
        Space::Done
    }

    pub(crate) fn data_from(&self, off: u64) -> io::Result<u64> {
        let (st, _) = self.enter(Call::Seek)?;
        Ok(st.inodes[&self.ino(&st)].cur.data_from(off))
    }

    pub(crate) fn hole_from(&self, off: u64) -> Option<u64> {
        let (st, _) = self.enter(Call::Seek).ok()?;
        Some(st.inodes[&self.ino(&st)].cur.hole_from(off))
    }

    pub(crate) fn allocated_bytes(&self) -> io::Result<u64> {
        let (st, _) = self.enter(Call::Stat)?;
        Ok(st.inodes[&self.ino(&st)].cur.allocated() * BS)
    }

    pub(crate) fn try_lock(&self) -> io::Result<bool> {
        let (mut st, _) = self.enter(Call::Lock)?;
        let ino = self.ino(&st);
        let me = self.0.ofd;
        if st
            .ofds
            .iter()
            .any(|(&k, o)| k != me && o.ino == ino && o.locked && !o.dead)
        {
            return Ok(false);
        }
        st.ofds.get_mut(&me).expect("open").locked = true;
        Ok(true)
    }

    /// Whether this description's inode is the one `name` names now.
    pub(crate) fn is_named(&self, name: &str) -> io::Result<bool> {
        let (st, _) = self.enter(Call::Stat)?;
        Ok(st.names.get(name) == Some(&self.ino(&st)))
    }

    pub(crate) fn nlink(&self) -> io::Result<u64> {
        let (st, _) = self.enter(Call::Stat)?;
        let ino = self.ino(&st);
        Ok(st.names.values().filter(|&&i| i == ino).count() as u64)
    }
}

fn split_data(d: &WData, at: u64) -> (WData, WData) {
    match d {
        WData::Bytes(b) => (
            WData::Bytes(b[..at as usize].into()),
            WData::Bytes(b[at as usize..].into()),
        ),
        WData::Zeros(n) => (WData::Zeros(at), WData::Zeros(n - at)),
    }
}

/// Record that inode `ino`'s length changed: count a return to a length a
/// reader read before a punch.
fn note_len(st: &mut State, ino: u64) {
    let len = st.inodes[&ino].cur.len;
    if let Some(seen) = st.seen_lens.get_mut(&ino) {
        if seen.get(&len) == Some(&true) {
            st.stats.len_returned_after_punch += 1;
            sched::note_len_return();
            seen.insert(len, false);
        }
    }
}

/// Path calls on a simulated directory. Each is one scheduling point.
pub(crate) fn open(path: &Path, how: OpenHow) -> io::Result<SimFile> {
    let (fs, name) = lookup(path).ok_or_else(|| errno(ENOENT))?;
    sched::point(Call::Open).check()?;
    fs.open_impl(&name, how)
}

pub(crate) fn exists(path: &Path) -> bool {
    lookup(path).is_some_and(|(fs, name)| fs.ino_of(&name).is_some())
}

pub(crate) fn rename(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let (fs, a) = lookup(from).ok_or_else(|| errno(ENOENT))?;
    let (_, b) = lookup(to).ok_or_else(|| errno(ENOENT))?;
    sched::point(Call::Rename).check()?;
    fs.dead_check()?;
    fs.rename_impl(&a, &b, replace)
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
    let (fs, name) = lookup(path).ok_or_else(|| errno(ENOENT))?;
    sched::point(Call::Remove).check()?;
    fs.dead_check()?;
    fs.remove_impl(&name)
}

pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    let Some((fs, _)) = lookup(path) else {
        return Err(errno(ENOENT));
    };
    sched::point(Call::SyncDir).check()?;
    fs.dead_check()?;
    fs.sync_dir_impl();
    Ok(())
}

impl SimFs {
    fn dead_check(&self) -> io::Result<()> {
        if self.lock().dead_pids.contains(&sched::pid()) {
            return Err(errno(EIO));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed sync drops its writes. A later write into one of their
    /// blocks makes writeback write that block whole, the dropped bytes
    /// included; a write into another block, or no write, leaves them
    /// lost, and a later sync succeeds without writing them.
    #[test]
    fn a_write_into_a_block_a_failed_sync_dropped_writes_it_again() {
        for (later, kept) in [(Some(BS + 100), true), (Some(3 * BS), false), (None, false)] {
            let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
            let f = open(&fs.path("f"), OpenHow::CreateNew).unwrap();
            f.write_zeros_at(4 * BS, 0).unwrap();
            f.sync(Durability::Commit).unwrap();
            f.write_all_at(&[7; 64], BS).unwrap();
            fs.before_failed_sync(Who::Writer, || {});
            assert!(f.sync(Durability::Commit).is_err());
            if let Some(at) = later {
                f.write_all_at(&[9; 8], at).unwrap();
            }
            f.sync(Durability::Commit).unwrap();
            fs.crash(&mut |_| 0);
            let g = open(&fs.path("f"), OpenHow::Read).unwrap();
            let mut b = [0u8; 64];
            g.read_exact_at(&mut b, BS).unwrap();
            assert_eq!(b == [7; 64], kept, "a later write at {later:?}");
        }
    }

    /// ext4 `data=ordered`: a shrinking truncate into a block adds the
    /// block's rewrite to the transaction's ordered data, so when the
    /// truncate commits, the block's bytes before the new end have landed,
    /// even an overwrite that was never synced and that a crash otherwise
    /// loses.
    #[test]
    fn an_ext4_truncate_that_commits_lands_the_block_it_cuts_into() {
        let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
        let f = open(&fs.path("f"), OpenHow::CreateNew).unwrap();
        f.write_zeros_at(4 * BS, 0).unwrap();
        f.sync(Durability::Commit).unwrap();
        f.write_all_at(&[7; 64], BS).unwrap();
        f.set_len(BS + 100).unwrap();
        // The directory's prefix (nothing pending), then every metadata
        // operation, then every unforced write lost.
        let mut n = 0;
        fs.crash(&mut |k| {
            n += 1;
            if n == 2 {
                k - 1
            } else {
                0
            }
        });
        let g = open(&fs.path("f"), OpenHow::Read).unwrap();
        assert_eq!(g.len().unwrap(), BS + 100, "the truncate committed");
        let mut b = [0u8; 64];
        g.read_exact_at(&mut b, BS).unwrap();
        assert_eq!(b, [7; 64], "the block's rewrite landed with it");
    }

    /// A crash can keep a sector of a write past the end and lose the
    /// write's extension of the length. Once the file grows again, the
    /// bytes past the old end read as zeros, as POSIX requires of an
    /// extending `ftruncate`, not as the kept sector.
    #[test]
    fn a_sector_kept_past_the_end_reads_as_zeros_once_the_file_grows() {
        let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
        fs.set_torn(true);
        let f = open(&fs.path("f"), OpenHow::CreateNew).unwrap();
        f.write_zeros_at(2 * BS, 0).unwrap();
        f.sync(Durability::Commit).unwrap();
        fs.crash(&mut |_| 1);
        let f = open(&fs.path("f"), OpenHow::ReadWrite).unwrap();
        f.write_all_at(&[7; 2 * SECTOR as usize], 2 * BS).unwrap();
        // Sector by sector; the first kept, the second lost; the length
        // change lost.
        let mut picks = [2, 1, 0, 0].into_iter();
        fs.crash(&mut |_| picks.next().expect("four picks"));
        let f = open(&fs.path("f"), OpenHow::ReadWrite).unwrap();
        assert_eq!(f.len().unwrap(), 2 * BS, "the length change was lost");
        f.set_len(3 * BS).unwrap();
        let mut b = [1u8; SECTOR as usize];
        f.read_exact_at(&mut b, 2 * BS).unwrap();
        assert_eq!(b, [0; SECTOR as usize]);
    }
}
