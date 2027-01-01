//! The writing side of the log: create (FORMAT-v6.md §9), the writer's open
//! (§8.1), appending a commit and its sync (§3, §7), and index records at
//! the cadence of §4.3 and at close (§4.4).

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::catalog::Catalog;
use super::codec::FileId;
use super::fault::{injected, Allow, FaultPoint, Faults};
use super::index::encode_index;
use super::io::ReadAt;
use super::log::{self, Opened};
use super::ops::{decode_commit, encode_commit, Op};
use super::record::{
    encode, encode_closed, encode_superseded, read_framed, HeaderMeta, Kind, Layout,
    FORMAT_VERSION, HEADER_OFFSET, MAGIC, MAX_META,
};
use super::space::{self, Added, Space};
use super::sys::{self, Durability, Handle, OpenHow, SpaceCall};
use crate::error::{Error, Result};

pub(crate) mod regions;

/// The on-disk layout a writer writes (FORMAT-v6-regions). Unstable until
/// the regions layout becomes the only one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LayoutChoice {
    #[default]
    Linear,
    Regions(u64),
}

/// The longest a writer goes without a full sync (§7) while it is appending.
/// [`LogWriter::sync_if_due`] covers a writer that stops appending; the
/// caller that owns the writer's clock calls it.
pub(crate) const DURABLE_INTERVAL: Duration = Duration::from_secs(10);

/// §4.3: an index once the records since the last one total this many
/// bytes, or four times the last index's size if that is larger.
const INDEX_EVERY_BYTES: u64 = 16 << 20;
/// §4.3: an index once this many records follow the last one.
const INDEX_EVERY_RECORDS: u64 = 4096;

/// How many times the writer's open re-opens the path when the file it
/// locked is no longer the one there (§8.1).
const REOPENS: usize = 3;

fn open_rw(path: &Path) -> std::io::Result<Handle> {
    sys::open(path, OpenHow::ReadWrite)
}

fn io(what: &Path, doing: &str) -> impl FnOnce(std::io::Error) -> Error {
    let what = what.display().to_string();
    let doing = doing.to_string();
    move |source| Error::Io {
        what,
        doing,
        source,
    }
}

/// The temporary name a rebase writes under: `<path>.dendro-rebase`
/// (§10.6).
pub(crate) fn rebase_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".dendro-rebase");
    PathBuf::from(p)
}

/// `path` with its symlinks resolved: a rebase renames in the directory of
/// the resolved path (§10.6), and a create in the directory of a path that
/// was not a link (§9), so that is the directory a writer's open syncs. A
/// path that does not resolve is an error rather than a sync of the link's
/// own directory.
#[cfg(unix)]
fn renamed_dir_path(path: &Path) -> Result<PathBuf> {
    sys::canonicalize(path).map_err(io(path, "resolve the path of"))
}

/// §8.1 and §10.6 step 1: remove a `<path>.dendro-rebase` that a killed
/// rebase left, when no running rebase holds its lock. Best effort.
pub(crate) fn remove_stale_rebase(path: &Path, faults: &Faults) {
    // A rebase names its file after the path with symlinks resolved.
    let real = sys::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = rebase_path(&real);
    let Ok(f) = sys::open(&tmp, OpenHow::ReadWrite) else {
        return;
    };
    if sys::try_lock(&f).unwrap_or(false) {
        let _ = sys::remove(&tmp, faults);
    }
}

/// Refuse a meta larger than a reader accepts ([`MAX_META`]).
fn check_meta(meta: &[u8]) -> Result<()> {
    if meta.len() as u64 > u64::from(MAX_META) {
        return Err(Error::Message(format!(
            "a record meta of {} bytes exceeds the {MAX_META}-byte limit",
            meta.len()
        )));
    }
    Ok(())
}

/// `N` bytes from the OS random source (§2.1).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    // A thread in a simulated run draws from the run's seed, so that the
    // run repeats (`super::sim`).
    #[cfg(any(test, feature = "test-support"))]
    if super::sim::sched::random_fill(&mut b) {
        return Ok(b);
    }
    getrandom::fill(&mut b)
        .map_err(|e| Error::Message(format!("the OS random source failed: {e}")))?;
    Ok(b)
}

/// `N` bytes from the browser's or Node.js's `crypto.getRandomValues`,
/// through getrandom 0.2's `js` backend (the `wasm-js` feature).
#[cfg(all(target_family = "wasm", target_os = "unknown", feature = "wasm-js"))]
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom_js::getrandom(&mut b)
        .map_err(|e| Error::Message(format!("crypto.getRandomValues failed: {e}")))?;
    Ok(b)
}

/// On `wasm32-unknown-unknown` without the `wasm-js` feature there is no
/// random source this crate can reach. These bytes come from `RandomState`
/// keys and a counter. std on that target seeds the keys from the address
/// of a stack local and of a heap allocation
/// (`std/src/sys/random/unsupported.rs`), which are the same in every run
/// of one build that reaches its first `RandomState::new` by the same path.
/// So the bytes are distinct within a run and the sequence repeats from run
/// to run: two browser sessions of one build mint the same uuids in the
/// same order, and their images share `file_uuid`, `lineage_uuid` and
/// source uuids. A consumer that reopens by lineage would accept one for
/// the other, and a copy that matches sources by uuid would treat distinct
/// sources as one. A browser build that writes archives enables `wasm-js`.
#[cfg(all(
    target_family = "wasm",
    target_os = "unknown",
    not(feature = "wasm-js")
))]
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let state = std::collections::hash_map::RandomState::new();
    let mut b = [0u8; N];
    for chunk in b.chunks_mut(8) {
        let mut h = state.build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        let v = h.finish().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    Ok(b)
}

/// The wall clock in nanoseconds since the Unix epoch.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn now_ns() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    #[cfg(any(test, feature = "test-support"))]
    if let Some(ns) = super::sim::sched::wall_ns() {
        return ns;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// The wall clock from `Date.now()`, at millisecond resolution (the
/// `wasm-js` feature). `SystemTime::now` panics on this target.
#[cfg(all(target_family = "wasm", target_os = "unknown", feature = "wasm-js"))]
pub(crate) fn now_ns() -> i64 {
    ms_to_ns(js_sys::Date::now())
}

/// Without the `wasm-js` feature this target has no wall clock this crate
/// can read (`SystemTime::now` panics, `std/src/sys/time/unsupported.rs`),
/// so the times a writer stamps (the header's `created_wall_ns`, a
/// document's `created_wall_ns`) are 0.
#[cfg(all(
    target_family = "wasm",
    target_os = "unknown",
    not(feature = "wasm-js")
))]
pub(crate) fn now_ns() -> i64 {
    0
}

/// Milliseconds since the epoch, as `Date.now()` gives them, in
/// nanoseconds; 0 for a value that is not finite.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown", feature = "wasm-js")),
    allow(dead_code)
)]
fn ms_to_ns(ms: f64) -> i64 {
    if ms.is_finite() {
        // `as` saturates at the i64 bounds.
        (ms.trunc() as i64).saturating_mul(1_000_000)
    } else {
        0
    }
}

/// `Instant::now`, or `None` on `wasm32-unknown-unknown`, where it panics.
/// There the writer is in memory and a sync does nothing, so the full-sync
/// timer has nothing to time.
fn monotonic_now() -> Option<Instant> {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    {
        Some(Instant::now())
    }
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    {
        None
    }
}

/// Where a writer's records go: a locked file, or a growable buffer for an
/// in-memory archive (§11.2), which has no lock and no sync.
#[derive(Debug)]
pub(crate) enum Media {
    File(Handle),
    Memory(Vec<u8>),
}

impl Media {
    fn write_at(&mut self, faults: &Faults, buf: &[u8], offset: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::write_at(f, faults, buf, offset),
            Media::Memory(v) => {
                // A short write lands its first bytes and fails, as in
                // `sys::write_at`.
                let (buf, short) = match faults.check(FaultPoint::Write)? {
                    Allow::All => (buf, false),
                    Allow::Short(n) => (&buf[..n.min(buf.len())], true),
                };
                let start = usize::try_from(offset).map_err(std::io::Error::other)?;
                let end = start + buf.len();
                if v.len() < end {
                    v.resize(end, 0);
                }
                v[start..end].copy_from_slice(buf);
                if short {
                    return Err(injected(FaultPoint::Write));
                }
                Ok(())
            }
        }
    }

    fn sync(&self, faults: &Faults, how: Durability) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::sync(f, faults, how),
            Media::Memory(_) => Ok(()),
        }
    }

    fn truncate(&mut self, faults: &Faults, len: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::truncate(f, faults, len),
            Media::Memory(v) => {
                v.truncate(usize::try_from(len).map_err(std::io::Error::other)?);
                Ok(())
            }
        }
    }

    /// Extend to at least `len` bytes, zeros after the old end
    /// ([`sys::grow_to`]).
    fn grow_to(&mut self, faults: &Faults, len: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::grow_to(f, faults, len),
            Media::Memory(v) => {
                faults.check(FaultPoint::Resize)?;
                let len = usize::try_from(len).map_err(std::io::Error::other)?;
                if v.len() < len {
                    v.resize(len, 0);
                }
                Ok(())
            }
        }
    }

    /// Write zeros over `from..to` ([`sys::write_zeros`]).
    fn write_zeros(&mut self, faults: &Faults, from: u64, to: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::write_zeros(f, faults, from, to),
            Media::Memory(v) => {
                faults.check(FaultPoint::Allocate)?;
                let from = usize::try_from(from).map_err(std::io::Error::other)?;
                let to = usize::try_from(to).map_err(std::io::Error::other)?;
                if v.len() < to {
                    v.resize(to, 0);
                }
                v[from..to].fill(0);
                Ok(())
            }
        }
    }

    /// Punch `len` bytes at `offset` ([`sys::punch`]). In memory the range
    /// reads as zeros afterwards, as a punched range does.
    fn punch(&mut self, faults: &Faults, offset: u64, len: u64) -> SpaceCall {
        match self {
            Media::File(f) => sys::punch(f, faults, offset, len),
            Media::Memory(v) => {
                let (Ok(from), Ok(to)) = (usize::try_from(offset), usize::try_from(offset + len))
                else {
                    return SpaceCall::Failed;
                };
                let to = to.min(v.len());
                if from < to {
                    v[from..to].fill(0);
                }
                SpaceCall::Done
            }
        }
    }

    /// The block size punches are aligned to ([`sys::block_size`]); 4,096
    /// in memory.
    fn block_size(&self) -> u64 {
        match self {
            Media::File(f) => sys::block_size(f),
            Media::Memory(_) => 4096,
        }
    }
}

impl ReadAt for Media {
    fn len_now(&self) -> std::io::Result<u64> {
        match self {
            Media::File(f) => f.len_now(),
            Media::Memory(v) => v.len_now(),
        }
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => f.read_exact_at(buf, offset),
            Media::Memory(v) => v.read_exact_at(buf, offset),
        }
    }
    fn data_from(&self, offset: u64) -> std::io::Result<u64> {
        match self {
            Media::File(f) => f.data_from(offset),
            Media::Memory(_) => Ok(offset),
        }
    }
}

/// A writing handle on a v6 log. It holds the writer lock for its life.
#[derive(Debug)]
pub(crate) struct LogWriter {
    media: Media,
    path: PathBuf,
    faults: Faults,
    header: HeaderMeta,
    catalog: Catalog,
    /// Where the next record goes: the end of the log.
    end: u64,
    next_number: u64,
    newest_index: u64,
    last_index_len: u64,
    since_index_records: u64,
    since_index_bytes: u64,
    last_full_sync: Option<Instant>,
    /// Append a sync marker after each commit (§12.1). Set by the store's
    /// writing handle on a file; off for an in-memory archive, which has no
    /// sync and no other reader, and in this layer's own tests.
    sync_markers: bool,
    /// A write or sync failed after `end`: the bytes there are not part of
    /// the log and are truncated before the next append.
    torn_tail: bool,
    /// A rebase renamed this file over the path and the directory sync
    /// after it failed (§10.6 step 3): the rename may not survive a power
    /// loss. Each append syncs the directory after its own sync, and fails
    /// if that fails, until one succeeds.
    dir_unsynced: bool,
    /// The last record is a commit with operations and no sync marker
    /// follows it: its marker failed, the file was opened so, or the commit
    /// was just appended. With `sync_markers`, the next record's caller
    /// writes one before it
    /// ([`write_owed_marker`](Self::write_owed_marker)), and so do the
    /// next idle sync check ([`sync_if_due`](Self::sync_if_due)) and
    /// the switch that turns markers on
    /// ([`mark_synced_commits`](Self::mark_synced_commits)).
    marker_due: bool,
    /// A record was appended after the last full sync.
    unsynced: bool,
    /// A copy of the bytes this handle wrote into the log since its last
    /// successful sync and keeps there: sync markers, and a new file's
    /// first records before its first sync. They end at `end`. Every other
    /// record is synced by its own append, or removed when that sync fails.
    since_sync: Vec<u8>,
    /// A sync failed since the last one that succeeded. A failed sync
    /// leaves the pages it could not write clean and reports its error
    /// once, so a later sync returns success without writing them. While
    /// this is set, every sync first writes `since_sync` again, so that its
    /// pages are dirty and the sync writes them or fails
    /// ([`sync_log`](Self::sync_log)).
    rewrite_due: bool,
    /// Set by a writer's open: where the bytes a killed writer may have
    /// kept in the log without a successful sync start (its last record
    /// and the sync markers before it). They end at `end`. The open cannot
    /// see whether a sync of them failed, since that error was reported to
    /// the killed writer's description, so it sets `rewrite_due`, and
    /// [`sync_log`](Self::sync_log) reads these bytes back and writes them
    /// again before each sync until one succeeds.
    reread_from: Option<u64>,
    /// `close` ran: a later `close` writes nothing.
    closed: bool,
    /// Sync the file. Off for a conversion's private copy in a temporary
    /// directory (FORMAT-v6.md §14.3), which nothing reads after a crash,
    /// and for a rebase's copy until `finish_rebase` syncs it once before
    /// the rename (§10.6).
    durable: bool,
    /// The record table and dead-record state of §10 for a file; `None`
    /// for an in-memory archive, which neither preallocates nor punches.
    space: Option<Space>,
    /// §10.4's floor; [`space::CARRY_FLOOR`] except in tests.
    carry_floor: u64,
    /// A carry is being written, so its own commit does not start another.
    carrying: bool,
    /// Write no index until close or `finish_rebase` (§4.3): the file is a
    /// copy that nothing reads until then, so an intermediate index would
    /// be dead once the last one is written, and punching it would leave a
    /// hole.
    index_at_close_only: bool,
    /// The end of the log when this handle opened a file whose last record
    /// was `Closed` (§4.4). If nothing has been appended since, the file is
    /// still closed, and close writes nothing: a new `Index` would make the
    /// previous one dead, and punching it would leave a hole.
    closed_at_open: Option<u64>,
    /// The end of the log when its last record is an `Index` of the whole
    /// log: one this handle wrote with [`write_index`](Self::write_index),
    /// the empty index of a create, or the last record of the file it
    /// opened. If nothing has been appended since, close writes only
    /// `Closed` (§4.4): a second `Index` would make that one dead, and
    /// punching it would leave a hole.
    index_ends_log: Option<u64>,
    /// A commit after this instant fails: the rebase at close stops at its
    /// deadline (§10.6).
    deadline: Option<Instant>,
    /// Where `DENDRO_SPACE_STATS=1` sends its lines, if it was set.
    stats_out: Option<StatsOut>,
    /// The largest length this handle has seen the file have, the length
    /// it found at open included. An extension goes past it, so the length
    /// after an extension differs from every length a reader can have read
    /// during this handle's life, a truncate in between included (§10.1).
    max_len: u64,
    /// An `Index` was appended and the file's length has not moved since
    /// its bytes were written: punch nothing (§10.1, §10.3). A reader's
    /// open and refresh take an unchanged length to mean that nothing was
    /// punched (§4.2 step 6, §12.1).
    punch_held: bool,
    /// This handle's offset, a multiple of 8 below one block, added to the
    /// lengths it extends to (§10.1). A handle starts from the length its
    /// predecessor's close left, so without it two writers in a row would
    /// extend to the same lengths, and a reader that read one of the first
    /// writer's would take the second's for no change. 0 until the first
    /// extension draws it.
    len_salt: u64,
    /// The region layout's state, for a writer of a region file
    /// (FORMAT-v6-regions §R6); `None` for the linear layout.
    regions: Option<Box<regions::Regions>>,
}

/// How often a writer with `DENDRO_SPACE_STATS=1` appends a line.
const STATS_EVERY: Duration = Duration::from_secs(600);

/// The space-stats lines of Gate 2's criterion S2: with the environment
/// variable `DENDRO_SPACE_STATS=1`, a writing handle on a file appends one
/// JSON line of §10.7's fields to `<path>.space-stats` every
/// [`STATS_EVERY`], at a step boundary, and one when it closes. This is
/// measurement instrumentation, not part of the format.
#[derive(Debug, Clone)]
struct StatsOut {
    path: PathBuf,
    last: Option<Instant>,
}

impl LogWriter {
    /// Create a new archive at `path` (§9): write the magic, a header and an
    /// empty index to `<path>.dendro-create-<16 hex>` under the writer lock,
    /// sync, rename it to `path` without replacing, and sync the directory.
    /// A file at `path` is [`Error::AlreadyExists`]. An error from the
    /// directory sync, after the rename, leaves a valid empty archive at
    /// `path`, and the lock is released with the returned error.
    ///
    /// Where the filesystem has no exclusive rename, the rename is a
    /// `hard_link` of the temporary file to `path` and then a `remove_file`
    /// of the temporary name ([`sys::rename_noreplace`]). If the link
    /// succeeds and the removal fails, create returns the removal's error
    /// and `path` holds a valid empty archive; create then tries once more
    /// to remove the temporary name.
    #[cfg_attr(not(any(test, feature = "read-v5")), allow(dead_code))]
    pub(crate) fn create(path: &Path, faults: Faults) -> Result<LogWriter> {
        Self::create_as(path, faults, LayoutChoice::Linear)
    }

    /// [`create`](Self::create) in the layout `layout`: for the regions
    /// layout (FORMAT-v6-regions §R6.1) the magic, the header with bit 0 and
    /// `region_bytes`, zeros to 4,096, region 0's header and its `Index`,
    /// synced under the temporary name and renamed.
    pub(crate) fn create_as(
        path: &Path,
        faults: Faults,
        layout: LayoutChoice,
    ) -> Result<LogWriter> {
        if let LayoutChoice::Regions(n) = layout {
            if !super::region::valid_region_bytes(n) {
                return Err(Error::Message(format!(
                    "region_bytes {n} is not a whole MiB from 4 MiB to 1 GiB"
                )));
            }
        }
        if sys::exists(path) {
            return Err(Error::AlreadyExists(path.to_path_buf()));
        }
        let suffix: [u8; 8] = random_bytes()?;
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".dendro-create-");
        for b in suffix {
            tmp.push(format!("{b:02x}"));
        }
        let tmp = PathBuf::from(tmp);
        let file = sys::open(&tmp, OpenHow::CreateNew).map_err(io(&tmp, "create"))?;
        match Self::create_in(file, &tmp, path, faults.clone(), layout) {
            Ok(w) => Ok(w),
            Err((e, renamed)) => {
                if !renamed {
                    // Best effort: a crash fault refuses it, as a kill
                    // would, and leaves the temporary file (§9).
                    let _ = sys::remove(&tmp, &faults);
                }
                Err(e)
            }
        }
    }

    /// The steps of create after the temporary file exists. The `bool` in
    /// the error says whether the rename happened.
    fn create_in(
        file: Handle,
        tmp: &Path,
        path: &Path,
        faults: Faults,
        layout: LayoutChoice,
    ) -> std::result::Result<LogWriter, (Error, bool)> {
        let early = |e| (e, false);
        if !sys::try_lock(&file)
            .map_err(io(tmp, "lock"))
            .map_err(early)?
        {
            return Err(early(Error::InUse {
                what: tmp.display().to_string(),
            }));
        }
        if let LayoutChoice::Regions(region_bytes) = layout {
            let (header, catalog, rg, image) =
                Self::first_region_records(region_bytes).map_err(early)?;
            sys::write_at(&file, &faults, &image, 0)
                .map_err(io(tmp, "write"))
                .map_err(early)?;
            // The length holds region 0 whole, so a reader's header vector
            // holds it (FORMAT-v6-regions §R2: whole regions plus 4,096).
            sys::grow_to(&file, &faults, super::region::FIRST_REGION + region_bytes)
                .map_err(io(tmp, "extend"))
                .map_err(early)?;
            sys::sync(&file, &faults, Durability::Full)
                .map_err(io(tmp, "sync"))
                .map_err(early)?;
            Self::rename_created(tmp, path, &faults)?;
            return Ok(Self::fresh_regions(
                Media::File(file),
                path,
                faults,
                header,
                catalog,
                rg,
                image.len() as u64,
            ));
        }
        let (header, catalog, head, index) = Self::first_records().map_err(early)?;
        let index_at = head.len() as u64;
        sys::write_at(&file, &faults, &head, 0)
            .map_err(io(tmp, "write"))
            .map_err(early)?;
        sys::write_at(&file, &faults, &index, index_at)
            .map_err(io(tmp, "write"))
            .map_err(early)?;
        sys::sync(&file, &faults, Durability::Full)
            .map_err(io(tmp, "sync"))
            .map_err(early)?;
        Self::rename_created(tmp, path, &faults)?;
        let block = sys::block_size(&file);
        let mut w = Self::fresh(
            Media::File(file),
            path,
            faults,
            header,
            catalog,
            index_at,
            index.len() as u64,
        );
        w.space = Some(Space::fresh(
            block,
            index_at - HEADER_OFFSET,
            index_at,
            index.len() as u64,
        ));
        Ok(w)
    }

    /// §9 steps 4 and 5: rename the temporary file to `path` without
    /// replacing, then sync the directory. The `bool` in the error says
    /// whether the rename happened.
    fn rename_created(
        tmp: &Path,
        path: &Path,
        faults: &Faults,
    ) -> std::result::Result<(), (Error, bool)> {
        let early = |e| (e, false);
        match sys::rename_noreplace(tmp, path, faults) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(early(Error::AlreadyExists(path.to_path_buf())));
            }
            Err(e) => return Err(early(io(tmp, "rename")(e))),
        }
        sys::sync_dir(path, faults)
            .map_err(io(path, "sync the directory of"))
            .map_err(|e| (e, true))
    }

    /// The magic and header record, and the empty index after them, of a
    /// new file (§9 step 2), with a new `file_uuid` and `lineage_uuid`.
    #[allow(clippy::type_complexity)]
    fn first_records() -> Result<(HeaderMeta, Catalog, Vec<u8>, Vec<u8>)> {
        let file_uuid: FileId = random_bytes()?;
        let header = HeaderMeta {
            format_version: FORMAT_VERSION,
            file_uuid,
            rebased_from: None,
            lineage_uuid: random_bytes()?,
            generation: 0,
            created_wall_ns: now_ns(),
            created_by: format!("dendro {}", env!("CARGO_PKG_VERSION")),
            region_bytes: None,
        };
        let catalog = Catalog::new(file_uuid);
        let mut head = MAGIC.to_vec();
        head.extend(encode(Kind::Header as u8, 0, 0, &header.encode(), &[]));
        let index_at = head.len() as u64;
        let index = encode(
            Kind::Index as u8,
            1,
            0,
            &encode_index(&catalog, index_at),
            &[],
        );
        Ok((header, catalog, head, index))
    }

    fn fresh(
        media: Media,
        path: &Path,
        faults: Faults,
        header: HeaderMeta,
        catalog: Catalog,
        index_at: u64,
        index_len: u64,
    ) -> LogWriter {
        LogWriter {
            media,
            path: path.to_path_buf(),
            faults,
            header,
            catalog,
            end: index_at + index_len,
            next_number: 2,
            newest_index: index_at,
            last_index_len: index_len,
            since_index_records: 0,
            since_index_bytes: 0,
            last_full_sync: monotonic_now(),
            sync_markers: false,
            marker_due: false,
            unsynced: false,
            since_sync: Vec::new(),
            rewrite_due: false,
            reread_from: None,
            torn_tail: false,
            dir_unsynced: false,
            closed: false,
            durable: true,
            space: None,
            carry_floor: space::CARRY_FLOOR,
            carrying: false,
            index_at_close_only: false,
            closed_at_open: None,
            index_ends_log: Some(index_at + index_len),
            deadline: None,
            stats_out: None,
            max_len: 0,
            punch_held: false,
            len_salt: 0,
            regions: None,
        }
    }

    /// A new archive written into `file`, which the caller created empty
    /// and holds as it needs to (FORMAT-v6.md §14.3: a conversion's copy).
    /// `name` stands in for a path in errors. With `durable` off, nothing
    /// is synced.
    #[cfg(feature = "read-v5")]
    #[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
    pub(crate) fn create_on(
        file: Handle,
        name: &Path,
        faults: Faults,
        durable: bool,
    ) -> Result<LogWriter> {
        Self::create_on_as(file, name, faults, durable, LayoutChoice::Linear)
    }

    /// [`create_on`](Self::create_on) in `layout`. For the regions layout
    /// the image of [`create_as`](Self::create_as) is written and the file
    /// extended to hold region 0 whole (FORMAT-v6-regions §R6.1), unsynced:
    /// the first commit's sync, or the caller's, covers it. The region
    /// writer syncs each record whatever `durable` says.
    #[cfg(feature = "read-v5")]
    #[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
    pub(crate) fn create_on_as(
        file: Handle,
        name: &Path,
        faults: Faults,
        durable: bool,
        layout: LayoutChoice,
    ) -> Result<LogWriter> {
        if let LayoutChoice::Regions(region_bytes) = layout {
            let (header, catalog, rg, image) = Self::first_region_records(region_bytes)?;
            sys::write_at(&file, &faults, &image, 0).map_err(io(name, "write"))?;
            sys::grow_to(&file, &faults, super::region::FIRST_REGION + region_bytes)
                .map_err(io(name, "extend"))?;
            let mut w = Self::fresh_regions(
                Media::File(file),
                name,
                faults,
                header,
                catalog,
                rg,
                image.len() as u64,
            );
            w.durable = durable;
            return Ok(w);
        }
        let (header, catalog, head, index) = Self::first_records()?;
        let index_at = head.len() as u64;
        sys::write_at(&file, &faults, &head, 0).map_err(io(name, "write"))?;
        sys::write_at(&file, &faults, &index, index_at).map_err(io(name, "write"))?;
        let mut first = head;
        first.extend_from_slice(&index);
        let mut w = Self::fresh(
            Media::File(file),
            name,
            faults,
            header,
            catalog,
            index_at,
            index.len() as u64,
        );
        w.durable = durable;
        // Unsynced until the first append's sync.
        if durable {
            w.since_sync = first;
        }
        Ok(w)
    }

    /// The file of a writer on one, after [`close`](Self::close_in_place).
    #[cfg(feature = "read-v5")]
    #[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
    pub(crate) fn into_file(self) -> Option<Handle> {
        match self.media {
            Media::File(f) => Some(f),
            Media::Memory(_) => None,
        }
    }

    /// Start a rebase of the archive at `path`, whose header is `from`
    /// (§10.6 steps 1 and 2): create `<path>.dendro-rebase` with
    /// `O_CREAT | O_EXCL`, lock it, and write the magic and a `Header` with
    /// a new `file_uuid`, `rebased_from` set to `from`'s, `from`'s
    /// `lineage_uuid`, and `from`'s `generation` plus one. A `from` at
    /// `u64::MAX` is refused before anything is created. A leftover whose
    /// lock can be taken is a killed rebase's and is removed first; one
    /// whose lock is held is another rebase's, and this one is refused with
    /// [`Error::InUse`].
    pub(crate) fn create_rebase(
        path: &Path,
        from: &HeaderMeta,
        faults: Faults,
    ) -> Result<LogWriter> {
        faults.rebase_started();
        let generation = from.generation.checked_add(1).ok_or_else(|| {
            Error::Message(format!(
                "{}: the archive's rebase generation is at its maximum",
                path.display()
            ))
        })?;
        let tmp = rebase_path(path);
        for _ in 0..2 {
            let file = match sys::open(&tmp, OpenHow::CreateNew) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let held = sys::open(&tmp, OpenHow::ReadWrite).map_err(io(&tmp, "open"))?;
                    if !sys::try_lock(&held).map_err(io(&tmp, "lock"))? {
                        return Err(Error::InUse {
                            what: tmp.display().to_string(),
                        });
                    }
                    sys::remove(&tmp, &faults).map_err(io(&tmp, "remove"))?;
                    continue;
                }
                Err(e) => return Err(io(&tmp, "create")(e)),
            };
            if !sys::try_lock(&file).map_err(io(&tmp, "lock"))? {
                return Err(Error::InUse {
                    what: tmp.display().to_string(),
                });
            }
            let file_uuid: FileId = random_bytes()?;
            let header = HeaderMeta {
                format_version: FORMAT_VERSION,
                file_uuid,
                rebased_from: Some(from.file_uuid),
                lineage_uuid: from.lineage_uuid,
                generation,
                created_wall_ns: faults.wall_ns().unwrap_or_else(now_ns),
                created_by: format!("dendro {}", env!("CARGO_PKG_VERSION")),
                region_bytes: None,
            };
            let mut head = MAGIC.to_vec();
            head.extend(encode(Kind::Header as u8, 0, 0, &header.encode(), &[]));
            let header_len = head.len() as u64 - HEADER_OFFSET;
            let block = sys::block_size(&file);
            let mut w = LogWriter {
                media: Media::File(file),
                path: tmp.clone(),
                faults,
                header,
                catalog: Catalog::new(file_uuid),
                end: 0,
                next_number: 1,
                newest_index: 0,
                last_index_len: 0,
                since_index_records: 0,
                since_index_bytes: 0,
                last_full_sync: monotonic_now(),
                sync_markers: false,
                marker_due: false,
                unsynced: true,
                since_sync: Vec::new(),
                rewrite_due: false,
                reread_from: None,
                torn_tail: false,
                dir_unsynced: false,
                closed: false,
                // Unsynced until `finish_rebase`, whose full sync before
                // the rename covers every commit of the copy. Nothing opens
                // the copy before the rename, and an open after a crash
                // before it removes the temporary file (`create_rebase`).
                durable: false,
                space: Some(Space::header_only(block, header_len)),
                carry_floor: space::CARRY_FLOOR,
                // A copy restates live rows; it never carries them.
                carrying: true,
                // Nothing opens the copy before `finish_rebase` renames it.
                index_at_close_only: true,
                closed_at_open: None,
                index_ends_log: None,
                deadline: None,
                stats_out: None,
                max_len: 0,
                punch_held: false,
                len_salt: 0,
                regions: None,
            };
            if let Err(e) = w.media.write_at(&w.faults, &head, 0) {
                // A crash fault refuses the removal, as a kill would.
                let _ = sys::remove(&tmp, &w.faults);
                return Err(io(&tmp, "write")(e));
            }
            w.end = head.len() as u64;
            // Unsynced until `finish_rebase`'s sync.
            w.since_sync = head;
            return Ok(w);
        }
        Err(Error::InUse {
            what: tmp.display().to_string(),
        })
    }

    /// Finish a rebase (§10.6 steps 2 and 3): an `Index`, and `Closed` when
    /// `closing`; the mode bits (and owner, where permitted) of `path`; a
    /// full sync; the rename over `path`; a sync of the directory. From
    /// then on this handle is the writer of `path`. An error before the
    /// rename leaves `path` as it was and the temporary file in place; the
    /// caller removes it. A failed directory sync is returned after the
    /// rename: this handle is then the writer of `path`, and its next append
    /// syncs the directory again before it succeeds.
    pub(crate) fn finish_rebase(
        &mut self,
        path: &Path,
        closing: bool,
        replaces: Option<&Handle>,
    ) -> Result<()> {
        let tmp = self.path.clone();
        // The copy's records were written without syncs (`create_rebase`):
        // this one sync makes all of them durable before the rename.
        if closing {
            self.close_in_place()?;
        } else {
            self.write_index()?;
        }
        self.durable = true;
        self.sync_log(Durability::Full).map_err(io(&tmp, "sync"))?;
        self.last_full_sync = monotonic_now();
        self.unsynced = false;
        if let Media::File(f) = &self.media {
            sys::copy_owner(f, path);
        }
        if let Some(old) = replaces {
            sys::check_rebase_target(old, path)?;
        }
        sys::rename_replace(&tmp, path, &self.faults).map_err(io(&tmp, "rename"))?;
        self.path = path.to_path_buf();
        self.carrying = false;
        self.index_at_close_only = false;
        self.max_len = self.end;
        self.dir_unsynced = true;
        sys::sync_dir(path, &self.faults).map_err(io(path, "sync the directory of"))?;
        self.dir_unsynced = false;
        Ok(())
    }

    /// §10.6 step 4: append `Superseded`, naming the file renamed over this
    /// one, and sync. A reader still on this file then reopens by path.
    /// Nothing is written after it.
    pub(crate) fn supersede(&mut self, new_file_uuid: &FileId) -> Result<()> {
        self.closed = true;
        self.write_owed_marker()?;
        let record = encode(
            Kind::Superseded as u8,
            self.next_number,
            self.newest_index,
            &encode_superseded(new_file_uuid),
            &[],
        );
        self.append(&record)
    }

    /// The fault hook this handle's calls pass through.
    pub(crate) fn faults(&self) -> &Faults {
        &self.faults
    }

    /// Write the index only at close (§4.3), for a copy that nothing reads
    /// until its writer closes: a conversion's copy, a snapshot, or
    /// `serialize`. A rebase's copy is created so.
    pub(crate) fn index_at_close_only(mut self) -> Self {
        self.index_at_close_only = true;
        self
    }

    /// Fail any commit after `at` (the rebase at close, §10.6).
    pub(crate) fn set_deadline(&mut self, at: Option<Instant>) {
        self.deadline = at;
    }

    /// Write a rebase's unsynced copy back to the device before a check of
    /// its deadline (§10.6), so the deadline measures bytes the device has
    /// taken, not bytes in the page cache. `Durability::Commit`: the data
    /// reaches the device, and the drive's cache is left to the full sync
    /// before the rename. The copy stays unsynced for every other purpose.
    pub(crate) fn write_back(&mut self) -> Result<()> {
        debug_assert!(
            self.regions.is_none(),
            "a copy is written in the linear layout"
        );
        let path = self.path.clone();
        self.sync_log(Durability::Commit).map_err(io(&path, "sync"))
    }

    /// Whether the archive is on a file (not in memory).
    pub(crate) fn on_file(&self) -> bool {
        matches!(self.media, Media::File(_))
    }

    /// A second descriptor for the file this handle writes, for checks by
    /// identity; `None` in memory.
    pub(crate) fn file_clone(&self) -> Option<Handle> {
        match &self.media {
            Media::File(f) => sys::try_clone(f).ok(),
            Media::Memory(_) => None,
        }
    }

    /// Carry the counts of refused calls and rebases, and the space-stats
    /// output, from the handle this one replaces.
    pub(crate) fn take_counts(&mut self, from: &LogWriter) {
        if let (Some(sp), Some(old)) = (&mut self.space, &from.space) {
            sp.counts = old.counts.clone();
        }
        self.stats_out = from.stats_out.clone();
    }

    /// §10.7: the file's apparent and allocated bytes, and the space state
    /// (`None` for an archive in memory).
    pub(crate) fn space_report(&self) -> Result<(u64, Option<u64>, Option<space::Stats>)> {
        let apparent = self.media.len_now().map_err(io(&self.path, "stat"))?;
        let allocated = match &self.media {
            Media::File(f) => sys::allocated_bytes(f).map_err(io(&self.path, "stat"))?,
            Media::Memory(_) => None,
        };
        Ok((
            apparent,
            allocated,
            self.space.as_ref().map(|s| s.stats(&self.catalog)),
        ))
    }

    /// Turn on the space-stats lines when `DENDRO_SPACE_STATS=1` is set and
    /// the archive is a file.
    pub(crate) fn space_stats_from_env(&mut self) {
        if !self.on_file() || std::env::var_os("DENDRO_SPACE_STATS").is_none_or(|v| v != "1") {
            return;
        }
        let mut p = self.path.as_os_str().to_os_string();
        p.push(".space-stats");
        self.stats_out = Some(StatsOut {
            path: PathBuf::from(p),
            last: monotonic_now(),
        });
    }

    /// Append a space-stats line when one is due.
    fn stats_if_due(&mut self) {
        let due = self
            .stats_out
            .as_ref()
            .is_some_and(|o| o.last.is_none_or(|t| t.elapsed() >= STATS_EVERY));
        if due {
            self.write_stats_line("");
        }
    }

    /// Append one space-stats line, with `extra` (`,"key":value` pairs)
    /// after the fields of §10.7. Best effort: a failure loses the line.
    pub(crate) fn write_stats_line(&mut self, extra: &str) {
        let Some(out) = &self.stats_out else { return };
        let path = out.path.clone();
        let Ok((apparent, allocated, Some(st))) = self.space_report() else {
            return;
        };
        let newest_ts = self
            .catalog
            .sources
            .values()
            .flat_map(|s| s.streams.values())
            .filter_map(|st| {
                let live = st.live.keys().next_back().copied();
                let seg = st.segments.values().map(|g| g.last_ts).max();
                live.max(seg)
            })
            .max();
        let opt = |v: Option<i64>| v.map_or("null".to_string(), |v| v.to_string());
        let wall_ms = now_ns() / 1_000_000;
        let line = format!(
            "{{\"wall_ms\":{wall_ms},\"format\":6,\"apparent_bytes\":{apparent},\
             \"log_bytes\":{},\"allocated_bytes\":{},\"live_bytes\":{},\"wal_record_bytes\":{},\
             \"oldest_wal_record_ts\":{},\"awaiting_index_bytes\":{},\"dead_bytes\":{},\
             \"punched_bytes\":{},\"punchable_bytes\":{},\
             \"last_commit_punchable_increase\":{},\"preallocations_refused\":{},\
             \"punches_refused\":{},\"rebases\":{},\"rebases_skipped\":{},\
             \"newest_ts\":{}{extra}}}\n",
            self.end,
            allocated.map_or("null".to_string(), |a| a.to_string()),
            st.live_bytes,
            st.wal_record_bytes,
            opt(st.oldest_wal_record_ts),
            st.awaiting_index_bytes,
            st.dead_bytes,
            st.punched_bytes,
            st.punchable_bytes,
            st.last_commit_punchable_increase,
            st.counts.preallocations_refused,
            st.counts.punches_refused,
            st.counts.rebases,
            st.counts.rebases_skipped,
            opt(newest_ts),
        );
        let written = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        if written.is_ok() {
            if let Some(o) = &mut self.stats_out {
                o.last = monotonic_now();
            }
        }
    }

    /// The counts of §10.7, to update.
    pub(crate) fn counts_mut(&mut self) -> Option<&mut space::Counts> {
        self.space.as_mut().map(|s| &mut s.counts)
    }

    /// §10.6's test at close: every source complete, and punched bytes at
    /// least a quarter of the apparent size.
    pub(crate) fn rebase_due_at_close(&self) -> bool {
        let (Media::File(f), Some(sp)) = (&self.media, &self.space) else {
            return false;
        };
        let _ = f;
        // The log's length: the zeros kept ahead of it (§10.1) go at close.
        let apparent = self.end;
        !self.closed
            && self.catalog.sources.values().all(|s| s.complete)
            && sp.punched_bytes().saturating_mul(4) >= apparent
            && sp.punched_bytes() > 0
    }

    /// What §10.6's tests while writing read: the apparent size (the
    /// log's length, not `st_size`), the live bytes, and whether punching still works on
    /// this handle. `None` in memory, after close, and when the size
    /// cannot be read.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn rebase_inputs(&self) -> Option<(u64, u64, bool)> {
        let (Media::File(f), Some(sp)) = (&self.media, &self.space) else {
            return None;
        };
        if self.closed {
            return None;
        }
        let _ = f;
        // The log's length, not `st_size`: the zeros kept ahead of the log
        // (§10.1) are neither live nor dead.
        Some((self.end, sp.live_bytes(), sp.can_punch))
    }

    /// A new archive in a growable buffer (§11.2): no file, no lock, no
    /// sync. `name` stands in for a path in errors.
    pub(crate) fn create_in_memory(name: &str, faults: Faults) -> Result<LogWriter> {
        Self::create_in_memory_as(name, faults, LayoutChoice::Linear)
    }

    /// [`create_in_memory`](Self::create_in_memory) in `layout`: for the
    /// regions layout, the image [`create_as`](Self::create_as) writes, with
    /// region 0 whole (FORMAT-v6-regions §R6.1), in a buffer.
    pub(crate) fn create_in_memory_as(
        name: &str,
        faults: Faults,
        layout: LayoutChoice,
    ) -> Result<LogWriter> {
        if let LayoutChoice::Regions(region_bytes) = layout {
            let (header, catalog, rg, mut image) = Self::first_region_records(region_bytes)?;
            let image_len = image.len() as u64;
            image.resize(
                usize::try_from(super::region::FIRST_REGION + region_bytes)
                    .map_err(|_| Error::Message("a region larger than memory".into()))?,
                0,
            );
            return Ok(Self::fresh_regions(
                Media::Memory(image),
                Path::new(name),
                faults,
                header,
                catalog,
                rg,
                image_len,
            ));
        }
        let (header, catalog, mut head, index) = Self::first_records()?;
        let index_at = head.len() as u64;
        head.extend_from_slice(&index);
        Ok(Self::fresh(
            Media::Memory(head),
            Path::new(name),
            faults,
            header,
            catalog,
            index_at,
            index.len() as u64,
        ))
    }

    /// Open the archive at `path` for writing (§8.1): open it read-write,
    /// take the writer lock, check the locked file is the one at the path
    /// and not superseded, find the end of the log, and truncate a torn
    /// tail. A held lock is [`Error::InUse`], and nothing is written. Every
    /// open outside the unit tests goes through
    /// [`open_counted`](Self::open_counted).
    #[cfg(test)]
    pub(crate) fn open(path: &Path, faults: Faults) -> Result<LogWriter> {
        Self::open_by(path, faults, LayoutChoice::Linear, || {
            open_rw(path).map_err(io(path, "open"))
        })
    }

    /// Open the archive at `path` for writing, as `open` does, with a
    /// descriptor counted by `counted`, the
    /// registry's count of an open of `path` (FORMAT-v6.md §14.3, "In the
    /// same process"). Between the caller's sniff and this open, the path
    /// can come to name a v4 or v5 file that a conversion in this process
    /// reads, and closing a descriptor on it would release that
    /// conversion's SQLite locks. So the file is first opened through the
    /// registry, which keeps that descriptor open while a conversion reads,
    /// and the open is refused unless its header is a v6 header. The writer
    /// then opens the path again for a descriptor of its own, so that its
    /// `flock` is not shared with a descriptor the registry lends to others.
    /// That descriptor is checked too. When it is not a v6 file, the path
    /// was renamed over between the two opens. Closing it releases the
    /// locks of a conversion of that file in this process, which the
    /// registry does not prevent (FORMAT-v6.md §14.3).
    pub(crate) fn open_counted(
        path: &Path,
        faults: Faults,
        counted: &crate::archive::registry::Counted,
        layout: LayoutChoice,
    ) -> Result<LogWriter> {
        let what = path.display().to_string();
        Self::open_by(path, faults, layout, || {
            counted
                .with_file(
                    true,
                    || open_rw(path),
                    |lent| -> Result<Handle> {
                        log::read_header(lent, &what)?;
                        let own = open_rw(path).map_err(io(path, "open"))?;
                        log::read_header(&own, &what)?;
                        Ok(own)
                    },
                )
                .map_err(io(path, "open"))?
        })
    }

    fn open_by(
        path: &Path,
        faults: Faults,
        layout: LayoutChoice,
        open: impl Fn() -> Result<Handle>,
    ) -> Result<LogWriter> {
        let what = path.display().to_string();
        for _ in 0..REOPENS {
            let file = open()?;
            if !sys::try_lock(&file).map_err(io(path, "lock"))? {
                return Err(Error::InUse { what });
            }
            faults.locked();
            match Self::adopt_locked_as(file, path, faults.clone(), layout)? {
                Some(w) => return Ok(w),
                None => continue,
            }
        }
        Err(Error::Message(format!(
            "{what} was replaced {REOPENS} times while opening it for writing"
        )))
    }

    /// The rest of [`open`](Self::open) for a writer of `layout`, once the
    /// writer lock on `file` is held: `None` when `file` is no longer the
    /// file at `path` or is superseded. An in-place conversion
    /// (FORMAT-v6.md §14.3 step 8) continues here with the lock it took on
    /// its copy. A linear writer refuses a region file and a region writer
    /// a linear file, each with [`Error::UnsupportedFeature`].
    pub(crate) fn adopt_locked_as(
        file: Handle,
        path: &Path,
        faults: Faults,
        layout: LayoutChoice,
    ) -> Result<Option<LogWriter>> {
        let what = path.display().to_string();
        {
            if !sys::is_file_at(&file, path).map_err(io(path, "stat"))? {
                return Ok(None);
            }
            let regions_file = log::read_header(&file, &what)?.1.region_bytes.is_some();
            let regions_writer = matches!(layout, LayoutChoice::Regions(_));
            if regions_file && !regions_writer {
                return Err(Error::UnsupportedFeature {
                    what,
                    feature: "layout: the file is in the regions layout (header bit 0), which \
                              a writer opened with Layout::Linear does not write; open it with \
                              Layout::Regions"
                        .into(),
                });
            }
            if !regions_file && regions_writer {
                return Err(Error::UnsupportedFeature {
                    what,
                    feature: "layout: the file is in the linear layout, which a writer opened \
                              with Layout::Regions does not write; open it with Layout::Linear"
                        .into(),
                });
            }
            let opened = log::open(&file, &what)?;
            if regions_file {
                if opened.catalog.skipped_unknown || opened.header_extra {
                    return Err(Error::UnsupportedFeature {
                        what,
                        feature: "a record, operation, index section or field this build \
                                  skips; a writer would drop it"
                            .into(),
                    });
                }
                sys::remove_v5_sidecars(path, &file);
                return Self::adopt_regions(Media::File(file), path, faults, opened).map(Some);
            }
            if opened.last_kind == Kind::Superseded as u8 {
                return Ok(None);
            }
            if opened.catalog.skipped_unknown || opened.header_extra {
                return Err(Error::UnsupportedFeature {
                    what,
                    feature: "a record, operation, index section or field this build skips; \
                              a writer would drop it"
                        .into(),
                });
            }
            // Only once the file is known to be a v6 archive: beside
            // anything else, `-wal` could be live.
            sys::remove_v5_sidecars(path, &file);
            let opened_kind = opened.last_kind;
            let was_closed = opened_kind == Kind::Closed as u8;
            let lost_markers = opened.lost_markers.clone();
            let mut w = Self::from_opened(Media::File(file), path, faults, opened);
            if was_closed {
                w.closed_at_open = Some(w.end);
            } else if opened_kind == Kind::Index as u8 {
                w.index_ends_log = Some(w.end);
            }
            let len = w.media.len_now().map_err(io(path, "stat"))?;
            w.max_len = len;
            // The previous writer may have kept bytes in the log whose sync
            // failed before it was killed: its last record, and sync
            // markers before it. That failure left their pages clean and
            // was reported to its description, not this one, so this
            // open's sync would return success without writing them. Each
            // sync below writes them again first, so that their pages are
            // dirty.
            w.reread_from = Some(log::unsynced_tail(&w.media, w.end).map_err(io(path, "read"))?);
            w.rewrite_due = true;
            let truncated = if len > w.end {
                w.truncate_tail()?
            } else {
                // The previous writer may have been killed between a
                // commit's write and its sync. A reader takes every record
                // that has a non-zero `sync` after it as synced (§2.4), so that record
                // is made durable before anything is appended after it.
                w.sync_log(Durability::Commit).map_err(io(path, "sync"))?;
                false
            };
            // The directory sync after the rename that put this file at the
            // path may have failed, or its writer was killed before it: a
            // create's (§9) or a rebase's (§10.6). A retried create returns
            // `AlreadyExists`, and nothing else syncs the directory, so a
            // power loss could remove the name and every commit in the file.
            // Sync the directory before this writer reports any commit
            // durable. Windows does not sync directories (§7), so nothing is
            // resolved.
            #[cfg(unix)]
            {
                let real = renamed_dir_path(path)?;
                sys::sync_dir(&real, &w.faults).map_err(io(path, "sync the directory of"))?;
            }
            // A commit with operations as the last record has no marker after
            // it: its writer was killed between the sync and the marker, or
            // the marker failed. Its marker goes in when markers are turned
            // on, so a publisher can ship it (§2.4).
            w.marker_due = log::commit_ending_at(&w.media, w.end)
                .map_err(io(path, "read"))?
                .is_some_and(|(_, c)| !c.ops.is_empty());
            // §8.1: rebuild the liveness state, release what a killed
            // writer preallocated, punch what it left dead, and remove a
            // stale rebase file.
            w.rebuild_space(&lost_markers)?;
            w.release_stale_preallocation();
            // Until the length moves, a punch could go unseen by a reader
            // that read this length (§10.1); the truncate moved it.
            w.punch_held = w.extends_ahead() && !truncated;
            if w.punch_held
                && w.space
                    .as_ref()
                    .is_some_and(|s| !s.to_punch(true).is_empty())
            {
                // Records a killed writer left dead: move the length before
                // punching them. A failure leaves them for a later punch.
                let end = w.end;
                let _ = w.media.len_now().map(|len0| w.extend_past(end, len0, true));
            }
            w.punch(true);
            remove_stale_rebase(path, &w.faults);
            Ok(Some(w))
        }
    }

    fn from_opened(media: Media, path: &Path, faults: Faults, o: Opened) -> LogWriter {
        LogWriter {
            media,
            path: path.to_path_buf(),
            faults,
            header: o.header,
            catalog: o.catalog,
            end: o.end,
            next_number: o.last_number + 1,
            newest_index: o.newest_index,
            last_index_len: o.newest_index_len,
            since_index_records: o.since_index_records,
            since_index_bytes: o.since_index_bytes,
            last_full_sync: monotonic_now(),
            sync_markers: false,
            marker_due: false,
            // The previous writer may have stopped before a full sync.
            unsynced: true,
            since_sync: Vec::new(),
            rewrite_due: false,
            reread_from: None,
            torn_tail: false,
            dir_unsynced: false,
            closed: false,
            durable: true,
            space: None,
            carry_floor: space::CARRY_FLOOR,
            carrying: false,
            index_at_close_only: false,
            closed_at_open: None,
            index_ends_log: None,
            deadline: None,
            stats_out: None,
            max_len: 0,
            punch_held: false,
            len_salt: 0,
            regions: None,
        }
    }

    /// Punch the whole blocks after the end of the log; whether the punch
    /// succeeded.
    fn punch_past_end(&self) -> bool {
        let Media::File(f) = &self.media else {
            return false;
        };
        let block = sys::block_size(f);
        let lo = self.end.div_ceil(block) * block;
        let hi = f.len_now().unwrap_or(0) / block * block;
        hi > lo && sys::punch(f, &self.faults, lo, hi - lo) == SpaceCall::Done
    }

    /// Remove bytes after the end of the log (§2.4, §8.1) and sync.
    /// Returns true when the truncate, or the truncate after a punch,
    /// succeeded and synced. Returns false when the cleanup ended by zeroing
    /// (§10.1), which includes a truncate that succeeded but whose sync
    /// failed.
    ///
    /// First records the file's current length in `max_len`: a failed write
    /// (short, or a sync marker's) may have moved the length past every
    /// length the handle had seen without an extension recording it, and
    /// the next extension must go past it (§10.1).
    fn truncate_tail(&mut self) -> Result<bool> {
        // A failed stat skips the truncate: `torn_tail` stays set and the
        // next append tries again, rather than shrink the file with a
        // largest length that may be stale.
        let l = self.media.len_now().map_err(io(&self.path, "stat"))?;
        self.max_len = self.max_len.max(l);
        let truncated = match self.truncate_and_sync_tail() {
            Ok(()) => true,
            Err(e) => {
                // A shrinking ftruncate can fail with ENOSPC on APFS.
                // Free whole blocks past the log and try again. If the
                // punch did not return Done or the retry failed, overwrite
                // nonzero bytes in allocated extents after the log with
                // zeros. The failed record's head then no longer checks.
                if self.punch_past_end() && self.truncate_and_sync_tail().is_ok() {
                    true
                } else {
                    let Media::File(f) = &self.media else {
                        return Err(e);
                    };
                    // The truncate may have succeeded before its sync failed.
                    // Keep zeroing inside the current file length.
                    let to = f.len_now().map_err(io(&self.path, "stat"))?.min(l);
                    if sys::zero_allocated(f, &self.faults, self.end, to).is_err() {
                        return Err(e);
                    }
                    self.sync_log(Durability::Commit)
                        .map_err(io(&self.path, "sync"))?;
                    false
                }
            }
        };
        self.torn_tail = false;
        Ok(truncated)
    }

    /// Truncate and sync, before trying the full-volume fallback.
    fn truncate_and_sync_tail(&mut self) -> Result<()> {
        self.media
            .truncate(&self.faults, self.end)
            .map_err(io(&self.path, "truncate"))?;
        // A shrinking truncate frees the blocks past the new end,
        // preallocated ones included (§10.1), so the next append
        // preallocates again.
        if let Some(sp) = &mut self.space {
            sp.prealloc_end = sp.prealloc_end.min(self.end);
        }
        self.sync_log(Durability::Commit)
            .map_err(io(&self.path, "sync"))?;
        Ok(())
    }

    /// Sync the file. After a failed sync, or at open, first write the
    /// bytes kept in the log since the last successful sync again
    /// ([`reread_from`](Self::reread_from), read back in 1 MiB pieces, and
    /// [`since_sync`](Self::since_sync)): a failed sync left their pages
    /// clean, so the sync would succeed without writing them. A failed
    /// rewrite fails the sync and leaves the rewrite due.
    fn sync_log(&mut self, how: Durability) -> std::io::Result<()> {
        if self.rewrite_due {
            let held = self.end - self.since_sync.len() as u64;
            if let Some(from) = self.reread_from {
                self.rewrite_from_file(from, held)?;
            }
            if !self.since_sync.is_empty() {
                self.media.write_at(&self.faults, &self.since_sync, held)?;
            }
        }
        match self.media.sync(&self.faults, how) {
            Ok(()) => {
                self.rewrite_due = false;
                self.reread_from = None;
                self.since_sync.clear();
                Ok(())
            }
            Err(e) => {
                self.rewrite_due = true;
                Err(e)
            }
        }
    }

    /// Write the bytes in `from..to` again as they read now. Used for the
    /// bytes a killed writer may have kept in the log without a successful
    /// sync (§2.4, §8.1): a writer syncs every record but a sync marker
    /// before it writes past it, and writes a marker only after its
    /// commit's sync returned, so only the last record and the markers
    /// before it can be unsynced. The open framed these bytes from the page
    /// cache. If the kernel evicted those pages after a failed writeback,
    /// this reads and writes back what the disk holds.
    fn rewrite_from_file(&mut self, from: u64, to: u64) -> std::io::Result<()> {
        const PIECE: u64 = 1 << 20;
        let mut buf = Vec::new();
        let mut at = from;
        while at < to {
            let n = (to - at).min(PIECE);
            buf.resize(n as usize, 0);
            self.media.read_exact_at(&mut buf, at)?;
            self.media.write_at(&self.faults, &buf, at)?;
            at += n;
        }
        Ok(())
    }

    pub(crate) fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// The catalog, to change without a commit: a test's way to a state
    /// the commit checks do not let operations reach.
    #[cfg(test)]
    pub(crate) fn catalog_mut_for_test(&mut self) -> &mut Catalog {
        &mut self.catalog
    }

    pub(crate) fn header(&self) -> &HeaderMeta {
        &self.header
    }

    /// The bytes the records are in, for reading blobs back.
    pub(crate) fn media(&self) -> &Media {
        &self.media
    }

    /// The bytes of an in-memory archive; `None` for a file.
    pub(crate) fn into_memory(self) -> Option<Vec<u8>> {
        match self.media {
            Media::Memory(v) => Some(v),
            Media::File(_) => None,
        }
    }

    /// The path the writer opened or created; the name it was given for an
    /// in-memory archive.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The offset just past the last record.
    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    /// Append `record` (encoded with `self.next_number`) and sync it. On
    /// failure the catalog and `end` are unchanged and the bytes written are
    /// truncated or zeroed at once, so a commit reported as failed is not
    /// in the file a later open reads. If cleanup fails too (a crash fault,
    /// a dead disk), the next append retries it; until then a reader or a later
    /// writer can still find the record, as after a kill between the write
    /// and its acknowledgement.
    fn append(&mut self, record: &[u8]) -> Result<()> {
        self.append_moving(record, false)
    }

    /// [`append`](Self::append); with `move_len`, as for an `Index`, the
    /// file's length also moves after the record's bytes are written, on a
    /// handle that keeps the file longer than its log (§10.1).
    ///
    /// The caller has written any marker owed first
    /// ([`write_owed_marker`](Self::write_owed_marker)), before it encoded
    /// `record`.
    fn append_moving(&mut self, record: &[u8], move_len: bool) -> Result<()> {
        debug_assert!(
            !(self.sync_markers && self.marker_due),
            "a record directly after a commit whose sync marker is owed"
        );
        if self.torn_tail {
            self.truncate_tail()?;
        }
        let how = if self
            .last_full_sync
            .is_none_or(|t| t.elapsed() >= DURABLE_INTERVAL)
        {
            Durability::Full
        } else {
            Durability::Commit
        };
        let end = self.end;
        let need = end + record.len() as u64;
        let extends = self.extends_ahead();
        let len0 = if extends {
            match self.media.len_now() {
                Ok(l) => Some(l),
                Err(e) => return Err(io(&self.path, "stat")(e)),
            }
        } else {
            self.preallocate(need);
            None
        };
        let durable = self.durable;
        let written = self
            .media
            .write_at(&self.faults, record, end)
            .map(|()| {
                if let Some(len0) = len0 {
                    if move_len {
                        self.punch_held = true;
                    }
                    if move_len || need > len0 {
                        self.extend_past(need, len0, move_len);
                    }
                }
            })
            .and_then(|()| if durable { self.sync_log(how) } else { Ok(()) })
            .and_then(|()| {
                if self.dir_unsynced {
                    sys::sync_dir(&self.path, &self.faults)?;
                    self.dir_unsynced = false;
                }
                Ok(())
            });
        if let Err(e) = written {
            self.torn_tail = true;
            let _ = self.truncate_tail();
            return Err(io(&self.path, "append to")(e));
        }
        if how == Durability::Full {
            self.last_full_sync = monotonic_now();
            self.unsynced = false;
        } else {
            self.unsynced = true;
        }
        // Bytes now follow the record before this one.
        self.marker_due = false;
        // Synced with the record (or, without `durable`, never to be).
        self.since_sync.clear();
        self.end += record.len() as u64;
        self.next_number += 1;
        Ok(())
    }

    /// FORMAT-v6.md §2.4, "Synced records": with markers on, the record
    /// directly after a commit with operations is its sync marker. When
    /// that marker is owed (`marker_due`: its write failed, or the commit
    /// was just appended and an index or carry follows it), write it now,
    /// before the caller encodes its record: the marker moves `end` and
    /// `next_number`, which the record's encoding uses. On error nothing
    /// else may be written, and the marker stays owed.
    fn write_owed_marker(&mut self) -> Result<()> {
        if self.sync_markers && self.marker_due {
            self.write_marker()?;
        }
        Ok(())
    }

    /// Remove or zero the bytes of a failed write (a commit, or the sync
    /// marker, index or carry after one) when cleanup is owed (`torn_tail`),
    /// and sync. Returns the cleanup's error; with nothing owed it does
    /// nothing. This is what an empty
    /// commit does: it must not report success while a failed commit's
    /// bytes could still become durable, and it must not
    /// write a `Commit` record, which with no operations is a sync marker
    /// (§2.4).
    pub(crate) fn settle(&mut self) -> Result<()> {
        if self.regions.is_some() {
            return self.region_settle();
        }
        if self.torn_tail {
            return self.truncate_tail().map(|_| ());
        }
        Ok(())
    }

    /// Write one commit (§3): apply every operation to the catalog, append
    /// the record and sync. A refused operation leaves the catalog as it
    /// was and writes nothing; a failed append reverts the commit. A sync marker owed after the last commit
    /// is written before the record (§2.4). May then append an index
    /// (§4.3).
    pub(crate) fn commit<B: AsRef<[u8]>>(&mut self, ops: &[Op<B>]) -> Result<()> {
        if self.regions.is_some() {
            return self.region_commit(ops);
        }
        let (meta, body) = encode_commit(ops);
        check_meta(&meta)?;
        let decoded = decode_commit(&meta, body.len() as u64).map_err(|e| {
            Error::Message(format!(
                "a commit this build encoded does not decode: {e:?}"
            ))
        })?;
        let layout = Layout::of(
            u32::try_from(meta.len())
                .map_err(|_| Error::Message("commit meta too large".into()))?,
            body.len() as u64,
        )
        .ok_or_else(|| Error::Message("commit too large".into()))?;
        if self
            .deadline
            .is_some_and(|d| monotonic_now().is_some_and(|n| n >= d))
        {
            return Err(Error::Message(format!(
                "{}: the rebase passed its deadline",
                self.path.display()
            )));
        }
        if self.sync_markers && self.marker_due {
            // Checked against the catalog before the owed marker, so a
            // refused operation writes nothing; the offsets the commit
            // records are taken after it.
            let checked =
                self.catalog
                    .try_commit(self.end, self.end + layout.body_start, &decoded.ops)?;
            self.catalog.revert(checked);
            self.write_owed_marker()?;
        }
        // What the commit changes the pins of, as they are before it
        // (§10.3): all `on_commit` reads of the catalog before the commit.
        let pins_before = self
            .space
            .as_ref()
            .map(|_| space::PinsBefore::of(&decoded.ops, &self.catalog));
        // Applied in place; refused, it leaves the catalog as it was.
        let applied =
            self.catalog
                .try_commit(self.end, self.end + layout.body_start, &decoded.ops)?;
        let record = encode(
            Kind::Commit as u8,
            self.next_number,
            self.newest_index,
            &meta,
            &body,
        );
        let at = self.end;
        if let Err(e) = self.append(&record) {
            self.catalog.revert(applied);
            return Err(e);
        }
        drop(applied);
        if let (Some(sp), Some(pins_before)) = (&mut self.space, pins_before) {
            sp.on_commit(
                Added {
                    offset: at,
                    len: record.len() as u64,
                    kind: Kind::Commit as u8,
                    keep: space::holds_document(&decoded.ops),
                },
                pins_before,
                &self.catalog,
            );
        }
        // §10.3: the commit is durable, so the records it killed may go.
        self.punch(false);
        self.marker_due = !decoded.ops.is_empty();
        self.since_index_records += 1;
        self.since_index_bytes += record.len() as u64;
        if self.index_due() {
            // The commit is durable already, so a failed index does not fail
            // it. The counters still say an index is due, and the next
            // commit tries again after truncating what this one left.
            let _ = self.write_index();
        }
        if !self.carrying {
            // A failed carry fails nothing: the commit is durable, and the
            // next commit tries again.
            let _ = self.carry_if_due();
        }
        if self.sync_markers && self.marker_due {
            self.mark_synced();
        }
        self.stats_if_due();
        Ok(())
    }

    /// §4.3: an index once the records since the last one are large or
    /// many enough, or once `punchable_bytes` reaches
    /// [`space::INDEX_PUNCHABLE`] on a handle that has had no punch
    /// refused.
    fn index_due(&self) -> bool {
        if self.index_at_close_only {
            return false;
        }
        self.since_index_bytes >= INDEX_EVERY_BYTES.max(4 * self.last_index_len)
            || self.since_index_records >= INDEX_EVERY_RECORDS
            || self
                .space
                .as_ref()
                .is_some_and(|s| s.can_punch && s.punchable() >= space::INDEX_PUNCHABLE)
    }

    /// Whether this handle keeps the file longer than its log (§10.1): a
    /// writing handle on a file that syncs its commits. Not an in-memory
    /// archive, and not a copy that writes its index only at close
    /// (conversion, snapshot, serialize, a rebase before its rename):
    /// nothing reads those while they are written, and writing their bytes
    /// twice would slow them.
    fn extends_ahead(&self) -> bool {
        matches!(self.media, Media::File(_))
            && self.durable
            && !self.index_at_close_only
            && !self.faults.no_extend()
            && self.space.is_some()
    }

    /// §10.1: after a record ending at `need` was written into a file whose
    /// length was `len0`, write zeros from the larger of the two to the next
    /// multiple of [`space::EXTEND_CHUNK`] past `need`, and past every length this
    /// handle has seen by at least a block. The record's sync then covers
    /// them, and later commits overwrite zeros inside the file. `forced`
    /// (an `Index`, or an open about to punch) moves the length even when
    /// the record ended inside the file. A failure is counted and costs
    /// only the cheap commits: the next append that crosses the length
    /// tries again. When the zeros fail while a punch waits for the length
    /// to move (a full volume), the length still moves: the file grows to
    /// the same target with `ftruncate`, after punching some of the zeros
    /// after the log when the grow fails (FORMAT-v6.md §10.1, "A full
    /// volume").
    fn extend_past(&mut self, need: u64, len0: u64, forced: bool) {
        let (Media::File(f), Some(sp)) = (&self.media, &mut self.space) else {
            return;
        };
        self.max_len = self.max_len.max(len0);
        if need > len0 {
            // The record's own write moved the length. It may have moved it
            // back to a length this handle left earlier (a failed short
            // write that `truncate_tail` cut back), so a held punch is
            // released only past every length the handle has had (§10.1).
            if need > self.max_len {
                self.punch_held = false;
            }
            self.max_len = self.max_len.max(need);
        } else if !forced {
            return;
        }
        if self.len_salt == 0 {
            self.len_salt = self.faults.len_salt().unwrap_or_else(|| {
                let r = random_bytes::<2>()
                    .map(u16::from_le_bytes)
                    .unwrap_or_else(|_| now_ns() as u16);
                (u64::from(r) % 511 + 1) * 8
            });
        }
        let target = need
            .div_ceil(space::EXTEND_CHUNK)
            .saturating_mul(space::EXTEND_CHUNK)
            .saturating_add(self.len_salt)
            .max(self.max_len.saturating_add(sp.block));
        let from = need.max(len0);
        match sys::write_zeros(f, &self.faults, from, target) {
            Ok(()) => {
                self.max_len = target;
                self.punch_held = false;
            }
            Err(_) => {
                sp.counts.preallocations_failed += 1;
                let grown = self.punch_held
                    && (sys::grow_to(f, &self.faults, target).is_ok() || {
                        // APFS needs free space to change a length at all
                        // (measured on a full volume: a growing and a
                        // shrinking `ftruncate` both fail, a punch does
                        // not, and a grow succeeded once 64 KiB were
                        // free). Punch the allocated zeros after the log
                        // from their end, a block and then twice what was
                        // punched before, until a grow succeeds. The
                        // punched bytes read as zeros. The zeros before
                        // them stay allocated, so on a volume that is full
                        // again the next records land in them and the next
                        // fallback has blocks to free.
                        let lo = need.div_ceil(sp.block) * sp.block;
                        let len = f.len_now().unwrap_or(0);
                        let mut hi =
                            sys::hole_from(f, lo).unwrap_or(len).min(len) / sp.block * sp.block;
                        let mut n = sp.block;
                        loop {
                            let at = hi.saturating_sub(n).max(lo);
                            if at >= hi
                                || sys::punch(f, &self.faults, at, hi - at) != SpaceCall::Done
                            {
                                break false;
                            }
                            if sys::grow_to(f, &self.faults, target).is_ok() {
                                break true;
                            }
                            n = n.saturating_mul(2);
                            hi = at;
                        }
                    });
                if grown {
                    // The bytes the grow added are a hole: later commits
                    // into it allocate, but the length moved, so punching
                    // resumes and retention can free space on a full
                    // volume.
                    self.max_len = target;
                    self.punch_held = false;
                } else if let Ok(l) = f.len_now() {
                    // Some zeros may have landed and moved the length; a
                    // punch still waits for a move past every length this
                    // handle has had.
                    self.max_len = self.max_len.max(l);
                }
            }
        }
    }

    /// §10.1: before an append that would end past the preallocated range,
    /// allocate up to the next multiple of [`space::CHUNK`] past it. Only
    /// on a handle that does not extend ahead ([`extends_ahead`](Self::extends_ahead)).
    fn preallocate(&mut self, need: u64) {
        let (Media::File(f), Some(sp)) = (&self.media, &mut self.space) else {
            return;
        };
        if need <= sp.prealloc_end || !sp.can_prealloc {
            return;
        }
        let from = sp.prealloc_end.max(self.end);
        let to = need.div_ceil(space::CHUNK) * space::CHUNK;
        match sys::preallocate(f, &self.faults, from, to - from) {
            SpaceCall::Done => sp.prealloc_end = to,
            SpaceCall::Refused => {
                sp.can_prealloc = false;
                sp.counts.preallocations_refused += 1;
            }
            SpaceCall::Failed => sp.counts.preallocations_failed += 1,
        }
    }

    /// §10.3: punch the runs of dead records that are due, every run with
    /// a whole block when `after_index`. A refused punch is counted and
    /// stops punching for this handle; the rebase is then what returns the
    /// space (§10.6).
    fn punch(&mut self, after_index: bool) {
        if self.punch_held {
            return;
        }
        let (Media::File(f), Some(sp)) = (&self.media, &mut self.space) else {
            return;
        };
        for (lo, hi) in sp.to_punch(after_index) {
            match sys::punch(f, &self.faults, lo, hi - lo) {
                SpaceCall::Done => sp.punched(lo, hi),
                SpaceCall::Refused => {
                    sp.can_punch = false;
                    sp.counts.punches_refused += 1;
                    return;
                }
                SpaceCall::Failed => {
                    sp.counts.punches_failed += 1;
                    return;
                }
            }
        }
        if after_index {
            sp.index_punched();
        }
    }

    /// Rebuild the record table of §10.2 for a file this handle opened
    /// (§8.1): walk the records from the header, then classify each against
    /// the catalog and the newest index's `LiveRecords`.
    fn rebuild_space(&mut self, lost_markers: &[u64]) -> Result<()> {
        let Media::File(f) = &self.media else {
            return Ok(());
        };
        let path = self.path.clone();
        let walked = space::walk(f, HEADER_OFFSET, self.end).map_err(io(&path, "read"))?;
        let index = read_framed(f, self.newest_index, self.end)
            .map_err(io(&path, "read"))?
            .and_then(|fr| super::index::decode_index(&fr.meta).ok())
            .ok_or_else(|| {
                Error::Message(format!(
                    "{}: the newest index no longer reads",
                    path.display()
                ))
            })?;
        let mut added = Vec::with_capacity(walked.records.len());
        for fr in &walked.records {
            let keep = fr.head.kind == Kind::Header as u8
                || (fr.head.kind == Kind::Commit as u8
                    && decode_commit(&fr.meta, fr.head.body_len)
                        .is_ok_and(|c| space::holds_document(&c.ops)));
            added.push(Added {
                offset: fr.offset,
                len: fr.layout.record_len,
                kind: fr.head.kind,
                keep,
            });
        }
        let pins = space::all_pins(&self.catalog);
        let mut sp = Space::opened(
            sys::block_size(f),
            self.end,
            &added,
            &walked.gaps,
            &pins,
            self.newest_index,
            index.live_records,
        );
        for &at in lost_markers {
            sp.lost_marker(at);
        }
        self.space = Some(sp);
        Ok(())
    }

    /// §10.4: while the records holding live rows and nothing else total
    /// more than 8 MiB and more than 1.5 × what a carry of every live row
    /// would write, and the oldest of them is older than this call's first
    /// carry, append a `Commit` of `CarryRows` restating the live rows of
    /// every stream with a row in the oldest of those records, so it and the
    /// records like it die. A record that also holds a segment, a
    /// document or a stream's newest reset is left out: carrying its rows
    /// would not free it.
    fn carry_if_due(&mut self) -> Result<()> {
        // Each pass carries every stream of the oldest record holding only
        // live rows, so that record dies. One pass can add more than it
        // frees (a stream's rows sit in records other streams keep live),
        // so the total can fall only after several. Once the oldest such
        // record is one this call wrote, every live row has been carried
        // and another pass would free nothing. With the per-stream bytes in
        // the estimate this stop does not bind above the floor; it guards
        // an estimate that falls short. The count bounds the passes per
        // commit.
        //
        // Each check over the floor counts the streams with a live row, and
        // each pass scans every stream for rows in the oldest record: a walk
        // of the catalog per commit while the floor is passed.
        let first_carry = self.end;
        for _ in 0..64 {
            let Some(sp) = &self.space else { return Ok(()) };
            if !sp.carry_over_floor(self.carry_floor) {
                return Ok(());
            }
            let streams = self
                .catalog
                .sources
                .values()
                .flat_map(|s| s.streams.values())
                .filter(|st| !st.live.is_empty())
                .count() as u64;
            if !sp.carry_due(self.carry_floor, streams) {
                return Ok(());
            }
            let Some(oldest) = sp.oldest_row_record() else {
                return Ok(());
            };
            if oldest >= first_carry {
                return Ok(());
            }
            let mut ops = Vec::new();
            for (&sid, s) in &self.catalog.sources {
                for (&stid, st) in &s.streams {
                    if !st.live.values().any(|r| r.record == oldest) {
                        continue;
                    }
                    let mut rows = Vec::with_capacity(st.live.len());
                    for (&ts, r) in &st.live {
                        let row = self
                            .media
                            .read_vec_at(r.row.offset, r.row.len as usize)
                            .map_err(io(&self.path, "read"))?;
                        if crc32c::crc32c(&row) != r.row.crc {
                            return Err(Error::Corrupt {
                                what: self.path.display().to_string(),
                                detail: format!(
                                    "a live row at offset {} does not match its CRC",
                                    r.row.offset
                                ),
                            });
                        }
                        rows.push(super::ops::CarryRowOp {
                            ts,
                            wall_offset: r.wall_offset,
                            row,
                        });
                    }
                    let newest = *st.live.keys().next_back().expect("a live row");
                    let through = st.carry.map_or(newest, |(_, t)| t.max(newest));
                    ops.push(Op::CarryRows {
                        source_id: sid,
                        stream_id: stid,
                        through_ts: through,
                        rows,
                    });
                }
            }
            if ops.is_empty() {
                return Ok(());
            }
            self.carrying = true;
            let r = self.commit(&ops);
            self.carrying = false;
            r?;
        }
        Ok(())
    }

    /// Append a sync marker after each later commit (§12.1), on a file, and
    /// at once when the last record is a commit with operations and no marker:
    /// an open of a file whose writer was killed between a commit's sync
    /// and its marker. The open synced the file first, so that commit is
    /// durable. A failure is left for the next idle sync check.
    pub(crate) fn mark_synced_commits(&mut self) {
        self.sync_markers = matches!(self.media, Media::File(_));
        if self.sync_markers && self.marker_due {
            if self.regions.is_some() {
                let _ = self.region_sync_if_due();
                return;
            }
            self.mark_synced();
        }
    }

    /// Append a sync marker (§2.4, §12.1): a `Commit` with no operations,
    /// written without a sync after a commit's sync returned. A reader
    /// takes a commit as synced only once bytes follow it, so this lets a
    /// publisher ship the commit without waiting for the next one. Its
    /// record is 64 bytes. It carries nothing, so it needs no sync of its
    /// own: lost in a crash, it only delays the commit before it until the
    /// next record, and a next record kept without it is read past it
    /// (FORMAT-v6.md §2.4, "A lost sync marker"). A failure is not the
    /// commit's: the marker's bytes are truncated, and the marker is
    /// written again before the next record, by that record's caller
    /// ([`write_owed_marker`](Self::write_owed_marker)), or by the next
    /// [`sync_if_due`](Self::sync_if_due) if no record follows the commit by
    /// then.
    fn mark_synced(&mut self) {
        let _ = self.write_marker();
    }

    /// [`mark_synced`](Self::mark_synced), returning the error of the
    /// truncate before the marker or of the marker's write. On error
    /// `marker_due` stays set.
    fn write_marker(&mut self) -> Result<()> {
        let (meta, body) = encode_commit::<Vec<u8>>(&[]);
        let record = encode(
            Kind::Commit as u8,
            self.next_number,
            self.newest_index,
            &meta,
            &body,
        );
        if self.torn_tail {
            self.truncate_tail()?;
        }
        if let Err(e) = self.media.write_at(&self.faults, &record, self.end) {
            self.torn_tail = true;
            let _ = self.truncate_tail();
            return Err(io(&self.path, "append to")(e));
        }
        self.unsynced = true;
        // Not synced until the next record's sync.
        self.since_sync.extend_from_slice(&record);
        if let Some(sp) = &mut self.space {
            sp.on_empty(Added {
                offset: self.end,
                len: record.len() as u64,
                kind: Kind::Commit as u8,
                keep: false,
            });
        }
        // Counted in bytes but not as a record toward `INDEX_EVERY_RECORDS`,
        // so markers do not halve the commits between indexes. An open
        // counts every record after the newest index, markers included,
        // which brings only the first index after it forward.
        self.since_index_bytes += record.len() as u64;
        self.end += record.len() as u64;
        self.next_number += 1;
        self.marker_due = false;
        Ok(())
    }

    /// A full sync when records were appended since the last one and
    /// [`DURABLE_INTERVAL`] has passed (§7). The writer has no thread of its
    /// own; whatever drives it calls this at least that often.
    ///
    /// First, if a failed write's bytes are still past the end of the log,
    /// they are truncated or zeroed (§2.4, §10.1), so the sync does not
    /// make them durable. If cleanup cannot be completed and synced, the
    /// error is returned and the marker and the full sync do not run. Then
    /// a sync marker whose write failed after a commit is written again
    /// (§2.4), so an idle writer's last commit becomes
    /// shippable at the next check rather than at its next commit.
    pub(crate) fn sync_if_due(&mut self) -> Result<()> {
        if self.regions.is_some() {
            return self.region_sync_if_due();
        }
        if self.torn_tail {
            self.truncate_tail()?;
        }
        if self.sync_markers && self.marker_due {
            self.mark_synced();
        }
        if self.unsynced
            && self
                .last_full_sync
                .is_none_or(|t| t.elapsed() >= DURABLE_INTERVAL)
        {
            self.sync_log(Durability::Full)
                .map_err(io(&self.path, "sync"))?;
            self.last_full_sync = monotonic_now();
            self.unsynced = false;
        }
        self.stats_if_due();
        Ok(())
    }

    /// Set the floor of §10.4's carry test, so a test can make a carry
    /// due without 8 MiB of rows.
    #[cfg(test)]
    pub(crate) fn set_carry_floor(&mut self, floor: u64) {
        self.carry_floor = floor;
    }

    /// Make the next [`sync_if_due`](Self::sync_if_due) run its full sync.
    #[cfg(test)]
    pub(crate) fn make_full_sync_due(&mut self) {
        self.last_full_sync = None;
        self.unsynced = true;
    }

    /// Append an `Index` record of the catalog as of the last record (§4.1).
    pub(crate) fn write_index(&mut self) -> Result<()> {
        if self.regions.is_some() {
            return self.region_write_index();
        }
        self.write_owed_marker()?;
        let live = self.catalog.live_records();
        self.write_index_meta(
            super::index::encode_index_listing(&self.catalog, live.clone(), self.end),
            live,
        )?;
        self.index_ends_log = Some(self.end);
        Ok(())
    }

    /// Punch nothing from now on, for tests that read every record from
    /// the header.
    #[cfg(test)]
    pub(crate) fn stop_punching(&mut self) {
        if let Some(sp) = &mut self.space {
            sp.can_punch = false;
        }
    }

    /// The offset of the newest `Index`.
    #[cfg(test)]
    pub(crate) fn newest_index(&self) -> u64 {
        self.newest_index
    }

    /// Preallocate nothing and keep no zeros ahead of the log from now on,
    /// so the file grows only by appends. A refused preallocation alone
    /// does not stop the zeros (§10.1).
    #[cfg(test)]
    pub(crate) fn stop_preallocating(&mut self) {
        if let Some(sp) = &mut self.space {
            sp.can_prealloc = false;
        }
        self.faults.set_no_extend(true);
    }

    /// Append an `Index` whose `LiveRecords` also lists `extra`, as §4.1's
    /// "may be live" allows.
    #[cfg(test)]
    pub(crate) fn write_index_listing_also(&mut self, extra: &[u64]) -> Result<()> {
        let mut live = self.catalog.live_records();
        live.extend(extra.iter().copied());
        self.write_index_listing(live)
    }

    /// Append an `Index` whose `LiveRecords` is `live`, for tests of what
    /// open does with a list that is not the catalog's.
    #[cfg(test)]
    pub(crate) fn write_index_listing(
        &mut self,
        live: std::collections::BTreeSet<u64>,
    ) -> Result<()> {
        self.write_owed_marker()?;
        self.write_index_meta(
            super::index::encode_index_listing(&self.catalog, live.clone(), self.end),
            live,
        )
    }

    /// Append an `Index` whose meta is the catalog's, changed by `edit`,
    /// for tests of what open does with an index this build cannot read.
    #[cfg(test)]
    pub(crate) fn write_index_with(&mut self, edit: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        self.write_owed_marker()?;
        let mut meta = encode_index(&self.catalog, self.end);
        edit(&mut meta);
        self.write_index_meta(meta, self.catalog.live_records())
    }

    /// Append an `Index` record with `meta`, whose `LiveRecords` is `live`,
    /// and punch what it made dead (§10.3).
    fn write_index_meta(
        &mut self,
        meta: Vec<u8>,
        live: std::collections::BTreeSet<u64>,
    ) -> Result<()> {
        let at = self.end;
        check_meta(&meta)?;
        let record = encode(
            Kind::Index as u8,
            self.next_number,
            self.newest_index,
            &meta,
            &[],
        );
        self.append_moving(&record, true)?;
        self.newest_index = at;
        self.last_index_len = record.len() as u64;
        self.since_index_records = 0;
        self.since_index_bytes = 0;
        if let Some(sp) = &mut self.space {
            sp.on_index(
                Added {
                    offset: at,
                    len: record.len() as u64,
                    kind: Kind::Index as u8,
                    keep: false,
                },
                live,
            );
        }
        self.punch(true);
        Ok(())
    }

    /// Close cleanly (§4.4): an `Index`, then `Closed`, then a full sync.
    /// When the log already ends with an `Index` of the whole log (a
    /// rebase's, or one written since the last append), close writes only
    /// `Closed`. A handle that opened a closed file and added no record
    /// writes no records; the file already ends with them. It removes the
    /// bytes after the log, the zeros a writer keeps ahead of it (§10.1) and
    /// the bytes of a commit that failed, by truncating the file to the end
    /// of the log. On a full volume where neither the truncate nor a punch
    /// then truncate succeeds, it zeros them instead and still runs the full
    /// sync (§4.4).
    pub(crate) fn close(mut self) -> Result<()> {
        self.close_in_place()
    }

    /// [`close`](Self::close) without consuming the handle, for a `Drop`.
    /// Once it has run, a second call writes nothing.
    pub(crate) fn close_in_place(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if self.regions.is_some() {
            return self.region_close();
        }
        if self.closed_at_open != Some(self.end) {
            if self.index_ends_log != Some(self.end) {
                self.write_index()?;
            }
            let finished = self.catalog.sources.values().all(|s| s.complete);
            let record = encode(
                Kind::Closed as u8,
                self.next_number,
                self.newest_index,
                &encode_closed(finished),
                &[],
            );
            let at = self.end;
            self.append(&record)?;
            if let Some(sp) = &mut self.space {
                sp.on_empty(Added {
                    offset: at,
                    len: record.len() as u64,
                    kind: Kind::Closed as u8,
                    keep: false,
                });
            }
        }
        // §4.4, §10.1: remove the zeros kept ahead of the log and a failed
        // commit's bytes. On a full volume the fallback may keep trailing
        // zeros; close must still release preallocation and fully sync.
        if let Media::File(f) = &self.media {
            if f.len_now().map_err(io(&self.path, "stat"))? > self.end {
                self.truncate_tail()?;
            }
        }
        self.release_preallocation();
        if !self.durable {
            return Ok(());
        }
        self.sync_log(Durability::Full)
            .map_err(io(&self.path, "sync"))
    }

    /// §8.1: free the blocks a writer that did not close preallocated past
    /// the end of file. macOS preallocates from the physical end of file,
    /// so without this every killed session's chunk would stay allocated
    /// and the next one would add another. Done at every open: the
    /// allocated size cannot show it on a file with holes, and the release
    /// is two `ftruncate` calls.
    fn release_stale_preallocation(&mut self) {
        let (Media::File(f), Some(sp)) = (&self.media, &mut self.space) else {
            return;
        };
        match sys::release_past(f, &self.faults, self.end) {
            SpaceCall::Done => sp.prealloc_end = self.end,
            SpaceCall::Refused => sp.counts.punches_refused += 1,
            SpaceCall::Failed => sp.counts.punches_failed += 1,
        }
    }

    /// §10.1 at close: free what was preallocated past the end of file.
    fn release_preallocation(&mut self) {
        let (Media::File(f), Some(sp)) = (&self.media, &mut self.space) else {
            return;
        };
        if sp.prealloc_end <= self.end {
            return;
        }
        match sys::release_past(f, &self.faults, self.end) {
            SpaceCall::Done => sp.prealloc_end = self.end,
            SpaceCall::Refused => sp.counts.punches_refused += 1,
            SpaceCall::Failed => sp.counts.punches_failed += 1,
        }
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    /// The `wasm-js` clock path's conversion of `Date.now()`, which this
    /// host can run: whole milliseconds to nanoseconds, the fraction
    /// dropped, and a value that is not finite as 0 rather than a panic.
    #[test]
    fn date_now_milliseconds_convert_to_nanoseconds() {
        assert_eq!(ms_to_ns(1_700_000_000_123.0), 1_700_000_000_123_000_000);
        assert_eq!(ms_to_ns(1.9), 1_000_000);
        assert_eq!(ms_to_ns(f64::NAN), 0);
        assert_eq!(ms_to_ns(f64::INFINITY), 0);
        assert_eq!(ms_to_ns(1e300), i64::MAX);
    }

    /// The writer keeps no `Instant` where it cannot read one; a missing
    /// reading counts as a full sync being due, which is harmless for the
    /// in-memory writer that target uses.
    #[test]
    fn a_writer_with_no_monotonic_reading_syncs_when_asked() {
        let mut w = LogWriter::create_in_memory("<m>", Faults::none()).unwrap();
        w.last_full_sync = None;
        w.unsynced = true;
        w.sync_if_due().unwrap();
        assert!(!w.unsynced);
    }
}

#[cfg(all(test, unix))]
mod renamed_dir_tests {
    use super::*;

    /// A writer's open syncs the directory of the resolved path: through a
    /// symlink, the target's directory, not the link's. A path that does
    /// not resolve is an error.
    #[test]
    fn the_synced_directory_is_the_resolved_paths() {
        let outer = tempfile::tempdir().unwrap();
        let a = outer.path().join("a");
        let b = outer.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join("real.dendro"), b"x").unwrap();
        let link = a.join("link.dendro");
        std::os::unix::fs::symlink(b.join("real.dendro"), &link).unwrap();
        let got = renamed_dir_path(&link).unwrap();
        assert_eq!(got.parent().unwrap(), std::fs::canonicalize(&b).unwrap());
        assert!(renamed_dir_path(&a.join("missing.dendro")).is_err());
    }
}

#[cfg(test)]
mod memory_media_tests {
    use super::{Faults, Media};

    /// In memory, `write_zeros` zeroes bytes written before, and `grow_to`
    /// and `write_zeros` past the end extend with zeros, as on a file: a
    /// buffer a region file is written into reads the same as the file.
    #[test]
    fn memory_media_zero_what_was_written() {
        let f = Faults::none();
        let mut m = Media::Memory(Vec::new());
        m.write_at(&f, &[7; 64], 0).unwrap();
        m.write_zeros(&f, 16, 48).unwrap();
        m.write_zeros(&f, 60, 80).unwrap();
        m.grow_to(&f, 100).unwrap();
        let Media::Memory(v) = &m else { unreachable!() };
        let mut want = vec![7u8; 64];
        want[16..48].fill(0);
        want.resize(100, 0);
        want[60..64].fill(0);
        assert_eq!(v, &want);
    }
}
