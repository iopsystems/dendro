//! The writer thread. See DESIGN.md.
//!
//! One dedicated thread behind a bounded channel. Encoding a large segment
//! cannot skew the caller's append cadence and a disk that cannot keep up
//! applies backpressure instead of growing memory. One bounded exception: a
//! seal batch is encoded whole before its commit is written, so its
//! segments' bytes are all resident at once (see `seal_batch`).
//!
//! **A seal batch is one commit.** The file at `path` is a valid, openable
//! archive from the moment [`Writer::create`](crate::writer::Writer::create)
//! returns. There is no staging file, no rename, and no separate manifest to
//! keep in step: each commit is one checksummed record that lands whole or
//! not at all (FORMAT-v6.md §2.4).
//!
//! **There is one writing handle.** It holds a lock on the file for its
//! life, and a second is refused with [`Error::InUse`]. Every mutation
//! therefore goes through this thread's channel, including ones a caller
//! could in principle do itself.
//!
//! The writer is panic-free: every fallible operation returns `Err`. A caller that
//! installs a panic hook exiting the process before unwinding would otherwise
//! never reach the send-error path here: the source would skip finalize and
//! the thread would never be joined.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::warn;

use crate::archive::{
    Archive, ArchiveMut, CallerRow, Evicted, RevisionId, SegmentMeta, SourceMeta, WalRow,
};
use crate::error::{Error, Result};
use crate::segment::{EncodeContext, SegmentEncoder};

/// Which streams a retention pass touches; `None` is the whole source.
///
/// Boxed and `Send` because the decision is the caller's and crosses the
/// channel to the writer thread.
pub type StreamFilter = Box<dyn Fn(&str) -> bool + Send>;

/// A [`CallerRowFloor`](crate::archive::CallerRowFloor) the writer thread
/// can own: boxed and `Send` for the same reason as [`StreamFilter`]. It runs
/// on the writer thread while the pass builds its commit, so it must not call
/// back into the writer.
pub type CallerRowFloorFn = Box<dyn Fn(&str, Option<i64>) -> i64 + Send>;

enum Msg {
    /// Insert a `sources` row and hand its id back.
    ///
    /// Goes through the channel rather than being done by the caller because
    /// the writer thread owns the one writing handle the file's lock allows.
    /// The reply channel is the same shape `Sync` already uses.
    AddSource {
        seed: Box<SourceMeta>,
        /// The identity the source already has, when it comes from somewhere
        /// else. `None` mints a fresh one, which is what an ordinary
        /// `add_source` does.
        uuid: Option<String>,
        /// The new handle's liveness token; see `SourceWriter::_alive`.
        alive: Weak<()>,
        reply: SyncSender<Result<i64>>,
    },
    /// Reopen an existing source for a new writer session: verify it, refuse
    /// an anchor at or before its newest row, clear `complete`, record the
    /// session, and hand back what the handle needs.
    ResumeSource {
        source_id: i64,
        clock_anchor_wall_ns: i64,
        /// The new handle's liveness token; see `SourceWriter::_alive`.
        alive: Weak<()>,
        reply: SyncSender<Result<Resumed>>,
    },
    /// One tick's WAL rows for every source in the archive, across all
    /// their streams: one commit, and therefore one sync.
    ///
    /// Per tick rather than per source, because the cost is paid on the
    /// append loop: `wal`/`wal_tick` is a blocking send on a bound-1 channel
    /// from inside the tick, and a commit per source made that cost scale
    /// linearly with endpoint count. `seal_batch` already refused the same
    /// trade (a commit per stream would be a sync per stream against a
    /// ~46 ms tick); this carries the argument across sources.
    Wal { ticks: Vec<(i64, Vec<WalRow>)> },
    /// One seal batch for one source = one transaction. `max_rows` is the
    /// most WAL rows one segment may hold; `usize::MAX` for an uncapped
    /// `seal`.
    Seal {
        source_id: i64,
        batch: Vec<String>,
        max_rows: usize,
    },
    /// One segment built elsewhere, to be inserted at the stream's next
    /// `seq`. The seal path's other entrance: `Seal` says "encode what is in
    /// the WAL", this says "here are the bytes". Replies, unlike `Seal`,
    /// because the sender is applying a stream of them and an overlap it must
    /// stop on is not something to find out about one frame later.
    AdoptSegment {
        source_id: i64,
        /// Boxed for the reason `AddSource`'s seed is: every message shares
        /// the size of the largest variant, and this one carries a whole
        /// segment.
        segment: Box<Adopted>,
        /// Whether it was inserted. `false` is a segment the stream's
        /// watermark already covers, which a reconnect produces normally.
        reply: SyncSender<Result<bool>>,
    },
    /// Retention: drop segments wholly older than `cutoff_ts` and the live
    /// rows before it that a segment covers, in one commit. Only a caller
    /// with a retention policy sends this.
    ///
    /// `streams` restricts the pass, so different streams can be worth
    /// different amounts of time; `None` is the whole source. It is boxed
    /// because the decision is the caller's and crosses a thread boundary —
    /// dendro knows what a cutoff means but not which streams are worth
    /// keeping.
    Evict {
        source_id: i64,
        cutoff_ts: i64,
        streams: Option<StreamFilter>,
        floor: Option<CallerRowFloorFn>,
        reply: SyncSender<Result<Evicted>>,
    },
    /// Delete the live WAL rows of the streams `streams` accepts, keeping
    /// their segments, and take those streams off the deferred-seal list.
    DiscardLive {
        source_id: i64,
        streams: StreamFilter,
        reply: SyncSender<Result<usize>>,
    },
    /// Merge keys into one source's metadata, in order with the ticks around
    /// it. What a caller learns only from the rows themselves — a producer's
    /// epoch changing, a discontinuity worth an event — lands here as it
    /// happens rather than at finalize, which a kill never reaches. See
    /// [`crate::keys`] for the conventions.
    UpdateMetadata {
        source_id: i64,
        patch: BTreeMap<String, String>,
    },
    /// Replace one source's labels and metadata, in order with the ticks
    /// around it. A replication subscriber's
    /// [`SourceUpdate`](crate::replicate::Frame::SourceUpdate).
    SetIdentity {
        source_id: i64,
        labels: BTreeMap<String, String>,
        metadata: BTreeMap<String, String>,
    },
    /// One clock-drift observation, committed on its own.
    ///
    /// The writer records these itself at every seal and at finalize
    /// (FORMAT.md §5), derived from the rows it sealed, so an ordinary
    /// recording needs this never. It exists for a caller carrying a series
    /// somebody else observed — a replication subscriber, which must land the
    /// publisher's observations rather than invent its own from where its own
    /// seals happened to fall.
    ///
    /// At most one observation per `(source, ts)`: the table is keyed that
    /// way and inserted `OR IGNORE`, so the first at a timestamp wins and a
    /// second is dropped by the schema rather than by this.
    ClockOffset {
        source_id: i64,
        ts: i64,
        offset_ns: i64,
    },
    /// Rows for the caller's time-keyed store, in order with the ticks
    /// around them and committed on their own. See
    /// [`crate::archive::CallerRow`].
    CallerRows {
        source_id: i64,
        stream: String,
        rows: Vec<CallerRow>,
    },
    /// Write a document revision (FORMAT.md §3.6) and hand its id back, or
    /// the refusal. Archive-level, so it names no source. Replies because a
    /// conditional write's conflict is the caller's to act on.
    PutDocument {
        put: Box<DocumentPut>,
        reply: SyncSender<Result<RevisionId>>,
    },
    /// Delete a document by writing a deletion revision; replies with its
    /// id, or `None` when there was nothing to delete.
    DeleteDocument {
        kind: String,
        name: String,
        reply: SyncSender<Result<Option<RevisionId>>>,
    },
    /// One source's last clock observation, if it has one; marks *that*
    /// source complete.
    ///
    /// Does not stop the writer: an archive may hold several sources and the
    /// others may still be running. The thread exits when every handle has been
    /// dropped and the channel closes — see `writer_thread`.
    Finalize {
        source_id: i64,
        clock_offset: Option<(i64, i64)>,
    },
    /// Make a source a replicated copy's (WIRE.md §2.1): its stream bounds
    /// become the rows it holds, leaving out `bounds`, and the writer poisons
    /// the source when it would drop any row of a tick or any caller row for
    /// it ([`SourceWriter::poisoned`]). `alive` is `Some` for an existing source
    /// continued without a writer session, whose handle this opens; the
    /// reply carries its labels. `None` for a source just added.
    Replicate {
        source_id: i64,
        alive: Option<Weak<()>>,
        reply: SyncSender<Result<BTreeMap<String, String>>>,
    },
    /// Set one stream of a replicated copy to a sync point (WIRE.md §4.7).
    SyncStream {
        source_id: i64,
        stream: String,
        at: i64,
        reply: SyncSender<Result<Synced>>,
    },
    /// Insert segments of one stream that each replace a replicated copy's
    /// live rows above their `after` (WIRE.md §4.8), all in one transaction.
    /// Replies with the rows deleted below each segment's `first_ts`.
    AdoptAfter {
        source_id: i64,
        parts: Vec<AdoptedAfter>,
        reply: SyncSender<Result<u64>>,
    },
    /// Clear one source's `complete` flag.
    MarkIncomplete {
        source_id: i64,
        reply: SyncSender<Result<()>>,
    },
    /// Stop the writer, whatever else is still holding a sender.
    ///
    /// The exit signal is explicit rather than "the channel closed" because a
    /// handle outliving its archive would otherwise deadlock the join: the
    /// archive drops its own sender and waits, while the handle's clone keeps
    /// the channel open forever. With this, a leaked handle merely finds the
    /// receiver gone on its next send — the failure path it already has.
    Shutdown,
    /// Reply once everything queued ahead of this has been committed. Carries
    /// no data and changes nothing — see [`SourceWriter::sync`].
    Sync(SyncSender<()>),
    /// Answer with how many transactions the writer's connection has
    /// committed. A barrier as well as a question, exactly as `Sync` is: the
    /// reply means everything queued ahead of it has been handled, so a caller
    /// can count a tick's commits without racing the writer.
    #[cfg(any(test, feature = "test-support"))]
    Commits(SyncSender<u64>),
    /// Answer with the archive's space accounting (FORMAT-v6.md §10.7).
    SpaceStats(SyncSender<Result<crate::archive::SpaceStats>>),
    /// Replace the thresholds of the rebase while writing, then answer.
    #[cfg(any(test, feature = "test-support"))]
    RebaseWhileWriting(crate::archive::RebaseWhileWriting, SyncSender<()>),
}

/// A document write crossing to the writer thread. Boxed in [`Msg`] so the
/// four strings do not set every message's size.
struct DocumentPut {
    kind: String,
    name: String,
    schema: String,
    body: String,
    /// `None` writes unconditionally; `Some(e)` is
    /// [`ArchiveMut::put_document_if_current`] with `e`.
    expected: Option<Option<String>>,
}

/// Where the writer thread leaves its failure so a *handle* can report it.
///
/// With one source per archive the handle owned the thread, so a send
/// failure could join and surface the real error. An archive with several
/// sources has one thread and many handles, and a handle cannot join what it
/// does not own — so the thread stores its error here on the way out and every
/// handle reads it, keeping per-tick errors as specific as they were.
type ErrorSlot = Arc<Mutex<Option<Arc<Error>>>>;

/// Rows dropped as out of order, per source. Shared with the writer thread,
/// which is the only thing that can see the watermark — see
/// [`SourceWriter::dropped_out_of_order`].
///
/// A map behind one lock rather than an atomic per source: it is touched only
/// when a row is actually dropped, which for a well-behaved producer is
/// never, and read only when a caller asks.
type ShadowCounts = Arc<Mutex<BTreeMap<i64, Dropped>>>;

/// One source's drops: rows out of order, ticks whose commit failed, and
/// seals deferred.
#[derive(Clone, Default)]
struct Dropped {
    /// WAL rows; [`SourceWriter::dropped_out_of_order`].
    rows: u64,
    /// Caller rows; [`SourceWriter::dropped_caller_rows_out_of_order`].
    caller_rows: u64,
    /// A replicated copy's source the writer dropped something for, and
    /// whose later writes it refuses; [`SourceWriter::poisoned`].
    poisoned: bool,
    /// Ticks carrying rows of this source whose commit failed after
    /// retries; [`SourceWriter::dropped_ticks`].
    ticks: u64,
    /// Per stream, the seals deferred since the stream last sealed;
    /// [`SourceWriter::deferred_seals`].
    deferred_seals: BTreeMap<String, u64>,
}

/// Count a dropped tick against every source it carried rows for.
fn count_dropped_tick(shadowed: &ShadowCounts, ticks: &[(i64, Vec<WalRow>)]) {
    if let Ok(mut counts) = shadowed.lock() {
        let sources: BTreeSet<i64> = ticks.iter().map(|(id, _)| *id).collect();
        for id in sources {
            counts.entry(id).or_default().ticks += 1;
        }
    }
}

/// Count a deferred seal of each of `streams`.
fn count_deferred_seals<'s>(
    shadowed: &ShadowCounts,
    source_id: i64,
    streams: impl IntoIterator<Item = &'s String>,
) {
    if let Ok(mut counts) = shadowed.lock() {
        let pending = &mut counts.entry(source_id).or_default().deferred_seals;
        for stream in streams {
            *pending.entry(stream.clone()).or_default() += 1;
        }
    }
}

/// Clear the deferred-seal count of each of `streams`, which sealed.
fn clear_deferred_seals<'s>(
    shadowed: &ShadowCounts,
    source_id: i64,
    streams: impl IntoIterator<Item = &'s String>,
) {
    if let Ok(mut counts) = shadowed.lock() {
        if let Some(d) = counts.get_mut(&source_id) {
            for stream in streams {
                d.deferred_seals.remove(stream);
            }
        }
    }
}

/// What a [`Msg::SyncStream`] did, in rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Synced {
    /// Live rows at or below the sync point sealed into a segment.
    pub(crate) sealed: u64,
    /// Live rows at or below the sync point in no segment afterwards, and
    /// deleted: the encoder refused them or left them out.
    pub(crate) unsealable: u64,
    /// Rows above the sync point deleted, live or in a segment.
    pub(crate) replaced: u64,
}

/// Mark a replicated source poisoned.
fn poison(shadowed: &ShadowCounts, source_id: i64) {
    if let Ok(mut counts) = shadowed.lock() {
        counts.entry(source_id).or_default().poisoned = true;
    }
}

fn is_poisoned(shadowed: &ShadowCounts, source_id: i64) -> bool {
    shadowed
        .lock()
        .map(|c| c.get(&source_id).is_some_and(|d| d.poisoned))
        .unwrap_or(true)
}

/// The refusal of a write to a poisoned replicated source.
fn poisoned_error(source_id: i64) -> Error {
    Error::Message(format!(
        "source {source_id} is a replicated copy whose writer dropped rows; it takes no \
         more writes until it is resumed"
    ))
}

/// Version 5's cap on pages reclaimed per retention pass. A version 6
/// archive has no free list and nothing reads this.
#[doc(hidden)]
pub const RECLAIM_PAGES_PER_PASS: u32 = 100;

/// Version 5's threshold for a reclaim, as a divisor:
/// `freelist_count * RECLAIM_FREELIST_DIVISOR > page_count`. Only
/// [`should_reclaim`] reads it; a version 6 archive has no free list.
#[doc(hidden)]
pub const RECLAIM_FREELIST_DIVISOR: u32 = 10;

/// Version 5's budget for returning freed pages at a clean close. A version 6
/// archive has no free list and nothing reads this: dead records are punched
/// (FORMAT-v6.md §10.3), and the close's rebase has its own budget of 5 s
/// (§10.6).
pub const RECLAIM_AT_CLOSE_BUDGET: Duration = Duration::from_secs(2);

/// Handle to the writer thread. Every fallible hand-off reports the writer's
/// stored error, in the required order: send-failure → join → report.
///
/// While it runs, the writer thread may rebase the archive (FORMAT-v6.md
/// §10.6): it writes the live content to a new file and renames it over the
/// path, so the file (inode) at the path and its
/// [`file_uuid`](crate::archive::Archive::file_uuid) change.
/// [`lineage_uuid`](crate::archive::Archive::lineage_uuid) stays the same
/// across a rebase, as it does across a plain copy of the file.
pub struct Writer {
    /// The master sender. Kept only to clone per-source handles from, and
    /// dropped by `join` so the writer's channel can actually close.
    tx: Option<SyncSender<Msg>>,
    thread: Option<JoinHandle<Result<()>>>,
    path: PathBuf,
    err: ErrorSlot,
    shadowed: ShadowCounts,
    /// The encoder's [`version`](SegmentEncoder::version), copied before the
    /// encoder moves to the writer thread.
    encoder_version: Option<String>,
    /// The sources the archive holds: those in the file when it opened,
    /// and each `add_source` since. `wal_tick` refuses a tick naming any
    /// other before handing it to the writer thread.
    sources: BTreeSet<i64>,
}

impl Writer {
    /// Create the archive at `path` and spawn its writer thread.
    ///
    /// The file is a valid, openable archive from the moment this returns:
    /// there is no `.partial`, no rename at the end, and nothing to move
    /// aside at the start (`Archive::create` refuses an existing file
    /// atomically). No staging file is needed: an early-killed source is a
    /// source whose `complete` is 0.
    ///
    /// The archive holds no sources yet; add each with `add_source`.
    pub fn create(path: &Path, encoder: Box<dyn SegmentEncoder + Send>) -> Result<Self> {
        Self::create_checkpointing_every(path, encoder, CHECKPOINT_INTERVAL)
    }

    /// [`create`](Self::create) with the idle-sync cadence chosen by the
    /// caller: how often a writer with nothing to commit wakes to check
    /// whether a full sync is due (see [`CHECKPOINT_INTERVAL`]). Production
    /// takes the constant.
    pub fn create_checkpointing_every(
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        checkpoint_every: Duration,
    ) -> Result<Self> {
        let db = ArchiveMut::create(path)?;
        Self::spawn(
            db,
            path,
            encoder,
            Cadence::checkpointing_every(checkpoint_every),
            true,
        )
    }

    /// [`create`](Self::create) with the heartbeat cadence chosen by the
    /// caller, so a reader's liveness rule is testable without waiting
    /// [`HEARTBEAT_INTERVAL`]s.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_beating_every(
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        heartbeat_every: Duration,
    ) -> Result<Self> {
        let db = ArchiveMut::create(path)?;
        let cadence = Cadence {
            checkpoint_every: CHECKPOINT_INTERVAL,
            heartbeat_every,
        };
        Self::spawn(db, path, encoder, cadence, true)
    }

    /// Reopen an existing archive to append to it.
    ///
    /// Opening changes nothing; a source is changed only by
    /// [`resume_source`](Self::resume_source), which is what a caller that
    /// wants to continue one calls next. Segment numbering continues from
    /// what the file holds. A second writer of this file is refused as
    /// [`Error::InUse`].
    ///
    /// The writer lock is an `flock`, which a child process forked while a
    /// handle holds it shares until the child execs or exits. So a program
    /// that spawns processes can see a transient [`Error::InUse`] when it
    /// reopens an archive it has just dropped (FORMAT-v6.md §8.1).
    pub fn open(path: &Path, encoder: Box<dyn SegmentEncoder + Send>) -> Result<Self> {
        Self::open_checkpointing_every(path, encoder, CHECKPOINT_INTERVAL)
    }

    /// [`open`](Self::open) with the idle-sync cadence chosen by the caller,
    /// as [`create_checkpointing_every`](Self::create_checkpointing_every).
    pub fn open_checkpointing_every(
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        checkpoint_every: Duration,
    ) -> Result<Self> {
        let db = ArchiveMut::open_for_write(path)?;
        Self::spawn(
            db,
            path,
            encoder,
            Cadence::checkpointing_every(checkpoint_every),
            false,
        )
    }

    /// [`create`](Self::create), with the archive's writes, syncs,
    /// truncates and renames passing through `faults`, so a test can fail
    /// or crash the writer at any one of them.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_with_faults(
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        faults: &crate::archive::Faults,
    ) -> Result<Self> {
        let db = ArchiveMut::create_with_faults(path, faults)?;
        Self::spawn(
            db,
            path,
            encoder,
            Cadence::checkpointing_every(CHECKPOINT_INTERVAL),
            true,
        )
    }

    /// [`open`](Self::open), with the archive's writes, syncs and truncates
    /// passing through `faults`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_with_faults(
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        faults: &crate::archive::Faults,
    ) -> Result<Self> {
        let db = ArchiveMut::open_with_faults(path, faults)?;
        Self::spawn(
            db,
            path,
            encoder,
            Cadence::checkpointing_every(CHECKPOINT_INTERVAL),
            false,
        )
    }

    /// Start the writer thread over an open connection. `created` says
    /// whether the file is ours to remove if the spawn fails: a file we just
    /// created is; one we reopened is not.
    fn spawn(
        db: ArchiveMut,
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        cadence: Cadence,
        created: bool,
    ) -> Result<Self> {
        // Bound 1: the hand-off blocks while the writer is busy,
        // which is the intended backpressure signal. One slot for the archive
        // rather than per source, deliberately — the writer is a single
        // thread writing one file, so a deeper queue would only
        // move the wait, and one source falling behind SHOULD apply
        // backpressure to the shared append loop rather than growing a buffer.
        let sources = match db.read_sources() {
            Ok(rows) => rows.into_iter().map(|s| s.id).collect(),
            Err(e) => {
                drop(db);
                if created {
                    Archive::remove_archive(path);
                }
                return Err(e);
            }
        };
        let (tx, rx) = sync_channel(1);
        let err: ErrorSlot = Arc::new(Mutex::new(None));
        let thread_err = Arc::clone(&err);
        let shadowed: ShadowCounts = Arc::new(Mutex::new(BTreeMap::new()));
        let thread_shadowed = Arc::clone(&shadowed);
        let encoder_version = encoder.version().map(str::to_string);
        // A spawn failure removes the file. It leaves a
        // VALID empty source at the caller's chosen path — which used to be
        // the argument for keeping it — but valid is not the same as useful:
        // it holds nothing, and the writer refuses to overwrite an existing
        // archive, so leaving it turns the operator's retry into "the file
        // already exists". That reads as a bug in the retry rather than
        // fallout from the spawn failure that actually happened.
        let thread = match std::thread::Builder::new()
            .name("dendro-writer".to_string())
            .spawn(move || writer_thread(rx, db, thread_err, thread_shadowed, cadence, encoder))
        {
            Ok(thread) => thread,
            Err(e) => {
                // The closure was dropped with the failed spawn, and the
                // connection with it, so the file is closed and ours to remove
                // — if we made it. A reopened archive is left as it was.
                if created {
                    Archive::remove_archive(path);
                }
                return Err(Error::Message(format!(
                    "failed to spawn the archive writer thread: {e}"
                )));
            }
        };

        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            path: path.to_path_buf(),
            err,
            shadowed,
            encoder_version,
            sources,
        })
    }

    /// The version the archive's encoder reports, which the writer records
    /// under [`keys::ENCODER`](crate::keys::ENCODER) for each source it adds.
    pub fn encoder_version(&self) -> Option<&str> {
        self.encoder_version.as_deref()
    }

    /// Open one source in this archive and return its writer handle.
    ///
    /// Several may be open at once — that is the point of the container's
    /// label-tagged `sources` list — and they are independent: each has its
    /// own segment sequences, its own clock-offset series, and its own
    /// `complete` flag.
    pub fn add_source(&mut self, seed: SourceMeta) -> Result<SourceWriter> {
        self.add_source_with_uuid(seed, None)
    }

    /// [`add_source`](Self::add_source), for a source whose identity was
    /// minted somewhere else.
    ///
    /// `add_source` mints a fresh uuid, which is right for a source this
    /// process is starting. This one carries an existing identity across, so
    /// that the row here **is** that source rather than another one with the
    /// same labels — the property `SourceRow::uuid` exists for, and what makes
    /// "do these two archives hold the same source" a comparison instead of a
    /// guess (FORMAT.md §3.1).
    ///
    /// `None` mints a fresh one, exactly as `add_source` does. That is the
    /// right answer for a source from an archive written before the column
    /// existed: a fresh id claims only that two copies are not *known* to
    /// differ, where reusing a `NULL` would claim they are the same.
    ///
    /// A uuid the archive already holds is refused as [`Error::DuplicateSource`]
    /// (FORMAT.md §3.1). Nothing checks that it is a UUID at all; it is the
    /// caller's identity to assign, and the archive stores it the way it
    /// stores labels.
    pub fn add_source_with_uuid(
        &mut self,
        seed: SourceMeta,
        uuid: Option<&str>,
    ) -> Result<SourceWriter> {
        // Derived before the seed is sent, since the seed moves.
        let stagger_key = crate::seal::source_stagger_key(&seed.labels);
        let Some(tx) = self.tx.as_ref() else {
            return Err("the archive writer thread has already been joined".into());
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        let alive = Arc::new(());
        if tx
            .send(Msg::AddSource {
                seed: Box::new(seed),
                uuid: uuid.map(str::to_string),
                alive: Arc::downgrade(&alive),
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(self.take_error());
        }
        let source_id = match reply_rx.recv() {
            Ok(inserted) => inserted?,
            // The writer died between accepting the message and replying.
            Err(_) => return Err(self.take_error()),
        };
        self.sources.insert(source_id);
        Ok(SourceWriter {
            tx: tx.clone(),
            source_id,
            stagger_key,
            err: Arc::clone(&self.err),
            path: self.path.clone(),
            floor_ts: None,
            synced_dropped: dropped_ticks_of(&self.shadowed, source_id),
            shadowed: Arc::clone(&self.shadowed),
            _alive: alive,
        })
    }

    /// Continue an existing source in a reopened archive, as a new writer
    /// session.
    ///
    /// The source's `complete` flag is cleared, the session is recorded
    /// ([`keys::WRITER_SESSIONS`](crate::keys::WRITER_SESSIONS), plus a
    /// `writer_session` event under [`keys::EVENTS`](crate::keys::EVENTS) at
    /// the new anchor), and the handle refuses any row stamped at or before
    /// the newest row the source has held, the returned `last_ts`. That is
    /// the newest row it holds, or a newer one that retention or a discard
    /// removed, since a stream's timestamps strictly increase for the life
    /// of its source. So a clock that went backwards across the restart is
    /// [`Error::TimelineBackwards`], not a silent collision or a timeline
    /// that runs backwards. The anchor itself is checked the same way.
    ///
    /// `clock_anchor_wall_ns` is this session's anchor: the resuming process
    /// has a fresh monotonic clock, so its rows are `anchor + elapsed` from a
    /// new wall reading, not from the source's original anchor; rows keep
    /// `timestamp + wall_offset = wall` either way, and the gap between
    /// sessions is real time during which nothing was recorded.
    pub fn resume_source(
        &mut self,
        source_id: i64,
        clock_anchor_wall_ns: i64,
    ) -> Result<(SourceWriter, Option<i64>)> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(Error::WriterGone);
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        let alive = Arc::new(());
        if tx
            .send(Msg::ResumeSource {
                source_id,
                clock_anchor_wall_ns,
                alive: Arc::downgrade(&alive),
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(self.take_error());
        }
        let resumed = match reply_rx.recv() {
            Ok(resumed) => resumed?,
            Err(_) => return Err(self.take_error()),
        };
        Ok((
            SourceWriter {
                tx: tx.clone(),
                source_id,
                stagger_key: crate::seal::source_stagger_key(&resumed.labels),
                err: Arc::clone(&self.err),
                path: self.path.clone(),
                floor_ts: resumed.last_ts,
                synced_dropped: dropped_ticks_of(&self.shadowed, source_id),
                shadowed: Arc::clone(&self.shadowed),
                _alive: alive,
            },
            resumed.last_ts,
        ))
    }

    /// Continue an existing source as a replicated copy (WIRE.md §2.1),
    /// without a writer session: no `writer_sessions` entry, no event, no
    /// floor, and `complete` left as it is. The source's stream bounds are
    /// the rows it holds, leaving out `bounds`, because the protocol sets
    /// them from here on. Any write the writer would drop for it poisons it
    /// instead (`SourceWriter::poisoned`).
    pub(crate) fn continue_replica(&mut self, source_id: i64) -> Result<SourceWriter> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(Error::WriterGone);
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        let alive = Arc::new(());
        if tx
            .send(Msg::Replicate {
                source_id,
                alive: Some(Arc::downgrade(&alive)),
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(self.take_error());
        }
        let labels = match reply_rx.recv() {
            Ok(labels) => labels?,
            Err(_) => return Err(self.take_error()),
        };
        Ok(SourceWriter {
            tx: tx.clone(),
            source_id,
            stagger_key: crate::seal::source_stagger_key(&labels),
            err: Arc::clone(&self.err),
            path: self.path.clone(),
            floor_ts: None,
            synced_dropped: dropped_ticks_of(&self.shadowed, source_id),
            shadowed: Arc::clone(&self.shadowed),
            _alive: alive,
        })
    }

    /// The archive being written — valid and readable while it is written.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write a new revision of document `(kind, name)` through the writer
    /// thread, and return its id and uuid once it is committed.
    ///
    /// [`ArchiveMut::put_document`], for an archive this writer is
    /// recording: an `ArchiveMut` cannot open a file a writer holds, and
    /// there is one writing connection, so a document written during a
    /// recording goes through this thread like every other write. It is
    /// ordered after everything queued before it and committed on its own.
    /// A refusal (a reserved kind, a body that is not JSON, a v4 archive
    /// reopened with [`Writer::open`], which takes no documents) is returned
    /// and does not stop the writer.
    pub fn put_document(
        &mut self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
    ) -> Result<RevisionId> {
        self.send_document(kind, name, schema, body, None)
    }

    /// [`ArchiveMut::put_document_if_current`] through the writer thread:
    /// refused with [`Error::DocumentConflict`] unless the current
    /// document's uuid is `expected`.
    pub fn put_document_if_current(
        &mut self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
        expected: Option<&str>,
    ) -> Result<RevisionId> {
        self.send_document(kind, name, schema, body, Some(expected.map(str::to_string)))
    }

    /// [`ArchiveMut::delete_document`] through the writer thread.
    pub fn delete_document(&mut self, kind: &str, name: &str) -> Result<Option<RevisionId>> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(Error::WriterGone);
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        if tx
            .send(Msg::DeleteDocument {
                kind: kind.to_string(),
                name: name.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(self.take_error());
        }
        match reply_rx.recv() {
            Ok(deleted) => deleted,
            Err(_) => Err(self.take_error()),
        }
    }

    fn send_document(
        &mut self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
        expected: Option<Option<String>>,
    ) -> Result<RevisionId> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(Error::WriterGone);
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        let put = Box::new(DocumentPut {
            kind: kind.to_string(),
            name: name.to_string(),
            schema: schema.to_string(),
            body: body.to_string(),
            expected,
        });
        if tx
            .send(Msg::PutDocument {
                put,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(self.take_error());
        }
        match reply_rx.recv() {
            Ok(written) => written,
            Err(_) => Err(self.take_error()),
        }
    }

    /// Close the channel and join the writer, returning its stored result.
    /// Idempotent: a second call is a no-op `Ok`.
    ///
    /// Drop every handle first — but not because this would otherwise block.
    /// `Shutdown` is sent below *before* our own sender is released, and the
    /// writer honors it whoever else still holds a clone, so a wrong order is
    /// an error (work queued after the stop is dropped), not a hang. The
    /// guarantee comes from `Msg::Shutdown`, not from the drop order, and
    /// removing it would turn every "must drop first" note in this file into a
    /// real deadlock.
    pub fn join(&mut self) -> Result<()> {
        // Tell the writer to stop before releasing our own sender. A handle
        // that outlived its archive still holds a clone, so waiting for the
        // channel to close on its own could wait forever; `Shutdown` ends the
        // loop regardless of who is still holding one. A failed send just
        // means the writer already exited.
        if let Some(tx) = self.tx.as_ref() {
            let _ = tx.send(Msg::Shutdown);
        }
        self.tx = None;
        match self.thread.take() {
            // The panic arm is unreachable by contract (the global hook exits
            // the process before unwinding); it exists so this path cannot
            // itself panic.
            Some(handle) => handle
                .join()
                .unwrap_or_else(|_| Err("the archive writer thread panicked".into())),
            None => Ok(()),
        }
    }

    fn take_error(&mut self) -> Error {
        take_writer_error(&self.err)
    }

    /// Commit one tick's staged rows for every source in one transaction.
    ///
    /// The multi-source counterpart to [`SourceWriter::wal`]. Each
    /// source's rows come from the caller's staging; this hands them
    /// over together so the archive pays one commit, and one sync, per tick
    /// rather than one per endpoint.
    ///
    /// The hand-off is a blocking send on a
    /// bound-1 channel from inside the append, so a per-source commit
    /// put a linear-in-endpoint-count fsync bill on the loop that has to keep
    /// up with the sampling interval. `seal_batch` already refused exactly this
    /// trade within one source; this is the same argument across them.
    ///
    /// The tick commits for every source in it or for none. A tick naming a
    /// source the archive does not hold returns an error naming it, and
    /// nothing in the tick is written.
    ///
    /// An empty batch does not send: it still checks the writer is alive, so a
    /// tick where nothing advanced cannot mask a dead writer.
    pub fn wal_tick(&mut self, ticks: Vec<(i64, Vec<WalRow>)>) -> Result<()> {
        let ticks: Vec<(i64, Vec<WalRow>)> = ticks
            .into_iter()
            .filter(|(_, rows)| !rows.is_empty())
            .collect();
        if ticks.is_empty() {
            return self.check_alive();
        }
        // The whole tick or none of it: a tick naming a source the archive
        // does not hold is refused here, and no source's rows are written.
        if let Some((unknown, _)) = ticks.iter().find(|(id, _)| !self.sources.contains(id)) {
            return Err(Error::Message(format!(
                "the tick names source {unknown}, which the archive does not hold; \
                 nothing in the tick was written"
            )));
        }
        let Some(tx) = self.tx.as_ref() else {
            return Err("the archive writer thread has already been joined".into());
        };
        if tx.send(Msg::Wal { ticks }).is_ok() {
            return Ok(());
        }
        Err(take_writer_error(&self.err))
    }

    /// How many transactions the writer has committed, as a barrier: the
    /// answer arrives only after everything queued ahead of it is handled.
    ///
    /// Exists so "one commit per tick, whatever the endpoint count" is a
    /// property a test asserts rather than a comment claims — an fsync is not
    /// observable from inside the process, but the commit that causes it is.
    #[cfg(any(test, feature = "test-support"))]
    pub fn commits_for_test(&mut self) -> u64 {
        let (tx, rx) = sync_channel(0);
        let Some(sender) = self.tx.as_ref() else {
            return 0;
        };
        if sender.send(Msg::Commits(tx)).is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    }

    /// The archive's space accounting (FORMAT-v6.md §10.7), as
    /// [`ArchiveMut::space_stats`](crate::archive::ArchiveMut::space_stats)
    /// reports it: apparent, allocated, live, dead and punched bytes, and the
    /// counts of refused punches and of rebases, including those the writer
    /// ran while writing (§10.6). The answer reflects every message queued
    /// ahead of this one.
    pub fn space_stats(&mut self) -> Result<crate::archive::SpaceStats> {
        let (tx, rx) = sync_channel(0);
        let Some(sender) = self.tx.as_ref() else {
            return Err("the archive writer thread has already been joined".into());
        };
        if sender.send(Msg::SpaceStats(tx)).is_err() {
            return Err(take_writer_error(&self.err));
        }
        rx.recv().map_err(|_| take_writer_error(&self.err))?
    }

    /// Replace the thresholds of the rebase while writing (FORMAT-v6.md
    /// §10.6), so a test can trigger it on a small archive. Returns once the
    /// writer has them; messages queued ahead are handled first.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_rebase_while_writing(
        &mut self,
        limits: crate::archive::RebaseWhileWriting,
    ) -> Result<()> {
        let (tx, rx) = sync_channel(0);
        let Some(sender) = self.tx.as_ref() else {
            return Err("the archive writer thread has already been joined".into());
        };
        if sender.send(Msg::RebaseWhileWriting(limits, tx)).is_err() || rx.recv().is_err() {
            return Err(take_writer_error(&self.err));
        }
        Ok(())
    }

    /// Whether the writer thread is still alive, without writing anything.
    ///
    /// Mirrors `SourceWriter::check_alive`: the shared error slot is the
    /// only signal available, since the archive cannot ask a thread it owns
    /// whether it has finished without joining it.
    fn check_alive(&mut self) -> Result<()> {
        match self.err.lock() {
            Ok(guard) if guard.is_some() => Err(Error::Writer(guard.clone().expect("is_some"))),
            _ => Ok(()),
        }
    }

    /// Finalize the one source and join the writer, so the file is fully
    /// committed when this returns.
    ///
    /// The synchronous shape callers had before `finalize` was split: the
    /// handle can only *queue* completion now, since the archive owns the
    /// thread, so anything that reads the file straight afterwards has to join
    /// too.
    #[cfg(any(test, feature = "test-support"))]
    pub fn finalize_single(mut self, writer: SourceWriter, clock_offset: (i64, i64)) -> Result<()> {
        let queued = writer.finalize(clock_offset);
        let joined = self.join();
        queued.and(joined)
    }

    /// Create an archive holding exactly one source.
    ///
    /// The shape every caller had before archives could hold several, and
    /// still what a rolling buffer and a single-producer source want. Returns
    /// both halves because the archive owns the writer thread and must outlive
    /// the handle — `Shutdown` means a wrong order is an error rather than a
    /// hang, but the right order is still: finish with the handle, then join.
    #[cfg(any(test, feature = "test-support"))]
    pub fn single(
        path: &Path,
        encoder: Box<dyn SegmentEncoder + Send>,
        seed: SourceMeta,
    ) -> Result<(Self, SourceWriter)> {
        let mut archive = Self::create(path, encoder)?;
        let writer = archive.add_source(seed)?;
        Ok((archive, writer))
    }
}

impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("path", &self.path)
            .field("joined", &self.thread.is_none())
            .finish_non_exhaustive()
    }
}

impl Drop for Writer {
    /// The writer must be joined on every path out — including the ones that
    /// skip an explicit join — so a dropped archive never leaves a detached
    /// thread still writing to the database.
    fn drop(&mut self) {
        if let Err(e) = self.join() {
            warn!("the archive writer failed: {e}");
        }
    }
}

/// What the writer thread answers a `ResumeSource` with.
struct Resumed {
    labels: BTreeMap<String, String>,
    /// The newest row timestamp the source has held: what it holds,
    /// segments and WAL together, or a newer row a delete removed
    /// (`bounds`). `None` for a source that has held no rows.
    last_ts: Option<i64>,
}

/// The drop counts of `source_id`.
fn dropped_of(shadowed: &ShadowCounts, source_id: i64) -> Dropped {
    shadowed
        .lock()
        .ok()
        .and_then(|c| c.get(&source_id).cloned())
        .unwrap_or_default()
}

/// The ticks of `source_id` dropped so far.
fn dropped_ticks_of(shadowed: &ShadowCounts, source_id: i64) -> u64 {
    dropped_of(shadowed, source_id).ticks
}

/// One source's handle onto a shared archive writer.
///
/// Cheap and cloneable-in-spirit: it is a sender plus an id. Dropping it
/// releases this source's claim on the writer; the thread exits once every
/// handle *and* the archive's master sender are gone.
pub struct SourceWriter {
    tx: SyncSender<Msg>,
    source_id: i64,
    /// Set on a resumed source: every row this session commits must be
    /// stamped after it. See [`Writer::resume_source`].
    floor_ts: Option<i64>,
    /// This source's stagger identity — its canonical label set at
    /// `add_source`, which [`set_identity`](Self::set_identity) does not
    /// change. Held here
    /// so the seal policy can desync tables ACROSS sources as well as
    /// within one; see `stagger_bucket`.
    stagger_key: String,
    err: ErrorSlot,
    /// The archive this source lives in. Carried per handle so a caller
    /// holding only a source can still name its file — one `PathBuf` per
    /// source, against an archive that holds at most a handful.
    path: PathBuf,
    shadowed: ShadowCounts,
    /// This source's `dropped_ticks` as of the last [`sync`](Self::sync)
    /// (or the handle's creation), so `sync` can report the ticks dropped
    /// since then.
    synced_dropped: u64,
    /// Held only to be dropped with the handle. The writer keeps a `Weak` to
    /// it and stops this source's heartbeat once it cannot upgrade, so a
    /// handle dropped without `finalize` reads as a stopped writer, not a
    /// running one. A token rather than a message from `Drop`: `send` would
    /// block on the bounded channel, and `try_send` can lose the message.
    _alive: Arc<()>,
}

impl std::fmt::Debug for SourceWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceWriter")
            .field("source_id", &self.source_id)
            .field("path", &self.path)
            .field("floor_ts", &self.floor_ts)
            .finish_non_exhaustive()
    }
}

impl SourceWriter {
    /// The archive being written — valid and readable while it is written.
    ///
    /// Reachable only through a caller that stages per source, which no live caller
    /// uses: the recorder asks the archive directly. Kept because a recorder
    /// naming its own output is a natural use case.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The `sources` row this handle appends to.
    pub fn source_id(&self) -> i64 {
        self.source_id
    }

    #[cfg_attr(not(test), allow(dead_code))]
    /// This source's stagger identity — see `stagger_bucket`.
    pub fn stagger_key(&self) -> &str {
        &self.stagger_key
    }

    /// Hand one tick's WAL rows to the writer for this source.
    ///
    /// The single-source spelling.
    /// An archive with several sources must stage each one and commit the
    /// tick once, through [`Writer::wal_tick`]: one transaction instead of
    /// one per source.
    pub fn wal(&mut self, rows: Vec<WalRow>) -> Result<()> {
        if rows.is_empty() {
            return self.check_alive();
        }
        // The handle's half of the floor: a resumed source refuses, here and
        // now, a row at or before the newest row the source has held. The writer
        // thread enforces the same rule for rows that arrive through
        // `Writer::wal_tick`, which has no handle to ask.
        if let Some(floor) = self.floor_ts {
            if let Some(r) = rows.iter().find(|r| r.ts <= floor) {
                return Err(Error::TimelineBackwards {
                    source_id: self.source_id,
                    ts: r.ts,
                    floor,
                });
            }
        }
        self.send(Msg::Wal {
            ticks: vec![(self.source_id, rows)],
        })
    }

    /// The newest row timestamp the source has held, including one a
    /// delete removed (FORMAT.md §3.7), when this handle resumed a source;
    /// every row must be stamped after it.
    pub fn floor_ts(&self) -> Option<i64> {
        self.floor_ts
    }

    /// How many of this source's appends have been dropped for arriving at
    /// or below their stream's newest row, sealed or live, as it stood before
    /// the tick that carried them.
    ///
    /// A non-zero count is a producer appending out of order within a stream,
    /// which this container does not support. Below the newest sealed row such
    /// a row cannot be read: the watermark that keeps the seal seam free of
    /// duplicates shadows it exactly as it shadows an already-sealed row.
    /// Below the newest live row it could be read, but a reader that tails the
    /// stream by timestamp, such as a replication publisher, has already passed
    /// it. At the newest row's timestamp it would collide with that row. The
    /// writer drops it and logs once per stream. Within one tick a stream's
    /// rows may arrive in any order; a second row at one timestamp in the tick
    /// is dropped. A different stream or a different source has its own bound
    /// and is not affected.
    ///
    /// Counted rather than returned because an append is deliberately
    /// fire-and-forget: reporting per call would make every tick a
    /// round-trip to the writer thread, which is the cost the bound-1
    /// channel exists to avoid. Read it after a [`sync`](Self::sync) for a
    /// count that includes everything handed over so far.
    pub fn dropped_out_of_order(&self) -> u64 {
        self.dropped().rows
    }

    /// How many of this source's caller rows ([`caller_rows`](Self::caller_rows))
    /// have been dropped for arriving below their name's floor, as it stood
    /// before the call that carried them.
    ///
    /// A name's rows append in `ts` order: several may share the newest
    /// `ts`, and within one call they may arrive in any order, but a row
    /// below the newest is dropped. When the name's newest rows are not in
    /// the file, because retention removed them or a time-bounded copy left
    /// them out, the next row must be above them (FORMAT.md §3.7). Counted, not
    /// returned, for the reason [`dropped_out_of_order`](Self::dropped_out_of_order)
    /// gives.
    pub fn dropped_caller_rows_out_of_order(&self) -> u64 {
        self.dropped().caller_rows
    }

    /// How many ticks carrying rows of this source have been dropped
    /// because their commit failed after the writer's retries.
    ///
    /// An acknowledged append is not yet durable: a tick is committed on the
    /// writer thread after the call returns, and a commit that keeps failing
    /// (a disk returning `EIO`, a full filesystem) is dropped and counted
    /// here, and the next [`sync`](Self::sync) returns an error for it. The
    /// writer stops after 30 failures in a row of commits or caller-row
    /// floor reads; only a tick that commits resets that run. A tick naming several sources
    /// counts once for each. Read it after a [`sync`](Self::sync) for a
    /// count that includes everything handed over so far.
    pub fn dropped_ticks(&self) -> u64 {
        self.dropped().ticks
    }

    /// Per stream of this source, how many seals have been deferred since
    /// the stream last sealed.
    ///
    /// A seal is deferred when its commit fails after the writer's retries,
    /// or when the encoder returns an error for the stream. The stream's
    /// rows stay live, and seal with the next seal that names the stream; a
    /// seal that commits removes the stream from the map. The other streams
    /// of a batch seal whatever the encoder does with one of them. A count
    /// that keeps rising is a seal that will not succeed.
    ///
    /// Deferral has no cap. While an encoder keeps refusing a stream, every
    /// seal that names it reads and encodes all of the stream's live rows
    /// again, so the work per seal and the live rows held in the file grow
    /// with the time since the stream last sealed, and a reader of the tail
    /// materializes them all. Watch this count to bound that.
    pub fn deferred_seals(&self) -> BTreeMap<String, u64> {
        self.dropped().deferred_seals
    }

    fn dropped(&self) -> Dropped {
        dropped_of(&self.shadowed, self.source_id)
    }

    /// Hand one seal batch (= one transaction) to the writer, as the streams
    /// to seal. Blocks while the channel is full: that is the intended
    /// backpressure signal.
    ///
    /// Each stream's live rows become one segment, however many there are.
    /// A caller that asks for a seal when [`SegmentAccount::is_due`]
    /// says so can still get a segment past its policy's `max_rows`: rows
    /// that arrive between two seal checks all go into the next segment.
    /// [`seal_capped`](Self::seal_capped) bounds that.
    ///
    /// [`SegmentAccount::is_due`]: crate::seal::SegmentAccount::is_due
    pub fn seal(&mut self, batch: Vec<String>) -> Result<()> {
        self.seal_capped(batch, usize::MAX)
    }

    /// [`seal`](Self::seal), with no segment holding more than `max_rows`
    /// WAL rows. A stream with more live rows than that is sealed as
    /// consecutive segments of `max_rows` rows each, oldest first, and a
    /// last one with the remainder: 7 live rows at `max_rows = 2` become
    /// segments of 2, 2, 2 and 1 rows. All of them, for every stream in the
    /// batch, commit in the batch's one transaction. A `max_rows` of 0 is
    /// taken as 1.
    ///
    /// Pass the policy's `max_rows` ([`SealPolicy::max_rows`]). The cap is
    /// on WAL rows, which is what the catalog's `rows` counts, not on the
    /// parquet rows an encoder writes for them.
    ///
    /// Only the row cap is applied here. The byte cap and the age bound
    /// stay triggers: they decide when the caller asks for a seal, and a
    /// split does not look at them. The writer does not have the byte
    /// estimate the caller's account charged for each row, and splitting
    /// by a different measure would put the edges where the account did
    /// not.
    ///
    /// Every part after the first is encoded with
    /// [`SegmentEncoder::encode_after`], which an encoder whose rows depend
    /// on earlier rows must implement. If a part's segment does not hold
    /// every row it was given at the edges it shares with its neighbours
    /// (it dropped a row there, or returned no segment), the split is
    /// abandoned for that stream and its live rows are sealed as one
    /// segment, as `seal` would: a dropped row inside the run would
    /// otherwise sit below a later part's watermark, out of every segment
    /// and every read.
    ///
    /// [`SealPolicy::max_rows`]: crate::seal::SealPolicy::max_rows
    /// [`SegmentEncoder::encode_after`]: crate::segment::SegmentEncoder::encode_after
    pub fn seal_capped(&mut self, batch: Vec<String>, max_rows: usize) -> Result<()> {
        if batch.is_empty() {
            return self.check_alive();
        }
        self.send(Msg::Seal {
            source_id: self.source_id,
            batch,
            max_rows: max_rows.max(1),
        })
    }

    /// Insert a segment built elsewhere at this stream's next `seq`.
    ///
    /// The other entrance to the seal path. [`seal`](Self::seal) says "encode
    /// what is in the WAL"; this says "here are the bytes". It is what makes a
    /// replication catch-up cheap — shipping a sealed segment costs far less
    /// than replaying the rows that built it — and it is equally the way to
    /// splice a segment from another archive into a live one.
    ///
    /// **The bytes are not checked against anything.** A seal runs
    /// [`segment::materialize`](crate::segment::materialize) because it has the
    /// input rows to check the encoder's answer against; here there are none,
    /// and `meta` is taken on trust exactly as
    /// [`rewrite::copy_sources_into`](crate::rewrite::copy_sources_into) takes
    /// a segment it carries across. `meta` must describe the **segment**, never
    /// some other rows — see [`Segment`](crate::segment::Segment).
    ///
    /// What *is* checked is where the segment lands:
    ///
    /// * A segment wholly at or below the stream's newest sealed row is
    ///   **already held**, and this returns `Ok(false)`. That is the normal
    ///   outcome of a reconnect, not a failure.
    /// * A segment *straddling* it is refused. Its rows below the watermark
    ///   could never be read (FORMAT.md §3.3), and splitting it would mean
    ///   decoding it.
    /// * A segment whose span reaches an unsealed row already in the WAL is
    ///   refused. A seal earns the right to prune by having encoded exactly
    ///   the rows it covers; this one proves nothing about those rows, so
    ///   adopting it would shadow rows no segment holds.
    ///
    /// Unlike `wal` and `seal` this is **not** fire-and-forget: it waits for
    /// the writer. A caller applying a stream of segments cannot usefully learn
    /// about a refusal several segments later, and the bytes are in the message
    /// rather than in the WAL, so there is nothing to retry from.
    pub fn adopt_segment(
        &mut self,
        stream: &str,
        meta: &SegmentMeta,
        bytes: &[u8],
        caller_index: Option<&[u8]>,
    ) -> Result<bool> {
        let (reply_tx, reply_rx) = sync_channel(0);
        if self
            .tx
            .send(Msg::AdoptSegment {
                source_id: self.source_id,
                segment: Box::new(Adopted {
                    stream: stream.to_string(),
                    meta: *meta,
                    bytes: bytes.to_vec(),
                    caller_index: caller_index.map(<[u8]>::to_vec),
                }),
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(take_writer_error(&self.err));
        }
        match reply_rx.recv() {
            Ok(adopted) => adopted,
            // The writer died between accepting the message and replying.
            Err(_) => Err(take_writer_error(&self.err)),
        }
    }

    /// Make this source, just added, a replicated copy's (WIRE.md §2.1). See
    /// [`Writer::continue_replica`].
    pub(crate) fn replicate(&mut self) -> Result<()> {
        let source_id = self.source_id;
        self.request(|reply| Msg::Replicate {
            source_id,
            alive: None,
            reply,
        })
        .map(|_| ())
    }

    /// Whether this replicated copy's source has been poisoned: the writer
    /// dropped a tick, a row or an entry for it, and refuses its later
    /// writes. The file holds what was written before the drop, so a resume
    /// request built from it lies below the hole.
    pub(crate) fn poisoned(&self) -> bool {
        is_poisoned(&self.shadowed, self.source_id)
    }

    /// Set `stream` to the sync point `at` (WIRE.md §4.7), waiting for the
    /// writer. Only on a replicated copy.
    pub(crate) fn sync_to(&mut self, stream: &str, at: i64) -> Result<Synced> {
        let stream = stream.to_string();
        let source_id = self.source_id;
        self.request(|reply| Msg::SyncStream {
            source_id,
            stream,
            at,
            reply,
        })
    }

    /// Insert segments of `stream`, each of which replaces this copy's live
    /// rows in `(after, meta.last_ts]` (WIRE.md §4.8), in one transaction,
    /// waiting for the writer, and return the live rows they deleted below
    /// their `first_ts`. Each part is checked against the copy as the parts
    /// before it leave it; one that fails the check commits none of them.
    pub(crate) fn adopt_segments_after(
        &mut self,
        stream: &str,
        parts: Vec<AfterPart>,
    ) -> Result<u64> {
        let parts = parts
            .into_iter()
            .map(|p| AdoptedAfter {
                after: p.after,
                segment: Adopted {
                    stream: stream.to_string(),
                    meta: p.meta,
                    bytes: p.bytes,
                    caller_index: p.caller_index,
                },
            })
            .collect();
        let source_id = self.source_id;
        self.request(|reply| Msg::AdoptAfter {
            source_id,
            parts,
            reply,
        })
    }

    /// Clear this source's `complete` flag, waiting for the writer.
    pub(crate) fn mark_incomplete(&mut self) -> Result<()> {
        let source_id = self.source_id;
        self.request(|reply| Msg::MarkIncomplete { source_id, reply })
    }

    /// Send a message that replies, and wait for the reply.
    fn request<T>(&self, msg: impl FnOnce(SyncSender<Result<T>>) -> Msg) -> Result<T> {
        let (reply_tx, reply_rx) = sync_channel(0);
        if self.tx.send(msg(reply_tx)).is_err() {
            return Err(take_writer_error(&self.err));
        }
        match reply_rx.recv() {
            Ok(answer) => answer,
            Err(_) => Err(take_writer_error(&self.err)),
        }
    }

    /// Merge `patch` into this source's metadata, ordered with the ticks
    /// around it and committed on its own. Fire-and-forget like `wal`.
    ///
    /// Metadata is not the recording: a patch that cannot be applied — a
    /// lock that outlasts the retries, a source the writer cannot find — is
    /// logged and skipped, never a reason to stop the writer. A caller that
    /// must know it landed follows with [`sync`](Self::sync) and reads it
    /// back.
    pub fn update_metadata(&mut self, patch: BTreeMap<String, String>) -> Result<()> {
        if patch.is_empty() {
            return self.check_alive();
        }
        self.send(Msg::UpdateMetadata {
            source_id: self.source_id,
            patch,
        })
    }

    /// Replace this source's labels and metadata with these, ordered with
    /// the ticks around it and committed on its own. Fire-and-forget like
    /// `wal`, and never fatal, for the reason
    /// [`update_metadata`](Self::update_metadata) gives.
    ///
    /// Both maps are replaced whole, so a key absent from them is removed,
    /// except the keys this writer maintains, `encoder` and
    /// `writer_sessions`, which keep their stored values where the source has
    /// them; `events` is written
    /// as given, including a `writer_session` event dendro appended at a
    /// resume (see
    /// [`ArchiveMut::set_source_identity`](crate::archive::ArchiveMut::set_source_identity)).
    /// A recording adds keys with `update_metadata`; this is for a caller
    /// carrying an identity somebody else changed, such as a replication
    /// subscriber applying a
    /// [`SourceUpdate`](crate::replicate::Frame::SourceUpdate).
    pub fn set_identity(
        &mut self,
        labels: BTreeMap<String, String>,
        metadata: BTreeMap<String, String>,
    ) -> Result<()> {
        self.send(Msg::SetIdentity {
            source_id: self.source_id,
            labels,
            metadata,
        })
    }

    /// Record one clock-drift observation for this source, ordered with the
    /// ticks around it and committed on its own. Fire-and-forget like
    /// [`wal`](Self::wal).
    ///
    /// The writer already records these at every seal and at finalize
    /// (FORMAT.md §5), so a recording needs this never. It is for a caller
    /// carrying a series somebody else observed: a replication subscriber has
    /// to land the publisher's observations, because its own seals fall in
    /// different places and would summarize the same rows at different
    /// timestamps.
    ///
    /// At most one observation per `(source, ts)`, first one wins — the
    /// schema decides that, not this call.
    pub fn clock_offset(&mut self, ts: i64, offset_ns: i64) -> Result<()> {
        self.send(Msg::ClockOffset {
            source_id: self.source_id,
            ts,
            offset_ns,
        })
    }

    /// Append rows to the caller's time-keyed store for `stream`, ordered
    /// with the ticks around them and committed on their own. Fire-and-forget
    /// like [`wal`](Self::wal): a transient failure is retried, and a run of
    /// dropped commits stops the writer the way dropped ticks do. See
    /// [`CallerRow`] for what the store is.
    ///
    /// A row whose `ts` is below the name's newest is dropped and counted in
    /// [`dropped_caller_rows_out_of_order`](Self::dropped_caller_rows_out_of_order).
    /// Rows at the newest `ts` are kept, so several may share one.
    pub fn caller_rows(&mut self, stream: impl Into<String>, rows: Vec<CallerRow>) -> Result<()> {
        if rows.is_empty() {
            return self.check_alive();
        }
        self.send(Msg::CallerRows {
            source_id: self.source_id,
            stream: stream.into(),
            rows,
        })
    }

    /// Ask the writer to apply retention at `cutoff_ts`.
    ///
    /// It goes through the writer thread rather than a second connection for
    /// the same reason everything else does: the writer OWNS this file, and
    /// [`ArchiveMut::open`](crate::archive::ArchiveMut::open) on a file it holds is refused
    /// as `InUse`. Readers are unaffected either way; WAL mode
    /// lets them proceed while this commits.
    ///
    /// Not fire-and-forget, unlike `wal` and `seal`: it waits for the writer
    /// thread to run the pass and returns what it removed, or its error.
    ///
    /// The pass keeps every live row, whatever its timestamp, and counts the
    /// ones before the cutoff in [`Evicted::kept_live_rows`]; see
    /// [`ArchiveMut::evict_before`](crate::archive::ArchiveMut::evict_before).
    ///
    /// A stream whose last [`seal`](Self::seal) was deferred is sealed first,
    /// with that seal's retries, so the rows it seals can be evicted. After
    /// the first deferred stream whose retry fails with a retryable error,
    /// the remaining ones are not tried, so a pass waits for at most one
    /// retry schedule before its own commit; those stay deferred and are
    /// retried before the next pass. A stream whose retried seal fails with an error that is not
    /// retryable, such as an encoder error, is logged and no longer
    /// deferred. Either way the pass evicts the stream's segments and keeps
    /// its live rows, as for any stream. This applies to every eviction
    /// spelling.
    pub fn evict_before(&mut self, cutoff_ts: i64) -> Result<Evicted> {
        self.evict(cutoff_ts, None, None)
    }

    /// [`evict_before`](Self::evict_before), cutting each name's caller rows
    /// where `floor` says rather than at the cutoff. The writer-side spelling
    /// of
    /// [`ArchiveMut::evict_before_with_floor`](crate::archive::ArchiveMut::evict_before_with_floor);
    /// see [`CallerRowFloor`](crate::archive::CallerRowFloor).
    pub fn evict_before_with_floor(
        &mut self,
        cutoff_ts: i64,
        floor: CallerRowFloorFn,
    ) -> Result<Evicted> {
        self.evict(cutoff_ts, None, Some(floor))
    }

    /// [`evict_before`](Self::evict_before), restricted to the streams `evict`
    /// accepts.
    ///
    /// **The predicate selects what is REMOVED**, matching the verb in the
    /// name. It was called `keep` here, which inverted it: a caller following
    /// the doc deleted precisely the streams it meant to retain, silently and
    /// irreversibly.
    ///
    /// The writer-side spelling of
    /// [`ArchiveMut::evict_streams_before`](crate::archive::ArchiveMut::evict_streams_before),
    /// and the one to use while the writer runs: a `ArchiveMut::open` on a file
    /// this thread holds is refused as `InUse`.
    pub fn evict_streams_before(&mut self, cutoff_ts: i64, keep: StreamFilter) -> Result<Evicted> {
        self.evict(cutoff_ts, Some(keep), None)
    }

    /// [`evict_streams_before`](Self::evict_streams_before) with a
    /// [`CallerRowFloorFn`], asked only for the names `evict` accepts.
    pub fn evict_streams_before_with_floor(
        &mut self,
        cutoff_ts: i64,
        evict: StreamFilter,
        floor: CallerRowFloorFn,
    ) -> Result<Evicted> {
        self.evict(cutoff_ts, Some(evict), Some(floor))
    }

    /// Both spellings, and the reply that makes the count reachable.
    ///
    /// Synchronous, unlike the other hand-offs: a retention pass is not on the
    /// append path, and a caller running one wants to know what it did — that
    /// is the difference between "the window moved" and "nothing was old enough
    /// yet", and a size-bounded policy needs it to decide whether to cut again.
    fn evict(
        &mut self,
        cutoff_ts: i64,
        streams: Option<StreamFilter>,
        floor: Option<CallerRowFloorFn>,
    ) -> Result<Evicted> {
        let (tx, rx) = sync_channel(0);
        self.send(Msg::Evict {
            source_id: self.source_id,
            cutoff_ts,
            streams,
            floor,
            reply: tx,
        })?;
        rx.recv().map_err(|_| take_writer_error(&self.err))?
    }

    /// Delete the live WAL rows of this source's streams that `discard`
    /// accepts, the rows after each stream's newest sealed row or every row
    /// of a stream with no segment, keeping the streams' segments, and
    /// return how many rows were deleted. The
    /// writer-side spelling of
    /// [`ArchiveMut::discard_live_rows`](crate::archive::ArchiveMut::discard_live_rows).
    ///
    /// A deferred seal of those streams is dropped. The stream's timestamps
    /// strictly increase for the life of its source (FORMAT.md §3.7): a row
    /// written afterwards at or below a discarded row is dropped and counted
    /// in [`dropped_out_of_order`](Self::dropped_out_of_order) by this
    /// writer, and refused as [`Error::TimelineBackwards`] by a later writer
    /// that resumes the source, whose floor includes it. The discard is
    /// not replicated: a subscriber that already received the rows keeps
    /// them.
    /// Waits for the writer thread, as eviction does. A failed discard
    /// deletes nothing and does not stop the writer.
    pub fn discard_live_rows(&mut self, discard: StreamFilter) -> Result<usize> {
        let (tx, rx) = sync_channel(0);
        self.send(Msg::DiscardLive {
            source_id: self.source_id,
            streams: discard,
            reply: tx,
        })?;
        rx.recv().map_err(|_| take_writer_error(&self.err))?
    }

    /// Block until everything handed off so far has been handled, and
    /// report ticks of this source that were dropped.
    ///
    /// Returns [`Error::DroppedTicks`] when a tick of this source, sent
    /// through any handle or [`Writer::wal_tick`] before the call, was
    /// dropped since the previous `sync` on this handle, or since the handle
    /// was created (its commit failed after the writer's retries;
    /// [`dropped_ticks`](Self::dropped_ticks) counts it). So an `Ok` means
    /// no tick of this source sent since then was dropped for a failed
    /// commit. A tick sent from another thread while `sync` runs may be
    /// reported by this `sync` instead of the next. Rows dropped as out of
    /// order are counted by
    /// [`dropped_out_of_order`](Self::dropped_out_of_order) and do not make
    /// `sync` an error. Caller rows and clock offsets whose commit failed
    /// after the retries are not reported here either. The writer goes on
    /// after [`Error::DroppedTicks`]. 30 failures in a row of commits (ticks,
    /// caller rows or clock offsets) or of caller-row floor reads stop the
    /// writer, and then this returns the writer's error.
    ///
    /// The append hand-offs queue work and return immediately, so a caller
    /// that opens a second handle on the file right after a hand-off, for a
    /// status report or a dump, can see the state from before its own last
    /// call.
    /// `sync` waits until the writer has handled every message sent before
    /// it: the channel is FIFO and the writer is single-threaded, so the
    /// reply is sent only after every earlier message, including other
    /// sources' queued work on a shared writer.
    pub fn sync(&mut self) -> Result<()> {
        self.barrier()?;
        // A tick whose commit failed after the retries is dropped and the
        // writer goes on, so the barrier alone would report `Ok` for it
        // (finding 5 of docs/journal/2026-11-18-storage-audit.md). The count
        // was raised before the writer replied to the barrier, so it covers
        // every tick sent before it.
        let now = self.dropped_ticks();
        let dropped = now.saturating_sub(self.synced_dropped);
        self.synced_dropped = now;
        if dropped > 0 {
            return Err(Error::DroppedTicks {
                source_id: self.source_id,
                count: dropped,
            });
        }
        Ok(())
    }

    /// [`sync`](Self::sync) without its check for dropped ticks: block until
    /// everything handed off so far has been handled, and return the
    /// writer's error if it exited. The replication subscriber uses it: a
    /// resumed source stops on a dropped write, and a fresh source's dropped
    /// write is not reported.
    pub(crate) fn barrier(&mut self) -> Result<()> {
        let (tx, rx) = sync_channel(0);
        self.send(Msg::Sync(tx))?;
        // A closed reply channel means the writer exited before it reached this
        // barrier, which is exactly the case a caller is syncing to find out
        // about. Discarding it — `let _ = rx.recv()` — made `sync` report
        // success for work that was never committed, so a failed seal reached
        // the caller as `Ok(())` and only surfaced on some later send.
        rx.recv().map_err(|_| take_writer_error(&self.err))
    }

    /// Record this source's final clock offset and mark it complete.
    ///
    /// Consumes the handle, which is what releases its sender: the writer
    /// thread ends when the last handle and the archive's master sender are
    /// gone, so a handle kept alive past its finalize would stall the join.
    /// **Synchronous**, unlike the per-tick hand-offs. It used to queue and
    /// return `Ok(())` with nothing committed, so the only way to learn that
    /// the final transaction had failed was `Writer::join`, which is easy to
    /// omit because `Drop` looks like it handles things — and `Drop` cannot
    /// return an error, so it turns the failure into a log line. A caller that
    /// skipped the join got a silent downgrade from "finished archive" to
    /// "recovery artifact".
    ///
    /// A barrier costs nothing here: this is the last thing a source does.
    ///
    /// A tick dropped since the last [`sync`](Self::sync) is not reported
    /// here, and the handle is consumed; call `sync` before `finalize` to
    /// learn of it.
    pub fn finalize(self, clock_offset: (i64, i64)) -> Result<()> {
        self.finalize_with(Some(clock_offset))
    }

    /// [`finalize`](Self::finalize) with no final clock observation, for a
    /// replication subscriber whose publisher sent none.
    pub(crate) fn finalize_without_offset(self) -> Result<()> {
        self.finalize_with(None)
    }

    fn finalize_with(mut self, clock_offset: Option<(i64, i64)>) -> Result<()> {
        self.send(Msg::Finalize {
            source_id: self.source_id,
            clock_offset,
        })?;
        // The handle still holds its sender until this returns, so the writer
        // cannot exit on the last-handle rule before answering. The barrier,
        // not `sync`: the finalize itself has committed by now. A drop
        // before it is reported only by a `sync` called before `finalize`.
        self.barrier()
    }

    /// Report a writer that has already failed, on a hand-off that sends
    /// nothing. Without it, writer health would only be polled when there is
    /// something to write, and a source whose writer died would go on
    /// reporting success for every empty tick in between.
    fn check_alive(&mut self) -> Result<()> {
        // The shared error slot is the only signal available here: the thread
        // belongs to the archive, so this cannot ask whether it has finished,
        // and it deliberately does not send — a probe message would be a write
        // on a path whose whole point is that it has nothing to write. A
        // writer that exited *cleanly* while this handle is live is therefore
        // invisible here, which cannot happen today because the only clean
        // exit is `Shutdown`, sent last.
        match self.err.lock() {
            Ok(guard) if guard.is_some() => Err(Error::Writer(guard.clone().expect("is_some"))),
            _ => Ok(()),
        }
    }

    fn send(&mut self, msg: Msg) -> Result<()> {
        if self.tx.send(msg).is_ok() {
            return Ok(());
        }
        // The receiver is gone, so the writer has exited (it exits its receive
        // loop on the first error). The thread stored its error on the way out
        // — see `ErrorSlot` — so report that rather than logging per-tick
        // against a broken source.
        Err(take_writer_error(&self.err))
    }
}

/// Read the writer thread's stored failure, or a generic one if it exited
/// without storing one (a clean exit that a handle nonetheless outlived).
fn take_writer_error(slot: &ErrorSlot) -> Error {
    match slot.lock().ok().and_then(|guard| guard.clone()) {
        Some(e) => Error::Writer(e),
        None => Error::WriterGone,
    }
}

/// Backoff between attempts at a container operation that failed with a
/// condition that can clear on its own ([`Error::is_retryable`]): another
/// connection's lock, a full disk, an interrupted call. Three attempts over
/// ~310 ms, on the writer thread — which backpressures the append loop
/// through the bound-1 channel for that long, a bounded cost against losing
/// the tick.
const RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(250),
];

/// How many failures in a row of commits (ticks, caller rows or clock
/// offsets) or caller-row floor reads the writer allows before it stops;
/// only a tick commit resets the count. A lock or a full disk that clears
/// within a few seconds costs the data those failures held and nothing
/// else; one that does not clear is a failure the caller must hear about
/// rather than an archive that holds nothing without reporting it.
const MAX_CONSECUTIVE_DROPPED_TICKS: u32 = 30;

/// Run `op`, which calls the caller's code on the writer thread (a stream
/// filter, a caller-row floor), and return a panic in it as an error that
/// names the panic. Without this the panic ends the writer thread, and every
/// handle reports only that the writer is gone. A panic inside a
/// transaction's closure drops the transaction, so nothing is written.
fn guarded<T>(what: &str, op: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(op)).unwrap_or_else(|payload| {
        Err(Error::Message(format!(
            "{what} failed: the caller's closure panicked: {}",
            crate::segment::panic_message(&*payload)
        )))
    })
}

/// Run `op`, retrying on a retryable failure per [`RETRY_BACKOFF`]. Any other
/// failure — and a retryable one that outlasts the schedule — is returned as
/// is, for the caller to classify.
fn with_retries<T>(what: &str, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(e) if e.is_retryable() && attempt < RETRY_BACKOFF.len() => {
                warn!(
                    "{what} failed ({e}); retrying in {:?}",
                    RETRY_BACKOFF[attempt]
                );
                std::thread::sleep(RETRY_BACKOFF[attempt]);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// What the writer tracks to decide between "warn and carry on" and "stop".
#[derive(Default)]
struct WriterHealth {
    consecutive_dropped: u32,
    /// Likewise for a resumed source whose rows fall at or before its floor.
    warned_floors: BTreeSet<i64>,
    /// Streams already warned about for an out-of-order append, so a
    /// producer that is late every tick logs once rather than every tick.
    warned_shadowed: BTreeSet<(i64, String)>,
    /// Likewise for caller rows below their name's floor.
    warned_caller_rows: BTreeSet<(i64, String)>,
}

/// The floor a caller-row name's next rows must clear: a row is admitted at
/// `ts > floor`, or at `ts == floor` while the name still holds rows there.
#[derive(Clone, Copy)]
struct CallerFloor {
    floor: Option<i64>,
    /// Whether rows at exactly `floor` are admitted: the name holds rows at
    /// its newest `ts`. Not when retention removed them or a copy left them
    /// out, and `floor` is their `ts` from `bounds`.
    at_floor: bool,
}

impl CallerFloor {
    fn read(db: &ArchiveMut, source_id: i64, name: &str) -> Result<Self> {
        let (held, bound) = db.caller_row_floor(source_id, name)?;
        Ok(match (held, bound) {
            (Some(h), Some(b)) if b > h => CallerFloor {
                floor: Some(b),
                at_floor: false,
            },
            (Some(h), _) => CallerFloor {
                floor: Some(h),
                at_floor: true,
            },
            (None, b) => CallerFloor {
                floor: b,
                at_floor: false,
            },
        })
    }

    fn admits(&self, ts: i64) -> bool {
        match self.floor {
            None => true,
            Some(f) => ts > f || (self.at_floor && ts == f),
        }
    }

    /// The floor after rows up to `newest` were committed.
    fn after(&self, newest: i64) -> Self {
        CallerFloor {
            floor: Some(self.floor.map_or(newest, |f| f.max(newest))),
            at_floor: true,
        }
    }
}

impl WriterHealth {
    /// A tick committed. Only a tick ends a run of failures: a clock
    /// offset or caller rows committing between failed ticks says nothing
    /// about whether ticks can land.
    fn committed(&mut self) {
        self.consecutive_dropped = 0;
    }

    /// Count an append dropped as out of order. `bound` is the stream's
    /// newest row before the tick, or `None` for a second row at one
    /// timestamp within the tick. Logged once per stream.
    fn count_shadowed(
        &mut self,
        shadowed: &ShadowCounts,
        source_id: i64,
        stream: &str,
        ts: i64,
        bound: Option<i64>,
    ) {
        if let Ok(mut counts) = shadowed.lock() {
            counts.entry(source_id).or_default().rows += 1;
        }
        if self.warned_shadowed.insert((source_id, stream.to_string())) {
            let why = match bound {
                Some(n) => format!("at or below the newest row the stream already holds ({n})"),
                None => "a second row at that timestamp in one tick".to_string(),
            };
            warn!(
                "source {source_id}, stream {stream}: dropped an append at {ts}, {why}. Append \
                 in order per stream; later drops on this stream are counted, not logged"
            );
        }
    }

    /// Count caller rows dropped for arriving below their name's floor.
    /// Logged once per name.
    fn count_late_caller_rows(
        &mut self,
        shadowed: &ShadowCounts,
        source_id: i64,
        name: &str,
        n: u64,
    ) {
        if let Ok(mut counts) = shadowed.lock() {
            counts.entry(source_id).or_default().caller_rows += n;
        }
        if self
            .warned_caller_rows
            .insert((source_id, name.to_string()))
        {
            warn!(
                "source {source_id}, caller rows {name}: dropped {n} row(s) below the newest \
                 row the name has held. Append caller rows in ts order per name; later \
                 drops are counted, not logged"
            );
        }
    }

    /// A commit (a tick, caller rows or a clock offset) or a caller-row
    /// floor read failed after retries. `Err` once that has happened
    /// [`MAX_CONSECUTIVE_DROPPED_TICKS`] times in a row.
    fn dropped(&mut self, e: Error) -> Result<()> {
        self.consecutive_dropped += 1;
        warn!(
            "a write failed after retries ({e}); {} consecutive",
            self.consecutive_dropped
        );
        if self.consecutive_dropped >= MAX_CONSECUTIVE_DROPPED_TICKS {
            return Err(Error::Message(format!(
                "the archive writer had {} consecutive failures (commits of ticks, caller \
                 rows or clock offsets, or caller-row floor reads); last error: {e}",
                self.consecutive_dropped
            )));
        }
        Ok(())
    }
}

/// Commit one tick's rows for every source in the archive.
///
/// The whole tick is one transaction on the happy path (one fsync). When that
/// fails on a constraint — a source repeating a `(stream, ts)` it already
/// committed, which the `wal` primary key refuses — the failure is one
/// source's, so the tick is re-committed per source and only the colliding
/// source loses its rows. Before this, the batched commit meant one source's
/// bad tick failed every source in the archive, permanently, and told the
/// culprit `Ok`.
#[allow(clippy::too_many_arguments)]
fn commit_tick(
    db: &mut ArchiveMut,
    ticks: &[(i64, Vec<WalRow>)],
    floors: &BTreeMap<i64, i64>,
    newest: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    shadowed: &ShadowCounts,
    replicas: &BTreeSet<i64>,
    health: &mut WriterHealth,
) -> Result<()> {
    // A replicated copy's rows are all or nothing per source and tick. A row
    // the checks below would drop means the copy and its publisher disagree,
    // so the source's whole entry is dropped and the source poisoned: a later
    // row committed past the hole would put the copy's newest row, and so its
    // resume request, above rows it never received.
    let screened: Vec<(i64, Vec<WalRow>)>;
    let ticks: &[(i64, Vec<WalRow>)] = if ticks.iter().any(|(id, _)| replicas.contains(id)) {
        let mut keep = Vec::with_capacity(ticks.len());
        for (source_id, rows) in ticks {
            if replicas.contains(source_id) {
                if is_poisoned(shadowed, *source_id) {
                    continue;
                }
                let bound = newest.get(source_id);
                let mut seen = BTreeSet::new();
                let refused = rows.iter().any(|r| {
                    bound
                        .and_then(|b| b.get(&r.stream))
                        .is_some_and(|n| r.ts <= *n)
                        || !seen.insert((r.stream.as_str(), r.ts))
                });
                if refused {
                    poison(shadowed, *source_id);
                    warn!(
                        "source {source_id}: a replicated copy's tick held a row at or below \
                         its stream's newest; the tick was dropped and the source takes no \
                         more writes until it is resumed"
                    );
                    continue;
                }
            }
            keep.push((*source_id, rows.clone()));
        }
        screened = keep;
        &screened
    } else {
        ticks
    };
    let poison_replicas = |ticks: &[(i64, Vec<WalRow>)]| {
        for (source_id, _) in ticks {
            if replicas.contains(source_id) {
                poison(shadowed, *source_id);
            }
        }
    };
    // The writer's half of the resume floor (the handle checks `wal`; this
    // covers `wal_tick`, which has no handle to ask): a resumed source's rows
    // at or before the newest row it has held are that source's problem,
    // dropped and warned once, like a collision.
    let mut kept: Vec<(i64, Vec<WalRow>)> = Vec::with_capacity(ticks.len());
    for (source_id, rows) in ticks {
        match floors.get(source_id) {
            Some(floor) if rows.iter().any(|r| r.ts <= *floor) => {
                if health.warned_floors.insert(*source_id) {
                    let ts = rows.iter().map(|r| r.ts).min().unwrap_or(*floor);
                    warn!(
                        "{}; the tick was dropped, and later ones for this source are \
                         not logged",
                        Error::TimelineBackwards {
                            source_id: *source_id,
                            ts,
                            floor: *floor
                        }
                    );
                }
            }
            _ => kept.push((*source_id, rows.clone())),
        }
    }
    let ticks: &[(i64, Vec<WalRow>)] = if kept.len() == ticks.len() {
        ticks
    } else {
        &kept
    };

    // OUT OF ORDER. A row at or below its stream's newest row, sealed or
    // live, is dropped rather than stored, and said out loud.
    //
    // At or below the newest SEALED row it cannot be read: `live_wal`'s
    // watermark is what keeps the seal seam free of duplicates, so it shadows
    // this row exactly as it shadows one already sealed. At or below the
    // newest LIVE row it can be read, but a reader that tails the stream by
    // timestamp has already passed it: a replication publisher ships the rows
    // after the newest it sent, and never this one. At the same timestamp it
    // would collide with the row there, which costs the whole tick. See
    // `docs/journal/2026-09-11-out-of-order-appends.md`.
    //
    // The bound is the newest row before this tick, so a stream's rows may
    // arrive in any order within one tick; a second row at one
    // `(source, stream, ts)` in the tick, in the same entry or another entry
    // for the same source, is the only one of them dropped. Dropped per ROW,
    // not per tick, unlike the floor above: the floor says a whole session is
    // misaligned, while one late row among a tick's good ones is that row's
    // problem alone.
    //
    // The common tick costs a map lookup and a set insertion per row; the
    // rebuild below runs only once something is actually dropped.
    let bound = |source_id: i64, stream: &str| {
        newest
            .get(&source_id)
            .and_then(|streams| streams.get(stream))
            .copied()
    };
    let late = |source_id: i64, r: &WalRow| bound(source_id, &r.stream).is_some_and(|n| r.ts <= n);
    let repeats_within = || {
        let mut seen = std::collections::BTreeSet::new();
        ticks.iter().any(|(source_id, rows)| {
            rows.iter()
                .any(|r| !seen.insert((*source_id, r.stream.as_str(), r.ts)))
        })
    };
    let rebuilt: Vec<(i64, Vec<WalRow>)>;
    let ticks: &[(i64, Vec<WalRow>)] = if ticks
        .iter()
        .any(|(source_id, rows)| rows.iter().any(|r| late(*source_id, r)))
        || repeats_within()
    {
        let mut out: Vec<(i64, Vec<WalRow>)> = Vec::with_capacity(ticks.len());
        let mut seen = std::collections::BTreeSet::new();
        for (source_id, rows) in ticks {
            let mut keep: Vec<WalRow> = Vec::with_capacity(rows.len());
            for r in rows {
                let before = bound(*source_id, &r.stream);
                if before.is_some_and(|n| r.ts <= n) {
                    health.count_shadowed(shadowed, *source_id, &r.stream, r.ts, before);
                } else if !seen.insert((*source_id, r.stream.clone(), r.ts)) {
                    health.count_shadowed(shadowed, *source_id, &r.stream, r.ts, None);
                } else {
                    keep.push(r.clone());
                }
            }
            if !keep.is_empty() {
                out.push((*source_id, keep));
            }
        }
        rebuilt = out;
        &rebuilt
    } else {
        ticks
    };

    // Raise the bound for the rows of `sources` that committed.
    let advance = |newest: &mut BTreeMap<i64, BTreeMap<String, i64>>,
                   committed: &[(i64, Vec<WalRow>)]| {
        for (source_id, rows) in committed {
            let streams = newest.entry(*source_id).or_default();
            for r in rows {
                let n = streams.entry(r.stream.clone()).or_insert(r.ts);
                *n = (*n).max(r.ts);
            }
        }
    };

    if ticks.is_empty() {
        return Ok(());
    }
    // One commit for the whole tick, every source's rows in it (FORMAT-v6.md
    // §6): a tick lands for every source or for none. A tick naming a source
    // the archive does not hold is refused before anything is written, and
    // stops the writer with an error naming the source.
    match with_retries("committing a tick", || db.insert_wal_rows_batch(ticks)) {
        Ok(()) => {
            advance(newest, ticks);
            health.committed();
            Ok(())
        }
        Err(e) if e.is_retryable() => {
            poison_replicas(ticks);
            count_dropped_tick(shadowed, ticks);
            health.dropped(e)
        }
        Err(e) => Err(e),
    }
}

/// Re-read one source's newest-row bounds after `what` changed its rows. On
/// failure the old bounds stay, which drops rows the file would take rather
/// than accept rows below one it holds.
fn refresh_newest(
    db: &ArchiveMut,
    newest: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    source_id: i64,
    what: &str,
) {
    match db.newest_rows_of(source_id) {
        Ok(fresh) => {
            newest.insert(source_id, fresh);
        }
        Err(e) => warn!(
            "re-reading source {source_id}'s newest rows after {what} failed ({e}); its \
             streams keep their previous bounds until the next refresh or a restart"
        ),
    }
}

/// The metadata keys that append a writer session to a source whose
/// metadata is `metadata`: `WRITER_SESSIONS` with the session added, and,
/// for a resume, `EVENTS` with a `writer_session` event at the new anchor.
fn session_patch(
    db: &ArchiveMut,
    metadata: &BTreeMap<String, String>,
    clock_anchor_wall_ns: i64,
    resumed_after_ts: Option<Option<i64>>,
) -> Result<BTreeMap<String, String>> {
    use crate::keys;
    let session = db.mint_uuid()?;
    let mut sessions: Vec<serde_json::Value> = metadata
        .get(keys::WRITER_SESSIONS)
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_default();
    // Which build of this crate appended, for tracing a defect found later
    // to the sessions that had it. Provenance, not a gate: readability is
    // decided by the schema version in the header alone.
    let mut entry = serde_json::json!({
        "session": session,
        "clock_anchor_wall_ns": clock_anchor_wall_ns,
        "dendro": env!("CARGO_PKG_VERSION"),
    });
    let mut patch = BTreeMap::new();
    if let Some(after) = resumed_after_ts {
        entry["resumed_after_ts"] = serde_json::json!(after);
        // Appended to whatever events the caller already wrote, never a
        // replacement: the array is shared with them.
        let mut events: serde_json::Value = metadata
            .get(keys::EVENTS)
            .and_then(|v| serde_json::from_str(v).ok())
            .unwrap_or_else(|| serde_json::json!({ "events": [] }));
        if !events["events"].is_array() {
            events["events"] = serde_json::json!([]);
        }
        events["events"]
            .as_array_mut()
            .expect("just ensured")
            .push(serde_json::json!({
                "timestamp": clock_anchor_wall_ns,
                "description": "source resumed by a new writer session",
                "kind": "writer_session",
                "details": match after {
                    Some(ts) => format!("previous session's last row at {ts}"),
                    None => "previous session left no rows".to_string(),
                },
                "id": format!("writer_session:{session}"),
            }));
        patch.insert(keys::EVENTS.to_string(), events.to_string());
    }
    sessions.push(entry);
    patch.insert(
        keys::WRITER_SESSIONS.to_string(),
        serde_json::Value::Array(sessions).to_string(),
    );
    Ok(patch)
}

/// The writer-thread half of [`Writer::resume_source`].
fn resume_source(
    db: &mut ArchiveMut,
    source_id: i64,
    clock_anchor_wall_ns: i64,
    encoder: &(dyn SegmentEncoder + Send),
    heartbeat_every: Duration,
) -> Result<Resumed> {
    let Some(src) = db.read_sources()?.into_iter().find(|s| s.id == source_id) else {
        return Err(Error::Message(format!(
            "no source with id {source_id} to resume"
        )));
    };
    // A resuming writer must encode the way the previous one did, or the
    // stream's later segments will not decode like its earlier ones.
    crate::segment::check_encoder(source_id, &src.meta.metadata, encoder)?;
    let (_, last_ts) = db.source_time_span(source_id)?;
    // A stream's timestamps strictly increase across deletes, so the floor
    // is the newest row the source has held, not only what it holds now.
    let floor_ts = last_ts.max(db.newest_bound(source_id)?);
    if let Some(floor) = floor_ts {
        if clock_anchor_wall_ns <= floor {
            return Err(Error::TimelineBackwards {
                source_id,
                ts: clock_anchor_wall_ns,
                floor,
            });
        }
    }
    // One commit (FORMAT-v6.md §6), so a crash leaves the resume wholly
    // applied or not at all: incomplete, the session entry, and the beat.
    let patch = session_patch(db, &src.meta.metadata, clock_anchor_wall_ns, Some(last_ts))?;
    db.transaction(|tx| {
        tx.mark_incomplete(source_id)?;
        tx.patch_metadata(source_id, &patch, &[])?;
        tx.set_heartbeat_interval(source_id, interval_ns(heartbeat_every))?;
        tx.beat(&[source_id])
    })?;
    Ok(Resumed {
        labels: src.meta.labels,
        last_ts: floor_ts,
    })
}

/// An encoded segment waiting to be inserted.
struct Encoded {
    stream: String,
    seq: u64,
    meta: SegmentMeta,
    bytes: Vec<u8>,
    caller_index: Option<Vec<u8>>,
}

/// One segment built elsewhere, on its way to `adopt_segment`. `Encoded`
/// without the `seq`: the sender does not know the stream's numbering, and the
/// writer thread is the only thing that does.
pub(crate) struct Adopted {
    stream: String,
    meta: SegmentMeta,
    bytes: Vec<u8>,
    caller_index: Option<Vec<u8>>,
}

/// One `SegmentAfter` frame's segment, as the subscriber hands it to
/// [`SourceWriter::adopt_segments_after`].
pub(crate) struct AfterPart {
    pub(crate) after: i64,
    pub(crate) meta: SegmentMeta,
    pub(crate) bytes: Vec<u8>,
    pub(crate) caller_index: Option<Vec<u8>>,
}

/// An [`AfterPart`] on its way to the writer thread.
pub(crate) struct AdoptedAfter {
    after: i64,
    segment: Adopted,
}

/// The writer thread body. Every fallible operation returns `Err`; the loop
/// exits on the first error so the failure surfaces on the next hand-off
/// instead of accumulating against a broken source.
fn writer_thread(
    rx: Receiver<Msg>,
    mut db: ArchiveMut,
    err_slot: ErrorSlot,
    shadowed: ShadowCounts,
    cadence: Cadence,
    encoder: Box<dyn SegmentEncoder + Send>,
) -> Result<()> {
    // `rx` is BORROWED by the loop, not moved into it, so the receiver outlives
    // the error store below. That ordering is the whole point: a handle's send
    // fails the instant the receiver drops, and if the slot were still empty at
    // that moment the handle would report a generic "writer exited" instead of
    // the writer's own error. Holding `rx` here means the channel is still open
    // while the slot is written, so any send that fails afterwards finds it.
    match writer_loop(&rx, &mut db, &shadowed, cadence, encoder.as_ref()) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Shared, not stringified: every handle reports this same failure,
            // and flattening it to text here threw away the variant a caller
            // wants to branch on. `Error` is not `Clone` (nor is
            // `rusqlite::Error`), so the slot holds an `Arc` and the thread's
            // own return borrows the same one.
            let shared = Arc::new(e);
            *err_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared));
            Err(Error::Writer(shared))
        }
    }
}

/// How often a writer with nothing to commit wakes to check whether a full
/// sync is due (FORMAT-v6.md §7).
///
/// Every commit is followed by a data sync (`fdatasync` on Linux,
/// `F_BARRIERFSYNC` on macOS), so a committed record survives a process kill
/// and a kernel panic. A full sync (`F_FULLFSYNC` on macOS, the same call as
/// the data sync elsewhere) also flushes the drive's cache. The writer runs
/// one with the first commit after 10 s have passed since the last, and,
/// when it is not committing, at the first wake on this cadence after those
/// 10 s. So with this at 10 s, a record waits at most about 20 s for its
/// full sync; a shorter value does not make full syncs more frequent than
/// once per 10 s.
///
/// The name is from version 5, where this was SQLite's WAL checkpoint
/// cadence. A plain copy of a version 6 file needs no checkpoint: it holds
/// every record written before the copy.
pub const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10);

/// How often a writer bumps each open source's heartbeat (FORMAT.md §3.1),
/// whether or not it has rows to commit. A reader decides a writer stopped
/// after [`STOPPED_AFTER_INTERVALS`](crate::archive::STOPPED_AFTER_INTERVALS)
/// of these without a change. One small transaction per interval.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// The writer thread's timers.
#[derive(Clone, Copy, Debug)]
struct Cadence {
    checkpoint_every: Duration,
    heartbeat_every: Duration,
}

impl Cadence {
    fn checkpointing_every(checkpoint_every: Duration) -> Self {
        Self {
            checkpoint_every,
            heartbeat_every: HEARTBEAT_INTERVAL,
        }
    }
}

fn writer_loop(
    rx: &Receiver<Msg>,
    db: &mut ArchiveMut,
    shadowed: &ShadowCounts,
    cadence: Cadence,
    encoder: &(dyn SegmentEncoder + Send),
) -> Result<()> {
    let Cadence {
        checkpoint_every,
        heartbeat_every,
    } = cadence;
    // Sources added or resumed and not yet finalized, each with the liveness
    // tokens of its handles: the ones whose heartbeat this writer bumps,
    // while any of their handles lives. A list, because `resume_source` on
    // a source whose earlier handle still lives gives it a second one.
    let mut beating: BTreeMap<i64, Vec<Weak<()>>> = BTreeMap::new();
    let mut last_beat = Instant::now();
    // Next segment sequence number, per (source, stream). Keyed by both
    // because `seq` is scoped to a source's stream in the `segments` table:
    // two sources of the same host have the same stream names and each
    // needs its own sequence.
    //
    // Seeded from the file: empty on a freshly created archive, and on a
    // reopened one each stream continues where the previous writer stopped,
    // which is what keeps a resumed stream's `seq` from colliding with its
    // own past.
    let mut next_seq: BTreeMap<(i64, String), u64> = db.next_seqs()?;
    // Per resumed source, the newest row its previous session left: rows at
    // or before it are refused. See `resume_source`.
    let mut floors: BTreeMap<i64, i64> = BTreeMap::new();
    // Every stream's newest SEALED row — the watermark a reader compares
    // against. Advanced by `seal_batch`, re-read for a source after a
    // retention pass (which can evict a stream to nothing), and held here
    // rather than queried per append because an append is the hot path; see
    // `commit_tick`.
    //
    // Seeded from the catalog, which on a reopened archive is defense in
    // depth rather than the thing doing the work: a resumed source also
    // carries a FLOOR (the newest row anywhere in it), the floor is at or
    // above every one of its streams' watermarks, and the handle refuses
    // against the floor synchronously. The seeding is what keeps this map
    // true of the archive regardless, so the check here does not quietly
    // depend on a resume having happened.
    let mut watermarks: BTreeMap<i64, BTreeMap<String, i64>> = db.sealed_watermarks()?;
    // Every stream's newest row, sealed or live: the bound `commit_tick`
    // drops a late row against. Seeded from the file, advanced by each
    // commit, and re-read for a source after anything that deletes its rows
    // (retention, a discard); an adopted segment raises it in place.
    let mut newest: BTreeMap<i64, BTreeMap<String, i64>> = db.newest_rows()?;
    // Per `(source, caller-row name)`, the floor its next rows must clear.
    // Filled on a name's first rows and dropped for a source after
    // retention, which can remove a name's newest rows.
    let mut caller_floors: BTreeMap<(i64, String), CallerFloor> = BTreeMap::new();
    // Per source, the streams whose last seal was deferred, with the
    // smallest `max_rows` asked for them. `Evict` retries their seal first;
    // a stream still listed after that keeps its live rows through the
    // pass, as any stream does. A seal that commits takes its streams off
    // the list.
    let mut deferred: BTreeMap<i64, BTreeMap<String, usize>> = BTreeMap::new();
    // How many sources were opened, and how many closed cleanly.
    // `reclaim_all` runs at exit only when they match.
    let mut added: usize = 0;
    let mut finalized: usize = 0;
    // When the writer last checked for a due full sync (FORMAT-v6.md §7).
    // Advanced on every check, including ones taken while idle: the bound is
    // on elapsed time, not on arriving messages.
    let mut last_checkpoint = Instant::now();
    let mut health = WriterHealth::default();
    // Sources that are replicated copies (`Msg::Replicate`).
    let mut replicas: BTreeSet<i64> = BTreeSet::new();

    loop {
        // FORMAT-v6.md §10.6: the rebase while writing, one step per pass,
        // between messages, so it never splits a commit. Each step's pause
        // blocks the handles' sends on the bound-1 channel, which is
        // backpressure: the pause drops no tick, and a failed rebase is
        // counted in `rebases_skipped`, never as a dropped tick. A step copies
        // at most `step_bytes` of segments and stops at its deadline; the
        // index, full sync, rename and directory sync after the final step's
        // copy have none. After a step whose pause took t, no step runs for
        // `rest_factor` x t, so steps take at most about a quarter of the
        // writer's time. If that directory sync fails, later appends re-sync
        // the directory and fail while it fails, and those ticks are dropped,
        // as after any rebase.
        if let Some((trigger, Err(e))) = db.rebase_while_writing_if_due() {
            warn!("the rebase while writing ({trigger}) failed: {e}");
        }
        // `recv_timeout`, not `recv`: a writer with nothing to do still has to
        // wake to beat and to run a due full sync.
        // An incremental rebase resting between steps wakes the writer when
        // its rest ends.
        let waited = rx.recv_timeout(
            checkpoint_every
                .saturating_sub(last_checkpoint.elapsed())
                .min(heartbeat_every.saturating_sub(last_beat.elapsed()))
                .min(db.rebase_step_wait().unwrap_or(Duration::MAX)),
        );
        if last_beat.elapsed() >= heartbeat_every {
            // Best-effort, like the checkpoint: a missed beat is one a reader
            // tolerates (it waits several intervals), and failing the writer
            // over one would cost the recording.
            beating.retain(|_, handles| {
                handles.retain(|alive| alive.strong_count() > 0);
                !handles.is_empty()
            });
            if !beating.is_empty() {
                let ids: Vec<i64> = beating.keys().copied().collect();
                if let Err(e) = db.transaction(|tx| tx.beat(&ids)) {
                    warn!("failed to bump the heartbeat: {e}");
                }
            }
            last_beat = Instant::now();
        }
        if last_checkpoint.elapsed() >= checkpoint_every {
            // Best-effort: the full sync of FORMAT-v6.md §7 for a writer that
            // has stopped appending. Every commit already had its own sync,
            // so failing the writer over this one would trade every later
            // tick for the drive-cache flush.
            if let Err(e) = db.sync_if_due() {
                warn!("failed to sync the archive: {e}");
            }
            last_checkpoint = Instant::now();
        }
        let received = match waited {
            Ok(msg) => Ok(msg),
            // Nothing arrived within the wait: go round again.
            Err(RecvTimeoutError::Timeout) => continue,
            // Every handle is gone. Falls into the same arm the blocking
            // `recv` used to reach.
            Err(RecvTimeoutError::Disconnected) => Err(()),
        };
        match received {
            // Nothing to do but answer: arriving here at all means every
            // message queued before it has already been handled.
            Ok(Msg::Sync(reply)) => {
                let _ = reply.send(());
            }
            Ok(Msg::AddSource {
                seed,
                uuid,
                alive,
                reply,
            }) => {
                let inserted = add_source(db, &seed, uuid.as_deref(), encoder, heartbeat_every);
                // A failed insert is reported to the caller and does NOT kill
                // the writer: an archive's other sources are still valid,
                // and the caller decides whether to give up.
                if let Ok(id) = &inserted {
                    added += 1;
                    beating.entry(*id).or_default().push(alive);
                }
                let _ = reply.send(inserted);
            }
            Ok(Msg::ResumeSource {
                source_id,
                clock_anchor_wall_ns,
                alive,
                reply,
            }) => {
                let resumed = resume_source(
                    db,
                    source_id,
                    clock_anchor_wall_ns,
                    encoder,
                    heartbeat_every,
                );
                if let Ok(Resumed {
                    last_ts: Some(floor),
                    ..
                }) = &resumed
                {
                    floors.insert(source_id, *floor);
                }
                if resumed.is_ok() {
                    added += 1;
                    beating.entry(source_id).or_default().push(alive);
                }
                let _ = reply.send(resumed);
            }
            Ok(Msg::Wal { ticks }) => commit_tick(
                db,
                &ticks,
                &floors,
                &mut newest,
                shadowed,
                &replicas,
                &mut health,
            )?,
            #[cfg(any(test, feature = "test-support"))]
            Ok(Msg::Commits(reply)) => {
                let _ = reply.send(db.commits());
            }
            Ok(Msg::SpaceStats(reply)) => {
                let _ = reply.send(db.space_stats());
            }
            #[cfg(any(test, feature = "test-support"))]
            Ok(Msg::RebaseWhileWriting(limits, reply)) => {
                db.set_rebase_while_writing(limits);
                let _ = reply.send(());
            }
            Ok(Msg::Seal {
                source_id,
                batch,
                max_rows,
            }) => {
                // A seal that cannot commit is DEFERRED, not lost: its rows
                // are still live in the WAL, `seal_batch` re-reads them on
                // every attempt, and if the schedule runs out they stay live
                // and go out with the next batch that seals those streams,
                // or with the retry the next `Evict` makes first.
                // Nothing has to be undone — `seq` is advanced only by a
                // commit. An encoder that returns an error for a stream is not
                // retried, since it will recur: that stream is deferred and
                // counted, and the batch's other streams seal.
                match with_retries("sealing a segment batch", || {
                    seal_batch(
                        db,
                        source_id,
                        &mut next_seq,
                        &mut watermarks,
                        batch.clone(),
                        max_rows,
                        encoder,
                    )
                }) {
                    Ok(refused) => {
                        for (stream, e) in &refused {
                            warn!(
                                "seal of stream `{stream}` for source {source_id} deferred: \
                                 {e}; its rows stay live and seal with the next seal of it"
                            );
                        }
                        let refused: BTreeSet<&String> = refused.iter().map(|(s, _)| s).collect();
                        let sealed: Vec<&String> =
                            batch.iter().filter(|s| !refused.contains(s)).collect();
                        if let Some(pending) = deferred.get_mut(&source_id) {
                            for stream in &sealed {
                                pending.remove(*stream);
                            }
                        }
                        clear_deferred_seals(shadowed, source_id, sealed);
                        count_deferred_seals(shadowed, source_id, refused);
                    }
                    Err(e) if e.is_retryable() => {
                        warn!(
                            "seal of {} stream(s) for source {source_id} deferred ({e}); their \
                             rows stay in the WAL and seal with the next batch or \
                             before the next retention pass",
                            batch.len()
                        );
                        let named: BTreeSet<&String> = batch.iter().collect();
                        count_deferred_seals(shadowed, source_id, named);
                        let pending = deferred.entry(source_id).or_default();
                        for stream in batch {
                            let cap = pending.entry(stream).or_insert(max_rows);
                            *cap = (*cap).min(max_rows);
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(Msg::AdoptSegment {
                source_id,
                segment,
                reply,
            }) => {
                // Retried like a seal, and for the same reason: a lock that
                // will clear must not cost the frame. Unlike a seal it cannot
                // be DEFERRED — there is no WAL row holding the data for a
                // later attempt, the bytes are in this message — so a failure
                // that outlasts the retries goes back to the sender, which is
                // applying a stream and can stop.
                let adopted = if replicas.contains(&source_id) && is_poisoned(shadowed, source_id) {
                    Err(poisoned_error(source_id))
                } else {
                    with_retries("adopting a segment", || {
                        adopt_segment(db, source_id, &mut next_seq, &mut watermarks, &segment)
                    })
                };
                // `adopt_segment` only inserts, and refuses a segment at or
                // below a live row, so the bound becomes the segment's end.
                if matches!(adopted, Ok(true)) {
                    let n = newest
                        .entry(source_id)
                        .or_default()
                        .entry(segment.stream.clone())
                        .or_insert(segment.meta.last_ts);
                    *n = (*n).max(segment.meta.last_ts);
                }
                let _ = reply.send(adopted);
            }
            Ok(Msg::Replicate {
                source_id,
                alive,
                reply,
            }) => {
                let labels = with_retries("opening a replicated source", || {
                    let Some(src) = db.read_sources()?.into_iter().find(|s| s.id == source_id)
                    else {
                        return Err(Error::Message(format!(
                            "no source with id {source_id} to replicate into"
                        )));
                    };
                    Ok((src.meta.labels, db.held_newest_rows_of(source_id)?))
                });
                let labels = labels.map(|(labels, held)| {
                    // The protocol sets this source's bounds from here on:
                    // its own rows, not `bounds`, and no session floor.
                    newest.insert(source_id, held);
                    floors.remove(&source_id);
                    caller_floors.retain(|(source, _), _| *source != source_id);
                    replicas.insert(source_id);
                    if let Some(alive) = alive {
                        start_heartbeat(db, source_id, heartbeat_every);
                        added += 1;
                        beating.entry(source_id).or_default().push(alive);
                    }
                    labels
                });
                let _ = reply.send(labels);
            }
            Ok(Msg::SyncStream {
                source_id,
                stream,
                at,
                reply,
            }) => {
                let synced = if !replicas.contains(&source_id) {
                    Err(Error::Message(format!(
                        "source {source_id} is not a replicated copy, and only a copy is \
                         synced"
                    )))
                } else if is_poisoned(shadowed, source_id) {
                    Err(poisoned_error(source_id))
                } else {
                    sync_stream(
                        db,
                        source_id,
                        &stream,
                        at,
                        &mut next_seq,
                        &mut watermarks,
                        encoder,
                    )
                };
                match &synced {
                    Ok(_) => {
                        // Rows above `at` arrive again, so the bound is `at`.
                        newest.entry(source_id).or_default().insert(stream, at);
                    }
                    Err(e) if e.is_retryable() => poison(shadowed, source_id),
                    Err(_) => {}
                }
                let _ = reply.send(synced);
            }
            Ok(Msg::AdoptAfter {
                source_id,
                parts,
                reply,
            }) => {
                let adopted = if !replicas.contains(&source_id) {
                    Err(Error::Message(format!(
                        "source {source_id} is not a replicated copy, and only a copy adopts \
                         a segment after a point"
                    )))
                } else if is_poisoned(shadowed, source_id) {
                    Err(poisoned_error(source_id))
                } else {
                    with_retries("adopting a segment", || {
                        adopt_segments_after(db, source_id, &mut next_seq, &mut watermarks, &parts)
                    })
                };
                if adopted.is_ok() {
                    for part in &parts {
                        let n = newest
                            .entry(source_id)
                            .or_default()
                            .entry(part.segment.stream.clone())
                            .or_insert(part.segment.meta.last_ts);
                        *n = (*n).max(part.segment.meta.last_ts);
                    }
                }
                let _ = reply.send(adopted);
            }
            Ok(Msg::MarkIncomplete { source_id, reply }) => {
                let _ = reply.send(with_retries("reopening a source", || {
                    db.transaction(|tx| tx.mark_incomplete(source_id))
                }));
            }
            Ok(Msg::Evict {
                source_id,
                cutoff_ts,
                streams,
                floor,
                reply,
            }) => {
                // A stream whose seal was deferred is sealed now, before
                // anything is cut, so the rows it seals can be evicted. One
                // still unsealed after a retryable failure stays deferred;
                // the pass evicts its segments and keeps its live rows, as
                // for any stream.
                let unsealed = retry_deferred_seals(
                    db,
                    source_id,
                    &mut deferred,
                    &mut next_seq,
                    &mut watermarks,
                    encoder,
                    shadowed,
                );
                if !unsealed.is_empty() {
                    warn!(
                        "retention on source {source_id} could not seal {} deferred stream(s) \
                         first: {:?}; their live rows are kept and they are retried before \
                         the next pass",
                        unsealed.len(),
                        unsealed
                    );
                }
                // Retried like a tick or a seal: a failed write can clear
                // (FORMAT-v6.md §6), and the commit either landed whole or
                // left nothing.
                //
                // The stream filter and the floor are the caller's code. A
                // panic in either is caught, nothing is written, and the
                // caller's `evict` call returns an error naming the panic.
                let evicted = guarded("retention", || {
                    with_retries("retention", || match &streams {
                        Some(keep) => match &floor {
                            Some(floor) => db.evict_streams_before_with_floor(
                                source_id, cutoff_ts, &**keep, &**floor,
                            ),
                            None => db.evict_streams_before(source_id, cutoff_ts, &**keep),
                        },
                        None => match &floor {
                            Some(floor) => {
                                db.evict_before_with_floor(source_id, cutoff_ts, &**floor)
                            }
                            None => db.evict_before(source_id, cutoff_ts),
                        },
                    })
                });
                if let Ok(e) = &evicted {
                    if e.kept_live_rows > 0 {
                        warn!(
                            "retention on source {source_id} kept {} row(s) before the cutoff \
                             that no segment holds; they stay until a seal covers them or \
                             `discard_live_rows` deletes them",
                            e.kept_live_rows
                        );
                    }
                }
                let failed = evicted.is_err();
                let _ = reply.send(evicted);
                if failed {
                    // The caller has the error; the writer stays up. Retention
                    // failing is not a reason to lose the recording.
                    continue;
                }
                // A stream whose segments were all evicted has no watermark
                // in the file, so its next rows are live whatever their
                // timestamp. Re-read this source's watermarks so the cache
                // agrees. On failure the old ones stay, which drops rows the
                // file would serve rather than accept rows it would not.
                match db.sealed_watermarks_of(source_id) {
                    Ok(fresh) => {
                        watermarks.insert(source_id, fresh);
                    }
                    Err(e) => warn!(
                        "re-reading source {source_id}'s watermarks after retention failed \
                         ({e}); a stream evicted to nothing still drops rows at or below its \
                         old watermark until a later retention pass or a restart re-reads it"
                    ),
                }
                refresh_newest(db, &mut newest, source_id, "retention");
                caller_floors.retain(|(source, _), _| *source != source_id);
                // Same rule for the reclaim that follows: the caller was just
                // told retention succeeded, and it did. The reclaim writes an
                // index so the records retention killed are punched now; a
                // failure would be the next pass's problem, not the
                // recording's.
                if let Err(e) = reclaim_if_fragmented(db) {
                    warn!("reclaiming space after retention failed ({e}); skipped");
                }
            }
            Ok(Msg::DiscardLive {
                source_id,
                streams,
                reply,
            }) => {
                // Never fatal, as a failed retention pass is not: the caller
                // has the error and the rows are still there. A panic in the
                // caller's filter is caught as in `Evict`.
                let discarded = guarded("discarding live rows", || {
                    let n = with_retries("discarding live rows", || {
                        db.discard_live_rows(source_id, &*streams)
                    })?;
                    // A deferred seal of a discarded stream would find no
                    // live rows, and warn about it if the stream never
                    // sealed.
                    if let Some(pending) = deferred.get_mut(&source_id) {
                        pending.retain(|stream, _| !streams(stream));
                    }
                    if let Ok(mut counts) = shadowed.lock() {
                        if let Some(d) = counts.get_mut(&source_id) {
                            d.deferred_seals.retain(|stream, _| !streams(stream));
                        }
                    }
                    Ok(n)
                });
                if discarded.is_ok() {
                    refresh_newest(db, &mut newest, source_id, "discarding live rows");
                }
                let _ = reply.send(discarded);
            }
            Ok(Msg::UpdateMetadata { source_id, patch }) => {
                // Never fatal: metadata is not the recording, and the caller
                // was told how to find out whether it landed.
                if let Err(e) = with_retries("updating source metadata", || {
                    db.patch_source_metadata(source_id, &patch)
                }) {
                    warn!(
                        "metadata update for source {source_id} dropped ({e}); keys: {:?}",
                        patch.keys().collect::<Vec<_>>()
                    );
                }
            }
            Ok(Msg::SetIdentity {
                source_id,
                labels,
                metadata,
            }) => {
                // Never fatal, as `UpdateMetadata`.
                if let Err(e) = with_retries("replacing source identity", || {
                    db.set_source_identity(source_id, &labels, &metadata)
                }) {
                    warn!("identity update for source {source_id} dropped ({e})");
                }
            }
            Ok(Msg::PutDocument { put, reply }) => {
                // Never fatal: a document is not the recording, and the
                // caller is waiting for the answer.
                let DocumentPut {
                    kind,
                    name,
                    schema,
                    body,
                    expected,
                } = *put;
                let written = with_retries("writing a document", || {
                    db.transaction(|tx| match &expected {
                        None => tx.put_document(&kind, &name, &schema, &body),
                        Some(e) => {
                            tx.put_document_if_current(&kind, &name, &schema, &body, e.as_deref())
                        }
                    })
                });
                let _ = reply.send(written);
            }
            Ok(Msg::DeleteDocument { kind, name, reply }) => {
                let deleted = with_retries("deleting a document", || {
                    db.transaction(|tx| tx.delete_document(&kind, &name))
                });
                let _ = reply.send(deleted);
            }
            Ok(Msg::ClockOffset {
                source_id,
                ts,
                offset_ns,
            }) => {
                // Data, like the caller store: retried, and a run of failures
                // stops the writer rather than quietly thinning the series.
                match with_retries("committing a clock offset", || {
                    db.transaction(|tx| tx.insert_clock_offset(source_id, ts, offset_ns))
                }) {
                    // Only a tick that commits ends a run of failures.
                    Ok(()) => {}
                    Err(e) if e.is_retryable() => health.dropped(e)?,
                    Err(e) => return Err(e),
                }
            }
            Ok(Msg::CallerRows {
                source_id,
                stream,
                rows,
            }) => {
                // A name's rows append in `ts` order, judged against the
                // floor as it stood before this call (FORMAT.md §3.7).
                let floor = match caller_floors.get(&(source_id, stream.clone())) {
                    Some(floor) => *floor,
                    None => match with_retries("reading a caller-row floor", || {
                        CallerFloor::read(db, source_id, &stream)
                    }) {
                        Ok(floor) => {
                            caller_floors.insert((source_id, stream.clone()), floor);
                            floor
                        }
                        // Lost like a dropped commit: the rows are not
                        // written, and a run of these stops the writer.
                        Err(e) if e.is_retryable() => {
                            if replicas.contains(&source_id) {
                                poison(shadowed, source_id);
                            }
                            health.dropped(e)?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    },
                };
                let offered = rows.len();
                if replicas.contains(&source_id) {
                    // All or nothing, as for a replicated copy's WAL rows.
                    if is_poisoned(shadowed, source_id) {
                        continue;
                    }
                    if rows.iter().any(|r| !floor.admits(r.ts)) {
                        poison(shadowed, source_id);
                        health.count_late_caller_rows(shadowed, source_id, &stream, offered as u64);
                        continue;
                    }
                }
                let rows: Vec<CallerRow> =
                    rows.into_iter().filter(|r| floor.admits(r.ts)).collect();
                if rows.len() < offered {
                    health.count_late_caller_rows(
                        shadowed,
                        source_id,
                        &stream,
                        (offered - rows.len()) as u64,
                    );
                }
                if rows.is_empty() {
                    continue;
                }
                // Data, not metadata: a commit that fails after retries is
                // counted like a dropped tick, and a run of them stops the
                // writer.
                match with_retries("committing caller rows", || {
                    db.insert_caller_rows(source_id, &stream, &rows)
                }) {
                    Ok(()) => {
                        let newest = rows.iter().map(|r| r.ts).max().expect("not empty");
                        caller_floors.insert((source_id, stream), floor.after(newest));
                    }
                    Err(e) if e.is_retryable() => {
                        if replicas.contains(&source_id) {
                            poison(shadowed, source_id);
                        }
                        health.dropped(e)?
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(Msg::Finalize {
                source_id,
                clock_offset,
            }) => {
                caller_floors.retain(|(source, _), _| *source != source_id);
                // The loop's final tick observation joins the series only when
                // it adds a timestamp no sealed row already covers — otherwise
                // the series would carry two conflicting offsets at one
                // timestamp and consumers could not read it uniformly. The
                // row-derived value wins because it is a projection of the
                // `:wall_offset` column the segment itself carries. Same rule,
                // No `novel` check any more: `clock_offsets` is keyed
                // `(source_id, ts)` and inserted `OR IGNORE`, so the first
                // observation at a timestamp wins and a second is dropped by
                // the schema. That is strictly better than the set this used to
                // consult — the set only covered the finalize path, so two seal
                // batches landing on one `last_ts` still wrote conflicting
                // rows, and it grew for the life of the writer.
                with_retries("finalizing a source", || {
                    db.transaction(|tx| {
                        if let Some((ts, offset)) = clock_offset {
                            tx.insert_clock_offset(source_id, ts, offset)?;
                        }
                        tx.mark_complete(source_id)
                    })
                })?;
                finalized += 1;
                beating.remove(&source_id);
                // Deliberately NOT returning here, and not reclaiming yet. An
                // archive may hold several sources; this one is complete,
                // the others may still be writing. The reclaim is a
                // whole-file operation and belongs at the end, once — see the
                // loop's exit below.
            }
            // Asked to stop. Same accounting as the channel-close arm below:
            // `reclaim_all` only if every source opened was also finalized.
            Ok(Msg::Shutdown) => {
                if added > 0 && finalized == added {
                    reclaim_all(db)?;
                }
                return Ok(());
            }
            // Every handle has been dropped, so no further work can arrive.
            //
            // If all the sources that were opened also finalized, this is a
            // clean close, and `reclaim_all` runs after every `mark_complete`:
            // it punches what retention left awaiting an index, and the close
            // that follows rebases when FORMAT-v6.md §10.6's conditions hold.
            //
            // Otherwise a handle was dropped without finalizing. The file is
            // already a valid archive holding every committed tick, with
            // `complete` still 0: that is the recovery artifact.
            Err(_) => {
                if added > 0 && finalized == added {
                    reclaim_all(db)?;
                }
                return Ok(());
            }
        }
    }
}

/// Record that this writer beats `source_id` every `every`, and give it its
/// first beat. Best-effort, like the beats that follow: the replicated
/// source is already open, and a source whose interval could not be set
/// reads as unknown rather than as stopped.
fn start_heartbeat(db: &mut ArchiveMut, source_id: i64, every: Duration) {
    if let Err(e) = db.transaction(|tx| {
        tx.set_heartbeat_interval(source_id, interval_ns(every))?;
        tx.beat(&[source_id])
    }) {
        warn!("failed to start the heartbeat of source {source_id}: {e}");
    }
}

/// A heartbeat interval as the catalog holds it, in nanoseconds.
fn interval_ns(every: Duration) -> i64 {
    i64::try_from(every.as_nanos()).unwrap_or(i64::MAX)
}

/// The writer-thread half of [`Writer::add_source`]: the source, its
/// writer session and encoder metadata, its heartbeat interval and its
/// first beat, as one commit (FORMAT-v6.md §6), so a crash leaves the
/// source whole or absent.
fn add_source(
    db: &mut ArchiveMut,
    seed: &SourceMeta,
    uuid: Option<&str>,
    encoder: &(dyn SegmentEncoder + Send),
    heartbeat_every: Duration,
) -> Result<i64> {
    let mut seed = seed.clone();
    let patch = session_patch(db, &seed.metadata, seed.clock_anchor_wall_ns, None)?;
    seed.metadata.extend(patch);
    // The encoder that will write this source's rows, so a reader can tell
    // whether its own would decode them.
    if let Some(version) = encoder.version() {
        seed.metadata
            .insert(crate::keys::ENCODER.to_string(), version.to_string());
    }
    db.transaction(|tx| {
        let id = tx.insert_source_with_uuid(&seed, uuid)?;
        tx.set_heartbeat_interval(id, interval_ns(heartbeat_every))?;
        tx.beat(&[id])?;
        Ok(id)
    })
}

/// The reclaim after a retention pass: [`ArchiveMut::reclaim`], which
/// writes an index when the records retention killed hold whole blocks not
/// yet punched, so they are punched now rather than at the next index of
/// §4.3's cadence (FORMAT-v6.md §10.3).
#[cfg_attr(not(any(test, feature = "test-support")), doc(hidden))]
#[doc(hidden)]
pub fn reclaim_if_fragmented(db: &mut ArchiveMut) -> Result<()> {
    db.reclaim().map(|_| ())
}

/// Version 5's reclaim threshold, as a function: whether `free_pages` is
/// more than [`RECLAIM_FREELIST_DIVISOR`]th of `pages`. Nothing on version 6
/// calls it.
#[cfg_attr(not(any(test, feature = "test-support")), doc(hidden))]
#[doc(hidden)]
pub fn should_reclaim(free_pages: u32, pages: u32) -> bool {
    free_pages.saturating_mul(RECLAIM_FREELIST_DIVISOR) > pages
}

/// The reclaim at a clean close: [`reclaim_if_fragmented`]. The close that
/// follows rebases when §10.6's conditions hold; otherwise it writes only
/// `Closed` when the reclaim wrote an `Index` (FORMAT-v6.md §4.4).
fn reclaim_all(db: &mut ArchiveMut) -> Result<()> {
    reclaim_if_fragmented(db)
}

/// Seal `source_id`'s deferred streams, each in its own transaction and
/// retried like any seal, and return the ones still unsealed after a
/// retryable failure. One stream per transaction, so one stream's encoder
/// failure does not hold back another; nothing relies on deferred streams
/// sealing together.
///
/// After the first retryable failure the remaining streams stay deferred
/// without being tried. A lock or I/O error that outlasted one retry schedule will
/// almost always outlast the next, and a schedule per stream would block
/// the writer thread for one schedule (about 20 s at the default busy
/// timeout) per deferred stream.
///
/// A stream that seals, or whose seal fails with an error that is not
/// retryable, is taken off `deferred`. The second is logged rather than
/// returned, because retention failing must not stop the writer, and it is
/// not retried at later passes: an encoder that fails on these rows fails on
/// them at every pass, and each retry would re-encode the stream's growing
/// backlog. Retention keeps its live rows, so unless the caller deletes them
/// with `discard_live_rows`, a `Seal` of the stream that fails the same way
/// stops the writer.
fn retry_deferred_seals(
    db: &mut ArchiveMut,
    source_id: i64,
    deferred: &mut BTreeMap<i64, BTreeMap<String, usize>>,
    next_seq: &mut BTreeMap<(i64, String), u64>,
    watermarks: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    encoder: &(dyn SegmentEncoder + Send),
    shadowed: &ShadowCounts,
) -> BTreeSet<String> {
    let Some(listed) = deferred.remove(&source_id) else {
        return BTreeSet::new();
    };
    let mut still = BTreeMap::new();
    for (stream, cap) in listed {
        if !still.is_empty() {
            still.insert(stream, cap);
            continue;
        }
        match with_retries("sealing a deferred stream before retention", || {
            seal_batch(
                db,
                source_id,
                next_seq,
                watermarks,
                vec![stream.clone()],
                cap,
                encoder,
            )
        }) {
            Ok(refused) if refused.is_empty() => {
                clear_deferred_seals(shadowed, source_id, [&stream]);
            }
            Ok(refused) => {
                let (_, e) = &refused[0];
                count_deferred_seals(shadowed, source_id, [&stream]);
                warn!(
                    "sealing deferred stream `{stream}` of source {source_id} before retention \
                     failed ({e}); its segments are evicted and its live rows are kept"
                );
            }
            Err(e) if e.is_retryable() => {
                count_deferred_seals(shadowed, source_id, [&stream]);
                still.insert(stream, cap);
            }
            Err(e) => {
                count_deferred_seals(shadowed, source_id, [&stream]);
                warn!(
                    "sealing deferred stream `{stream}` of source {source_id} before retention \
                     failed ({e}); its segments are evicted and its live rows are kept"
                )
            }
        }
    }
    let streams = still.keys().cloned().collect();
    if !still.is_empty() {
        deferred.insert(source_id, still);
    }
    streams
}

/// Insert a segment built elsewhere at this stream's next `seq`.
///
/// The other entrance to the seal path. `seal_batch` encodes what is in the
/// WAL; this takes bytes somebody else already encoded, which is what makes a
/// replication catch-up cheap — shipping a sealed segment costs far less than
/// replaying the rows that built it.
///
/// **It does not run [`segment::materialize`](crate::segment::materialize).**
/// There are no input rows to check the segment against: the sender's own seal
/// already ran that contract, and the bytes arrived opaque. This is the same
/// trust `rewrite::copy_sources_into` places in a segment it carries across.
/// What it checks instead is where the segment lands.
///
/// Returns whether it inserted. `false` means the stream's watermark already
/// covers the segment, which is the **normal** outcome of a reconnect: a
/// subscriber that reconnects and asks for the last hour is re-sent segments it
/// already holds, and refusing those would make an ordinary reconnect an error.
fn adopt_segment(
    db: &mut ArchiveMut,
    source_id: i64,
    next_seq: &mut BTreeMap<(i64, String), u64>,
    watermarks: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    segment: &Adopted,
) -> Result<bool> {
    let Adopted {
        stream,
        meta,
        bytes,
        caller_index,
    } = segment;
    let stream = stream.as_str();
    // The catalog facts have to describe a segment that could exist. A
    // zero-row segment has no span to compare against anything, and an
    // inverted one would set a watermark below its own first row.
    if meta.rows == 0 || meta.first_ts > meta.last_ts {
        return Err(Error::Message(format!(
            "source {source_id}: the segment offered for `{stream}` claims {} row(s) over [{}, {}], which is not a segment that can exist",
            meta.rows, meta.first_ts, meta.last_ts
        )));
    }

    let watermark = watermarks
        .get(&source_id)
        .and_then(|m| m.get(stream))
        .copied();
    if let Some(w) = watermark {
        // Wholly at or below the watermark: this stream already has these
        // rows. A reconnect re-sends them, so it is a skip and not a failure.
        if meta.last_ts <= w {
            return Ok(false);
        }
        // Straddling it is a different thing, and there is nothing sound to do
        // with it. Inserting would put the rows below `w` behind the read
        // watermark, where `LIVE_WAL_PREDICATE` shadows them and no read can
        // ever return them (FORMAT.md §3.3) — the same failure the
        // out-of-order rule exists to prevent, arriving as a segment instead of
        // a row. Splitting the segment would mean decoding it, which is the
        // one thing this layer cannot do.
        if meta.first_ts <= w {
            return Err(Error::Message(format!(
                "source {source_id}: the segment offered for `{stream}` spans [{}, {}], which straddles the stream's newest sealed row ({w}); its rows at or below {w} could never be read, and splitting it would mean decoding it",
                meta.first_ts, meta.last_ts
            )));
        }
    }

    // Nothing unsealed may be inside the span either. A seal earns the right
    // to prune by having encoded exactly the rows it covers; this segment
    // proves nothing about the subscriber's own WAL rows, so pruning them
    // would delete rows that end up in no segment. Refusing instead keeps
    // `adopt_segment` a pure insert: it never deletes anything.
    //
    // In a well-formed stream this cannot fire — catch-up segments arrive
    // before the tail they precede — so it fires when the sender interleaved
    // the two, which is a protocol error worth naming.
    let live = db.live_wal_span(source_id, stream)?;
    if let Some(first) = live.first_ts {
        if first <= meta.last_ts {
            return Err(Error::Message(format!(
                "source {source_id}: the segment offered for `{stream}` ends at {}, at or after an unsealed row already in the WAL ({first}); adopting it would shadow rows no segment holds",
                meta.last_ts
            )));
        }
    }

    let seq = next_seq
        .get(&(source_id, stream.to_string()))
        .copied()
        .unwrap_or(0);
    db.insert_segment_with_index(source_id, stream, seq, meta, bytes, caller_index.as_deref())?;
    // After the commit, like `seal_batch`: a failed attempt must reuse the
    // same number, or the stream's sequence carries a hole per retry.
    next_seq.insert((source_id, stream.to_string()), seq + 1);
    watermarks
        .entry(source_id)
        .or_default()
        .insert(stream.to_string(), meta.last_ts);
    Ok(true)
}

/// The writer-thread half of [`SourceWriter::sync_to`] (WIRE.md §4.7).
///
/// Reads and encodes outside the transaction, then makes every change in
/// one: a kill leaves the stream as it was or as the sync left it. An
/// encoder error does not fail the sync; the rows it covered are deleted and
/// counted in `unsealable`.
#[allow(clippy::too_many_arguments)]
fn sync_stream(
    db: &mut ArchiveMut,
    source_id: i64,
    stream: &str,
    at: i64,
    next_seq: &mut BTreeMap<(i64, String), u64>,
    watermarks: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    encoder: &(dyn SegmentEncoder + Send),
) -> Result<Synced> {
    let (segments, wal, uuid) = with_retries("reading a stream to sync", || {
        Ok((
            db.read_segment_meta(source_id, stream)?,
            db.read_wal(source_id, stream)?,
            db.source_uuid(source_id)?,
        ))
    })?;
    if let Some((_, m)) = segments
        .iter()
        .find(|(_, m)| m.first_ts <= at && at < m.last_ts)
    {
        return Err(Error::Message(format!(
            "source {source_id}: the sync point {at} of `{stream}` is inside the copy's \
             segment [{}, {}], and a sync deletes whole segments",
            m.first_ts, m.last_ts
        )));
    }
    let w0 = segments.iter().map(|(_, m)| m.last_ts).max();
    let held_newest = wal
        .iter()
        .map(|r| r.ts)
        .chain(segments.iter().map(|(_, m)| m.last_ts))
        .max();
    let live = |r: &&WalRow| w0.is_none_or(|w| r.ts > w);

    // 1. Seal the live rows at or below `at`.
    let to_seal: Vec<WalRow> = wal
        .iter()
        .filter(live)
        .filter(|r| r.ts <= at)
        .cloned()
        .collect();
    let sealed = if to_seal.is_empty() {
        None
    } else {
        let ctx = EncodeContext::new(source_id, stream).with_source_uuid(uuid.as_deref());
        match crate::segment::materialize(encoder, &ctx, &to_seal) {
            Ok(segment) => segment,
            Err(e) => {
                warn!(
                    "source {source_id}: sealing {} live row(s) of `{stream}` at or below the \
                     sync point {at} failed ({e}); they are deleted and counted as unsealable",
                    to_seal.len()
                );
                None
            }
        }
    };
    let removed: Vec<(u64, SegmentMeta)> = segments
        .iter()
        .filter(|(_, m)| m.first_ts > at)
        .copied()
        .collect();
    let w1 = segments
        .iter()
        .filter(|(_, m)| m.last_ts <= at)
        .map(|(_, m)| m.last_ts)
        .chain(sealed.as_ref().map(|s| s.last_ts))
        .max();
    let synced = Synced {
        sealed: sealed.as_ref().map_or(0, |s| s.rows),
        unsealable: to_seal.len() as u64 - sealed.as_ref().map_or(0, |s| s.rows),
        replaced: removed.iter().map(|(_, m)| m.rows).sum::<u64>()
            + wal.iter().filter(live).filter(|r| r.ts > at).count() as u64,
    };
    let seq = next_seq
        .get(&(source_id, stream.to_string()))
        .copied()
        .unwrap_or(0);

    with_retries("syncing a stream", || {
        // One commit: the bound, the deleted segments and the stream's new
        // rows land together or not at all.
        db.transaction_immediate(|tx| {
            if let Some(newest) = held_newest.filter(|n| *n > at) {
                tx.record_stream_bound(source_id, stream, newest)?;
            }
            for (seq, _) in &removed {
                tx.delete_segment(source_id, stream, *seq)?;
            }
            // 2. Retire every live row of the stream and set its floor to
            // `w1`, the newest row a kept segment holds: the rows above `at`
            // are replaced, and the live rows at or below it are sealed
            // below or counted unsealable. The floor may go down, so the
            // rows the publisher sends again above `at` are live.
            tx.reset_stream(source_id, stream, w1)?;
            if let Some(segment) = &sealed {
                tx.insert_segment_with_index(
                    source_id,
                    stream,
                    seq,
                    &SegmentMeta {
                        rows: segment.rows,
                        first_ts: segment.first_ts,
                        last_ts: segment.last_ts,
                    },
                    &segment.bytes,
                    segment.index.as_deref(),
                )?;
            }
            Ok(())
        })
    })?;
    if sealed.is_some() {
        next_seq.insert((source_id, stream.to_string()), seq + 1);
    }
    let marks = watermarks.entry(source_id).or_default();
    match w1 {
        Some(w) => marks.insert(stream.to_string(), w),
        None => marks.remove(stream),
    };
    Ok(synced)
}

/// The writer-thread half of [`SourceWriter::adopt_segments_after`] (WIRE.md
/// §4.8). Checks every part against the copy as the parts before it leave
/// it, then deletes and inserts for all of them in one transaction. Returns
/// the live rows deleted below each segment's `first_ts`.
fn adopt_segments_after(
    db: &mut ArchiveMut,
    source_id: i64,
    next_seq: &mut BTreeMap<(i64, String), u64>,
    watermarks: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    parts: &[AdoptedAfter],
) -> Result<u64> {
    let Some(first) = parts.first() else {
        return Ok(0);
    };
    let stream = first.segment.stream.as_str();
    if let Some(p) = parts.iter().find(|p| p.segment.stream != stream) {
        return Err(Error::Message(format!(
            "source {source_id}: segments of `{stream}` and `{}` offered to adopt together; \
             a group belongs to one stream",
            p.segment.stream
        )));
    }
    let mut w = watermarks
        .get(&source_id)
        .and_then(|m| m.get(stream))
        .copied();
    let mut live: Vec<i64> = db
        .live_wal(source_id, stream)?
        .iter()
        .map(|r| r.ts)
        .collect();
    let mut pruned = 0u64;
    for AdoptedAfter { after, segment } in parts {
        let after = *after;
        let meta = &segment.meta;
        if meta.rows == 0 || meta.first_ts > meta.last_ts || meta.last_ts <= after {
            return Err(Error::Message(format!(
                "source {source_id}: the segment offered for `{stream}` after {after} claims \
                 {} row(s) over [{}, {}], which is not a segment that can follow it",
                meta.rows, meta.first_ts, meta.last_ts
            )));
        }
        if let Some(w) = w.filter(|w| *w > after || meta.first_ts <= *w) {
            return Err(Error::Message(format!(
                "source {source_id}: the copy holds `{stream}` sealed to {w}, and the segment \
                 offered over [{}, {}] after {after} would overlap it",
                meta.first_ts, meta.last_ts
            )));
        }
        if let Some(ts) = live.iter().find(|ts| **ts <= after) {
            return Err(Error::Message(format!(
                "source {source_id}: the copy holds a live row of `{stream}` at {ts}, at or \
                 below {after}, where the segment offered after {after} says it holds none"
            )));
        }
        pruned += live
            .iter()
            .filter(|ts| **ts > after && **ts < meta.first_ts)
            .count() as u64;
        live.retain(|ts| *ts > meta.last_ts);
        w = Some(meta.last_ts);
    }
    let seq = next_seq
        .get(&(source_id, stream.to_string()))
        .copied()
        .unwrap_or(0);
    db.transaction(|tx| {
        for (i, AdoptedAfter { after, segment }) in parts.iter().enumerate() {
            tx.delete_wal_range(source_id, stream, Some(*after), Some(segment.meta.last_ts))?;
            tx.insert_segment_with_index(
                source_id,
                stream,
                seq + i as u64,
                &segment.meta,
                &segment.bytes,
                segment.caller_index.as_deref(),
            )?;
        }
        Ok(())
    })?;
    next_seq.insert((source_id, stream.to_string()), seq + parts.len() as u64);
    watermarks
        .entry(source_id)
        .or_default()
        .insert(stream.to_string(), w.expect("one part at least"));
    Ok(pruned)
}

/// Encode one batch's segments, then insert them, record the batch's clock
/// observation and retire the live rows they cover, all in one commit.
fn seal_batch(
    db: &mut ArchiveMut,
    source_id: i64,
    next_seq: &mut BTreeMap<(i64, String), u64>,
    watermarks: &mut BTreeMap<i64, BTreeMap<String, i64>>,
    batch: Vec<String>,
    max_rows: usize,
    encoder: &(dyn SegmentEncoder + Send),
) -> Result<Vec<(String, Error)>> {
    // A stream named twice is sealed once: a second pass would encode the
    // same rows at the same `seq`, and §5.2 refuses the second `Segment`.
    let mut named = BTreeSet::new();
    let batch: Vec<String> = batch
        .into_iter()
        .filter(|s| named.insert(s.clone()))
        .collect();
    // Streams whose encoder returned an error. Each is left out of the
    // commit, its rows stay live, and the other streams seal.
    let mut refused: Vec<(String, Error)> = Vec::new();
    // Read and encode before the commit is built. Both are proportional to
    // segment size, and the writer thread commits nothing else meanwhile.
    //
    // `live_wal` is what defines the segment: its watermark returns exactly the
    // rows past this stream's newest sealed segment, and because the ingest
    // side hands rows and seal requests down one FIFO channel, those are
    // exactly the rows the seal decision was made about. Nothing has to be
    // snapshotted or passed along for that to hold.
    let mut encoded = Vec::with_capacity(batch.len());
    // The batch's clock observation: the newest SEALED row's own
    // `(timestamp, wall_offset)` — one row, both halves. Derived from the rows
    // actually sealed, so every entry in the series is a projection of a row
    // that exists.
    let mut observation: Option<(i64, i64)> = None;
    let uuid = db.source_uuid(source_id)?;
    for stream in batch {
        let rows = db.live_wal(source_id, &stream)?;
        if rows.is_empty() {
            // No live rows: nothing to catalog and nothing to prune. A stream
            // whose rows were all sealed already is not an error worth failing
            // the source over.
            //
            // A stream nobody has ever written is a different thing, and it is
            // almost always a typo in the name handed to `seal`. Silence there
            // is expensive: the rows the caller meant to seal stay in the WAL
            // forever, so the archive grows without bound and re-encodes its
            // whole history on every read, with nothing anywhere saying why.
            if db.read_segments(source_id, &stream)?.is_empty() {
                warn!(
                    "asked to seal `{stream}`, which has no live rows and has \
                     never sealed a segment - is the name right?"
                );
            }
            continue;
        }
        // One contract for the three encode sites; see `segment::materialize`
        // for what it checks.
        // Split into parts of at most `max_rows`, each its own segment; see
        // `split_seal`.
        let ctx = EncodeContext::new(source_id, &stream).with_source_uuid(uuid.as_deref());
        let parts = match split_seal(encoder, &ctx, &rows, max_rows) {
            Ok(parts) => parts,
            Err(e) if is_encoder_refusal(&e) => {
                refused.push((stream, e));
                continue;
            }
            Err(e) => return Err(e),
        };
        let Some(tail) = parts.last() else {
            continue;
        };
        // The batch's clock observation: ONE row's `(ts, wall_offset)`, never
        // one row's timestamp against another's offset. The series is a
        // projection of the rows it summarizes, so an entry has to be a pair
        // some single row actually carried.
        //
        // `tail.last_ts` names the segment's last row, which is the one worth
        // recording — but the offset must come from THAT row, not from the raw
        // input's last, which is a different row whenever the encoder dropped a
        // trailing one. Pairing the two put the observation a whole tick out.
        //
        // `>=`, so a later stream wins a tie.
        let segment_last = rows
            .iter()
            .rev()
            .find(|r| r.ts == tail.last_ts)
            .expect("the segment's last_ts is one of the rows; `materialize` refuses a segment whose ends are not");
        if observation.is_none_or(|(seen, _)| segment_last.ts >= seen) {
            observation = Some((segment_last.ts, segment_last.wall_offset));
        }
        // Read here, advanced only after the commit below succeeds: a batch
        // that fails and is retried must reuse the same numbers, or the
        // stream's sequence would carry a hole per failed attempt. Keyed by
        // source as well as stream: `segments.seq` is scoped to
        // `(source_id, stream)`, so two sources of the same host must not
        // share a counter.
        let first_seq = next_seq
            .get(&(source_id, stream.clone()))
            .copied()
            .unwrap_or(0);
        for (seq, part) in (first_seq..).zip(parts) {
            encoded.push(encoded_part(stream.clone(), seq, part));
        }
    }

    // One commit record for the whole batch. A real workload seals a dozen
    // streams in lockstep, and a commit per stream would be a sync per
    // stream against a ~46 ms append interval.
    //
    // The batch's clock observation is an operation in the same commit, so
    // it costs no extra sync and lands if and only if the segments it was
    // derived from do. It is a clock observation in the catalog rather than
    // something a reader has to dig out of a segment, which keeps drift
    // readable from the catalog alone, including on a source killed before
    // it finalizes, where these are the only observations there will be.
    //
    // Each `Segment` raises its stream's floor to its `last_ts` in the same
    // commit, retiring the live rows it covers (FORMAT-v6.md §5.1), so a
    // committed seal leaves no live row at or below its watermark and a
    // failed one leaves the stream as it was. Each stream's floor moves only
    // to its own newest segment's `last_ts`: rows it ingested after the
    // sealed span, and every other stream's rows, stay live. A split
    // stream's parts are consecutive in `encoded`, oldest first, so its last
    // part carries the newest `last_ts`.
    db.transaction(|tx| {
        for e in &encoded {
            tx.insert_segment_with_index(
                source_id,
                &e.stream,
                e.seq,
                &e.meta,
                &e.bytes,
                e.caller_index.as_deref(),
            )?;
        }
        if let Some((ts, offset)) = observation {
            tx.insert_clock_offset(source_id, ts, offset)?;
        }
        for (i, e) in encoded.iter().enumerate() {
            if encoded
                .get(i + 1)
                .is_none_or(|next| next.stream != e.stream)
            {
                tx.delete_wal_range(source_id, &e.stream, None, Some(e.meta.last_ts))?;
            }
        }
        Ok(())
    })?;
    for e in &encoded {
        next_seq.insert((source_id, e.stream.clone()), e.seq + 1);
        // The watermark moves with the segment that set it, and only after
        // the commit: a deferred batch has not raised anything yet, so an
        // append it would have shadowed stays legal until the seal lands.
        watermarks
            .entry(source_id)
            .or_default()
            .insert(e.stream.clone(), e.meta.last_ts);
    }
    Ok(refused)
}

/// Whether `e` is an encoder returning an error, which defers its stream's
/// seal. A panicking encoder, and a segment that breaks the encoder
/// contract, are not: those stop the writer.
fn is_encoder_refusal(e: &Error) -> bool {
    matches!(e, Error::Encoder { source, .. }
        if source.downcast_ref::<crate::segment::EncoderPanicked>().is_none())
}

/// One part of a stream's seal, numbered and cataloged.
fn encoded_part(stream: String, seq: u64, segment: crate::segment::Segment) -> Encoded {
    Encoded {
        stream,
        seq,
        meta: SegmentMeta {
            // ALL THREE from the segment, never from the input rows. An
            // encoder may drop rows it cannot decode on their own, and those
            // are real WAL rows that never reach the segment; cataloging the
            // input's span would claim coverage the bytes do not have.
            //
            // `last_ts` is the one that used to come from the input, and it
            // was the expensive one: it is what the WAL prune and the read
            // watermark are both computed from, so a dropped trailing row was
            // deleted from the WAL, absent from the segment, and hidden by a
            // watermark claiming to cover it. Taken from the segment, that
            // row stays live and seals next time.
            rows: segment.rows,
            first_ts: segment.first_ts,
            last_ts: segment.last_ts,
        },
        bytes: segment.bytes,
        caller_index: segment.index,
    }
}

/// A stream's live rows as segments of at most `max_rows` WAL rows each,
/// oldest first; empty when the encoder produces no segment.
///
/// At or under the cap this is one `materialize`, exactly the unsplit seal.
/// Over it, part `k` is `rows[k * max_rows..]` up to `max_rows` rows,
/// encoded after the rows before it (`SegmentEncoder::encode_after`).
///
/// The parts must tile the run with no gap between them. A row an encoder
/// drops at the end of one part, or the start of the next, would be below
/// the next part's `last_ts`: the prune deletes it and the read watermark
/// hides it, so it is in no segment and no WAL. The first part may still
/// drop a leading run and the last a trailing one, as an unsplit segment
/// may. A part that drops at an inner edge, or yields no segment, abandons
/// the split: the whole run is encoded as one segment instead, which is no
/// worse than an uncapped seal and loses nothing.
fn split_seal(
    encoder: &(dyn SegmentEncoder + Send),
    ctx: &EncodeContext<'_>,
    rows: &[WalRow],
    max_rows: usize,
) -> Result<Vec<crate::segment::Segment>> {
    let stream = ctx.stream;
    let max_rows = max_rows.max(1);
    if rows.len() <= max_rows {
        return Ok(crate::segment::materialize(encoder, ctx, rows)?
            .into_iter()
            .collect());
    }
    let mut parts = Vec::with_capacity(rows.len().div_ceil(max_rows));
    let mut start = 0;
    while start < rows.len() {
        let end = rows.len().min(start + max_rows);
        let part = &rows[start..end];
        let segment = crate::segment::materialize_after(encoder, ctx, &rows[..start], part)?;
        let tiles = segment.as_ref().is_some_and(|s| {
            (start == 0 || s.first_ts == part[0].ts)
                && (end == rows.len() || s.last_ts == part[part.len() - 1].ts)
        });
        let Some(segment) = segment.filter(|_| tiles) else {
            warn!(
                "the encoder did not cover rows {start}..{end} of `{stream}`'s {} live rows \
                 at an edge shared with another part; sealing them as one segment, past the \
                 row cap of {max_rows}",
                rows.len()
            );
            return Ok(crate::segment::materialize(encoder, ctx, rows)?
                .into_iter()
                .collect());
        };
        parts.push(segment);
        start = end;
    }
    Ok(parts)
}
