//! [`ArchiveMut`] and [`Transaction`]: every write is one `Commit` record
//! (FORMAT-v6.md §6).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;

use super::super::types::*;
use super::super::v6::catalog::{Applied, Catalog};
use super::super::v6::codec::Blob;
use super::super::v6::fault::Faults;
use super::super::v6::ops::{
    AddSource, CarryRowOp, Op, PutDocument, SegmentOp, WalRowOp, BOUND_CALLER_ROWS, BOUND_STREAM,
};
use super::super::v6::writer::LogWriter;
use super::super::{SegmentMeta, WalRow};
use super::{
    corrupt, format_of, mint_uuid, read_ref, run_rows, sniff, source_id_u32, stream_of, Archive,
    State,
};
use crate::error::{Error, Result};

/// The write handle: an [`Archive`] that can also write.
///
/// `Deref<Target = Archive>`, so every reader on `Archive` is available here
/// and a `&ArchiveMut` coerces to `&Archive` at any read entry point. The
/// mutators live only here.
///
/// A handle holds the writer lock on the file for its life (FORMAT-v6.md
/// §8.1): a second writing handle, in this process or another, is refused
/// with [`Error::InUse`] and writes nothing. Readers take no lock, so an
/// [`Archive`] opened on the file beside this handle is not refused and
/// does not refuse it.
///
/// Every write method, and every [`transaction`](Self::transaction), is one
/// `Commit` record followed by a sync (§7). Dropping the handle writes an
/// `Index` and a `Closed` record (§4.4); only `Closed` when the log already
/// ends with an `Index`, and nothing when the handle opened a file ending
/// in `Closed` and added no record.
///
/// Dropping the handle of a file first rebases it (§10.6) when every
/// source is complete, punched bytes are at least a quarter of the file's
/// size, and live bytes are at most 256 MiB. The rebase replaces the file
/// at the path with a new inode. Its copy checks a 5 s deadline before its
/// first commit and then at least once per 64 MiB of blobs, writing the
/// copy back to the device before each of those later checks, and is
/// abandoned past it. The commits after the last check, and the index,
/// syncs, rename and directory sync after the copy, do not check the
/// deadline, so the drop has no hard time bound.
pub struct ArchiveMut {
    pub(super) db: Archive,
    /// The budget and size limit of the rebase at close (FORMAT-v6.md §10.6).
    pub(super) close_limits: super::space::CloseLimits,
    /// The thresholds of the rebase while writing, and when it may next
    /// run (FORMAT-v6.md §10.6).
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(super) writing_rebase: super::space::WritingRebase,
    /// Committed records. See [`ArchiveMut::commits`].
    #[cfg(any(test, feature = "test-support"))]
    commits: std::cell::Cell<u64>,
}

impl std::ops::Deref for ArchiveMut {
    type Target = Archive;
    fn deref(&self) -> &Archive {
        &self.db
    }
}

impl std::fmt::Debug for ArchiveMut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveMut").field("db", &self.db).finish()
    }
}

impl Drop for ArchiveMut {
    /// Close cleanly (FORMAT-v6.md §4.4): an `Index`, then `Closed` (no
    /// `Index` when the log already ends with one, as after
    /// [`rebase`](Self::rebase) with nothing added since; neither when the
    /// handle opened a file ending in `Closed` and added no record), then a
    /// full sync, after the rebase at close when its
    /// conditions hold (§10.6). A failure here is not reported; the
    /// archive's log is whole without them.
    ///
    /// `drop` has no hard time bound. The rebase at close runs only for an
    /// archive with at most 256 MiB of live bytes, and checks its 5 s
    /// deadline before the first commit of its copy and then at least once
    /// per 64 MiB of blobs. The index, full sync, rename and directory sync
    /// after the copy, and the close's own `Index`, `Closed` and full sync,
    /// do not check the deadline: `drop` returns when those calls return.
    fn drop(&mut self) {
        self.close_with_rebase();
    }
}

fn layout_choice(layout: Layout) -> super::super::v6::writer::LayoutChoice {
    use super::super::v6::writer::LayoutChoice;
    match layout {
        Layout::Linear => LayoutChoice::Linear,
        Layout::Regions { region_bytes } => LayoutChoice::Regions(region_bytes),
    }
}

/// The layout [`ArchiveMut::create`] and [`ArchiveMut::open`] write: the
/// linear layout, or, with the `test-support` feature and
/// `DENDRO_TEST_LAYOUT=regions` in the environment when it is first asked,
/// the regions layout at its default size (`regions:<MiB>` for another),
/// so that a test binary runs whole on region files.
fn default_layout() -> Layout {
    #[cfg(feature = "test-support")]
    {
        static LAYOUT: std::sync::OnceLock<Layout> = std::sync::OnceLock::new();
        *LAYOUT.get_or_init(|| {
            let v = std::env::var("DENDRO_TEST_LAYOUT").unwrap_or_default();
            match v.split_once(':') {
                _ if v.is_empty() || v == "linear" => Layout::Linear,
                _ if v == "regions" => Layout::regions(),
                Some(("regions", mib)) => Layout::Regions {
                    region_bytes: mib.parse::<u64>().expect("regions:<MiB>") << 20,
                },
                _ => panic!("DENDRO_TEST_LAYOUT {v}: linear, regions or regions:<MiB>"),
            }
        })
    }
    #[cfg(not(feature = "test-support"))]
    Layout::Linear
}

fn no_source(source_id: i64) -> Error {
    Error::Message(format!("no source with id {source_id}"))
}

impl ArchiveMut {
    fn wrap(mut w: LogWriter) -> ArchiveMut {
        w.mark_synced_commits();
        w.space_stats_from_env();
        let what = w.path().display().to_string();
        ArchiveMut {
            db: Archive::from_state(what, State::Writer(Box::new(w))),
            close_limits: Default::default(),
            writing_rebase: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            commits: std::cell::Cell::new(0),
        }
    }

    /// Create a new archive at `path` (FORMAT-v6.md §9): the header and an
    /// empty index are written to a temporary file in the same directory
    /// under the writer lock, synced, and renamed to `path` without
    /// replacing. A file at `path` is [`Error::AlreadyExists`].
    pub fn create(path: &Path) -> Result<Self> {
        Self::create_with(path, Faults::none())
    }

    pub(crate) fn create_with(path: &Path, faults: Faults) -> Result<Self> {
        Ok(Self::wrap(LogWriter::create_as(
            path,
            faults,
            layout_choice(default_layout()),
        )?))
    }

    /// [`create`](Self::create) in `layout`. **Unstable**: see [`Layout`].
    /// The regions layout (FORMAT-v6-regions §R6.1) writes the header,
    /// region 0's header and its `Index`, syncs and renames.
    pub fn create_with_layout(path: &Path, layout: Layout) -> Result<Self> {
        Ok(Self::wrap(LogWriter::create_as(
            path,
            Faults::none(),
            layout_choice(layout),
        )?))
    }

    /// [`create_with_layout`](Self::create_with_layout) with the writer's
    /// filesystem calls passing through `faults`.
    #[cfg(test)]
    pub(crate) fn create_with_layout_faults(
        path: &Path,
        layout: Layout,
        faults: Faults,
    ) -> Result<Self> {
        Ok(Self::wrap(LogWriter::create_as(
            path,
            faults,
            layout_choice(layout),
        )?))
    }

    /// The writer's `settle`: a region change owed is made now.
    #[cfg(test)]
    pub(crate) fn settle_for_test(&mut self) -> Result<()> {
        match &mut *self.db.state.borrow_mut() {
            State::Writer(w) => w.settle(),
            State::Reader { .. } => unreachable!(),
        }
    }

    /// Run `f` on the writer.
    #[cfg(all(any(test, feature = "test-support"), feature = "write"))]
    pub(crate) fn with_log_writer<T>(
        &self,
        f: impl FnOnce(&mut crate::archive::v6::writer::LogWriter) -> T,
    ) -> T {
        match &mut *self.db.state.borrow_mut() {
            State::Writer(w) => f(w),
            State::Reader { .. } => unreachable!(),
        }
    }

    /// The simulation's checks of a region writer's state
    /// (`LogWriter::region_check_for_sim`): each left head region's `seq`
    /// and `end` as the newest `Index` records them; nothing for a linear
    /// file.
    #[cfg(all(any(test, feature = "test-support"), feature = "write"))]
    pub(crate) fn region_check_for_sim(&self) -> std::result::Result<Vec<(u64, u64)>, String> {
        match &*self.db.state.borrow() {
            State::Writer(w) => w.region_check_for_sim(),
            State::Reader { .. } => unreachable!(),
        }
    }

    /// [`open`](Self::open) for a writer of `layout`. **Unstable**: see
    /// [`Layout`]. A file of the other layout is refused with
    /// [`Error::UnsupportedFeature`]. A v4 or v5 file is converted in place
    /// as [`open`](Self::open) converts one, to `layout`: for
    /// [`Layout::Regions`], a region file of its `region_bytes`, written
    /// densely (FORMAT-v6-regions §R9); without `read-v5` it is
    /// [`Error::ReadV5Disabled`]. A v4 or v5 file with a blob that does not
    /// fit one region beside its `Index`, such as a 9 MiB segment at the
    /// default 8 MiB regions, is refused and left as it was; a larger
    /// `region_bytes` converts it. For [`Layout::Regions`], a failed
    /// read of the newest `Index` during the open fails the open with
    /// [`Error::Io`]; nothing is written to the file and the lock is
    /// released.
    pub fn open_with_layout(path: &Path, layout: Layout) -> Result<Self> {
        Self::open_with_as(path, Faults::none(), layout)
    }

    /// Create an archive that lives only in memory (FORMAT-v6.md §11.2): a
    /// writer over a growable buffer, with no lock and no sync. For a
    /// consumer with no filesystem to write to, such as a browser assembling
    /// a report archive. [`serialize`](Archive::serialize) returns its bytes.
    pub fn create_in_memory() -> Result<Self> {
        Ok(Self::wrap(LogWriter::create_in_memory(
            "<memory>",
            Faults::none(),
        )?))
    }

    /// Open an existing archive to write to it (FORMAT-v6.md §8.1): take
    /// the writer lock, check the locked file is the one at the path, find
    /// the end of the log, and truncate a torn tail left by a writer that
    /// was killed. A held lock is [`Error::InUse`], and nothing is written.
    ///
    /// A v4 or v5 archive is converted in place, with the `read-v5`
    /// feature (FORMAT-v6.md §14.3): the v6 copy is written beside it,
    /// compared with it, and renamed over its symlink-resolved path, so the
    /// writes land at the path the caller named. dendro 0.8 and earlier
    /// cannot open the file afterwards. Refused, writing nothing, when the
    /// file or its filesystem is read-only ([`Error::ReadOnly`]), when
    /// another name links to it ([`Error::HardLinked`]), and while another
    /// writer or reader holds it ([`Error::InUse`]);
    /// [`rewrite::copy_forward`](crate::rewrite::copy_forward) to a writable
    /// destination converts such a file. A file owned by another user or
    /// group is converted only when the process may give the copy that
    /// owner; otherwise the conversion fails with [`Error::Io`] and the file
    /// is left as it was. Without `read-v5`, a v4 or v5 file is
    /// [`Error::ReadV5Disabled`].
    ///
    /// The writer lock is an `flock`, which a child process forked while a
    /// handle holds it shares until the child execs or exits. So a program
    /// that spawns processes can see a transient [`Error::InUse`] when it
    /// reopens an archive it has just dropped (FORMAT-v6.md §8.1).
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, Faults::none())
    }

    pub(crate) fn open_with(path: &Path, faults: Faults) -> Result<Self> {
        Self::open_with_as(path, faults, default_layout())
    }

    /// [`open_with_layout`](Self::open_with_layout) with the filesystem
    /// calls passing through `faults`.
    #[cfg(test)]
    pub(crate) fn open_with_layout_faults(
        path: &Path,
        layout: Layout,
        faults: Faults,
    ) -> Result<Self> {
        Self::open_with_as(path, faults, layout)
    }

    fn open_with_as(path: &Path, faults: Faults, layout: Layout) -> Result<Self> {
        let format = format_of(sniff(path)?)?;
        #[cfg(feature = "read-v5")]
        if let super::Format::Older(v) = format {
            super::super::convert::hooks::reach(
                super::super::convert::hooks::Point::AfterSniff,
                path,
            );
            if let Some(w) =
                super::super::convert::in_place(path, v, faults.clone(), layout_choice(layout))?
            {
                return Ok(Self::wrap(w));
            }
        }
        let _ = format;
        #[cfg(feature = "read-v5")]
        super::super::convert::hooks::reach(
            super::super::convert::hooks::Point::AfterV6Sniff,
            path,
        );
        let writer = {
            let counted = super::super::registry::enter(path)?;
            LogWriter::open_counted(path, faults, &counted, layout_choice(layout))
        }
        .map_err(|e| match e {
            // The file or the filesystem refuses writes: a reader opens it.
            // Only the open of the file itself says so; the same kinds from
            // the open's later calls (the directory sync, resolving the
            // path) are returned as they are.
            Error::Io {
                ref source,
                ref doing,
                ..
            } if doing == "open"
                && matches!(
                    source.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                Error::ReadOnly(crate::error::ReadOnly::Media)
            }
            other => other,
        })?;
        Ok(Self::wrap(writer))
    }

    /// [`create`](Self::create), with the writer's filesystem calls passing
    /// through `faults`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_with_faults(path: &Path, faults: &super::Faults) -> Result<Self> {
        Self::create_with(path, faults.0.clone())
    }

    /// [`open`](Self::open), with the writer's filesystem calls passing
    /// through `faults`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_with_faults(path: &Path, faults: &super::Faults) -> Result<Self> {
        Self::open_with(path, faults.0.clone())
    }

    /// [`create_with_layout`](Self::create_with_layout), with the
    /// writer's filesystem calls passing through `faults`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_with_layout_and_faults(
        path: &Path,
        layout: Layout,
        faults: &super::Faults,
    ) -> Result<Self> {
        Ok(Self::wrap(LogWriter::create_as(
            path,
            faults.0.clone(),
            layout_choice(layout),
        )?))
    }

    /// [`open_with_layout`](Self::open_with_layout), with the writer's
    /// filesystem calls, and those of a conversion in place, passing
    /// through `faults`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_with_layout_and_faults(
        path: &Path,
        layout: Layout,
        faults: &super::Faults,
    ) -> Result<Self> {
        Self::open_with_as(path, faults.0.clone(), layout)
    }

    /// The writer thread's open: the same as [`open`](Self::open).
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn open_for_write(path: &Path) -> Result<Self> {
        Self::open(path)
    }

    /// Set the rebase at close's deadline and the most live bytes it
    /// copies (FORMAT-v6.md §10.6), in place of 5 s and 256 MiB.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_rebase_at_close_limits(&mut self, budget: std::time::Duration, max_live: u64) {
        self.close_limits = super::space::CloseLimits { budget, max_live };
    }

    /// The simulated file this handle writes, when it writes one.
    #[cfg(any(test, feature = "test-support"))]
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn sim_file(&self) -> Option<crate::archive::v6::sim::fs::SimFile> {
        let state = self.db.state.borrow();
        let State::Writer(w) = &*state else {
            return None;
        };
        match w.file_clone()? {
            crate::archive::v6::sys::Handle::Sim(s) => Some(s),
            crate::archive::v6::sys::Handle::Os(_) => None,
        }
    }

    /// Make the next [`sync_if_due`](Self::sync_if_due) run its full sync.
    #[cfg(test)]
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn make_full_sync_due(&mut self) {
        if let State::Writer(w) = &mut *self.db.state.borrow_mut() {
            w.make_full_sync_due();
        }
    }

    /// Set the floor of the writer's carry test (FORMAT-v6.md §10.4).
    #[cfg(test)]
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn set_carry_floor(&mut self, floor: u64) {
        if let State::Writer(w) = &mut *self.db.state.borrow_mut() {
            w.set_carry_floor(floor);
        }
    }

    /// How many `Commit` records this handle has written.
    #[cfg(any(test, feature = "test-support"))]
    pub fn commits(&self) -> u64 {
        self.commits.get()
    }

    /// Write `ops` as one `Commit` record (FORMAT-v6.md §3): checked against
    /// the catalog first, so a refused operation writes nothing.
    ///
    /// An empty `ops` writes no `Commit` record (an empty `Commit` is a
    /// sync marker, FORMAT-v6.md §2.4). It does the cleanup of an earlier
    /// failed write when that is owed, as
    /// [`transaction`](Self::transaction) describes: in a linear file it
    /// truncates the failed write's bytes, or overwrites them with zeros
    /// when the truncate fails; in a region file it changes region, which
    /// writes an `Index`. It returns an error only when the cleanup fails.
    /// With no cleanup owed it writes nothing.
    pub(crate) fn commit_ops<B: AsRef<[u8]>>(&mut self, ops: &[Op<B>]) -> Result<()> {
        let mut state = self.db.state.borrow_mut();
        let State::Writer(w) = &mut *state else {
            unreachable!("an ArchiveMut holds a writer");
        };
        if ops.is_empty() {
            return w.settle();
        }
        w.commit(ops).map_err(|e| match e {
            Error::Message(m) => Error::Message(format!("{}: {m}", self.db.what)),
            other => other,
        })?;
        #[cfg(any(test, feature = "test-support"))]
        self.commits.set(self.commits.get() + 1);
        Ok(())
    }

    /// A full sync when one is due (FORMAT-v6.md §7). Whatever drives an
    /// idle writer calls this at least every `DURABLE_INTERVAL`.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn sync_if_due(&mut self) -> Result<()> {
        match &mut *self.db.state.borrow_mut() {
            State::Writer(w) => w.sync_if_due(),
            State::Reader { .. } => Ok(()),
        }
    }

    /// Run `f` as one commit: each operation a call in the closure stages is
    /// checked against the catalog as it is staged, and the staged
    /// operations are written as one `Commit` record when `f` returns `Ok`.
    /// Nothing is written when `f` returns `Err`.
    ///
    /// A call that returns `Err` stages nothing: the staged catalog and
    /// operations are as they were before the call, so the calls after it
    /// in `f` see the archive as if it had not been made. If `f` ignores the
    /// error and returns `Ok`, what the other calls staged is written; to
    /// write nothing after a call fails, return its error from `f`. When
    /// nothing is staged, no `Commit` record is written.
    ///
    /// If an earlier write failed (a commit, or a record written after one)
    /// and its cleanup is still owed, the call does the cleanup after `f`
    /// returns `Ok` and before it writes what is staged, also when nothing
    /// is staged. In a linear file the cleanup truncates the failed write's
    /// bytes, or overwrites them with zeros when the truncate fails. In a
    /// region file it is a change of region, which writes an `Index`. If
    /// the cleanup fails, the call returns that error, writes nothing
    /// staged and discards `f`'s result.
    pub fn transaction<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = Transaction::new(&self.db);
        let out = f(&tx)?;
        let ops = tx.finish()?;
        self.commit_ops(&ops)?;
        Ok(out)
    }

    /// [`transaction`](Self::transaction), with the handle's reader for the
    /// closure: for writes that read the file to build the commit.
    pub(crate) fn transaction_reading<T>(
        &mut self,
        f: impl FnOnce(&Transaction<'_>, &Archive) -> Result<T>,
    ) -> Result<T> {
        let tx = Transaction::new(&self.db);
        let out = f(&tx, &self.db)?;
        let ops = tx.finish()?;
        self.commit_ops(&ops)?;
        Ok(out)
    }

    /// The same as [`transaction`](Self::transaction): one commit record. A
    /// writing handle holds the file's lock for its life, so there is no
    /// lock to take earlier.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn transaction_immediate<T>(
        &mut self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.transaction(f)
    }

    /// Start a source, returning its id.
    pub fn insert_source(&mut self, meta: &SourceMeta) -> Result<i64> {
        self.transaction(|tx| tx.insert_source(meta))
    }

    /// Start a source that already has an identity, committing on its own.
    /// See [`Transaction::insert_source_with_uuid`].
    pub fn insert_source_with_uuid(
        &mut self,
        meta: &SourceMeta,
        uuid: Option<&str>,
    ) -> Result<i64> {
        self.transaction(|tx| tx.insert_source_with_uuid(meta, uuid))
    }

    /// Insert one sealed segment's bytes and catalog facts, committing on
    /// its own. The segment must follow the one before it by `seq` in time
    /// and end before the one after it (FORMAT-v6.md §5.2).
    pub fn insert_segment(
        &mut self,
        source_id: i64,
        stream: &str,
        seq: u64,
        meta: &SegmentMeta,
        bytes: &[u8],
    ) -> Result<()> {
        self.transaction(|tx| tx.insert_segment(source_id, stream, seq, meta, bytes))
    }

    /// [`insert_segment`](Self::insert_segment), carrying the caller's index
    /// over the segment; see
    /// [`Segment::index`](crate::segment::Segment::index).
    pub fn insert_segment_with_index(
        &mut self,
        source_id: i64,
        stream: &str,
        seq: u64,
        meta: &SegmentMeta,
        bytes: &[u8],
        caller_index: Option<&[u8]>,
    ) -> Result<()> {
        self.transaction(|tx| {
            tx.insert_segment_with_index(source_id, stream, seq, meta, bytes, caller_index)
        })
    }

    /// Replace the caller index of an existing segment, leaving the
    /// segment's bytes as they are. `None` removes the index. Returns
    /// `false`, writing nothing, when there is no segment at `(source_id,
    /// stream, seq)`.
    pub fn replace_segment_index(
        &mut self,
        source_id: i64,
        stream: &str,
        seq: u64,
        index: Option<&[u8]>,
    ) -> Result<bool> {
        self.transaction(|tx| tx.replace_segment_index(source_id, stream, seq, index))
    }

    /// Insert one tick's rows, one commit. A row at or below its stream's
    /// newest row, sealed or live, is refused with [`Error::OutOfOrder`]
    /// and nothing is written; see [`Transaction::insert_wal_rows`].
    pub fn insert_wal_rows(&mut self, source_id: i64, rows: &[WalRow]) -> Result<()> {
        self.transaction(|tx| tx.insert_wal_rows(source_id, rows))
    }

    /// One tick's rows for several sources, in one commit: atomic across
    /// sources (FORMAT-v6.md §6, the tick). The rows are checked against
    /// each stream's newest row before the commit, as in
    /// [`Transaction::insert_wal_rows`], so two entries for one source may
    /// hold a stream's rows in any order.
    pub fn insert_wal_rows_batch(&mut self, ticks: &[(i64, Vec<WalRow>)]) -> Result<()> {
        self.transaction(|tx| {
            for (source_id, rows) in ticks {
                tx.insert_wal_rows(*source_id, rows)?;
            }
            Ok(())
        })
    }

    /// Retire the live rows of `(source_id, stream)` at or below `upto_ts`,
    /// in a commit of its own, and return how many there were. A prune past
    /// the stream's watermark records the stream's newest row as its bound
    /// first (FORMAT.md §3.7). The record is a `RetireRows` through the
    /// smaller of `upto_ts` and the stream's newest row (FORMAT-v6.md §5.1),
    /// so a row the writer later accepts above the newest row is live.
    pub fn prune_wal(&mut self, source_id: i64, stream: &str, upto_ts: i64) -> Result<usize> {
        self.transaction(|tx| tx.prune_wal(source_id, stream, upto_ts))
    }

    /// **Retention.** Drop every segment that lies wholly before
    /// `cutoff_ts`, the caller rows before it, and the clock observations
    /// before it, in one commit.
    ///
    /// Live rows (FORMAT.md §3.3) are kept whatever their timestamp, and
    /// counted in [`Evicted::kept_live_rows`]. To delete them, call
    /// [`discard_live_rows`](Self::discard_live_rows).
    ///
    /// A segment goes only when its newest row is out of the window
    /// (`last_ts < cutoff_ts`), so a straddling segment is kept whole.
    /// Retention does not lower a stream's floor (FORMAT-v6.md §5.1), so the
    /// rows a dropped segment covered do not become live again.
    pub fn evict_before(&mut self, source_id: i64, cutoff_ts: i64) -> Result<Evicted> {
        self.transaction_reading(|tx, db| tx.evict(db, source_id, cutoff_ts, None, None))
    }

    /// [`evict_before`](Self::evict_before), cutting each name's caller rows
    /// where `floor` says rather than at the cutoff. See [`CallerRowFloor`].
    pub fn evict_before_with_floor(
        &mut self,
        source_id: i64,
        cutoff_ts: i64,
        floor: CallerRowFloor<'_>,
    ) -> Result<Evicted> {
        self.transaction_reading(|tx, db| tx.evict(db, source_id, cutoff_ts, None, Some(floor)))
    }

    /// [`evict_before`](Self::evict_before), restricted to the streams and
    /// caller-row names `evict` accepts.
    ///
    /// **`evict` selects what is REMOVED.** This is the opposite polarity
    /// from [`CopySpec::keep_streams`](crate::rewrite::CopySpec).
    pub fn evict_streams_before(
        &mut self,
        source_id: i64,
        cutoff_ts: i64,
        evict: &dyn Fn(&str) -> bool,
    ) -> Result<Evicted> {
        self.transaction_reading(|tx, db| tx.evict(db, source_id, cutoff_ts, Some(evict), None))
    }

    /// [`evict_streams_before`](Self::evict_streams_before) with a
    /// [`CallerRowFloor`]. `floor` is asked only for the names `evict`
    /// accepts.
    pub fn evict_streams_before_with_floor(
        &mut self,
        source_id: i64,
        cutoff_ts: i64,
        evict: &dyn Fn(&str) -> bool,
        floor: CallerRowFloor<'_>,
    ) -> Result<Evicted> {
        self.transaction_reading(|tx, db| {
            tx.evict(db, source_id, cutoff_ts, Some(evict), Some(floor))
        })
    }

    /// Retire the live rows (FORMAT.md §3.3) of `source_id`'s streams that
    /// `discard` accepts, keeping their segments, caller rows and the
    /// source's clock offsets. Returns the number of rows retired. One
    /// commit, or none when `discard` accepts no stream. With no commit to
    /// write, it still does the cleanup of an earlier failed write when
    /// that is owed, as [`transaction`](Self::transaction) does, and
    /// returns an error only when the cleanup fails.
    ///
    /// Each stream's newest row is recorded as its bound first (FORMAT.md
    /// §3.7), so a writer on this file drops a later row at or below it.
    pub fn discard_live_rows(
        &mut self,
        source_id: i64,
        discard: &dyn Fn(&str) -> bool,
    ) -> Result<usize> {
        let streams: Vec<String> = self
            .db
            .all_streams(source_id)?
            .into_iter()
            .filter(|s| discard(s))
            .collect();
        if streams.is_empty() {
            self.commit_ops::<&[u8]>(&[])?;
            return Ok(0);
        }
        self.transaction(|tx| {
            let mut n = 0;
            for s in &streams {
                n += tx.discard_live(source_id, s)?;
            }
            Ok(n)
        })
    }

    /// [`Transaction::insert_caller_rows`] as its own commit.
    pub fn insert_caller_rows(
        &mut self,
        source_id: i64,
        stream: &str,
        rows: &[CallerRow],
    ) -> Result<()> {
        self.transaction(|tx| tx.insert_caller_rows(source_id, stream, rows))
    }

    /// Mark a source cleanly finalized, outside any batch.
    pub fn mark_complete(&mut self, source_id: i64) -> Result<()> {
        self.transaction(|tx| tx.mark_complete(source_id))
    }

    /// Merge `patch` into a source's metadata: keys in the patch replace the
    /// stored value, every other key is kept.
    pub fn patch_source_metadata(
        &mut self,
        source_id: i64,
        patch: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.transaction(|tx| tx.patch_metadata(source_id, patch, &[]))
    }

    /// Replace one source's labels and metadata together. The keys this
    /// archive's writer maintains for the source,
    /// [`ENCODER`](crate::keys::ENCODER) and
    /// [`WRITER_SESSIONS`](crate::keys::WRITER_SESSIONS), keep their stored
    /// values where the source has them. Every other key is as given, so a
    /// key absent from `metadata` is removed.
    pub fn set_source_identity(
        &mut self,
        source_id: i64,
        labels: &BTreeMap<String, String>,
        metadata: &BTreeMap<String, String>,
    ) -> Result<()> {
        let stored = self.db.source_metadata(source_id)?;
        let mut metadata = metadata.clone();
        for key in [crate::keys::ENCODER, crate::keys::WRITER_SESSIONS] {
            if let Some(value) = stored.get(key) {
                metadata.insert(key.to_string(), value.clone());
            }
        }
        self.transaction(|tx| tx.set_source_identity(source_id, labels, &metadata))
    }

    /// Replace one source's metadata map.
    pub fn update_source_metadata(
        &mut self,
        source_id: i64,
        metadata: &BTreeMap<String, String>,
    ) -> Result<()> {
        let stored = self.db.source_metadata(source_id)?;
        let remove: Vec<String> = stored
            .keys()
            .filter(|k| !metadata.contains_key(*k))
            .cloned()
            .collect();
        self.transaction(|tx| tx.patch_metadata(source_id, metadata, &remove))
    }

    /// Replace one source's labels. The source keeps its `uuid`.
    pub fn update_source_labels(
        &mut self,
        source_id: i64,
        labels: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.transaction(|tx| {
            let id = tx.source(source_id)?;
            tx.push(Op::SetLabels {
                source_id: id,
                labels: labels.clone(),
            })
        })
    }
}

/// The writes that make up one commit, handed to
/// [`ArchiveMut::transaction`]'s closure. Everything here lands or nothing
/// does, and a call that returns `Err` stages none of its work.
///
/// Each write is checked against the archive as the commit has left it so
/// far, so an id `insert_source` returns can be used by the writes after it.
pub struct Transaction<'a> {
    staged: RefCell<Catalog>,
    ops: RefCell<Vec<Op<Vec<u8>>>>,
    /// What the calls inside [`atomic`](Self::atomic) changed, oldest
    /// first, for undoing a call that fails. Empty outside it.
    journal: RefCell<Vec<Step>>,
    /// How many [`atomic`](Self::atomic) calls are running.
    depth: Cell<u32>,
    /// The offset the record will be written at, which the staged catalog
    /// records as each row's record.
    record_at: u64,
    /// The handle the commit is for, to read what it holds.
    db: &'a Archive,
}

/// One change a call made to a [`Transaction`], holding what undoes it.
enum Step {
    /// An operation pushed onto `ops`, and what applying it changed in the
    /// staged catalog.
    Pushed(Applied),
    /// An operation [`push_reset`](Transaction::push_reset) took out of
    /// `ops`, and the index it goes back to.
    OpRemoved(usize, Op<Vec<u8>>),
    /// Rows `push_reset` took out of the `WalRows` at an index of `ops`,
    /// each with its index in that operation's rows, in ascending order.
    RowsRemoved(usize, Vec<(usize, WalRowOp<Vec<u8>>)>),
}

/// `op` with each byte string replaced by a blob of its length, for applying
/// to the staged catalog, whose blob positions are never read.
fn blobless(op: &Op<Vec<u8>>) -> Op<Blob> {
    let b = |v: &Vec<u8>| Blob {
        offset: 0,
        len: u32::try_from(v.len()).unwrap_or(u32::MAX),
        crc: 0,
    };
    match op {
        Op::AddSource(a) => Op::AddSource(a.clone()),
        Op::DefineStream {
            source_id,
            stream_id,
            name,
        } => Op::DefineStream {
            source_id: *source_id,
            stream_id: *stream_id,
            name: name.clone(),
        },
        Op::WalRows { source_id, rows } => Op::WalRows {
            source_id: *source_id,
            rows: rows
                .iter()
                .map(|r| WalRowOp {
                    stream_id: r.stream_id,
                    ts: r.ts,
                    wall_offset: r.wall_offset,
                    row: b(&r.row),
                })
                .collect(),
        },
        Op::CarryRows {
            source_id,
            stream_id,
            through_ts,
            rows,
        } => Op::CarryRows {
            source_id: *source_id,
            stream_id: *stream_id,
            through_ts: *through_ts,
            rows: rows
                .iter()
                .map(|r| CarryRowOp {
                    ts: r.ts,
                    wall_offset: r.wall_offset,
                    row: b(&r.row),
                })
                .collect(),
        },
        Op::Segment(s) => Op::Segment(SegmentOp {
            source_id: s.source_id,
            stream_id: s.stream_id,
            seq: s.seq,
            rows: s.rows,
            first_ts: s.first_ts,
            last_ts: s.last_ts,
            dropped_leading: s.dropped_leading,
            data: b(&s.data),
            index: s.index.as_ref().map(b),
        }),
        Op::SegmentIndex {
            source_id,
            stream_id,
            seq,
            index,
        } => Op::SegmentIndex {
            source_id: *source_id,
            stream_id: *stream_id,
            seq: *seq,
            index: index.as_ref().map(b),
        },
        Op::DropSegments {
            source_id,
            segments,
        } => Op::DropSegments {
            source_id: *source_id,
            segments: segments.clone(),
        },
        Op::RetireRows {
            source_id,
            stream_id,
            through_ts,
        } => Op::RetireRows {
            source_id: *source_id,
            stream_id: *stream_id,
            through_ts: *through_ts,
        },
        Op::CallerRows {
            source_id,
            name,
            rows,
        } => Op::CallerRows {
            source_id: *source_id,
            name: name.clone(),
            rows: rows.iter().map(|(t, v)| (*t, b(v))).collect(),
        },
        Op::DropCallerRows {
            source_id,
            name,
            below_ts,
        } => Op::DropCallerRows {
            source_id: *source_id,
            name: name.clone(),
            below_ts: *below_ts,
        },
        Op::ClockOffset {
            source_id,
            ts,
            offset_ns,
        } => Op::ClockOffset {
            source_id: *source_id,
            ts: *ts,
            offset_ns: *offset_ns,
        },
        Op::DropClockOffsets {
            source_id,
            below_ts,
        } => Op::DropClockOffsets {
            source_id: *source_id,
            below_ts: *below_ts,
        },
        Op::Bound {
            source_id,
            kind,
            name,
            ts,
        } => Op::Bound {
            source_id: *source_id,
            kind: *kind,
            name: name.clone(),
            ts: *ts,
        },
        Op::PatchMetadata {
            source_id,
            set,
            remove,
        } => Op::PatchMetadata {
            source_id: *source_id,
            set: set.clone(),
            remove: remove.clone(),
        },
        Op::SetLabels { source_id, labels } => Op::SetLabels {
            source_id: *source_id,
            labels: labels.clone(),
        },
        Op::SetIdentity {
            source_id,
            labels,
            metadata,
        } => Op::SetIdentity {
            source_id: *source_id,
            labels: labels.clone(),
            metadata: metadata.clone(),
        },
        Op::SetOrigin { source_id, origin } => Op::SetOrigin {
            source_id: *source_id,
            origin: origin.clone(),
        },
        Op::SetHeartbeatInterval {
            source_id,
            interval_ns,
        } => Op::SetHeartbeatInterval {
            source_id: *source_id,
            interval_ns: *interval_ns,
        },
        Op::Beat { beats } => Op::Beat {
            beats: beats.clone(),
        },
        Op::SetComplete {
            source_id,
            complete,
        } => Op::SetComplete {
            source_id: *source_id,
            complete: *complete,
        },
        Op::PutDocument(d) => Op::PutDocument(PutDocument {
            uuid: d.uuid.clone(),
            kind: d.kind.clone(),
            name: d.name.clone(),
            content: d.content.as_ref().map(|(s, v)| (s.clone(), b(v))),
            created_wall_ns: d.created_wall_ns,
            supersedes: d.supersedes.clone(),
        }),
        Op::ResetStream {
            source_id,
            stream_id,
            floor,
        } => Op::ResetStream {
            source_id: *source_id,
            stream_id: *stream_id,
            floor: *floor,
        },
        Op::MoveBlobs { moves } => Op::MoveBlobs {
            moves: moves.clone(),
        },
        Op::CarryCallerRows {
            source_id,
            name,
            through_ts,
            rows,
        } => Op::CarryCallerRows {
            source_id: *source_id,
            name: name.clone(),
            through_ts: *through_ts,
            rows: rows.iter().map(|(ts, r)| (*ts, b(r))).collect(),
        },
        Op::CarryDocument { uuid, body } => Op::CarryDocument {
            uuid: uuid.clone(),
            body: b(body),
        },
        Op::Unknown { code } => Op::Unknown { code: *code },
    }
}

impl<'a> Transaction<'a> {
    fn new(db: &'a Archive) -> Self {
        let state = db.state.borrow();
        let (catalog, record_at) = match &*state {
            State::Writer(w) => (w.catalog().clone(), w.end()),
            State::Reader { view, .. } => (view.catalog.clone(), view.end),
        };
        Transaction {
            staged: RefCell::new(catalog),
            ops: RefCell::new(Vec::new()),
            journal: RefCell::new(Vec::new()),
            depth: Cell::new(0),
            record_at,
            db,
        }
    }

    /// Check `op` against the catalog as the commit has left it, and add it.
    /// On `Err` the staged catalog and the operations are as they were.
    pub(crate) fn push(&self, op: Op<Vec<u8>>) -> Result<()> {
        let at = self.record_at;
        let applied = self
            .staged
            .borrow_mut()
            .try_commit(at, at, &[blobless(&op)])
            .map_err(|e| match e {
                Error::Message(m) => {
                    Error::Message(m.strip_prefix("operation 0: ").unwrap_or(&m).to_string())
                }
                other => other,
            })?;
        self.ops.borrow_mut().push(op);
        self.record(Step::Pushed(applied));
        Ok(())
    }

    /// Keep `step` for undoing, inside [`atomic`](Self::atomic).
    fn record(&self, step: Step) {
        if self.depth.get() > 0 {
            self.journal.borrow_mut().push(step);
        }
    }

    /// Run `f`, a call that may change the staged catalog and the
    /// operations more than once, so that on `Err` both are as they were
    /// before it. Calls nest: an inner one that fails undoes only its own
    /// changes.
    ///
    /// Each change keeps only what undoes it (the catalog's
    /// [`try_commit`](Catalog::try_commit) log, or the operations
    /// `push_reset` took out), not a copy of the catalog or of the
    /// operations.
    pub(crate) fn atomic<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let mark = self.journal.borrow().len();
        self.depth.set(self.depth.get() + 1);
        let out = f();
        self.depth.set(self.depth.get() - 1);
        if out.is_err() {
            self.undo_to(mark);
        }
        if self.depth.get() == 0 {
            self.journal.borrow_mut().clear();
        }
        out
    }

    /// Undo the changes the journal holds after its first `mark`, newest
    /// first.
    fn undo_to(&self, mark: usize) {
        let steps = self.journal.borrow_mut().split_off(mark);
        let mut ops = self.ops.borrow_mut();
        let mut staged = self.staged.borrow_mut();
        for step in steps.into_iter().rev() {
            match step {
                Step::Pushed(applied) => {
                    ops.pop();
                    staged.revert(applied);
                }
                Step::OpRemoved(at, op) => ops.insert(at, op),
                Step::RowsRemoved(at, removed) => {
                    let Op::WalRows { rows, .. } = &mut ops[at] else {
                        unreachable!("rows were taken out of a WalRows");
                    };
                    for (i, r) in removed {
                        rows.insert(i, r);
                    }
                }
            }
        }
    }

    /// The operations staged so far.
    pub(crate) fn ops(&self) -> std::cell::Ref<'_, Vec<Op<Vec<u8>>>> {
        self.ops.borrow()
    }

    /// The handle the commit is for.
    pub(crate) fn db(&self) -> &'a Archive {
        self.db
    }

    /// The staged catalog, for reading.
    pub(crate) fn staged(&self) -> std::cell::Ref<'_, Catalog> {
        self.staged.borrow()
    }

    /// The id of an existing source, or an error naming it.
    pub(crate) fn source(&self, source_id: i64) -> Result<u32> {
        let id = source_id_u32(source_id)?;
        if self.staged.borrow().sources.contains_key(&id) {
            Ok(id)
        } else {
            Err(no_source(source_id))
        }
    }

    /// The id of `name` in source `id`, defining the stream first when the
    /// source has none by that name (FORMAT-v6.md §3.1).
    pub(crate) fn stream_id(&self, id: u32, name: &str) -> Result<u32> {
        let next = {
            let staged = self.staged.borrow();
            let source = staged
                .sources
                .get(&id)
                .ok_or_else(|| no_source(i64::from(id)))?;
            if let Some(s) = source.stream_id(name) {
                return Ok(s);
            }
            source
                .next_stream_id()
                .ok_or_else(|| Error::Message(format!("source {id} has no stream ids left")))?
        };
        self.push(Op::DefineStream {
            source_id: id,
            stream_id: next,
            name: name.to_string(),
        })?;
        Ok(next)
    }

    /// The id of `name` in source `id` when it exists.
    fn existing_stream(&self, id: u32, name: &str) -> Option<u32> {
        self.staged.borrow().sources.get(&id)?.stream_id(name)
    }

    /// The operations to write.
    fn finish(self) -> Result<Vec<Op<Vec<u8>>>> {
        Ok(self.ops.take())
    }

    /// After `delete_segment` dropped a segment of the stream: when the
    /// floor is now above the newest remaining segment, lower it to that
    /// segment's `last_ts` (FORMAT-v6.md §5.1) with a `ResetStream`, and a
    /// `CarryRows` of the stream's live rows, which the reset would
    /// otherwise retire.
    ///
    /// A record may hold no row of a stream before that stream's
    /// `ResetStream` (§6). Rows this commit already added to the stream are
    /// live in the staged catalog, so the carry holds them, and they are
    /// taken out of the earlier operations, with any earlier reset and
    /// carry of the stream. Rows added after this go after the reset.
    fn lower_floor(&self, sid: u32, stid: u32) -> Result<()> {
        let (newest, floor, live) = {
            let staged = self.staged.borrow();
            let Some(st) = staged.sources.get(&sid).and_then(|s| s.streams.get(&stid)) else {
                return Ok(());
            };
            (
                st.segments.values().map(|g| g.last_ts).max(),
                st.wal_floor,
                st.live
                    .iter()
                    .map(|(&ts, r)| (ts, r.wall_offset, r.record))
                    .collect::<Vec<_>>(),
            )
        };
        let lower = match (floor, newest) {
            (Some(f), Some(n)) => f > n,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if !lower {
            return Ok(());
        }
        let mut rows = Vec::with_capacity(live.len());
        for (ts, wall_offset, record) in live {
            rows.push(CarryRowOp {
                ts,
                wall_offset,
                row: self.row_bytes(self.db, sid, stid, ts, record)?,
            });
        }
        self.push_reset(sid, stid, newest)?;
        if let Some(through) = rows.iter().map(|r| r.ts).max() {
            self.push(Op::CarryRows {
                source_id: sid,
                stream_id: stid,
                through_ts: through,
                rows,
            })?;
        }
        Ok(())
    }

    /// Push a `ResetStream` of the stream to `floor`. A record may hold no
    /// row of a stream before that stream's `ResetStream` (§6), and the
    /// reset retires every live row of the stream, so the rows this commit
    /// added to the stream earlier, and any earlier reset and carry of it,
    /// are taken out of the operations first. A caller that keeps some of
    /// those rows carries them after this.
    ///
    /// Inside [`atomic`](Self::atomic), what it takes out is kept for
    /// undoing.
    fn push_reset(&self, sid: u32, stid: u32, floor: Option<i64>) -> Result<()> {
        {
            let mut ops = self.ops.borrow_mut();
            let before = std::mem::take(&mut *ops);
            for op in before {
                match op {
                    Op::WalRows { source_id, rows }
                        if source_id == sid && rows.iter().any(|r| r.stream_id == stid) =>
                    {
                        if rows.iter().all(|r| r.stream_id == stid) {
                            self.record(Step::OpRemoved(
                                ops.len(),
                                Op::WalRows { source_id, rows },
                            ));
                            continue;
                        }
                        let mut kept = Vec::with_capacity(rows.len());
                        let mut removed = Vec::new();
                        for (i, r) in rows.into_iter().enumerate() {
                            if r.stream_id == stid {
                                removed.push((i, r));
                            } else {
                                kept.push(r);
                            }
                        }
                        self.record(Step::RowsRemoved(ops.len(), removed));
                        ops.push(Op::WalRows {
                            source_id,
                            rows: kept,
                        });
                    }
                    Op::CarryRows {
                        source_id,
                        stream_id,
                        ..
                    }
                    | Op::ResetStream {
                        source_id,
                        stream_id,
                        ..
                    } if (source_id, stream_id) == (sid, stid) => {
                        self.record(Step::OpRemoved(ops.len(), op));
                    }
                    op => ops.push(op),
                }
            }
        }
        self.push(Op::ResetStream {
            source_id: sid,
            stream_id: stid,
            floor,
        })
    }

    /// The bytes of a live row: from this commit's operations when it was
    /// added here, else from the file.
    fn row_bytes(
        &self,
        db: &Archive,
        sid: u32,
        stid: u32,
        ts: i64,
        record: u64,
    ) -> Result<Vec<u8>> {
        if record == self.record_at {
            for op in self.ops.borrow().iter().rev() {
                match op {
                    Op::WalRows { source_id, rows } if *source_id == sid => {
                        if let Some(r) = rows.iter().find(|r| r.stream_id == stid && r.ts == ts) {
                            return Ok(r.row.clone());
                        }
                    }
                    Op::CarryRows {
                        source_id,
                        stream_id,
                        rows,
                        ..
                    } if *source_id == sid && *stream_id == stid => {
                        if let Some(r) = rows.iter().find(|r| r.ts == ts) {
                            return Ok(r.row.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        let state = db.state.borrow();
        let r = state
            .catalog()
            .sources
            .get(&sid)
            .and_then(|s| s.streams.get(&stid))
            .and_then(|s| s.live.get(&ts))
            .map(|r| r.row)
            .ok_or_else(|| corrupt(&db.what, format!("live row {ts} of stream {stid} is gone")))?;
        match read_ref(&state.bytes(), r) {
            Ok(Ok(b)) => Ok(b),
            Ok(Err(_)) => Err(corrupt(
                &db.what,
                format!("a live row at offset {} does not match its CRC", r.offset),
            )),
            Err(e) => Err(super::read_failed(&db.what, e)),
        }
    }

    /// Start a source, returning its id. The source gets a fresh uuid.
    pub fn insert_source(&self, meta: &SourceMeta) -> Result<i64> {
        self.insert_source_with_uuid(meta, None)
    }

    /// Insert a source that already has an identity: a copy. `None` mints a
    /// fresh one. A uuid the archive holds is [`Error::DuplicateSource`].
    pub fn insert_source_with_uuid(&self, meta: &SourceMeta, uuid: Option<&str>) -> Result<i64> {
        let uuid = match uuid {
            Some(u) => u.to_string(),
            None => mint_uuid()?,
        };
        let id = self.staged.borrow().next_source_id;
        self.push(Op::AddSource(AddSource {
            source_id: id,
            uuid,
            origin: None,
            labels: meta.labels.clone(),
            metadata: meta.metadata.clone(),
            clock_anchor_wall_ns: meta.clock_anchor_wall_ns,
            complete: false,
            heartbeat: None,
            heartbeat_interval_ns: None,
        }))?;
        Ok(i64::from(id))
    }

    /// Insert one sealed segment's bytes and catalog facts. It must follow
    /// the one before it by `seq` in time and end before the one after it
    /// (FORMAT-v6.md §5.2). The stream's floor rises to its `last_ts`, so
    /// the live rows it covers are retired.
    pub fn insert_segment(
        &self,
        source_id: i64,
        stream: &str,
        seq: u64,
        meta: &SegmentMeta,
        bytes: &[u8],
    ) -> Result<()> {
        self.insert_segment_with_index(source_id, stream, seq, meta, bytes, None)
    }

    /// Insert a segment, with how many rows at or below its `last_ts` it
    /// does not hold (an encoder's dropped leading run, FORMAT-v6.md §3.2).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_segment_counted(
        &self,
        source_id: i64,
        stream: &str,
        seq: u64,
        meta: &SegmentMeta,
        bytes: &[u8],
        caller_index: Option<&[u8]>,
        dropped_leading: u64,
    ) -> Result<()> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let stream_id = self.stream_id(id, stream)?;
            self.push(Op::Segment(SegmentOp {
                source_id: id,
                stream_id,
                seq,
                rows: meta.rows,
                first_ts: meta.first_ts,
                last_ts: meta.last_ts,
                dropped_leading,
                data: bytes.to_vec(),
                index: caller_index.map(<[u8]>::to_vec),
            }))
            .map_err(|e| match e {
                Error::Message(m) => {
                    Error::Message(format!("failed to insert segment {stream}#{seq}: {m}"))
                }
                other => other,
            })
        })
    }

    /// Remove one sealed segment, recording the stream's newest row as its
    /// bound first (FORMAT.md §3.7).
    ///
    /// When the commit ends with the stream's newest segment gone and no
    /// segment in its place ending at the same row (a compaction puts one
    /// back), the stream's floor is lowered to the newest remaining
    /// segment's `last_ts` and its live rows carried (FORMAT-v6.md §5.1). A
    /// row a later commit inserts is live when it is above that `last_ts`
    /// and above the stream's newest live row. In this commit,
    /// [`insert_wal_rows`](Self::insert_wal_rows) still refuses a row at or
    /// below the newest row the stream held before the commit, the deleted
    /// segment's included: delete and insert in two commits (when the stream
    /// has no newer live row), or insert a replacement segment.
    pub fn delete_segment(&self, source_id: i64, stream: &str, seq: u64) -> Result<()> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let Some(stream_id) = self.existing_stream(id, stream) else {
                return Ok(());
            };
            let exists = self.staged.borrow().sources[&id].streams[&stream_id]
                .segments
                .contains_key(&seq);
            if !exists {
                return Ok(());
            }
            self.bound_newest(id, stream_id, None)?;
            self.push(Op::DropSegments {
                source_id: id,
                segments: vec![(stream_id, seq)],
            })?;
            self.lower_floor(id, stream_id)
        })
    }

    /// Record the stream's newest row, live or sealed, as its bound, when
    /// there is one and it is below `below` (or always, with no `below`).
    fn bound_newest(&self, id: u32, stream_id: u32, below: Option<i64>) -> Result<()> {
        let (name, newest) = {
            let staged = self.staged.borrow();
            let st = &staged.sources[&id].streams[&stream_id];
            let newest = st
                .live
                .keys()
                .next_back()
                .copied()
                .into_iter()
                .chain(st.segments.values().map(|g| g.last_ts))
                .max();
            (st.name.clone(), newest)
        };
        match newest {
            Some(ts) if below.is_none_or(|b| ts < b) => self.push(Op::Bound {
                source_id: id,
                kind: BOUND_STREAM,
                name,
                ts,
            }),
            _ => Ok(()),
        }
    }

    /// [`insert_segment`](Self::insert_segment), carrying the caller's index.
    pub fn insert_segment_with_index(
        &self,
        source_id: i64,
        stream: &str,
        seq: u64,
        meta: &SegmentMeta,
        bytes: &[u8],
        caller_index: Option<&[u8]>,
    ) -> Result<()> {
        self.insert_segment_counted(source_id, stream, seq, meta, bytes, caller_index, 0)
    }

    /// [`ArchiveMut::replace_segment_index`], in this commit.
    pub fn replace_segment_index(
        &self,
        source_id: i64,
        stream: &str,
        seq: u64,
        index: Option<&[u8]>,
    ) -> Result<bool> {
        let id = self.source(source_id)?;
        let Some(stream_id) = self.existing_stream(id, stream) else {
            return Ok(false);
        };
        let exists = self.staged.borrow().sources[&id].streams[&stream_id]
            .segments
            .contains_key(&seq);
        if !exists {
            return Ok(false);
        }
        self.push(Op::SegmentIndex {
            source_id: id,
            stream_id,
            seq,
            index: index.map(<[u8]>::to_vec),
        })?;
        Ok(true)
    }

    /// Retire `stream`'s live rows with `ts` above `above` and at or below
    /// `upto`, each bound absent for no bound, and return how many there
    /// were. Records nothing as a bound; a caller that removes the stream's
    /// newest rows records it itself.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn delete_wal_range(
        &self,
        source_id: i64,
        stream: &str,
        above: Option<i64>,
        upto: Option<i64>,
    ) -> Result<usize> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let Some(stream_id) = self.existing_stream(id, stream) else {
                return Ok(0);
            };
            let in_range = |ts: i64| above.is_none_or(|a| ts > a) && upto.is_none_or(|u| ts <= u);
            let (removed, through, below_kept, floor) = {
                let staged = self.staged.borrow();
                let st = &staged.sources[&id].streams[&stream_id];
                let removed: Vec<i64> = st.live.keys().copied().filter(|&t| in_range(t)).collect();
                let below_kept = st
                    .live
                    .keys()
                    .any(|&t| !in_range(t) && removed.first().is_some_and(|&r| t < r));
                (
                    removed.len(),
                    removed.last().copied(),
                    below_kept,
                    st.wal_floor,
                )
            };
            let Some(through) = through else {
                return Ok(0);
            };
            if !below_kept {
                self.push(Op::RetireRows {
                    source_id: id,
                    stream_id,
                    through_ts: through,
                })?;
                return Ok(removed);
            }
            // Rows below the range stay live: reset the stream at its floor and
            // carry every live row outside the range.
            self.reset_keeping(id, stream_id, floor, |ts| !in_range(ts))?;
            Ok(removed)
        })
    }

    /// Set a stream's floor to `floor`, which may lower it, and retire
    /// every live row of it, as a replicated `Sync` does (WIRE.md §4.7,
    /// FORMAT-v6.md §5.1). Nothing is written for a stream the source does
    /// not have.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn reset_stream(
        &self,
        source_id: i64,
        stream: &str,
        floor: Option<i64>,
    ) -> Result<()> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let Some(stream_id) = self.existing_stream(id, stream) else {
                return Ok(());
            };
            self.push_reset(id, stream_id, floor)
        })
    }

    /// A `ResetStream` of a stream to `floor`, then a `CarryRows` of its
    /// live rows that `keep` accepts.
    fn reset_keeping(
        &self,
        id: u32,
        stream_id: u32,
        floor: Option<i64>,
        keep: impl Fn(i64) -> bool,
    ) -> Result<()> {
        let kept: Vec<(i64, i64, super::super::v6::codec::Ref)> = {
            let staged = self.staged.borrow();
            staged.sources[&id].streams[&stream_id]
                .live
                .iter()
                .filter(|(&ts, _)| keep(ts))
                .map(|(&ts, r)| (ts, r.wall_offset, r.row))
                .collect()
        };
        if !kept.is_empty() {
            return Err(Error::NotYetOnV6 {
                feature: "retiring live rows above other live rows of the same stream".into(),
            });
        }
        self.push_reset(id, stream_id, floor)
    }

    /// Insert one tick's rows for one source.
    ///
    /// A row at or below its stream's newest row, sealed or live, as the
    /// archive held it before this commit, is refused with
    /// [`Error::OutOfOrder`], and none of `rows` is staged. A reader that
    /// tails a stream by timestamp, such as a replication publisher, has
    /// passed such a row and would never ship it as a live row. The
    /// comparison is with the archive before the commit, so a stream's rows
    /// may arrive in any order within one commit, across calls. In the same
    /// commit as a [`delete_segment`](Self::delete_segment), the newest row
    /// compared with is still the deleted segment's, when it was the newest.
    ///
    /// This is part of the rule a writer applies (FORMAT-v6.md §5.1): the
    /// stream's recorded bound (FORMAT.md §3.7) is not checked. A replicated
    /// copy's `Sync` (WIRE.md §4.7) records the newest row it deletes as the
    /// bound and then inserts the rows the publisher sends again, at or below
    /// it. The consequence: after `delete_segment` removes a stream's newest
    /// segment, a later commit can insert a live row above the remaining
    /// segments and the newest live row but at or below the deleted
    /// segment's `last_ts`, which a replication publisher has already passed
    /// and will not ship as a live row.
    ///
    /// A row above the newest row but at or below the stream's floor (after
    /// [`ArchiveMut::discard_live_rows`], [`ArchiveMut::prune_wal`] or
    /// [`ArchiveMut::evict_before`], for example), or at or below a segment
    /// staged earlier in this commit, is written and is not live (§5.1). A
    /// second live row at one `(stream, ts)` is refused (§5.2).
    pub fn insert_wal_rows(&self, source_id: i64, rows: &[WalRow]) -> Result<()> {
        self.atomic(|| {
            if rows.is_empty() {
                return Ok(());
            }
            let id = self.source(source_id)?;
            self.check_after_newest(source_id, id, rows)?;
            let mut ops = Vec::with_capacity(rows.len());
            for r in rows {
                ops.push(WalRowOp {
                    stream_id: self.stream_id(id, &r.stream)?,
                    ts: r.ts,
                    wall_offset: r.wall_offset,
                    row: r.row.clone(),
                });
            }
            self.push(Op::WalRows {
                source_id: id,
                rows: ops,
            })
            .map_err(|e| match e {
                Error::Message(m) => Error::Message(format!("failed to insert WAL rows: {m}")),
                other => other,
            })
        })
    }

    /// Refuse the first of `rows` at or below its stream's newest row,
    /// live or sealed, in the catalog the archive held before this commit.
    /// Stream ids are never reused, so a stream this commit defines has no
    /// entry there and no newest row.
    fn check_after_newest(&self, source_id: i64, id: u32, rows: &[WalRow]) -> Result<()> {
        let state = self.db.state.borrow();
        let before = match &*state {
            State::Writer(w) => w.catalog(),
            State::Reader { view, .. } => &view.catalog,
        };
        let Some(source) = before.sources.get(&id) else {
            return Ok(());
        };
        let mut newest: BTreeMap<u32, Option<i64>> = BTreeMap::new();
        for r in rows {
            let Some(stream_id) = self.existing_stream(id, &r.stream) else {
                continue;
            };
            let last = *newest.entry(stream_id).or_insert_with(|| {
                let st = source.streams.get(&stream_id)?;
                // Applying a segment refuses one that overlaps its
                // neighbours by `seq`, so the last by `seq` ends last. An
                // `Index` is not checked for this on load; `verify` reports
                // one that breaks it.
                let sealed = st.segments.values().next_back().map(|g| g.last_ts);
                st.live.keys().next_back().copied().max(sealed)
            });
            if let Some(n) = last.filter(|n| r.ts <= *n) {
                return Err(Error::OutOfOrder {
                    source_id,
                    stream: r.stream.clone(),
                    ts: r.ts,
                    newest: n,
                });
            }
        }
        Ok(())
    }

    /// Record that caller-row name `name` of `source_id` has held a row at
    /// `ts` (FORMAT.md §3.7). Keeps the larger of `ts` and any bound already
    /// recorded.
    pub fn record_caller_row_bound(&self, source_id: i64, name: &str, ts: i64) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::Bound {
            source_id: id,
            kind: BOUND_CALLER_ROWS,
            name: name.to_string(),
            ts,
        })
    }

    /// Record that `stream` of `source_id` has held a row at `ts`, so a
    /// writer on this file drops rows at or below it (FORMAT.md §3.7).
    /// Keeps the larger of `ts` and any bound already recorded.
    pub fn record_stream_bound(&self, source_id: i64, stream: &str, ts: i64) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::Bound {
            source_id: id,
            kind: BOUND_STREAM,
            name: stream.to_string(),
            ts,
        })
    }

    /// Add one `(ts, offset_ns)` clock observation for the source; ignored
    /// when one is held at `ts` (the first wins).
    pub fn insert_clock_offset(&self, source_id: i64, ts: i64, offset_ns: i64) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::ClockOffset {
            source_id: id,
            ts,
            offset_ns,
        })
    }

    /// Append rows to the caller's time-keyed store for `(source_id,
    /// stream)`, in the order given. See [`CallerRow`].
    pub fn insert_caller_rows(
        &self,
        source_id: i64,
        stream: &str,
        rows: &[CallerRow],
    ) -> Result<()> {
        let id = self.source(source_id)?;
        if rows.is_empty() {
            return Ok(());
        }
        self.push(Op::CallerRows {
            source_id: id,
            name: stream.to_string(),
            rows: rows.iter().map(|r| (r.ts, r.blob.clone())).collect(),
        })
    }

    /// The inverse of `mark_complete`, for a source a new writer session is
    /// about to append to. `Err` if there is no such source.
    pub fn mark_incomplete(&self, source_id: i64) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::SetComplete {
            source_id: id,
            complete: false,
        })
    }

    /// Mark the source cleanly finalized.
    pub fn mark_complete(&self, source_id: i64) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::SetComplete {
            source_id: id,
            complete: true,
        })
    }

    /// Replace a source's labels and metadata together, as given.
    pub fn set_source_identity(
        &self,
        source_id: i64,
        labels: &BTreeMap<String, String>,
        metadata: &BTreeMap<String, String>,
    ) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::SetIdentity {
            source_id: id,
            labels: labels.clone(),
            metadata: metadata.clone(),
        })
    }

    /// Set and remove metadata keys of a source.
    pub(crate) fn patch_metadata(
        &self,
        source_id: i64,
        set: &BTreeMap<String, String>,
        remove: &[String],
    ) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::PatchMetadata {
            source_id: id,
            set: set.clone(),
            remove: remove.to_vec(),
        })
    }

    /// Set a source's heartbeat and its interval, as a copy carries them.
    /// `None` leaves the value as it is: a v6 archive has no operation that
    /// clears either.
    pub fn set_heartbeat(
        &self,
        source_id: i64,
        heartbeat: Option<i64>,
        interval_ns: Option<i64>,
    ) -> Result<()> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            if let Some(interval_ns) = interval_ns {
                self.push(Op::SetHeartbeatInterval {
                    source_id: id,
                    interval_ns,
                })?;
            }
            if let Some(h) = heartbeat {
                let h = u64::try_from(h)
                    .map_err(|_| Error::Message(format!("heartbeat {h} is negative")))?;
                self.push(Op::Beat {
                    beats: vec![(id, h)],
                })?;
            }
            Ok(())
        })
    }

    /// Record that `source_id` is a copy of the source whose uuid is
    /// `origin` ([`SourceRow::origin`]).
    pub fn set_origin(&self, source_id: i64, origin: &str) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::SetOrigin {
            source_id: id,
            origin: origin.to_string(),
        })
    }

    /// Set the interval a writer bumps `source_id`'s heartbeat at, keeping
    /// the count it has.
    pub fn set_heartbeat_interval(&self, source_id: i64, interval_ns: i64) -> Result<()> {
        let id = self.source(source_id)?;
        self.push(Op::SetHeartbeatInterval {
            source_id: id,
            interval_ns,
        })
    }

    /// Bump the heartbeat of each source in `source_ids`. A source whose
    /// heartbeat is unset starts from 1.
    pub fn beat(&self, source_ids: &[i64]) -> Result<()> {
        if source_ids.is_empty() {
            return Ok(());
        }
        let mut beats = Vec::with_capacity(source_ids.len());
        for &s in source_ids {
            let id = self.source(s)?;
            let next = self.staged.borrow().sources[&id]
                .heartbeat
                .unwrap_or(0)
                .saturating_add(1);
            beats.push((id, next));
        }
        self.push(Op::Beat { beats })
    }

    /// [`ArchiveMut::prune_wal`], in this commit.
    pub(crate) fn prune_wal(&self, source_id: i64, stream: &str, upto_ts: i64) -> Result<usize> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let Some(stream_id) = self.existing_stream(id, stream) else {
                return Ok(0);
            };
            let (count, newest, watermark) = {
                let staged = self.staged.borrow();
                let st = &staged.sources[&id].streams[&stream_id];
                let newest = st
                    .live
                    .keys()
                    .next_back()
                    .copied()
                    .into_iter()
                    .chain(st.segments.values().map(|g| g.last_ts))
                    .max();
                (
                    st.live.range(..=upto_ts).count(),
                    newest,
                    st.segments.values().map(|g| g.last_ts).max(),
                )
            };
            if watermark.is_none_or(|w| upto_ts > w) {
                self.bound_newest(id, stream_id, None)?;
            }
            if count > 0 {
                let through = newest.map_or(upto_ts, |n| n.min(upto_ts));
                self.push(Op::RetireRows {
                    source_id: id,
                    stream_id,
                    through_ts: through,
                })?;
            }
            Ok(count)
        })
    }

    /// Retire a stream's live rows, recording its newest row as its bound
    /// first. Returns how many there were.
    pub(crate) fn discard_live(&self, source_id: i64, stream: &str) -> Result<usize> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let Some(stream_id) = self.existing_stream(id, stream) else {
                return Ok(0);
            };
            self.bound_newest(id, stream_id, None)?;
            let (count, newest_live) = {
                let staged = self.staged.borrow();
                let st = &staged.sources[&id].streams[&stream_id];
                (st.live.len(), st.live.keys().next_back().copied())
            };
            if let Some(through) = newest_live {
                self.push(Op::RetireRows {
                    source_id: id,
                    stream_id,
                    through_ts: through,
                })?;
            }
            Ok(count)
        })
    }

    /// Retention (FORMAT-v6.md §6): `DropSegments` of the segments wholly
    /// before the cutoff, `DropCallerRows` per name, the `Bound`s for what
    /// they remove, and `DropClockOffsets`, all in this commit. `streams`
    /// restricts the pass to the streams and caller-row names it accepts.
    /// Retention does not lower a stream's floor (§5.1).
    pub(crate) fn evict(
        &self,
        db: &Archive,
        source_id: i64,
        cutoff_ts: i64,
        streams: Option<&dyn Fn(&str) -> bool>,
        floor: Option<CallerRowFloor<'_>>,
    ) -> Result<Evicted> {
        self.atomic(|| {
            let id = self.source(source_id)?;
            let mut total = Evicted::default();
            let accepts = |name: &str| streams.is_none_or(|f| f(name));
            let in_scope: Vec<u32> = {
                let staged = self.staged.borrow();
                staged.sources[&id]
                    .streams
                    .iter()
                    .filter(|(_, st)| accepts(&st.name))
                    .map(|(&sid, _)| sid)
                    .collect()
            };
            let mut drop = Vec::new();
            for &stream_id in &in_scope {
                self.bound_newest(id, stream_id, Some(cutoff_ts))?;
                let staged = self.staged.borrow();
                let st = &staged.sources[&id].streams[&stream_id];
                total.kept_live_rows += st.live.range(..cutoff_ts).count();
                for (&seq, g) in &st.segments {
                    if g.last_ts < cutoff_ts {
                        drop.push((stream_id, seq));
                    }
                }
            }
            total.segments = drop.len();
            if !drop.is_empty() {
                self.push(Op::DropSegments {
                    source_id: id,
                    segments: drop,
                })?;
            }
            // Caller rows: every name the pass accepts, cut at the cutoff or at
            // the caller's floor for it when that is older.
            let names: Vec<String> = {
                let staged = self.staged.borrow();
                staged.sources[&id]
                    .caller
                    .keys()
                    .filter(|n| accepts(n))
                    .cloned()
                    .collect()
            };
            for name in names {
                let cut = match floor {
                    Some(f) => f(&name, self.oldest_row(id, &name)).min(cutoff_ts),
                    None => cutoff_ts,
                };
                total.caller_rows += self.drop_caller_rows(db, id, &name, cut)?;
            }
            // The clock-offset series is per source. A whole-source pass cuts
            // it at the cutoff; a per-stream pass cuts it at the oldest row the
            // source still holds anywhere, and at the cutoff when it holds none.
            let below = if streams.is_none() {
                cutoff_ts
            } else {
                let staged = self.staged.borrow();
                staged.sources[&id]
                    .streams
                    .values()
                    .flat_map(|st| {
                        st.segments
                            .values()
                            .map(|g| g.first_ts)
                            .chain(st.live.keys().next().copied())
                    })
                    .min()
                    .unwrap_or(cutoff_ts)
            };
            let any = self.staged.borrow().sources[&id]
                .clock_offsets
                .range(..below)
                .next()
                .is_some();
            if any {
                self.push(Op::DropClockOffsets {
                    source_id: id,
                    below_ts: below,
                })?;
            }
            Ok(total)
        })
    }

    /// The oldest row stream `name` of source `id` holds, segments and live
    /// rows together.
    fn oldest_row(&self, id: u32, name: &str) -> Option<i64> {
        let staged = self.staged.borrow();
        let st = stream_of(&staged.sources[&id], name)?;
        st.segments
            .values()
            .map(|g| g.first_ts)
            .chain(st.live.keys().next().copied())
            .min()
    }

    /// Remove name's caller rows below `cut`: a `DropCallerRows`, and the
    /// name's newest row as its bound when the cut removes every row
    /// (FORMAT.md §3.7). Returns how many rows it removed.
    fn drop_caller_rows(&self, db: &Archive, id: u32, name: &str, cut: i64) -> Result<usize> {
        let runs: Vec<super::super::v6::catalog::CallerRun> = {
            let staged = self.staged.borrow();
            staged.sources[&id]
                .caller
                .get(name)
                .map(|n| n.runs.clone())
                .unwrap_or_default()
        };
        let mut held: Vec<i64> = Vec::new();
        for run in &runs {
            if run.below_ts.is_none() && run.first_ts >= cut {
                // No row of the run is removed; only its newest matters.
                held.push(run.last_ts);
                continue;
            }
            let state = db.state.borrow();
            for (ts, _) in run_rows(&state.bytes(), state.last_record(), &db.what, run)? {
                if run.reads(ts) {
                    held.push(ts);
                }
            }
        }
        let removed = held.iter().filter(|&&t| t < cut).count();
        if let Some(&newest) = held.iter().max() {
            if newest < cut {
                self.push(Op::Bound {
                    source_id: id,
                    kind: BOUND_CALLER_ROWS,
                    name: name.to_string(),
                    ts: newest,
                })?;
            }
        }
        if removed > 0 {
            self.push(Op::DropCallerRows {
                source_id: id,
                name: name.to_string(),
                below_ts: cut,
            })?;
        }
        Ok(removed)
    }
}
