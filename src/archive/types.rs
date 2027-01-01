//! The plain values the archive API takes and returns, shared by the v6
//! container that stores archives and the SQLite code kept to read v4 and
//! v5 files.

use std::collections::BTreeMap;

use super::SegmentMeta;
#[allow(unused_imports)] // doc links
use super::{Archive, ArchiveMut};

/// The information about a file available from its first 100 bytes. See
/// [`sniff_bytes`](crate::archive::sniff_bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub enum Sniff {
    /// An archive; `version` is its format version, which an open still
    /// gates. A version 6 archive carries the v6 magic and its version in
    /// the header record (FORMAT-v6.md §2.3); a version 4 or 5 archive is a
    /// SQLite file stamped with [`APPLICATION_ID`](crate::archive::APPLICATION_ID),
    /// and `version` is its `user_version` (1004 and 1005, an in-place
    /// conversion's stamp, are reported as 4 and 5). An open copies a
    /// version 4 or 5 file forward with the `read-v5` feature (without it,
    /// [`Error::ReadV5Disabled`](crate::Error::ReadV5Disabled)) and refuses
    /// any other version this build does not read with
    /// [`Error::UnsupportedSchema`](crate::Error::UnsupportedSchema).
    Stamped {
        /// The file's format version.
        version: i64,
    },
    /// Neither the v6 magic nor a SQLite database with the stamp: another
    /// application's file, or a `.rez` recording from before dendro.
    NotAnArchive,
}

/// One source's identity: everything known when the source starts.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceMeta {
    /// What distinguishes this source from the others: one producer, one
    /// clock domain, one label set.
    pub labels: BTreeMap<String, String>,
    /// The caller's metadata map. dendro reads none of it; see
    /// [`crate::keys`] for the keys with an agreed meaning across callers.
    pub metadata: BTreeMap<String, String>,
    /// Wall-clock reading (ns since epoch) at source start. Row timestamps
    /// are `anchor + monotonic elapsed`, so this pins the timeline to wall time.
    pub clock_anchor_wall_ns: i64,
}

/// A row of the `sources` table.
#[derive(Clone, Debug, PartialEq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub struct SourceRow {
    /// The row id, which names this source within one archive.
    pub id: i64,
    /// The identity the source was started with.
    pub meta: SourceMeta,
    /// The row's name across files: a v4 UUID minted when the row was
    /// inserted and carried verbatim by a copy, so whether two archives hold
    /// the same source is a comparison rather than a guess from labels. A
    /// copy made with [`copy_sources_into_as_copies`](crate::rewrite::copy_sources_into_as_copies)
    /// of a source the destination holds is minted one instead (see
    /// [`origin`](Self::origin)). `None` for an archive written before the
    /// column existed.
    pub uuid: Option<String>,
    /// Whether the source was cleanly finalized. This is what replaced the
    /// `.partial` filename convention: an archive is a valid file from creation,
    /// so "was it finished" has to be a queryable property.
    pub complete: bool,
    /// A counter a running writer bumps every
    /// [`heartbeat_interval_ns`](Self::heartbeat_interval_ns). It changes
    /// while a writer has the source open and stays fixed once the writer
    /// finalizes, stops, or the file is a copy. `None` where no writer since
    /// the column existed has written the source. See [`HeartbeatWatch`].
    pub heartbeat: Option<i64>,
    /// How often the writer bumps [`heartbeat`](Self::heartbeat), in ns.
    pub heartbeat_interval_ns: Option<i64>,
    /// For a source copied in under a fresh uuid because the destination
    /// already held its own ([`copy_sources_into_as_copies`](crate::rewrite::copy_sources_into_as_copies)),
    /// and for any copy of such a source, the uuid of the first source in
    /// that chain of copies; `None` for any other source, and in an archive
    /// without the column. See [`identity`](Self::identity).
    pub origin: Option<String>,
}

impl SourceRow {
    /// The uuid of the source this row records: its [`origin`](Self::origin)
    /// when it is a copy kept under a fresh uuid, else its own
    /// [`uuid`](Self::uuid). Two rows with one identity hold rows of one
    /// source, as two copies of a source under one uuid did before an
    /// archive held a source once.
    pub fn identity(&self) -> Option<&str> {
        self.origin.as_deref().or(self.uuid.as_deref())
    }
}

/// Whether a source's writer is running, judged from its heartbeat across
/// successive reads of the catalog.
///
/// A running writer bumps [`SourceRow::heartbeat`] every
/// [`SourceRow::heartbeat_interval_ns`]. One read cannot tell a live writer
/// from a stopped one, so the watch keeps the last value it saw and when it
/// first saw it. A heartbeat that has not changed for
/// [`STOPPED_AFTER_INTERVALS`] intervals of the reader's own clock is a
/// stopped writer: one that was killed, or a file that is a copy. The rule
/// compares values the file holds, not the writer's clock with the reader's,
/// so clock skew between hosts does not affect it.
///
/// A watch serves one source. The first observation of a source that is not
/// complete is [`WriterState::Live`] until the heartbeat has had time to
/// change. The caller supplies the time; on `wasm32-unknown-unknown`, where
/// `Instant::now` panics, it has to come from the host.
#[derive(Clone, Debug, Default)]
pub struct HeartbeatWatch {
    seen: Option<(i64, std::time::Instant)>,
}

/// What [`HeartbeatWatch::observe`] concludes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriterState {
    /// The source was finalized; nothing more will be appended.
    Complete,
    /// The heartbeat changed, or has been watched for fewer than
    /// [`STOPPED_AFTER_INTERVALS`] intervals.
    Live,
    /// The heartbeat has not changed for [`STOPPED_AFTER_INTERVALS`]
    /// intervals: the writer was killed, the source's handle was dropped
    /// without finalizing, this file is a copy, or a writer is blocked for
    /// that long (a stalled disk). A later observation that
    /// finds the heartbeat changed returns [`Live`](Self::Live) again.
    Stopped,
    /// The source has no heartbeat: no writer since the columns existed has
    /// written it.
    Unknown,
}

/// How many heartbeat intervals without a change make a writer
/// [`WriterState::Stopped`].
pub const STOPPED_AFTER_INTERVALS: u32 = 3;

impl HeartbeatWatch {
    /// A watch that has seen nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold in one read of `source` taken at `now`.
    pub fn observe(&mut self, source: &SourceRow, now: std::time::Instant) -> WriterState {
        if source.complete {
            return WriterState::Complete;
        }
        let (Some(beat), Some(interval)) = (source.heartbeat, source.heartbeat_interval_ns) else {
            return WriterState::Unknown;
        };
        if interval <= 0 {
            return WriterState::Unknown;
        }
        match self.seen {
            Some((seen, since)) if seen == beat => {
                let interval = std::time::Duration::from_nanos(interval.max(0) as u64);
                if now.saturating_duration_since(since) >= interval * STOPPED_AFTER_INTERVALS {
                    WriterState::Stopped
                } else {
                    WriterState::Live
                }
            }
            _ => {
                self.seen = Some((beat, now));
                WriterState::Live
            }
        }
    }
}

/// A row of the `segments` table for one `(source, stream)`.
#[derive(Clone, Debug, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub struct SegmentRow {
    /// Position in the stream, oldest first. Segments are read in this order.
    pub seq: u64,
    /// What the catalog knows about the segment.
    pub meta: SegmentMeta,
    /// The segment itself: one parquet file.
    pub bytes: Vec<u8>,
    /// The caller's index over this segment, as it was written — see
    /// [`Segment::index`](crate::segment::Segment::index). Carried here so a
    /// copy can move it with the bytes it describes; a caller that only
    /// wants indexes uses
    /// [`read_segment_indexes`](Archive::read_segment_indexes), which reads no
    /// payload.
    pub caller_index: Option<Vec<u8>>,
}

/// A row of the `caller_rows` table: one timestamped payload on one stream
/// that the archive stores and never decodes.
///
/// The caller's time-keyed store. The archive knows a segment's stream and
/// span and nothing about what is inside it, and the per-segment
/// [`Segment::index`](crate::segment::Segment::index) is dropped by a merge
/// and by a column projection because an index over one input cannot
/// describe two. Anything a caller needs to keep against *time* rather than
/// against a segment, such as which series a column slot meant from when,
/// lives here: keyed by `(source, stream, ts)`, unaffected by compaction and
/// projection, carried verbatim by every copy, and evicted by the same
/// cutoff that evicts segments unless the caller supplies a floor
/// ([`CallerRowFloor`]). Several rows may share a timestamp; they
/// read back in insertion order.
///
/// A row here does not make a stream exist. `all_streams` is still the
/// union of `segments` and `wal`, so a series kept under a name no stream
/// uses appears in no stream listing and is evicted by whole-source
/// retention only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerRow {
    /// The row's timestamp, in the unit the caller's row timestamps use.
    pub ts: i64,
    /// The payload. Opaque to dendro.
    pub blob: Vec<u8>,
}

/// Where a retention pass may cut one name's caller rows, for a caller whose
/// rows depend on earlier rows.
///
/// A retention pass cuts a name's caller rows at the row cutoff by default.
/// That is right for rows that stand alone and wrong for a log of deltas: a
/// delta means nothing without the full statement before it, and that full
/// statement can be older than the cutoff while rows it describes are not.
///
/// The pass calls this once for every name it touches, inside its
/// transaction and after the segment and WAL deletes, with the name and the
/// timestamp of the oldest row that name still holds (the older of its
/// oldest segment's `first_ts` and its oldest WAL row), or `None` when it
/// holds none. That timestamp can be older than the cutoff: a segment is
/// deleted only when its newest row is, so a segment spanning the cutoff
/// keeps older rows. The function returns the floor, and the pass deletes the
/// name's caller rows only below `min(floor, cutoff_ts)`.
///
/// A log of deltas returns the timestamp of its latest full statement at or
/// before the oldest surviving row, or `i64::MIN` when it has none, which
/// keeps the name's whole history. Returning `i64::MAX` gives the default
/// cut. dendro does not read the rows; which row is a full statement is the
/// caller's knowledge, so the function holds it.
///
/// It runs on the thread doing the eviction (the writer thread, for
/// [`SourceWriter`](crate::writer::SourceWriter)) while the pass builds its
/// commit, and nothing else commits meanwhile, so it should be a lookup, and
/// it must not call back into the writer.
pub type CallerRowFloor<'a> = &'a dyn Fn(&str, Option<i64>) -> i64;

/// What one retention pass removed. Returned rather than logged so a caller
/// can tell "the window moved" from "nothing was old enough yet" — and so a
/// test can assert the WAL rows went with their segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub struct Evicted {
    /// Sealed segments deleted.
    pub segments: usize,
    /// WAL rows deleted that a sealed segment covered. Always 0 on archive
    /// format version 6, where a seal retires the rows its segment covers in
    /// the same commit (FORMAT-v6.md §5.1), so retention finds none left.
    pub wal_rows: usize,
    /// Live WAL rows (FORMAT.md §3.3) stamped before the cutoff, which the
    /// pass kept. Retention never deletes a row no segment holds: such a row
    /// stays until a seal puts it in a segment and a later pass evicts that
    /// segment. A stream that goes longer without sealing than the retention
    /// window keeps rows older than the cutoff this way until it seals. To
    /// delete live rows, call [`ArchiveMut::discard_live_rows`].
    pub kept_live_rows: usize,
    /// Rows of the caller's time-keyed store deleted; see [`CallerRow`].
    pub caller_rows: usize,
}

/// How many rows a table holds and what time span they cover, answered from
/// catalog columns alone — no segment or WAL payload is read. `first_ts` and
/// `last_ts` are `None` when `rows` is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub struct Span {
    /// How many rows.
    pub rows: u64,
    /// The oldest row's timestamp; `None` when `rows` is 0.
    pub first_ts: Option<i64>,
    /// The newest row's timestamp; `None` when `rows` is 0.
    pub last_ts: Option<i64>,
}

/// How hard [`Archive::verify`] looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// The records from the newest index to the end of the log check and
    /// decode, the catalog they build matches the handle's, every blob the
    /// catalog names lies inside the log, the catalog holds the rules of
    /// FORMAT-v6.md §5.1 and §5.2, and every blob a read can return
    /// (segments, their indexes, live rows, caller rows, document bodies)
    /// matches its CRC (FORMAT-v6.md §12.5). Reads every live byte; damage
    /// in a record no read reaches (a dead one, before the newest index) is
    /// not found.
    Quick,
    /// Everything `Quick` does, and every record from the header to the end
    /// of the log checks, decodes and is numbered one after the record
    /// before it. Reads the whole file.
    Full,
}

/// What [`Archive::verify`] found. Empty `problems` is a sound archive.
#[derive(Debug, Clone, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub struct Report {
    /// Sources in the archive.
    pub sources: usize,
    /// Streams across every source.
    pub streams: usize,
    /// Sealed segments across every stream.
    pub segments: usize,
    /// Live WAL rows (FORMAT-v6.md §5.1). A row at or below its stream's
    /// floor is not live and is not counted.
    pub wal_rows: usize,
    /// Everything wrong that was found. Empty is a sound archive.
    pub problems: Vec<Problem>,
}

impl Report {
    /// Nothing wrong was found. Note what that does and does not mean: a
    /// [`Depth::Quick`] pass that finds nothing has not read the segment
    /// payloads, and a [`Depth::Full`] pass checks their CRCs but does not
    /// decode them. What is inside a segment is the encoder's, and only the
    /// caller can check it.
    pub fn is_sound(&self) -> bool {
        self.problems.is_empty()
    }
}

/// One thing wrong with an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub enum Problem {
    /// The file is damaged: a record that does not check or decode, a
    /// blob that does not match its CRC, a reference past the end of the
    /// log, or records numbered out of order. The string says which and
    /// where.
    Corrupt(String),
    /// A row points at a source that is not there. Reported for v4 and v5
    /// archives written before foreign keys were enforced; never for a v6
    /// archive, whose catalog cannot hold such a row.
    ForeignKey(String),
    /// A segment whose catalog entry contradicts itself.
    Segment {
        /// The source it belongs to.
        source_id: i64,
        /// The stream it belongs to.
        stream: String,
        /// Its position in that stream.
        seq: u64,
        /// How the entry contradicts itself.
        detail: String,
    },
    /// WAL rows that no read path can reach: live in the catalog, yet at or
    /// below their stream's floor (FORMAT-v6.md §5.1). A v6 catalog built by
    /// this crate holds none, since a row at or below the floor is not
    /// live; reported so a catalog that breaks the rule is found.
    UnreadableWalRows {
        /// The source holding them.
        source_id: i64,
        /// The stream holding them.
        stream: String,
        /// How many.
        rows: usize,
    },
    /// Several sources carry one uuid, so they claim to be one source. A
    /// v6 archive refuses the second when it is added (FORMAT-v6.md §5.2),
    /// so this is a catalog that breaks that rule.
    DuplicateUuid {
        /// The uuid.
        uuid: String,
        /// The sources carrying it.
        source_ids: Vec<i64>,
    },
    /// A v6 sync marker that does not check, between a commit and the next
    /// record, which does (FORMAT-v6.md §2.4). The marker carries no data,
    /// so no data was lost, and reads and writes go on. A power loss leaves
    /// this when the marker ends at or crosses a boundary of the device's
    /// power-fail write unit (512 bytes or 4 KiB, say): the next record's
    /// unit reached the disk and the marker's did not. Where the marker
    /// lies inside the unit the next record starts in, it indicates media
    /// damage, or the residual case FORMAT-v6.md §2.4 names "A forged
    /// record after a lost head".
    LostSyncMarker {
        /// The marker's offset in the file.
        offset: u64,
    },
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Problem::Corrupt(m) => write!(f, "corrupt: {m}"),
            Problem::ForeignKey(m) => write!(f, "dangling reference: {m}"),
            Problem::Segment {
                source_id,
                stream,
                seq,
                detail,
            } => write!(
                f,
                "source {source_id}, stream {stream}, segment {seq}: {detail}"
            ),
            Problem::UnreadableWalRows {
                source_id,
                stream,
                rows,
            } => write!(
                f,
                "source {source_id}, stream {stream}: {rows} WAL row(s) at or below the \
                 sealed watermark, which no read path can reach"
            ),
            Problem::DuplicateUuid { uuid, source_ids } => write!(
                f,
                "sources {source_ids:?} all carry uuid {uuid}, so they claim to be one source"
            ),
            Problem::LostSyncMarker { offset } => write!(
                f,
                "the sync marker at offset {offset} does not check; it carries no data, and \
                 the records around it do"
            ),
        }
    }
}

/// A writing handle's space accounting (FORMAT-v6.md §10.7), as of the
/// last step: after the punching that followed the last durable record.
/// See [`ArchiveMut::space_stats`].
#[derive(Clone, Debug, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it.
#[non_exhaustive]
pub struct SpaceStats {
    /// The file's length (`st_size`). Punching frees blocks, not length.
    /// While a writer runs it is longer than the log: the writer keeps
    /// zeros after the log (FORMAT-v6.md §10.1), and a close removes them.
    pub apparent_bytes: u64,
    /// Where the log ends: the bytes of every record, live, dead or
    /// punched, from the start of the file. On a file in the regions
    /// layout, the file offset where the head region's log ends; the
    /// regions before it may be in use, free or punched, so it is not a
    /// count of record bytes there (see [`regions`](Self::regions)).
    pub log_bytes: u64,
    /// Bytes allocated to the file (`st_blocks` × 512), preallocation
    /// included; `None` where the platform does not report it, and for an
    /// archive in memory.
    pub allocated_bytes: Option<u64>,
    /// Bytes of records that are not dead and not awaiting an index.
    pub live_bytes: u64,
    /// Of `live_bytes`, the records live only because they hold a live row.
    pub wal_record_bytes: u64,
    /// The newest row timestamp in the oldest of those records, in row
    /// time; `None` when there is none.
    pub oldest_wal_record_ts: Option<i64>,
    /// Records dead except that no durable index follows them yet, or that
    /// the newest durable index still lists them in `LiveRecords`.
    pub awaiting_index_bytes: u64,
    /// Dead bytes not yet punched, the partial blocks at the ends of
    /// punched runs included.
    pub dead_bytes: u64,
    /// Bytes punched. For a file opened by this handle, what the filesystem
    /// reported as holes at the open in ranges that hold no record the
    /// catalog names, plus what this handle punched.
    pub punched_bytes: u64,
    /// Bytes of whole filesystem blocks inside runs of dead or awaiting
    /// bytes (records dead or awaiting an index, and lost sync markers), not
    /// yet punched: what the punch after the next index frees.
    pub punchable_bytes: u64,
    /// Zero when the most recent record is an index whose punch has run;
    /// otherwise how much the most recent record raised `punchable_bytes`.
    pub last_commit_punchable_increase: u64,
    /// The filesystem block a punch rounds to, in both layouts.
    pub block_size: u64,
    /// Preallocations the filesystem refused as unsupported, on this
    /// handle. The writer then appends without preallocating.
    pub preallocations_refused: u64,
    /// Punches the filesystem refused as unsupported, on this handle. The
    /// writer then punches nothing more; only a rebase returns the space:
    /// [`ArchiveMut::rebase`](crate::archive::ArchiveMut::rebase),
    /// `rewrite::compact`, the rebase at close, and the background
    /// `Writer`'s rebase while writing
    /// (FORMAT-v6.md §10.6).
    pub punches_refused: u64,
    /// Rebases this handle ran.
    pub rebases: u64,
    /// Rebases that did not finish: at close, when its conditions held,
    /// after `rewrite::compact`, and while writing (the reason then starts
    /// with "while writing"). An explicit
    /// [`ArchiveMut::rebase`](crate::archive::ArchiveMut::rebase) returns
    /// its error instead.
    pub rebases_skipped: u64,
    /// Why the last skipped rebase did not finish.
    pub last_rebase_skipped: Option<String>,
    /// For a file in the region layout (FORMAT-v6-regions §R7.7), the
    /// writer's region figures; `None` for a file in the linear layout.
    /// On a region file `apparent_bytes`, `allocated_bytes`, `log_bytes`
    /// and `block_size` are as documented above, `live_bytes` is
    /// [`RegionSpaceStats::live_bytes`], and the fields of the linear
    /// layout's record table (`wal_record_bytes`, `oldest_wal_record_ts`,
    /// `awaiting_index_bytes`, `dead_bytes`, `punched_bytes`,
    /// `punchable_bytes`, `last_commit_punchable_increase`) and the rebase
    /// and preallocation counts are 0 or `None`.
    /// Unstable until the region layout is the only one: its fields can
    /// change in any release.
    pub regions: Option<RegionSpaceStats>,
}

/// A region file's space figures (FORMAT-v6-regions §R7.7), from
/// [`SpaceStats::regions`]. Unstable until the region layout is the only
/// one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegionSpaceStats {
    /// The size of every region.
    pub region_bytes: u64,
    /// Region positions the file's length holds.
    pub regions_in_file: u64,
    /// Regions whose header is a head or cold region the writer has not
    /// freed.
    pub regions_in_use: u64,
    /// Bytes of the records the catalog names an item in, from the
    /// writer's per-region live counters (§R7.1).
    pub live_bytes: u64,
    /// Bytes from the start of each region in use to the end of its log.
    pub in_use_bytes: u64,
    /// Regions this handle left after a failed write or sync (§R6.4).
    pub regions_abandoned: u64,
    /// Punches that failed, on this handle: of a left region's zeros and
    /// unused tail, of a freed region, and of the zeros ahead at close.
    pub punch_failed: u64,
    /// Positions held and not yet freed (§R6.3): after a header's write or
    /// sync failed, and a writer open's position of a change in progress.
    pub held_positions: u64,
    /// Regions this handle has cleaned (§R7.4): each victim whose live
    /// items it restated elsewhere, every step's commit synced.
    pub cleanings: u64,
    /// Live bytes this handle's cleanings moved out of their victims: for
    /// each victim, its live-byte count when chosen less its count after,
    /// for a cleaning that stopped or was refused as well.
    pub bytes_cleaned: u64,
    /// Closed regions that wait (§R7.4): cleaned by this handle, or holding
    /// no live byte, and not yet freed (§R7.2 keeps them, usually until the
    /// next region change). `in_use_bytes` counts them whole.
    pub regions_waiting: u64,
    /// Closed regions whose cleaning was refused (rows that do not fit one
    /// commit, a document body that cannot be restated, or damage), or
    /// where a read of a cleaning failed, under the present head region:
    /// not chosen again until the head region changes. Outside §R7.5's
    /// bound.
    pub regions_uncleanable: u64,
    /// Closed regions holding a stream's `rows_from` record, or its `carry`
    /// record with no live row in it, which cleaning does not restate
    /// (§R7.4 step 6): such a region may never be freed.
    pub regions_with_stream_records: u64,
}

/// The archive file's size in pages. See [`Archive::page_stats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Fields are added without a major version; construct one only by
/// asking dendro for it, and match with a wildcard arm.
#[non_exhaustive]
pub struct PageStats {
    /// Pages in the file.
    pub pages: u32,
    /// Of those, how many hold records that are dead or awaiting an index
    /// and are not yet punched, on a writing handle; 0 on a reader. See
    /// [`Archive::page_stats`].
    pub free: u32,
    /// Bytes per page: 4096.
    pub page_size: u32,
}

/// Kinds that start with this are dendro's, and a caller's
/// [`put_document`](ArchiveMut::put_document) refuses them. dendro writes
/// none today; the prefix is held so it can later without colliding with a
/// caller's namespace.
pub const RESERVED_KIND_PREFIX: &str = "dendro.";

/// The current revision of one document: its newest, when that revision is
/// not a deletion. See [`Archive::document`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Document {
    /// The revision's row id in this file. A copy renumbers it, so it is
    /// not an identity.
    pub id: i64,
    /// The revision's identity, carried by the copies this crate makes, and
    /// what [`put_document_if_current`](ArchiveMut::put_document_if_current)
    /// compares against. Replication does not carry documents
    /// (FORMAT.md §3.6).
    pub uuid: String,
    /// The caller's namespace for documents of one purpose.
    pub kind: String,
    /// Which document of that kind.
    pub name: String,
    /// The body's type and version, as the writer named it.
    pub schema: String,
    /// The document itself: JSON text, as written.
    pub body: String,
    /// The wall clock when the revision was written, in nanoseconds since
    /// the epoch, at millisecond resolution. Provenance only.
    pub created_wall_ns: i64,
    /// The revision that was current when this one was written, by this
    /// file's id. `None` for a document's first revision.
    pub supersedes: Option<i64>,
}

/// A revision that deleted a document. See [`Revision`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Deletion {
    /// The revision's row id in this file.
    pub id: i64,
    /// The revision's identity, carried by the copies this crate makes.
    pub uuid: String,
    /// The deleted document's kind.
    pub kind: String,
    /// The deleted document's name.
    pub name: String,
    /// The wall clock when the deletion was written, as in
    /// [`Document::created_wall_ns`].
    pub created_wall_ns: i64,
    /// The revision it deleted, by this file's id.
    pub supersedes: Option<i64>,
}

/// One entry in a document's history: a body written, or the document
/// deleted. See [`Archive::document_history`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Revision {
    /// A body was written.
    Put(Document),
    /// The document was deleted.
    Delete(Deletion),
}

impl Revision {
    /// The revision's row id in this file.
    pub fn id(&self) -> i64 {
        match self {
            Revision::Put(d) => d.id,
            Revision::Delete(d) => d.id,
        }
    }

    /// The revision that was current when this one was written.
    ///
    /// Two revisions with the same `supersedes` are a fork: two writers each
    /// replaced the revision they had read. The newer by id is current; the
    /// other stays in the history.
    pub fn supersedes(&self) -> Option<i64> {
        match self {
            Revision::Put(d) => d.supersedes,
            Revision::Delete(d) => d.supersedes,
        }
    }
}

/// The revision a write created: its id in this file and its uuid, which
/// is what [`put_document_if_current`](ArchiveMut::put_document_if_current)
/// takes, so a caller can chain conditional saves without reading the
/// document back between them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RevisionId {
    /// The revision's row id in this file.
    pub id: i64,
    /// The revision's identity, carried by the copies this crate makes.
    pub uuid: String,
}

/// A document whose current revision a copy replaced with one that does
/// not supersede it. See [`CopiedDocuments::forked`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Fork {
    /// The document's kind.
    pub kind: String,
    /// The document's name.
    pub name: String,
    /// The uuid of the revision that was current in the destination before
    /// the copy, and is now only in the history. It can be a deletion.
    pub displaced: String,
    /// The uuid of the revision that is current now, which the copy
    /// inserted. It can be a deletion.
    pub current: String,
}

/// What [`copy_documents_into`](crate::rewrite::copy_documents_into) did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CopiedDocuments {
    /// Revisions inserted. A revision the destination already held is not
    /// counted.
    pub inserted: usize,
    /// The `(kind, name)` of every document this copy inserted a revision
    /// of, in `(kind, name)` order. Inserted revisions take the newest ids,
    /// so each of these documents' newest revision, deletion included, is
    /// the newest one this copy inserted. That is the input's own current
    /// revision unless the destination already held that one; then an
    /// older revision the input brought is current, and the document is in
    /// `forked`. A document whose revisions the destination already held is
    /// not listed.
    pub current: Vec<(String, String)>,
    /// The documents in `current` whose new current revision does not
    /// supersede, directly or through earlier revisions, the revision the
    /// destination had as newest before the copy. That revision is now only
    /// in the history: two inputs held two versions of one document, and the
    /// later one won. A deletion counts on either side, so a delete in one
    /// input and an edit in another are a fork in either order. A
    /// destination whose newest revision was a deletion with no revision in
    /// common with the incoming one is not forked: the document was gone,
    /// and an unrelated one took its name. In `(kind, name)` order. A caller
    /// combining archives checks this to choose between the two or rename
    /// one.
    pub forked: Vec<Fork>,
}

/// The on-disk layout a writer writes (FORMAT-v6-regions).
///
/// **Unstable.** A file in the regions layout may not be readable by a
/// later build until the regions layout becomes the only one; the option
/// is then removed. The default is [`Layout::Linear`]. A region writer
/// moves the oldest segments and the largest metadata of an `Index` that
/// would be large into `Index` parts, in cold regions of their own. After
/// a commit's sync, while the regions in use hold more than 1.2 times the
/// live bytes, it cleans: it restates elsewhere the live items of the
/// closed region with the fewest live bytes, and then of the next. While
/// it runs it frees a head or cold region once nothing in it is live and
/// no `Index` it still depends on names it, usually at the next region
/// change. The writer of `snapshot_into`, `serialize` or a conversion
/// does not clean. An
/// `Index` larger than an empty region once what can move is in parts is
/// refused, and the writer then takes no further commit.
/// A writer opened with one layout refuses a file of the other with
/// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature), and
/// converts a v4 or v5 file in place to its own layout.
/// [`snapshot_into`](crate::archive::Archive::snapshot_into) and
/// [`serialize`](crate::archive::Archive::serialize) write the layout of
/// the file they copy; `copy_sources_into` writes the destination's.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    /// One append-only log (FORMAT-v6.md).
    #[default]
    Linear,
    /// Fixed regions of `region_bytes` inside one file (FORMAT-v6-regions):
    /// a whole MiB from 4 MiB to 1 GiB.
    Regions {
        /// The size of every region of the file.
        region_bytes: u64,
    },
}

impl Layout {
    /// The regions layout with its default size, 8 MiB (FORMAT-v6-regions
    /// §R2.1, choice 2).
    pub const fn regions() -> Layout {
        Layout::Regions {
            region_bytes: 8 << 20,
        }
    }
}
