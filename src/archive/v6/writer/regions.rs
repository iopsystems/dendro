//! The writer of region files (FORMAT-v6-regions §R6, §R7.1 to §R7.5,
//! §R7.7): create, filling a head region with zeros kept ahead of
//! its log, region change with its retries and held positions, leaving a
//! region after a failed write or sync, writer open, close, and the live
//! bytes of each region in use.
//!
//! A [`LogWriter`] whose `regions` is set writes a region file. Its
//! `end`, `newest_index` and the catalog's offsets are log addresses
//! (`region::addr`); this module turns them into file offsets.
//!
//! An `Index` whose inline size would exceed T (§R3.1) moves entries into
//! `Index` parts, written to an open cold region before the `Index` that
//! names them (the `parts` submodule). Every region an `Index` in the base
//! region's log names, by an inline reference or a part, stays in use
//! until the next region change (§R7.2, the `Index` hold).
//!
//! After each commit's sync the writer runs a cleaning pass (§R7.4, the
//! `cleaner` submodule, with the operations it writes in `clean.rs`), and
//! it frees closed regions that nothing keeps, left head regions and cold
//! regions alike, while it runs (§R7.2).
//!
//! The writer writes through [`Media`], so a region file can be built in
//! memory too (`serialize`, FORMAT-v6-regions §R9). A dense copy sizes its
//! commits to the head region's room ([`LogWriter::region_batch_room`]), so
//! that head regions fill in order, and its writer does not clean.
//!
//! A region change whose
//! `Index`, with what can move in parts moved, does not fit an empty
//! region is refused before its header is written, on every attempt:
//! commits that fit the head region are still written, and once one does
//! not, every commit and the close's `Index` are refused, in this handle
//! and after a writer open. The file stays readable, ending where the last
//! record that fit ends.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{check_meta, io, monotonic_now, random_bytes, LogWriter, Media, DURABLE_INTERVAL};
use crate::archive::v6::catalog::{Applied, Catalog};
use crate::archive::v6::codec::FileId;
use crate::archive::v6::fault::Faults;
use crate::archive::v6::index::decode_index_in;
use crate::archive::v6::io::ReadAt;
use crate::archive::v6::log::{self, Opened, MARKER_LEN};
use crate::archive::v6::ops::{decode_commit_in, encode_commit, encode_commit_in, Op};
use crate::archive::v6::record::{
    encode, encode_closed, encode_seeded, read_framed, Framed, HeaderMeta, Kind, Layout,
};
use crate::archive::v6::region::parts::{Body, NamedPart};
use crate::archive::v6::region::{
    self, addr, region_start, seed_crc, seq_of, within, Mapped, Prev, RegionEntry, RegionHeader,
    RegionsSection, Role, Slot, Space, FIRST_REGION, HEADER_BLOCK,
};
use crate::archive::v6::space;
use crate::archive::v6::sys::{self, Durability, SpaceCall};
use crate::error::{Error, Result};

mod clean;
mod cleaner;
mod parts;

#[cfg(test)]
pub(crate) use cleaner::PASSES_ON_THREAD;
#[cfg(any(test, feature = "test-support"))]
#[allow(unused_imports)]
pub(crate) use cleaner::{no_cleaning, set_cleaning, PassEnd};

/// The zeros a head region keeps ahead of its log (§R7.5): a commit that
/// ends within this of the zeros written so far writes this many more, or
/// the rest of the region.
pub(crate) const ZEROS_AHEAD: u64 = 8 << 20;

/// The window over which §R6.3's cap counts regions left after failures
/// and positions held ("within one hour of commits").
const CAP_WINDOW: Duration = Duration::from_secs(3600);

/// A region in use, as the writer tracks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InUse {
    seq: u64,
    nonce: u64,
    role: Role,
}

/// A region change the writer owes before its next record (§R6.3, §R6.4).
#[derive(Debug, Clone)]
enum Pending {
    /// Leave the head region: after a failed write or sync in it
    /// (`abandoned`), or after an unclean end found at open. Nothing of the
    /// change is written yet; its `prev_*` come from the last record whose
    /// sync returned.
    Leave { abandoned: bool },
    /// A header attempt's write or sync failed, or a writer open found a
    /// change in progress: the change goes from §R6.3 step 2 at another
    /// position, with these `prev_*`. After a failed header the parts the
    /// change needs are written and synced (`parts_done`), and the retry
    /// writes none (§R6.3: no part between a failed header and its retry).
    Header { prev: Prev, parts_done: bool },
    /// The header's sync returned and the `Index`'s write or sync failed:
    /// the change goes from step 3, writing these bytes again at the same
    /// place and writing no header.
    Index {
        position: u32,
        header: RegionHeader,
        record: Vec<u8>,
    },
}

/// The live-byte count of each region in use (§R7.1), kept by commit: a
/// record that holds something live adds its bytes to its region, and an
/// operation that removes its last live item subtracts them. Replaces the
/// linear layout's record table (`space::Space`) on a region file.
///
/// A part's `Blobs` record counts whole in its cold region while an
/// `Index` in the base's log or in a change in progress names it, or
/// while the writer holds it synced for the next `Index` to name
/// ([`Live::set_parts`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Live {
    /// Records holding something live, by log address.
    records: BTreeMap<u64, (u64, u32, bool)>,
    /// The parts' `Blobs` records counted live, by log address: length.
    parts: BTreeMap<u64, u64>,
    /// Live bytes by region `seq`.
    by_seq: BTreeMap<u64, u64>,
    total: u64,
}

impl Live {
    /// The live bytes of region `seq`, for tests.
    #[cfg(all(test, feature = "write"))]
    pub(crate) fn of_seq(&self, seq: u64) -> u64 {
        self.by_seq.get(&seq).copied().unwrap_or(0)
    }

    /// Count exactly the part records `parts` (log address to length) as
    /// live, in place of those counted before.
    pub(crate) fn set_parts(&mut self, parts: BTreeMap<u64, u64>) {
        for (&at, &len) in &self.parts {
            let s = seq_of(at);
            let n = self.by_seq.get_mut(&s).expect("a region with a live part");
            *n -= len;
            if *n == 0 {
                self.by_seq.remove(&s);
            }
            self.total -= len;
        }
        for (&at, &len) in &parts {
            *self.by_seq.entry(seq_of(at)).or_default() += len;
            self.total += len;
        }
        self.parts = parts;
    }

    /// Count the record at `at` as live. A record already counted keeps
    /// its pins: `of_catalog` reaches a record once per pin it holds.
    fn insert(&mut self, at: u64, len: u64, keep: bool) {
        if let std::collections::btree_map::Entry::Vacant(e) = self.records.entry(at) {
            e.insert((len, 0, keep));
            *self.by_seq.entry(seq_of(at)).or_default() += len;
            self.total += len;
        }
    }

    /// The record holding the address `a`.
    fn holder(&self, a: u64) -> Option<u64> {
        let (&o, &(len, _, _)) = self.records.range(..=a).next_back()?;
        (a < o + len).then_some(o)
    }

    fn pin(&mut self, a: u64, d: i32) -> Option<u64> {
        let at = self.holder(a)?;
        let r = self.records.get_mut(&at).expect("the holder is held");
        r.1 = r.1.saturating_add_signed(d);
        Some(at)
    }

    fn settle(&mut self, at: u64) {
        if let Some(&(len, pins, keep)) = self.records.get(&at) {
            if pins == 0 && !keep {
                self.records.remove(&at);
                let s = seq_of(at);
                let n = self
                    .by_seq
                    .get_mut(&s)
                    .expect("a region with a live record");
                *n -= len;
                if *n == 0 {
                    self.by_seq.remove(&s);
                }
                self.total -= len;
            }
        }
    }

    /// Account for a commit at `at` of `len` bytes whose pin changes are
    /// `changes`.
    fn on_commit(&mut self, at: u64, len: u64, keep: bool, changes: &[(u64, i32)]) {
        self.insert(at, len, keep);
        // Additions first, so a pin moved within the record never drops it.
        for &(a, d) in changes.iter().filter(|c| c.1 > 0) {
            self.pin(a, d);
        }
        let mut touched = Vec::with_capacity(changes.len() + 1);
        for &(a, d) in changes.iter().filter(|c| c.1 < 0) {
            touched.extend(self.pin(a, d));
        }
        touched.push(at);
        for t in touched {
            self.settle(t);
        }
    }

    pub(crate) fn total(&self) -> u64 {
        self.total
    }

    /// The live bytes counted in region `seq`.
    #[cfg(all(test, feature = "write"))]
    pub(crate) fn by_seq_for_test(&self, seq: u64) -> u64 {
        self.by_seq.get(&seq).copied().unwrap_or(0)
    }

    /// The counters of `catalog`, whose records' bounds are `frames` (by
    /// log address, `(start, len)`), built from every pin it holds: what a
    /// writer open starts from, and what a test compares the counters a
    /// writer kept with.
    pub(crate) fn of_catalog(catalog: &Catalog, frames: &BTreeMap<u64, u64>) -> Live {
        let mut live = Live::default();
        let holder = |a: u64| -> Option<(u64, u64)> {
            let (&o, &len) = frames.range(..=a).next_back()?;
            (a < o + len).then_some((o, len))
        };
        // A document revision's body is a pin like any other item (§R7.1),
        // so that a `CarryDocument` moves it.
        let bodies = catalog
            .documents
            .iter()
            .filter_map(|d| d.content.as_ref().map(|c| c.1.offset));
        for a in space::all_pins(catalog)
            .into_iter()
            .map(|p| p.0)
            .chain(bodies)
        {
            if let Some((o, len)) = holder(a) {
                live.insert(o, len, false);
                live.pin(o, 1);
            }
        }
        live
    }

    /// Count the `Blobs` records `records` (log address to length) about
    /// to be named by a `MoveBlobs`: the commit's pins attach to them.
    #[cfg_attr(
        not(all(any(test, feature = "test-support"), feature = "write")),
        allow(dead_code)
    )]
    fn add_blobs(&mut self, records: &[(u64, u64)]) {
        for &(at, len) in records {
            self.insert(at, len, false);
        }
    }

    /// Stop counting those of `records` that hold nothing live: after a
    /// `MoveBlobs` that failed, or one that names a later copy of the same
    /// blob.
    #[cfg_attr(
        not(all(any(test, feature = "test-support"), feature = "write")),
        allow(dead_code)
    )]
    fn drop_unpinned(&mut self, records: &[(u64, u64)]) {
        for &(at, _) in records {
            self.settle(at);
        }
    }

    /// The log address where the last record counted live in region `seq`
    /// ends, if any.
    fn last_end_in(&self, seq: u64) -> Option<u64> {
        self.records
            .range(addr(seq, 0)..addr(seq + 1, 0))
            .map(|(&at, &(len, _, _))| at + len)
            .next_back()
    }
}

/// What a region file's writer keeps besides the linear writer's fields.
#[derive(Debug)]
pub(crate) struct Regions {
    region_bytes: u64,
    file_uuid: FileId,
    /// Regions in use by position: the head, left head regions, and a
    /// change in progress's new region once its header synced.
    in_use: BTreeMap<u32, InUse>,
    /// Where each left head region's log ends, and each cold region's
    /// last `Blobs` record (file offset), by `seq` (§R3, `end`).
    ends: BTreeMap<u64, u64>,
    /// The head region's position: the base (§R6.3).
    head: u32,
    /// The file offset of the head region's newest `Index`.
    index_file: u64,
    /// The file offset up to which zeros have been written ahead of the
    /// log in the head region (§R7.5).
    zeros_to: u64,
    /// The highest `seq` written in a header or tombstone, and of a head
    /// header (§R2.2, §R8.3).
    high_seq: u64,
    high_head_seq: u64,
    /// Positions a change's header attempts left (§R6.3, "Held
    /// positions"): neither free nor in use until the change completes.
    held: BTreeSet<u32>,
    /// Free regions: the free positions a writer open found, and those
    /// this handle freed since; whether each was punched.
    free: BTreeMap<u32, bool>,
    /// The file offset where the last commit or `Index` of the head region
    /// whose sync returned ends, and its number: a change's `prev_end`,
    /// and one less than its `first_number` (§R6.3 step 2).
    synced_end: u64,
    synced_number: u64,
    pending: Option<Pending>,
    /// Regions to free once the pending change completes (§R6.4: a writer
    /// open's frees wait for the change it completes), by position and the
    /// `seq` of the header that was there. A position freed another way
    /// meanwhile, and perhaps reused, holds another `seq` then, and is
    /// not freed again.
    deferred_frees: Vec<(u32, u64)>,
    space: Arc<Space>,
    live: Live,
    /// When each region left after a failure and each position held was
    /// counted, for the cap (§R6.3): those of the caller's commits and of
    /// everything else but a cleaning.
    counted: VecDeque<Option<Instant>>,
    /// The same for the failures met while a cleaning pass runs (§R7.4):
    /// counted apart, and never what stops the writer.
    clean_counted: VecDeque<Option<Instant>>,
    /// The writer stopped at the cap, with the last error (§R6.3).
    stopped: Option<String>,
    /// A write failed with `ENOSPC`: punch nothing more, and prefer
    /// unpunched positions (§R7.6).
    enospc: bool,
    /// Punches waiting for the next full sync (§R7.3: every punch follows
    /// the full sync of what was written before it).
    punches: Vec<(u64, u64)>,
    /// The bytes of a written `Index` record's encoding, last measured: a
    /// commit larger than an empty region less this is refused (§R6.2),
    /// unless the next change's `Index`, with the entries it would move
    /// into parts, leaves room for it.
    last_index_len: u64,
    /// T, the inline size above which an `Index` moves entries into parts,
    /// and the most entry bytes in one `Segments` part (§R3.1).
    part_t: u64,
    part_max: u64,
    /// The most bytes written into one cold region after its header: the
    /// region's, or less in a test, so that cold regions fill and close.
    cold_cap: u64,
    /// The parts the next `Index` names, in its `Parts` order: those the
    /// newest `Index` named that the rewrite rule keeps, and new ones
    /// written and synced for it (§R3.1).
    parts: Vec<WPart>,
    /// The open cold region parts and moved blobs are written to (§R2.6).
    cold: Option<Cold>,
    /// The cold regions holding `Blobs` records synced for a `MoveBlobs`
    /// not yet committed, by `seq` (§R7.2: blobs the writer is still to
    /// name). Empty outside [`LogWriter::move_blobs`].
    to_name: BTreeSet<u64>,
    /// The part records an `Index` in the base's log names, or the `Index`
    /// of a change in progress, written or attempted (a failed `Index`
    /// may persist): body log address to the record's log address and
    /// length (§R7.1).
    log_parts: LogParts,
    /// The `seq`s of the regions an `Index` in the base's log, or of a
    /// change in progress, names anything in, written or attempted: a
    /// part, or a reference of the catalog it states (§R7.2, the `Index`
    /// hold).
    index_named: BTreeSet<u64>,
    /// What checking the parts of the `Index` records counted in
    /// `log_parts` costs a reader, charged as §R3.1's "Reading" says:
    /// [`CHECK_ENTRY_BYTES`](crate::archive::v6::region::parts::CHECK_ENTRY_BYTES)
    /// per `Segments` entry of each part, for each `Index`. With the parts'
    /// bodies, the parts cost of the base's log (`Regions::parts_cost_with`).
    index_check_cost: u64,
    regions_abandoned: u64,
    punch_failed: u64,
    /// The cleaner's state (§R7.4).
    clean: cleaner::CleanState,
    #[cfg(any(test, feature = "test-support"))]
    mutation: Mutation,
}

/// Part records by their body's log address: the record's log address
/// and length.
type LogParts = BTreeMap<u64, (u64, u64)>;

/// A part the writer holds (§R3.1): its source, its body's log address,
/// length and CRC, its `Blobs` record's log address and length, the body,
/// and the ordinals known dead whatever the catalog holds (an adopted
/// part's dead entries, whose `ref`s may name freed regions).
#[derive(Debug, Clone)]
struct WPart {
    source_id: u32,
    body: crate::archive::v6::codec::Ref,
    record: (u64, u64),
    content: Body,
    dead: Vec<u8>,
}

impl WPart {
    fn named(&self) -> NamedPart<'_> {
        NamedPart {
            source_id: self.source_id,
            body: self.body,
            content: &self.content,
            dead: &self.dead,
        }
    }

    fn is_metadata(&self) -> bool {
        matches!(self.content, Body::Metadata(_))
    }
}

/// The open cold region: its position, `seq`, nonce, and the file offset
/// where its next record goes.
#[derive(Debug, Clone, Copy)]
struct Cold {
    position: u32,
    seq: u64,
    nonce: u64,
    next: u64,
}

/// The parts an `Index` is to name (§R3.1): which of the writer's parts it
/// keeps, how many of those left out were all dead, the bodies of the new
/// ones to write, and the `Index`'s measured length, which is above T only
/// when nothing more can move.
#[derive(Debug)]
struct Plan {
    keep: Vec<usize>,
    /// How many of the parts left out had every entry dead.
    died: usize,
    new: Vec<(u32, Body)>,
    len: u64,
}

/// The most entry bytes in one `Segments` part (§R3.1, a writer constant).
const PART_ENTRIES_MAX: u64 = 1 << 20;

/// The most T can be: T = min(`region_bytes` / 4, 2 MiB) (§R3.1).
const PART_T_MAX: u64 = 2 << 20;

/// What a change's `Index` can grow by over the one measured with the base
/// as the head: the new region's and a new cold region's `Regions` entries.
const INDEX_SLACK: u64 = 64;

/// The writer keeps the parts cost of the base's log at most
/// 1 / `PARTS_COST_SHARE` of the limit a reader sets (§R3.1, "The
/// writer"), so that an open of the file never refuses it as too costly.
const PARTS_COST_SHARE: u64 = 2;

/// The length of a part's `Blobs` meta: `count` 1, then one blob (§R2.6).
const PART_META: u32 = 4 + 16;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// T and the most entry bytes in one part, for writers this thread
    /// creates or opens: small, so a test or a simulated run writes,
    /// rewrites and frees parts, or large, so none is written.
    static PART_LIMITS: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// Set T and the most entry bytes in one part for writers this thread
/// creates or opens from now on; `None` for §R3.1's.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn set_part_limits(limits: Option<(u64, u64)>) {
    PART_LIMITS.with(|l| l.set(limits));
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static COLD_CAP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Set the most bytes written into one cold region after its header, for
/// writers this thread creates or opens from now on; `None` for the
/// region's.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn set_cold_cap(cap: Option<u64>) {
    COLD_CAP.with(|c| c.set(cap));
}

fn cold_cap(region_bytes: u64) -> u64 {
    let all = region_bytes - HEADER_BLOCK;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(c) = COLD_CAP.with(std::cell::Cell::get) {
        return c.min(all);
    }
    all
}

/// T and the most entry bytes in one part for a region of `region_bytes`.
fn part_limits(region_bytes: u64) -> (u64, u64) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(l) = PART_LIMITS.with(std::cell::Cell::get) {
        return l;
    }
    ((region_bytes / 4).min(PART_T_MAX), PART_ENTRIES_MAX)
}

/// A rule broken on purpose, for tests that must fail when the rule is
/// broken (§R6.3's position rules, §R6.4's leaving, §R3.1's parts and
/// §R7.2's holds of them).
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Mutation {
    #[default]
    None,
    /// A header retry writes at the position it failed at.
    RetrySamePosition,
    /// A header retry takes a free position whose header checks.
    RetryTakesChecking,
    /// A first header takes the growth position over a free region.
    FirstHeaderGrows,
    /// Under `ENOSPC`, prefer a punched position.
    IgnoreUnpunched,
    /// After a failed commit, go on writing in the same region.
    StayAfterFailure,
    /// A failed `Index` retries from the header (a new header at another
    /// position) instead of writing the same `Index` again.
    IndexRetryWritesHeader,
    /// No cap: the writer never stops after repeated failures.
    NoCap,
    /// A writer open completes a change in progress at its own position.
    OpenSamePosition,
    /// `prev_end` past the owed marker.
    PrevEndPastMarker,
    /// A writer open writes the base's tail again from its last record,
    /// not from the markers before it (§R6.4 step 2).
    TailFromLastRecord,
    /// A writer open's `index_names` ignores the parts an `Index` names
    /// and the regions of their live entries.
    IndexSeqsIgnoreParts,
    /// A writer open keeps only what the newest catalog names, not what
    /// an earlier `Index` in the base's log names.
    OpenKeepsCatalogOnly,
    /// Parts synced and not yet named do not keep their cold region.
    UnnamedPartsFree,
    /// A part the rewrite rule drops has its region freed at once, while
    /// an earlier `Index` in the base's log names it.
    FreeDroppedPartAtOnce,
    /// Parts are not synced before the `Index` that names them.
    PartsNotSynced,
    /// Every entry of a part is stated live: no `dead` bit is set.
    NoDeadBits,
    /// A writer open names none of the parts the newest `Index` names.
    OpenDropsParts,
    /// The rewrite rule counts dead prefixes as other dead entries.
    NoDeadPrefix,
    /// A part is named again whatever its `dead` bits.
    NoRewrite,
    /// `SetIdentity` keeps the source's metadata part named.
    IdentityKeepsPart,
    /// The room of an empty region is measured from the newest `Index`
    /// alone.
    RoomFromNewestIndex,
    /// Every operation on a source's identity fields (labels, origin,
    /// `complete`, heartbeat) stops naming its metadata part, as
    /// `SetIdentity` does.
    SourceOpsDropPart,
    /// An `Index` in the head region is written whatever the parts cost of
    /// the base's log.
    IgnorePartsBudget,
    /// A writer open counts no parts cost for the `Index` records already
    /// in the base's log.
    OpenForgetsPartsCost,
    /// A failed sync of a part, a cold region's header or a full sync
    /// leaves the writer in the head region, an owed marker unsynced.
    StayAfterFileSync,
    /// A cold region closed after a failed part, and a position a failed
    /// cold header holds, do not count toward the cap.
    ColdFailuresUncounted,
    /// After a part's failed write or sync the open cold region stays
    /// open, and the next part goes after the failed one.
    ColdStaysOpenAfterFailure,
    /// After a part's failed write or sync, the parts the same attempt
    /// wrote and synced before it are kept for the next `Index`.
    KeepAttemptPartsAfterFailure,
    /// A new part is taken whether or not it shortens the `Index`, and any
    /// non-empty metadata map moves.
    MoveWhateverTheSize,
    /// New parts take the source of the newest inline entry first.
    NewestSourceFirst,
    /// Metadata maps move smallest first.
    SmallestMetadataFirst,
    /// The metadata part's rewrite rule never drops it.
    NoMetadataRewrite,
    /// A writer open's `index_names` counts the regions parts lie in, not
    /// those of the entries live in them.
    IndexSeqsIgnorePartEntries,
    /// A part fits when its body, not its whole record, fits half a
    /// region.
    PartFitsBodyOnly,
    /// `Blobs` records synced for a `MoveBlobs` not yet committed do not
    /// keep their cold region (§R7.2: blobs the writer is still to name).
    UnnamedBlobsFree,
    /// A writer open gives a cold region the newest `Index` does not list
    /// its header block's end, even when the catalog names a blob past it.
    OpenColdEndAtHeader,
    /// A writer open's `high_seq` ignores the `seq`s the `MoveBlobs` in the
    /// base's log name.
    OpenForgetsMovedSeq,
    /// A successful `move_blobs` keeps counting a `Blobs` record none of
    /// whose blobs is read.
    MoveKeepsUnreadCopies,
    /// `carry_caller_rows` restates a row without checking its CRC.
    CarryTrustsRowCrc,
    /// A `MoveBlobs` whose commit fails leaves its cold region open.
    MoveCommitKeepsCold,
    /// A left head region is freed only at a writer open, never while the
    /// writer runs.
    HeadsWaitForOpen,
    /// A left head region is freed while an `Index` in the base's log
    /// names it (§R7.2, the `Index` hold).
    HeadIgnoresIndexHold,
    /// A punch queued for a region's earlier use is kept when the region
    /// is freed or its position reused (§R7.3).
    QueuedPunchSurvivesReuse,
    /// `move_blobs` writes its blobs before it checks that its commit fits.
    MoveWritesBeforeFitCheck,
    /// A victim whose cleaning is refused may be chosen again in the same
    /// pass (§R7.4).
    RefusedChosenAgain,
    /// A victim whose cleaning is refused is chosen again by every later
    /// pass, though nothing in it has changed.
    RefusedRetriedEveryPass,
    /// The loop's test counts a region that waits whole (§R7.4).
    TestCountsWaitingWhole,
    /// A region this handle has cleaned does not wait (§R7.4).
    CleanedDoesNotWait,
    /// A pass does not end when a write or sync of a cleaning fails.
    PassGoesOnAfterFailure,
    /// A region closed during a pass may be a candidate in it.
    CandidateClosedInPass,
    /// A cleaning's failures count toward the cap with the caller's, and
    /// can stop the writer.
    CleanFailuresShareCap,
    /// A pass starts whatever cleaning's failures in the last hour.
    CleanPastCapRuns,
    /// After a pass that ended on a failure on a full volume, the next
    /// commit starts a pass again.
    CleanOnFullVolume,
    /// A candidate's live bytes are compared with what is written in it
    /// only, not with its room (§R7.4).
    CandidateIgnoresRoom,
    /// A read of a cleaning that fails ends the pass, as a failed write
    /// does.
    UnreadEndsPass,
    /// A carry reads its rows before it checks that they fit a commit.
    CarryReadsBeforeFitCheck,
    /// A pass cleans while the next `Index` does not fit an empty region.
    CleanWhileIndexTooLarge,
    /// Step 4 makes one commit for each caller name and document.
    CarryOneCommitEach,
    /// A cleaning's carries are grouped into commits of any size.
    NoCarryLimit,
    /// A cleaning makes its next call though an earlier call's write after
    /// its synced commit (the sync marker) failed and left a change owed.
    FailedMarkerGoesOn,
    /// A cleaning's group of carries is limited by 4 MiB and half a region
    /// only, not by the room beside the newest `Index`.
    GroupIgnoresIndexRoom,
    /// A group of carries that is refused ends its step, and its
    /// operations are not tried one by one.
    RefusedGroupSkipsRest,
    /// A cleaning checks that a stream's or name's carry fits only as it
    /// reaches it, after the rows of those before it are read.
    FitCheckedWhileReading,
    /// A victim whose cleaning was refused is chosen again once its live
    /// count changes, under the same head region.
    RefusedRetriedOnCount,
    /// A victim whose cleaning was refused is not chosen again until its
    /// live count has changed as well as the head region.
    RefusedHeldUntilCountChanges,
    /// A step of a cleaning reads every operation of it before its first
    /// commit.
    GroupsBuiltFirst,
    /// A pass that ends on a failed growth that is not `ENOSPC` does not
    /// pause cleaning.
    GrowthFailureNoPause,
    /// After a pass that ended on a failure on a full volume, no pass runs
    /// again, whatever the head region.
    CleanPausedForGood,
    /// A victim whose read failed is never chosen again.
    UnreadForGood,
    /// A change a cleaning's call could not start, with nothing written,
    /// is left owed.
    StopLeavesChangeOwed,
    /// The frees at the end of a pass count their failures as the
    /// caller's.
    FinalFreesAreCallers,
    /// A dense copy's writer cleans.
    CopiesClean,
    /// A cleaning reads the records of each caller name's runs for that
    /// name alone, once to check it fits and once to carry it.
    CallerRowsReadPerName,
    /// A failed growth of the file for a region change does not count as
    /// the pass's failed growth.
    ChangeGrowthNotCounted,
    /// A failed growth of the file for a cold region does not count as the
    /// pass's failed growth.
    ColdGrowthNotCounted,
    /// A failed growth counts for every later pass, not only its own.
    GrowthFailedNeverReset,
    /// The check before a victim's first row is read leaves out its caller
    /// names.
    FitCheckSkipsNames,
    /// The check before a victim's first row is read leaves out its
    /// streams.
    FitCheckSkipsStreams,
    /// Step 3 splits a victim's blobs over calls by their entries only, not
    /// by 4 MiB or half a region of blobs.
    MoveChunkIgnoresBytes,
    /// Step 3 makes its next `MoveBlobs` though a change is owed.
    MoveIgnoresOwed,
    /// Step 5 writes parts though a change is owed.
    PartsIgnoreOwed,
    /// The single retries of a refused group go on though a change is owed.
    RetriesIgnoreOwed,
    /// A group of carries leaves no room beside the newest `Index` and a
    /// marker for framing and meta.
    NoCarrySlack,
}

#[cfg(any(test, feature = "test-support"))]
impl Mutation {
    /// The mutation `DENDRO_REGION_MUTATION` names (its variant's name), so
    /// a whole test run or simulation sweep can run under one.
    fn from_env() -> Mutation {
        let all = [
            Mutation::RetrySamePosition,
            Mutation::RetryTakesChecking,
            Mutation::FirstHeaderGrows,
            Mutation::IgnoreUnpunched,
            Mutation::StayAfterFailure,
            Mutation::IndexRetryWritesHeader,
            Mutation::NoCap,
            Mutation::OpenSamePosition,
            Mutation::PrevEndPastMarker,
            Mutation::TailFromLastRecord,
            Mutation::IndexSeqsIgnoreParts,
            Mutation::OpenKeepsCatalogOnly,
            Mutation::UnnamedPartsFree,
            Mutation::FreeDroppedPartAtOnce,
            Mutation::PartsNotSynced,
            Mutation::NoDeadBits,
            Mutation::OpenDropsParts,
            Mutation::NoDeadPrefix,
            Mutation::NoRewrite,
            Mutation::IdentityKeepsPart,
            Mutation::RoomFromNewestIndex,
            Mutation::SourceOpsDropPart,
            Mutation::IgnorePartsBudget,
            Mutation::OpenForgetsPartsCost,
            Mutation::StayAfterFileSync,
            Mutation::ColdFailuresUncounted,
            Mutation::ColdStaysOpenAfterFailure,
            Mutation::KeepAttemptPartsAfterFailure,
            Mutation::MoveWhateverTheSize,
            Mutation::NewestSourceFirst,
            Mutation::SmallestMetadataFirst,
            Mutation::NoMetadataRewrite,
            Mutation::IndexSeqsIgnorePartEntries,
            Mutation::PartFitsBodyOnly,
            Mutation::UnnamedBlobsFree,
            Mutation::OpenColdEndAtHeader,
            Mutation::OpenForgetsMovedSeq,
            Mutation::MoveKeepsUnreadCopies,
            Mutation::CarryTrustsRowCrc,
            Mutation::MoveCommitKeepsCold,
            Mutation::HeadsWaitForOpen,
            Mutation::HeadIgnoresIndexHold,
            Mutation::QueuedPunchSurvivesReuse,
            Mutation::MoveWritesBeforeFitCheck,
            Mutation::RefusedChosenAgain,
            Mutation::RefusedRetriedEveryPass,
            Mutation::TestCountsWaitingWhole,
            Mutation::CleanedDoesNotWait,
            Mutation::PassGoesOnAfterFailure,
            Mutation::CandidateClosedInPass,
            Mutation::CleanFailuresShareCap,
            Mutation::CleanPastCapRuns,
            Mutation::CleanOnFullVolume,
            Mutation::CandidateIgnoresRoom,
            Mutation::UnreadEndsPass,
            Mutation::CarryReadsBeforeFitCheck,
            Mutation::CleanWhileIndexTooLarge,
            Mutation::CarryOneCommitEach,
            Mutation::NoCarryLimit,
            Mutation::FailedMarkerGoesOn,
            Mutation::GroupIgnoresIndexRoom,
            Mutation::RefusedGroupSkipsRest,
            Mutation::FitCheckedWhileReading,
            Mutation::RefusedRetriedOnCount,
            Mutation::RefusedHeldUntilCountChanges,
            Mutation::GroupsBuiltFirst,
            Mutation::GrowthFailureNoPause,
            Mutation::CleanPausedForGood,
            Mutation::UnreadForGood,
            Mutation::StopLeavesChangeOwed,
            Mutation::FinalFreesAreCallers,
            Mutation::CopiesClean,
            Mutation::CallerRowsReadPerName,
            Mutation::ChangeGrowthNotCounted,
            Mutation::ColdGrowthNotCounted,
            Mutation::GrowthFailedNeverReset,
            Mutation::FitCheckSkipsNames,
            Mutation::FitCheckSkipsStreams,
            Mutation::MoveChunkIgnoresBytes,
            Mutation::MoveIgnoresOwed,
            Mutation::PartsIgnoreOwed,
            Mutation::RetriesIgnoreOwed,
            Mutation::NoCarrySlack,
        ];
        let Ok(name) = std::env::var("DENDRO_REGION_MUTATION") else {
            return Mutation::None;
        };
        all.into_iter()
            .find(|m| format!("{m:?}") == name)
            .unwrap_or_else(|| panic!("no region mutation {name}"))
    }
}

/// Where a change takes its position (§R6.3, the three rules).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// A first header: the lowest free region.
    LowestFree,
    /// A header retry or a writer open: the lowest free position, not
    /// held, whose header block is a tombstone or does not check.
    NotChecking,
}

/// The length of a commit record whose meta is `meta` bytes and whose
/// body is `body` bytes; `u64::MAX` when it cannot be framed.
pub(crate) fn commit_record_len(meta: u64, body: u64) -> u64 {
    u32::try_from(meta)
        .ok()
        .and_then(|meta| Layout::of(meta, body))
        .map_or(u64::MAX, |l| l.record_len)
}

/// The most bytes one live-row or caller-row operation of a dense copy
/// into a region file holds, each row counted as its blob and
/// [`ROW_META_BYTES`], unless one row is larger (§R9): an operation is not
/// split between commits, and a commit fits one region.
pub(crate) const ROW_OP_BYTES: usize = 256 << 10;

/// The bytes a row takes in its operation's meta, at most: a live row's
/// stream id, `ts`, `wall_offset` and blob reference (a caller row's `ts`
/// and blob reference are 24). Without them, rows with small or empty
/// blobs would make an operation of any length.
pub(crate) const ROW_META_BYTES: usize = 4 + 8 + 8 + 16;

/// The rows of a dense copy, grouped into the row operations that hold
/// them: into a region file, at most [`ROW_OP_BYTES`] each, counted as
/// [`ROW_OP_BYTES`] says, unless one row is larger; into a linear file,
/// all in one.
pub(crate) struct RowOps<R> {
    regions: bool,
    rows: Vec<R>,
    bytes: usize,
}

impl<R> RowOps<R> {
    pub(crate) fn new(regions: bool) -> Self {
        RowOps {
            regions,
            rows: Vec::new(),
            bytes: 0,
        }
    }

    /// Add a row of `len` blob bytes. Returns the operation's rows and
    /// their blob bytes when the row starts a new operation.
    pub(crate) fn add(&mut self, row: R, len: usize) -> Option<(Vec<R>, usize)> {
        let with_meta = self.bytes + len + (self.rows.len() + 1) * ROW_META_BYTES;
        let full = self.regions && !self.rows.is_empty() && with_meta > ROW_OP_BYTES;
        let out = full.then(|| self.take());
        self.rows.push(row);
        self.bytes += len;
        out
    }

    /// The last operation's rows and their blob bytes, if any.
    pub(crate) fn finish(mut self) -> Option<(Vec<R>, usize)> {
        (!self.rows.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> (Vec<R>, usize) {
        (
            std::mem::take(&mut self.rows),
            std::mem::take(&mut self.bytes),
        )
    }
}

/// The refusal of an `Index` of `len` bytes that does not fit an empty
/// region of `region_bytes` beside a marker (§R2.1, §R3.1).
fn index_too_large(len: u64, region_bytes: u64) -> Error {
    Error::Message(format!(
        "the Index of {len} bytes does not fit an empty region of {region_bytes} bytes \
         with what can move in parts moved (FORMAT-v6-regions §R3.1)"
    ))
}

/// The refusal of a commit of `len` bytes that does not fit a region of
/// `region_bytes` less an `Index` of `index` bytes; `which` says which
/// `Index` was measured (§R6.2).
fn commit_too_large(len: u64, region_bytes: u64, index: u64, which: &str) -> Error {
    Error::Message(format!(
        "a commit of {len} bytes does not fit a region of {region_bytes} bytes less {which} \
         of {index} bytes (FORMAT-v6-regions §R6.2)"
    ))
}

fn corrupt(what: &str, detail: impl Into<String>) -> Error {
    Error::Corrupt {
        what: what.to_string(),
        detail: detail.into(),
    }
}

impl Regions {
    fn start(&self, p: u32) -> u64 {
        region_start(p, self.region_bytes)
    }

    /// Drop every queued punch that touches position `p` (§R7.3): a punch
    /// is keyed by its byte range, not by the region's `seq`, so one queued
    /// for an earlier use of the position would punch the bytes of the
    /// next. A punch is never needed for correctness, so dropping it costs
    /// only the blocks it would have freed.
    fn cancel_punches(&mut self, p: u32) {
        if self.mutated(Mutation::QueuedPunchSurvivesReuse) {
            return;
        }
        let (lo, hi) = (self.start(p), self.start(p) + self.region_bytes);
        self.punches.retain(|&(a, b)| b <= lo || a >= hi);
    }

    fn head_in_use(&self) -> InUse {
        self.in_use[&self.head]
    }

    fn seed(&self) -> u32 {
        let h = self.head_in_use();
        seed_crc(h.seq, h.nonce)
    }

    /// The log address of a file offset in the head region.
    fn head_addr(&self, file: u64) -> u64 {
        addr(self.head_in_use().seq, file - self.start(self.head))
    }

    fn head_end(&self) -> u64 {
        self.start(self.head) + self.region_bytes
    }

    fn rebuild_space(&mut self) {
        self.space = Arc::new(Space::from_regions(
            self.region_bytes,
            self.file_uuid,
            self.in_use
                .iter()
                .map(|(&p, r)| (r.seq, p, r.nonce, r.role)),
        ));
    }

    /// The `Regions` section of an `Index` written in the head region at
    /// position `head`: a region change's `Index` passes its new head,
    /// so the region it leaves gets its `end` (§R3).
    fn regions_section(&self, head: u32) -> RegionsSection {
        let mut regions: Vec<RegionEntry> = self
            .in_use
            .iter()
            .map(|(&position, r)| RegionEntry {
                position,
                seq: r.seq,
                role: r.role,
                end: if position == head {
                    0
                } else {
                    // Every region in use but the head has its `end`: a
                    // left head region from its successor's header or an
                    // `Index`, a cold region from its header and parts,
                    // and one a writer open finds unlisted its header
                    // block's end, or the end of the last record the
                    // catalog names there when that is further (§R3).
                    let e = self.ends.get(&r.seq).copied();
                    debug_assert!(
                        e.is_some(),
                        "region seq {} at p{position} has no end",
                        r.seq
                    );
                    e.unwrap_or(0)
                },
            })
            .collect();
        regions.sort_by_key(|e| e.seq);
        RegionsSection {
            regions,
            high_seq: self.high_seq,
        }
    }

    /// Whether the change owed, if any, leaves the head region after a
    /// failed write or sync (`prev_abandoned`, §R2.2).
    fn leaving_abandoned(&self) -> bool {
        matches!(self.pending, Some(Pending::Leave { abandoned: true }))
    }

    /// Count a region left after a failure or a position held toward the
    /// cap (§R6.3, "The cap"); whether the writer must stop. A failure met
    /// while a cleaning pass runs goes to a count of its own, which never
    /// stops the writer (§R7.4): the caller's commits may all be
    /// succeeding. It counts for whichever runs when it happens, so a
    /// change that a cleaning's failure left owed and that the caller's
    /// next commit attempts counts that commit's failures as the caller's.
    fn count_failure(&mut self) -> bool {
        let cleaning = self.clean.running && !self.mutated(Mutation::CleanFailuresShareCap);
        let q = if cleaning {
            &mut self.clean_counted
        } else {
            &mut self.counted
        };
        window(q, monotonic_now());
        if cleaning {
            return false;
        }
        self.counted.len() > self.cap() && !self.mutated(Mutation::NoCap)
    }

    /// The cap's limit: max(2, a quarter of the regions in use).
    fn cap(&self) -> usize {
        (self.in_use.len() / 4).max(2)
    }

    /// Whether the failures cleaning passes met in the last hour are past
    /// the cap's limit: no pass starts then (§R7.4).
    pub(super) fn clean_failures_past_cap(&mut self) -> bool {
        let now = monotonic_now();
        if let Some(n) = now {
            prune(&mut self.clean_counted, n);
        }
        let q = if self.mutated(Mutation::CleanFailuresShareCap) {
            &self.counted
        } else {
            &self.clean_counted
        };
        q.len() > self.cap() && !self.mutated(Mutation::CleanPastCapRuns)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn mutated(&self, m: Mutation) -> bool {
        self.mutation == m
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn mutated(&self, _m: Mutation) -> bool {
        false
    }
}

#[cfg(not(any(test, feature = "test-support")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum Mutation {
    RetrySamePosition,
    RetryTakesChecking,
    FirstHeaderGrows,
    IgnoreUnpunched,
    StayAfterFailure,
    IndexRetryWritesHeader,
    NoCap,
    OpenSamePosition,
    PrevEndPastMarker,
    TailFromLastRecord,
    IndexSeqsIgnoreParts,
    OpenKeepsCatalogOnly,
    UnnamedPartsFree,
    FreeDroppedPartAtOnce,
    PartsNotSynced,
    NoDeadBits,
    OpenDropsParts,
    NoDeadPrefix,
    NoRewrite,
    IdentityKeepsPart,
    RoomFromNewestIndex,
    SourceOpsDropPart,
    IgnorePartsBudget,
    OpenForgetsPartsCost,
    StayAfterFileSync,
    ColdFailuresUncounted,
    ColdStaysOpenAfterFailure,
    KeepAttemptPartsAfterFailure,
    MoveWhateverTheSize,
    NewestSourceFirst,
    SmallestMetadataFirst,
    NoMetadataRewrite,
    IndexSeqsIgnorePartEntries,
    PartFitsBodyOnly,
    UnnamedBlobsFree,
    OpenColdEndAtHeader,
    OpenForgetsMovedSeq,
    MoveKeepsUnreadCopies,
    CarryTrustsRowCrc,
    MoveCommitKeepsCold,
    HeadsWaitForOpen,
    HeadIgnoresIndexHold,
    QueuedPunchSurvivesReuse,
    MoveWritesBeforeFitCheck,
    RefusedChosenAgain,
    RefusedRetriedEveryPass,
    TestCountsWaitingWhole,
    CleanedDoesNotWait,
    PassGoesOnAfterFailure,
    CandidateClosedInPass,
    CleanFailuresShareCap,
    CleanPastCapRuns,
    CleanOnFullVolume,
    CandidateIgnoresRoom,
    UnreadEndsPass,
    CarryReadsBeforeFitCheck,
    CleanWhileIndexTooLarge,
    CarryOneCommitEach,
    NoCarryLimit,
    FailedMarkerGoesOn,
    GroupIgnoresIndexRoom,
    RefusedGroupSkipsRest,
    FitCheckedWhileReading,
    RefusedRetriedOnCount,
    RefusedHeldUntilCountChanges,
    GroupsBuiltFirst,
    GrowthFailureNoPause,
    CleanPausedForGood,
    UnreadForGood,
    StopLeavesChangeOwed,
    FinalFreesAreCallers,
    CopiesClean,
    CallerRowsReadPerName,
    ChangeGrowthNotCounted,
    ColdGrowthNotCounted,
    GrowthFailedNeverReset,
    FitCheckSkipsNames,
    FitCheckSkipsStreams,
    MoveChunkIgnoresBytes,
    MoveIgnoresOwed,
    PartsIgnoreOwed,
    RetriesIgnoreOwed,
    NoCarrySlack,
}

/// A test's change to a file before a writer open reads its tail again.
#[cfg(test)]
pub(crate) type BeforeRewrite = Option<Box<dyn FnMut(&std::path::Path)>>;

#[cfg(test)]
thread_local! {
    /// Run by a writer open on this thread just before it reads the base's
    /// tail again (§R6.4 step 2), with the file's path: a test changes the
    /// file there as an evicted page would.
    pub(crate) static BEFORE_REWRITE: std::cell::RefCell<BeforeRewrite> =
        const { std::cell::RefCell::new(None) };
}

/// One line of the simulation's trace (`SIM_TRACE`).
fn trace(f: impl FnOnce() -> String) {
    #[cfg(any(test, feature = "test-support"))]
    crate::archive::v6::sim::sched::trace(|| format!("REGIONS {}", f()));
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = f;
}

/// What the writer did with a part, counted by the simulation.
#[derive(Debug, Clone, Copy)]
enum PartNote {
    Written,
    Rewritten,
    Died,
    ColdFreed,
}

fn note_part(n: PartNote) {
    #[cfg(any(test, feature = "test-support"))]
    {
        use crate::archive::v6::sim::sched::{self, PartEvent};
        sched::note_part(match n {
            PartNote::Written => PartEvent::Written,
            PartNote::Rewritten => PartEvent::Rewritten,
            PartNote::Died => PartEvent::Died,
            PartNote::ColdFreed => PartEvent::ColdFreed,
        });
    }
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = n;
}

/// A fresh nonce (§R2.2): random, chosen at every header write.
fn nonce() -> Result<u64> {
    Ok(u64::from_le_bytes(random_bytes::<8>()?))
}

/// Add a failure at `now` to the cap's count `q`, and drop those older
/// than the window.
fn window(q: &mut VecDeque<Option<Instant>>, now: Option<Instant>) {
    q.push_back(now);
    if let Some(n) = now {
        prune(q, n);
    }
}

/// Drop from the cap's count `q` the failures older than the window.
fn prune(q: &mut VecDeque<Option<Instant>>, now: Instant) {
    while q
        .front()
        .is_some_and(|t| t.is_some_and(|t| now.duration_since(t) > CAP_WINDOW))
    {
        q.pop_front();
    }
}

fn is_enospc(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::StorageFull
}

/// The space-accounting figures of a region file (§R7.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RegionStats {
    pub(crate) region_bytes: u64,
    pub(crate) regions_in_file: u64,
    pub(crate) regions_in_use: u64,
    pub(crate) live_bytes: u64,
    pub(crate) in_use_bytes: u64,
    pub(crate) regions_abandoned: u64,
    pub(crate) punch_failed: u64,
    pub(crate) held_positions: u64,
    pub(crate) cleanings: u64,
    pub(crate) bytes_cleaned: u64,
    pub(crate) regions_waiting: u64,
    pub(crate) regions_uncleanable: u64,
    pub(crate) regions_with_stream_records: u64,
}

impl LogWriter {
    fn rg(&self) -> &Regions {
        self.regions.as_deref().expect("a region file's writer")
    }

    fn rg_mut(&mut self) -> &mut Regions {
        self.regions.as_deref_mut().expect("a region file's writer")
    }

    /// The regions of a region file's writer, through which its catalog's
    /// log addresses are read.
    pub(crate) fn region_space(&self) -> Option<&Arc<Space>> {
        self.regions.as_deref().map(|r| &r.space)
    }

    /// The positions this handle holds (§R6.3).
    #[cfg(test)]
    pub(crate) fn held_positions(&self) -> Vec<u32> {
        self.rg().held.iter().copied().collect()
    }

    /// The head region's position and `seq`.
    #[cfg(test)]
    pub(crate) fn head_region(&self) -> (u32, u64) {
        let r = self.rg();
        (r.head, r.head_in_use().seq)
    }

    /// Owe a region change before the next record, as when the next record
    /// does not fit.
    #[cfg(test)]
    pub(crate) fn force_region_change(&mut self) {
        let r = self.rg_mut();
        if r.pending.is_none() {
            r.pending = Some(Pending::Leave { abandoned: false });
        }
    }

    /// Free the regions at `positions` as §R7.3 does (a tombstone, a full
    /// sync, a punch), without the full sync the writer's own frees make
    /// first. The catalog must name nothing in them.
    #[cfg(test)]
    pub(crate) fn free_for_test(&mut self, positions: &[u32]) {
        assert!(!positions.contains(&self.rg().head));
        self.free_positions(positions);
    }

    /// Take the region at `p` as free and unpunched without writing its
    /// header block: a free region whose tombstone failed, its old header
    /// still checking (§R7.3).
    #[cfg(test)]
    pub(crate) fn mark_free_unpunched_for_test(&mut self, p: u32) {
        let r = self.rg_mut();
        assert_ne!(p, r.head);
        r.in_use.remove(&p);
        r.free.insert(p, false);
        r.rebuild_space();
    }

    /// Act as after a write that failed with `ENOSPC` (§R7.6).
    #[cfg(test)]
    pub(crate) fn set_enospc(&mut self) {
        self.rg_mut().enospc = true;
    }

    /// The free positions, and whether each was punched.
    #[cfg(test)]
    pub(crate) fn free_positions_known(&self) -> Vec<(u32, bool)> {
        self.rg().free.iter().map(|(&p, &b)| (p, b)).collect()
    }

    /// Turn the sync marker after each commit on or off (§12.1): off, a
    /// commit leaves no record unsynced after it, and a failed sync then
    /// does not leave the head region (§R6.4).
    #[cfg(all(test, feature = "write"))]
    pub(crate) fn set_sync_markers_for_test(&mut self, on: bool) {
        self.sync_markers = on;
    }

    /// The file offset where the log ends.
    #[cfg(test)]
    pub(crate) fn end_file_for_test(&self) -> u64 {
        self.end_file()
    }

    /// The file offset where the last commit or `Index` whose sync
    /// returned ends.
    #[cfg(test)]
    pub(crate) fn synced_end_for_test(&self) -> u64 {
        self.rg().synced_end
    }

    /// The file offset up to which zeros are written ahead of the log.
    #[cfg(test)]
    pub(crate) fn zeros_to(&self) -> u64 {
        self.rg().zeros_to
    }

    /// The `Regions` section of the newest `Index`, as the file holds it.
    #[cfg(test)]
    pub(crate) fn newest_regions_section_for_test(&self) -> RegionsSection {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let end = addr(seq_of(self.newest_index), r.region_bytes);
        let f = read_framed(&m, self.newest_index, end)
            .expect("the newest Index reads")
            .expect("the newest Index checks");
        decode_index_in(&f.meta, Some(&r.space))
            .expect("the newest Index decodes")
            .regions
            .expect("a Regions section")
    }

    /// The head region's `seq` and the bytes left in it after the log's
    /// end.
    #[cfg(all(test, feature = "write"))]
    pub(crate) fn head_room_for_test(&self) -> (u64, u64) {
        (seq_of(self.end), self.rg().region_bytes - within(self.end))
    }

    /// The file offset where the last record counted live in region
    /// `seq` ends, if any: for a cold region, the last `Blobs` record the
    /// catalog names there.
    #[cfg(all(test, feature = "write"))]
    pub(crate) fn last_named_end_for_test(&self, seq: u64) -> Option<u64> {
        let r = self.rg();
        let e = r.live.last_end_in(seq)?;
        let (&p, _) = r.in_use.iter().find(|(_, u)| u.seq == seq)?;
        Some(r.start(p) + within(e))
    }

    /// Whether a cold region is kept for blobs still to name.
    #[cfg(all(test, feature = "write"))]
    pub(crate) fn holds_to_name_for_test(&self) -> bool {
        !self.rg().to_name.is_empty()
    }

    /// The live counters this handle kept (§R7.1).
    #[cfg(test)]
    pub(crate) fn region_live(&self) -> &Live {
        &self.rg().live
    }

    /// The live counters rebuilt from the catalog and the records in the
    /// file, to compare with [`region_live`](Self::region_live).
    #[cfg(test)]
    pub(crate) fn region_live_rebuilt(&self) -> Live {
        let frames = self
            .region_frames(&self.live_seqs())
            .expect("the regions read");
        let mut live = Live::of_catalog(&self.catalog, &frames);
        live.set_parts(self.part_records_rebuilt().expect("the parts read"));
        live
    }

    /// The simulation's checks of a region writer's state (§R7.1, §R3),
    /// with every read through the writer's own file: the live counters
    /// this handle kept against a rebuild from the catalog and the records
    /// in the file, and the `end` the newest `Index` records for each left
    /// head region against its successor's `prev_end` in the header
    /// vector. Returns the `seq` and `end` of each left head region the
    /// catalog names, as that `Index` records them, for the caller to
    /// compare across `Index`es; nothing for a linear file. A region the
    /// catalog does not name is left out: once its freeing fails and its
    /// successor's header is freed, nothing in the file gives its `end`,
    /// and no reader reads it. The caller makes the reads quiet, so
    /// that they take no scheduling point or fault.
    #[cfg(all(any(test, feature = "test-support"), feature = "write"))]
    pub(crate) fn region_check_for_sim(&self) -> std::result::Result<Vec<(u64, u64)>, String> {
        let Some(r) = self.regions.as_deref() else {
            return Ok(Vec::new());
        };
        let frames = self
            .region_frames(&self.live_seqs())
            .map_err(|e| format!("the regions do not read: {e}"))?;
        let mut rebuilt = Live::of_catalog(&self.catalog, &frames);
        rebuilt.set_parts(
            self.part_records_rebuilt()
                .map_err(|e| format!("the parts do not read: {e}"))?,
        );
        if r.live != rebuilt {
            // The first record whose (length, pins, kept) differ, if any.
            let first = r
                .live
                .records
                .iter()
                .map(|(&a, &v)| (a, Some(v), rebuilt.records.get(&a).copied()))
                .chain(
                    rebuilt
                        .records
                        .iter()
                        .filter(|(a, _)| !r.live.records.contains_key(a))
                        .map(|(&a, &v)| (a, None, Some(v))),
                )
                .find(|(_, k, b)| k != b);
            return Err(format!(
                "the live counters kept ({} bytes, by seq {:?}) differ from a rebuild \
                 from the catalog ({} bytes, by seq {:?}); first record (at, kept, \
                 rebuilt) as (length, pins, kept): {first:?}",
                r.live.total, r.live.by_seq, rebuilt.total, rebuilt.by_seq
            ));
        }
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let head_seq = seq_of(self.newest_index);
        let end = addr(head_seq, r.region_bytes);
        let f = read_framed(&m, self.newest_index, end)
            .map_err(|e| format!("the newest Index does not read: {e}"))?
            .ok_or("the newest Index does not check")?;
        let section = decode_index_in(&f.meta, Some(&r.space))
            .map_err(|e| format!("the newest Index does not decode: {e:?}"))?
            .regions
            .ok_or("the newest Index has no Regions section")?;
        let v = region::Vector::read(&self.media, r.region_bytes, &r.file_uuid)
            .map_err(|e| format!("the header vector does not read: {e}"))?
            .map_err(|e| format!("the header vector is not supported: {e:?}"))?;
        // §R7.4 and §R7.5: every cleaning pass ended on its own, not at the
        // cap on its victims, and the bound held at its end unless it
        // stopped on a failure.
        if let Some(e) = &r.clean.violation {
            return Err(e.clone());
        }
        let named = self.live_seqs();
        let mut out = Vec::new();
        for e in section.regions.iter().filter(|e| e.role == Role::Head) {
            if e.seq == head_seq {
                if e.end != 0 {
                    return Err(format!(
                        "the Regions section gives the head region seq {} the end {:#x}",
                        e.seq, e.end
                    ));
                }
                continue;
            }
            if named.contains(&e.seq) {
                out.push((e.seq, e.end));
            }
            for h in v.headers() {
                if let Some(p) = h.prev.filter(|p| p.seq == e.seq && p.end != e.end) {
                    return Err(format!(
                        "the Regions section gives left head region seq {} the end {:#x}; \
                         the header of seq {} gives prev_end {:#x}",
                        e.seq, e.end, h.seq, p.end
                    ));
                }
            }
        }
        Ok(out)
    }

    /// The §R7.7 figures of a region file's writer.
    pub(crate) fn region_stats(&self) -> Option<RegionStats> {
        let r = self.regions.as_deref()?;
        let len = self.media.len_now().unwrap_or(0);
        let (waiting, uncleanable, stream_records) = r.outside_bound(&self.catalog);
        let in_use_bytes = r
            .in_use
            .iter()
            .map(|(&p, u)| {
                if p == r.head {
                    self.end_file() - r.start(p)
                } else {
                    r.ends.get(&u.seq).map_or(HEADER_BLOCK, |e| e - r.start(p))
                }
            })
            .sum();
        Some(RegionStats {
            region_bytes: r.region_bytes,
            regions_in_file: u64::from(region::positions(len, r.region_bytes)),
            regions_in_use: r.in_use.len() as u64,
            live_bytes: r.live.total(),
            in_use_bytes,
            regions_abandoned: r.regions_abandoned,
            punch_failed: r.punch_failed,
            held_positions: r.held.len() as u64,
            cleanings: r.clean.cleanings,
            bytes_cleaned: r.clean.bytes_cleaned,
            regions_waiting: waiting,
            regions_uncleanable: uncleanable,
            regions_with_stream_records: stream_records,
        })
    }

    /// `space_stats().log_bytes`: where the log ends, as a file offset. On
    /// a region file, the end of the head region's log.
    pub(crate) fn log_end_file(&self) -> u64 {
        if self.regions.is_some() {
            self.end_file()
        } else {
            self.end
        }
    }

    /// `space_stats().block_size` on a region file: the filesystem block
    /// its punches round to (§R7.3).
    pub(crate) fn region_block_size(&self) -> u64 {
        self.media.block_size()
    }

    /// For a dense copy, which fills head regions in order (§R9): the
    /// longest commit record that the head region takes now, beside a
    /// marker. `None` for a linear file.
    pub(crate) fn region_room(&self) -> Option<u64> {
        let r = self.regions.as_deref()?;
        Some(if r.pending.is_some() || r.stopped.is_some() {
            0
        } else {
            r.head_end()
                .saturating_sub(self.end_file())
                .saturating_sub(MARKER_LEN)
        })
    }

    /// For a dense copy: the longest record of a commit whose first
    /// operation adds `meta` bytes of meta and `body` bytes of body (its
    /// [`op_lens`](crate::archive::v6::ops::op_lens)). When that operation
    /// alone fits the head region ([`region_room`](Self::region_room)),
    /// the head region's room. Else the writer changes region before the
    /// commit, and the room is an empty region's beside the change's
    /// `Index`: the `Index` of the catalog as it is now, as planned with
    /// its parts, plus [`INDEX_SLACK`], as
    /// [`region_commit`](Self::region_commit) measures it. The plan runs
    /// only then: once for each commit whose first operation does not fit
    /// the head region, and once more for each time that operation is
    /// halved. `None` for a linear file.
    pub(crate) fn region_batch_room(&self, meta: u64, body: u64) -> Option<u64> {
        let now = self.region_room()?;
        if commit_record_len(4 + meta, body) <= now {
            return Some(now);
        }
        let r = self.rg();
        let index = r.plan(&self.catalog).len.saturating_add(INDEX_SLACK);
        Some(
            (r.region_bytes - HEADER_BLOCK)
                .saturating_sub(index)
                .saturating_sub(MARKER_LEN)
                .max(now),
        )
    }

    /// The file offset of the end of the log.
    fn end_file(&self) -> u64 {
        let r = self.rg();
        r.start(r.head) + within(self.end)
    }

    // ---- create (§R6.1) ----

    /// The records of a new region file: the magic, the header with
    /// `region_bytes`, zeros to 4,096, region 0's header (`seq` 1, head)
    /// and its `Index`, as one image of `FIRST_REGION + HEADER_BLOCK +
    /// index` bytes.
    pub(super) fn first_region_records(
        region_bytes: u64,
    ) -> Result<(HeaderMeta, Catalog, Regions, Vec<u8>)> {
        if !region::valid_region_bytes(region_bytes) {
            return Err(Error::Message(format!(
                "region_bytes {region_bytes} is not a whole MiB from 4 MiB to 1 GiB"
            )));
        }
        let file_uuid: FileId = random_bytes()?;
        let header = HeaderMeta {
            format_version: crate::archive::v6::record::FORMAT_VERSION,
            file_uuid,
            rebased_from: None,
            lineage_uuid: random_bytes()?,
            generation: 0,
            created_wall_ns: super::now_ns(),
            created_by: format!("dendro {}", env!("CARGO_PKG_VERSION")),
            region_bytes: Some(region_bytes),
        };
        let catalog = Catalog::new(file_uuid);
        let mut image = crate::archive::v6::record::MAGIC.to_vec();
        image.extend(encode(Kind::Header as u8, 0, 0, &header.encode(), &[]));
        if image.len() as u64 > FIRST_REGION {
            return Err(Error::Message(
                "the header runs into the first region".into(),
            ));
        }
        image.resize(FIRST_REGION as usize, 0);
        let h = RegionHeader {
            seq: 1,
            nonce: nonce()?,
            position: 0,
            file_uuid,
            role: Role::Head,
            head_seq: 1,
            prev: Some(Prev {
                seq: 0,
                end: 0,
                abandoned: false,
                first_number: 1,
            }),
        };
        image.extend(h.encode_block());
        let mut rg = Regions {
            region_bytes,
            file_uuid,
            in_use: BTreeMap::from([(
                0,
                InUse {
                    seq: 1,
                    nonce: h.nonce,
                    role: Role::Head,
                },
            )]),
            ends: BTreeMap::new(),
            head: 0,
            index_file: FIRST_REGION + HEADER_BLOCK,
            zeros_to: 0,
            high_seq: 1,
            high_head_seq: 1,
            held: BTreeSet::new(),
            free: BTreeMap::new(),
            synced_end: 0,
            synced_number: 1,
            pending: None,
            deferred_frees: Vec::new(),
            space: Arc::new(Space::from_regions(region_bytes, file_uuid, [])),
            live: Live::default(),
            counted: VecDeque::new(),
            clean_counted: VecDeque::new(),
            stopped: None,
            enospc: false,
            punches: Vec::new(),
            last_index_len: 0,
            part_t: part_limits(region_bytes).0,
            part_max: part_limits(region_bytes).1,
            cold_cap: cold_cap(region_bytes),
            parts: Vec::new(),
            cold: None,
            to_name: BTreeSet::new(),
            log_parts: BTreeMap::new(),
            index_named: BTreeSet::new(),
            index_check_cost: 0,
            regions_abandoned: 0,
            punch_failed: 0,
            clean: cleaner::CleanState::new(),
            #[cfg(any(test, feature = "test-support"))]
            mutation: Mutation::from_env(),
        };
        rg.rebuild_space();
        let index = rg.encode_index(&catalog, 1, FIRST_REGION + HEADER_BLOCK);
        rg.synced_end = FIRST_REGION + HEADER_BLOCK + index.len() as u64;
        rg.zeros_to = rg.synced_end;
        rg.last_index_len = index.len() as u64;
        image.extend(index);
        Ok((header, catalog, rg, image))
    }

    /// The writer of a region file just created whose image `image` was
    /// written and synced.
    pub(super) fn fresh_regions(
        media: Media,
        path: &std::path::Path,
        faults: Faults,
        header: HeaderMeta,
        catalog: Catalog,
        rg: Regions,
        image_len: u64,
    ) -> LogWriter {
        let index_at = FIRST_REGION + HEADER_BLOCK;
        let mut w = Self::fresh(
            media,
            path,
            faults,
            header,
            catalog,
            index_at,
            image_len - index_at,
        );
        w.end = addr(1, image_len - FIRST_REGION);
        w.newest_index = addr(1, HEADER_BLOCK);
        w.index_ends_log = Some(w.end);
        w.regions = Some(Box::new(rg));
        w
    }

    // ---- records in the head region ----

    /// The `Index` record of `catalog` written at file offset `at` with
    /// `number`, in the head region, its `Regions` section as of now.
    fn encode_index_record(&self, number: u64, at: u64) -> Vec<u8> {
        self.rg().encode_index(&self.catalog, number, at)
    }

    /// Write `record` at the end of the head region's log, then the zeros
    /// ahead (§R7.5), then sync. Returns the error of the write or the
    /// sync; a failure of the zeros alone is not one.
    fn head_write(&mut self, record: &[u8], how: Durability) -> std::io::Result<()> {
        let at = self.end_file();
        debug_assert!(
            at + record.len() as u64 <= self.rg().head_end(),
            "a record of {} bytes at {at:#x} runs past the head region's end {:#x}",
            record.len(),
            self.rg().head_end()
        );
        self.media.write_at(&self.faults, record, at)?;
        self.zeros_ahead(at + record.len() as u64);
        self.media.sync(&self.faults, how)
    }

    /// §R7.5: when the log ends within [`ZEROS_AHEAD`] of the zeros written
    /// so far, write the next [`ZEROS_AHEAD`] of zeros, or the rest of the
    /// region, after `end`. A failure does not fail the record; the next
    /// record that needs them tries again.
    fn zeros_ahead(&mut self, end: u64) {
        let r = self.rg();
        let region_end = r.head_end();
        if r.zeros_to.saturating_sub(end) >= ZEROS_AHEAD || r.zeros_to >= region_end {
            return;
        }
        let from = r.zeros_to.max(end);
        let to = (from + ZEROS_AHEAD).min(region_end);
        if from >= to {
            return;
        }
        match self.media.write_zeros(&self.faults, from, to) {
            Ok(()) => self.rg_mut().zeros_to = to,
            Err(e) => {
                if is_enospc(&e) {
                    self.rg_mut().enospc = true;
                }
            }
        }
    }

    /// The writer leaves the head region after a failed write or sync in
    /// it (§R6.4): the next record changes region first, with
    /// `prev_abandoned` 1, also when a change was already owed for another
    /// reason and none of it is written yet.
    fn leave_after_failure(&mut self, e: &std::io::Error) {
        let r = self.rg_mut();
        if is_enospc(e) {
            r.enospc = true;
        }
        if r.mutated(Mutation::StayAfterFailure) {
            return;
        }
        let newly = match r.pending {
            None => true,
            Some(Pending::Leave { abandoned }) => !abandoned,
            Some(_) => false,
        };
        if newly {
            r.pending = Some(Pending::Leave { abandoned: true });
            r.regions_abandoned += 1;
            if r.count_failure() {
                r.stopped = Some(e.to_string());
            }
        }
        self.marker_due = false;
    }

    fn stopped_error(&self) -> Option<Error> {
        self.rg().stopped.as_ref().map(|e| {
            Error::Message(format!(
                "{}: the writer stopped after repeated failed writes (FORMAT-v6-regions \
                 §R6.3, the cap): {e}",
                self.path.display()
            ))
        })
    }

    /// Write the marker owed after the last commit (§R2.5): no sync. A
    /// failure leaves the region.
    fn region_write_marker(&mut self) -> Result<()> {
        let (meta, body) = encode_commit::<Vec<u8>>(&[]);
        let record = encode_seeded(
            Some(self.rg().seed()),
            Kind::Commit as u8,
            self.next_number,
            self.rg().index_file,
            &meta,
            &body,
        );
        let at = self.end_file();
        if let Err(e) = self.media.write_at(&self.faults, &record, at) {
            self.leave_after_failure(&e);
            return Err(io(&self.path, "append to")(e));
        }
        self.unsynced = true;
        self.end += record.len() as u64;
        self.next_number += 1;
        self.marker_due = false;
        Ok(())
    }

    /// One commit in a region file (§R6.2).
    pub(super) fn region_commit<B: AsRef<[u8]>>(&mut self, ops: &[Op<B>]) -> Result<()> {
        if let Some(e) = self.stopped_error() {
            return Err(e);
        }
        let space = Arc::clone(&self.rg().space);
        let (meta, body) = encode_commit_in(ops, Some(&space));
        check_meta(&meta)?;
        let decoded = decode_commit_in(&meta, body.len() as u64, Some(&space)).map_err(|e| {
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
        let len = layout.record_len;
        self.check_commit_room(len)?;
        // Checked before anything is written, so a refused operation writes
        // nothing; the offsets are taken again after any change.
        let checked =
            self.catalog
                .try_commit(self.end, self.end + layout.body_start, &decoded.ops)?;
        self.catalog.revert(checked);
        let fits = |w: &LogWriter| w.end_file() + len + MARKER_LEN <= w.rg().head_end();
        if self.rg().pending.is_none() && self.sync_markers && self.marker_due && fits(self) {
            // A failure leaves the region; the change below takes the
            // commit elsewhere.
            let _ = self.region_write_marker();
        }
        if self.rg().pending.is_some() || !fits(self) {
            self.region_change()?;
            // The change's `Index` is of the catalog as of now, and can be
            // larger than the one the check above measured.
            if !fits(self) {
                let index = self.rg().last_index_len;
                return Err(commit_too_large(
                    len,
                    self.rg().region_bytes,
                    index,
                    "the region change's Index",
                ));
            }
        }
        let how = if self
            .last_full_sync
            .is_none_or(|t| t.elapsed() >= DURABLE_INTERVAL)
        {
            Durability::Full
        } else {
            Durability::Commit
        };
        let applied =
            self.catalog
                .try_commit(self.end, self.end + layout.body_start, &decoded.ops)?;
        let record = encode_seeded(
            Some(self.rg().seed()),
            Kind::Commit as u8,
            self.next_number,
            self.rg().index_file,
            &meta,
            &body,
        );
        debug_assert_eq!(record.len() as u64, len);
        let at = self.end;
        let wrote = self.head_write(&record, how);
        trace(|| format!("commit at {at:#x} ({} ops): {wrote:?}", decoded.ops.len()));
        if let Err(e) = wrote {
            self.catalog.revert(applied);
            self.leave_after_failure(&e);
            return Err(io(&self.path, "append to")(e));
        }
        self.after_full_sync_if(how);
        self.live_on_commit(at, len, &applied, false);
        drop(applied);
        self.parts_on_commit(&decoded.ops);
        self.end += len;
        let end_file = self.end_file();
        let number = self.next_number;
        let r = self.rg_mut();
        r.synced_end = end_file;
        r.synced_number = number;
        self.next_number += 1;
        self.marker_due = !decoded.ops.is_empty();
        self.index_ends_log = None;
        if self.sync_markers && self.marker_due {
            let _ = self.region_write_marker();
        }
        // §R7.4: victims are cleaned after a commit's sync. The commit is
        // durable whatever the pass meets, so nothing of it fails the
        // commit.
        self.clean_pass();
        self.stats_if_due();
        Ok(())
    }

    /// Whether a commit record of `len` bytes can be written (§R6.2): it
    /// must fit an empty region beside the newest `Index`, or beside the
    /// next change's `Index` as planned with its parts. Writes nothing.
    pub(super) fn check_commit_room(&self, len: u64) -> Result<()> {
        let room_empty = |index_len: u64| {
            (self.rg().region_bytes - HEADER_BLOCK)
                .checked_sub(index_len)
                .is_some_and(|room| len + MARKER_LEN <= room)
        };
        // `last_index_len` is the length of the newest `Index` the writer
        // wrote or a writer open read. The next change's `Index` can be
        // shorter, with entries moved into parts (§R3.1), so a commit that
        // does not fit beside the newest one is measured against the next
        // change's as planned. When the head region holds only the `Index`
        // a change opened it with, the plan measures that `Index` again,
        // and this is the same test as the one after a change in
        // `region_commit`, so a retry there is refused here with no
        // further change.
        if !room_empty(self.rg().last_index_len) {
            let next = if self.rg().mutated(Mutation::RoomFromNewestIndex) {
                self.rg().last_index_len
            } else {
                self.rg()
                    .plan(&self.catalog)
                    .len
                    .saturating_add(INDEX_SLACK)
            };
            if !room_empty(next) {
                return Err(commit_too_large(
                    len,
                    self.rg().region_bytes,
                    next,
                    "the next Index, as planned with its parts,",
                ));
            }
        }
        Ok(())
    }

    fn live_on_commit(&mut self, at: u64, len: u64, applied: &Applied, keep: bool) {
        let mut changes = Vec::new();
        applied.pin_changes(at, &self.catalog, &mut changes);
        let r = self.regions.as_deref_mut().expect("a region file");
        r.live.on_commit(at, len, keep, &changes);
    }

    /// After a sync of `how` returned: a full sync makes the punches that
    /// wait for it safe (§R7.3).
    fn after_full_sync_if(&mut self, how: Durability) {
        if how == Durability::Full {
            self.last_full_sync = monotonic_now();
            self.unsynced = false;
            self.run_punches();
        } else {
            self.unsynced = true;
        }
    }

    fn run_punches(&mut self) {
        let punches = std::mem::take(&mut self.rg_mut().punches);
        if self.rg().enospc {
            return;
        }
        let block = self.media.block_size();
        for (lo, hi) in punches {
            let lo = lo.div_ceil(block) * block;
            let hi = hi / block * block;
            if hi <= lo {
                continue;
            }
            if self.media.punch(&self.faults, lo, hi - lo) != SpaceCall::Done {
                self.rg_mut().punch_failed += 1;
            }
        }
    }

    /// §7's full sync of the file. A failure is [`Self::file_sync_failed`].
    fn full_sync(&mut self) -> std::io::Result<()> {
        if let Err(e) = self.media.sync(&self.faults, Durability::Full) {
            self.file_sync_failed(&e);
            return Err(e);
        }
        self.after_full_sync_if(Durability::Full);
        Ok(())
    }

    /// A sync of the file failed, whatever it was for (a part, a cold
    /// region's header, the full sync before a free): it may have dropped
    /// any dirty page of the file, those of the head region included. When
    /// the head region holds bytes written since its last record whose
    /// sync returned (an owed marker), the writer leaves it, as after a
    /// failed sync of a record there (§R6.4): a record written after a
    /// dropped page would follow a hole in the log.
    fn file_sync_failed(&mut self, e: &std::io::Error) {
        if self.end_file() > self.rg().synced_end && !self.rg().mutated(Mutation::StayAfterFileSync)
        {
            self.leave_after_failure(e);
        }
    }

    // ---- region change (§R6.3) ----

    /// The `prev_*` of a change that has written nothing yet.
    fn fresh_prev(&self, abandoned: bool) -> Prev {
        let r = self.rg();
        let mut end = r.synced_end;
        if r.mutated(Mutation::PrevEndPastMarker) {
            end = self.end_file();
        }
        Prev {
            seq: r.head_in_use().seq,
            end,
            abandoned,
            first_number: r.synced_number + 1,
        }
    }

    /// The header block of position `p` as it reads now; `None` past the
    /// file's end.
    fn read_slot(&self, p: u32) -> Option<Slot> {
        let r = self.rg();
        match region::read_slot(&self.media, p, r.region_bytes, &r.file_uuid) {
            Ok(Ok(s)) => Some(s),
            // A role a later layout wrote is not taken.
            Ok(Err(_)) => Some(Slot::Header(RegionHeader {
                seq: u64::MAX,
                nonce: 0,
                position: p,
                file_uuid: r.file_uuid,
                role: Role::Head,
                head_seq: 0,
                prev: None,
            })),
            Err(_) => None,
        }
    }

    /// The position a change's header goes to (§R6.3, §R6.4 step 1).
    fn take_position(&self, rule: Rule) -> u32 {
        let r = self.rg();
        let len = self.media.len_now().unwrap_or(0);
        let growth = region::positions(len, r.region_bytes).max(
            r.in_use
                .keys()
                .chain(r.held.iter())
                .map(|&p| p + 1)
                .max()
                .unwrap_or(0),
        );
        let prefer_unpunched = r.enospc && !r.mutated(Mutation::IgnoreUnpunched);
        let allowed = |p: u32| -> bool {
            match rule {
                Rule::LowestFree => true,
                Rule::NotChecking => {
                    r.mutated(Mutation::RetryTakesChecking)
                        || self
                            .read_slot(p)
                            .is_some_and(|s| s.header().is_none_or(|h| !h.in_use()))
                }
            }
        };
        if rule == Rule::LowestFree && r.mutated(Mutation::FirstHeaderGrows) {
            return growth;
        }
        let candidates: Vec<(u32, bool)> = r
            .free
            .iter()
            .filter(|(p, _)| !r.held.contains(p) && !r.in_use.contains_key(p))
            .filter(|(p, _)| allowed(**p))
            .map(|(&p, &punched)| (p, punched))
            .collect();
        if prefer_unpunched {
            if let Some(&(p, _)) = candidates.iter().find(|c| !c.1) {
                return p;
            }
        }
        candidates.first().map_or(growth, |c| c.0)
    }

    /// Make the pending region change, or a fresh one when none is
    /// pending (§R6.3). On error the change stays pending, and the next
    /// record retries it.
    pub(super) fn region_change(&mut self) -> Result<()> {
        if let Some(e) = self.stopped_error() {
            return Err(e);
        }
        let pending = self.rg().pending.clone();
        let (prev, rule) = match pending {
            Some(Pending::Index {
                position,
                header,
                record,
            }) if !self.rg().mutated(Mutation::IndexRetryWritesHeader) => {
                return self.retry_index(position, header, record);
            }
            Some(Pending::Index {
                position, header, ..
            }) => {
                // The mutation: the position whose header synced is
                // held, and the change moves to another.
                let r = self.rg_mut();
                r.in_use.remove(&position);
                r.held.insert(position);
                r.rebuild_space();
                (header.prev.expect("a head header"), Rule::NotChecking)
            }
            Some(Pending::Header { prev, parts_done }) => {
                if !parts_done {
                    self.prepare_parts()?;
                }
                (prev, Rule::NotChecking)
            }
            Some(Pending::Leave { .. }) => {
                self.prepare_parts()?;
                // `prepare_parts` runs no full sync while a change is
                // owed (`free_unkept_cold` returns first), so on success
                // the flag is as it was. A failed sync whose error it
                // returns can set the flag, and the next attempt reads it
                // here.
                let abandoned = self.rg().leaving_abandoned();
                (self.fresh_prev(abandoned), Rule::LowestFree)
            }
            None => {
                if let Err(e) = self.prepare_parts() {
                    // The change is owed: the next record makes it. A
                    // failed sync may already have made it owed after a
                    // failure (`file_sync_failed`).
                    let r = self.rg_mut();
                    if r.pending.is_none() {
                        r.pending = Some(Pending::Leave { abandoned: false });
                    }
                    return Err(e);
                }
                // A full sync in `prepare_parts` that failed, though it
                // returned success, leaves the region after a failure.
                let abandoned = self.rg().leaving_abandoned();
                (self.fresh_prev(abandoned), Rule::LowestFree)
            }
        };
        let p = if rule == Rule::NotChecking && self.rg().mutated(Mutation::RetrySamePosition) {
            self.rg()
                .held
                .iter()
                .next_back()
                .copied()
                .unwrap_or_else(|| self.take_position(rule))
        } else {
            self.take_position(rule)
        };
        self.change_at(p, prev)
    }

    /// §R6.3 steps 2 and 3 at position `p`. The `Index` is encoded first:
    /// one that does not fit an empty region is refused before the header
    /// is written, so the refusal takes no position and changes nothing,
    /// and every later attempt is refused the same way.
    fn change_at(&mut self, p: u32, prev: Prev) -> Result<()> {
        let region_bytes = self.rg().region_bytes;
        let start = self.rg().start(p);
        let n = nonce()?;
        let h = {
            let r = self.rg();
            let seq = r.high_seq + 1;
            RegionHeader {
                seq,
                nonce: n,
                position: p,
                file_uuid: r.file_uuid,
                role: Role::Head,
                head_seq: seq,
                prev: Some(prev),
            }
        };
        // The new region as it is once its header synced, for the `Index`'s
        // references and its `Regions` section; taken back if the header
        // is not written.
        let old_end = {
            let r = self.rg_mut();
            r.high_seq = h.seq;
            r.in_use.insert(
                p,
                InUse {
                    seq: h.seq,
                    nonce: h.nonce,
                    role: Role::Head,
                },
            );
            let old_end = r.ends.insert(prev.seq, prev.end);
            r.rebuild_space();
            old_end
        };
        let index_at = start + HEADER_BLOCK;
        let record = {
            let seed = seed_crc(h.seq, h.nonce);
            let meta = self
                .rg()
                .encode_index_meta(&self.catalog, addr(h.seq, HEADER_BLOCK), p);
            encode_seeded(
                Some(seed),
                Kind::Index as u8,
                prev.first_number,
                index_at,
                &meta,
                &[],
            )
        };
        let undo = |w: &mut LogWriter, keep_seq: bool| {
            let r = w.rg_mut();
            r.in_use.remove(&p);
            match old_end {
                Some(e) => r.ends.insert(prev.seq, e),
                None => r.ends.remove(&prev.seq),
            };
            if !keep_seq {
                r.high_seq = h.seq - 1;
            }
            r.rebuild_space();
        };
        if record.len() as u64 + MARKER_LEN > region_bytes - HEADER_BLOCK {
            // Even with every entry and metadata map that can move in
            // parts, the `Index` does not fit an empty region (§R2.1): what
            // does not move (§R3.1) is too large. `prepare_parts` refuses
            // such an `Index` as planned, before any part is written; this
            // measures the record itself, and the header is not written.
            // The change stays as it was.
            undo(self, false);
            let r = self.rg_mut();
            if r.pending.is_none() {
                r.pending = Some(Pending::Leave {
                    abandoned: prev.abandoned,
                });
            }
            return Err(index_too_large(record.len() as u64, region_bytes));
        }
        // Growth: the file's length holds the region whole before its
        // header is written, so a reader's vector holds the position.
        let len = match self.media.len_now() {
            Ok(l) => l,
            Err(e) => {
                undo(self, false);
                return Err(io(&self.path, "stat")(e));
            }
        };
        if len < start + region_bytes {
            if let Err(e) = self.media.grow_to(&self.faults, start + region_bytes) {
                undo(self, false);
                if !self.rg().mutated(Mutation::ChangeGrowthNotCounted) {
                    self.rg_mut().clean.growth_failed = true;
                }
                if is_enospc(&e) {
                    self.rg_mut().enospc = true;
                }
                // Nothing of the change is written; it is retried as it
                // was.
                let r = self.rg_mut();
                if r.pending.is_none() {
                    r.pending = Some(Pending::Leave {
                        abandoned: prev.abandoned,
                    });
                }
                return Err(io(&self.path, "extend")(e));
            }
        }
        self.rg_mut().high_head_seq = h.seq;
        self.rg_mut().free.remove(&p);
        self.rg_mut().cancel_punches(p);
        let written = self
            .media
            .write_at(&self.faults, &h.encode_block(), start)
            .and_then(|()| self.media.sync(&self.faults, Durability::Commit));
        trace(|| format!("header p{p} seq {} prev {prev:?}: {written:?}", h.seq));
        if let Err(e) = written {
            // §R6.3: the position is held until the change completes, and
            // the retry goes elsewhere. The seq stays issued.
            undo(self, true);
            let r = self.rg_mut();
            if is_enospc(&e) {
                r.enospc = true;
            }
            r.held.insert(p);
            r.pending = Some(Pending::Header {
                prev,
                parts_done: true,
            });
            if r.count_failure() {
                r.stopped = Some(e.to_string());
            }
            return Err(io(&self.path, "write a region header in")(e));
        }
        // The new region is in use from its header's sync: its `Index`
        // resolves through it.
        self.write_change_index(p, h, record)
    }

    /// §R6.3 step 3, or its retry: write the change's `Index` and sync.
    fn write_change_index(&mut self, p: u32, h: RegionHeader, record: Vec<u8>) -> Result<()> {
        // The change in progress's `Index` holds what it names, whether its
        // write and sync return or not (§R7.2).
        if let Some(r) = self.regions.as_deref_mut() {
            r.note_index(&self.catalog);
        }
        let index_at = self.rg().start(p) + HEADER_BLOCK;
        let end = index_at + record.len() as u64;
        let mut zeros_to = end;
        let written = self
            .media
            .write_at(&self.faults, &record, index_at)
            .and_then(|()| {
                // Zeros ahead in the new region (§R7.5), before the sync. A
                // failure does not fail the change, as in `zeros_ahead`: the
                // zeros start at the `Index`'s end, and the first commit that
                // needs them writes them again.
                let r = self.rg();
                let to = (end + ZEROS_AHEAD).min(r.start(p) + r.region_bytes);
                match self.media.write_zeros(&self.faults, end, to) {
                    Ok(()) => zeros_to = to,
                    Err(e) if is_enospc(&e) => self.rg_mut().enospc = true,
                    Err(_) => {}
                }
                self.media.sync(&self.faults, Durability::Commit)
            });
        trace(|| format!("index p{p} seq {}: {written:?}", h.seq));
        if let Err(e) = written {
            let r = self.rg_mut();
            if is_enospc(&e) {
                r.enospc = true;
            }
            r.pending = Some(Pending::Index {
                position: p,
                header: h,
                record,
            });
            return Err(io(&self.path, "write a region's Index in")(e));
        }
        self.complete_change(p, h, record.len() as u64, zeros_to);
        Ok(())
    }

    fn retry_index(&mut self, p: u32, h: RegionHeader, record: Vec<u8>) -> Result<()> {
        self.write_change_index(p, h, record)
    }

    /// The change's `Index` sync returned: the new region is the base
    /// (§R6.3 step 3); then step 4's punch of the left region, and the
    /// frees of the positions the change held.
    fn complete_change(&mut self, p: u32, h: RegionHeader, index_len: u64, zeros_to: u64) {
        let prev = h.prev.expect("a head header");
        let old = self.rg().head;
        let index_at = self.rg().start(p) + HEADER_BLOCK;
        let region_end_old = self.rg().start(old) + self.rg().region_bytes;
        {
            let r = self.rg_mut();
            r.head = p;
            r.index_file = index_at;
            r.zeros_to = zeros_to;
            r.synced_end = index_at + index_len;
            r.synced_number = prev.first_number;
            r.pending = None;
            r.last_index_len = index_len;
            // Step 4: the zeros ahead of the left region's log and its
            // unused tail, after the next full sync. The left region may be
            // the base that a writer open's change completes from, at
            // another position than the old head.
            if old != p && r.in_use.get(&old).is_some_and(|u| u.seq == prev.seq) {
                r.punches.push((prev.end, region_end_old));
            }
        }
        self.end = addr(h.seq, HEADER_BLOCK + index_len);
        self.newest_index = addr(h.seq, HEADER_BLOCK);
        self.next_number = prev.first_number + 1;
        self.marker_due = false;
        self.index_ends_log = Some(self.end);
        self.closed_at_open = None;
        if let Some(r) = self.regions.as_deref_mut() {
            r.reset_index_hold(&self.catalog);
        }
        self.free_held();
        self.free_unkept_cold();
    }

    /// Free every position the completed change held, and the regions a
    /// writer open deferred (§R6.3, "Held positions"; §R6.4): a tombstone
    /// for each, a full sync, then a punch of all but its first block
    /// (§R7.3).
    ///
    /// No full sync runs before the tombstones, as one does in
    /// `free_unkept_cold`. The one caller, [`Self::complete_change`], runs
    /// after the sync of the change's `Index` returned
    /// ([`Self::write_change_index`], `Durability::Commit`: `F_BARRIERFSYNC`
    /// on macOS, the same call as a full sync elsewhere). That sync orders
    /// the commits that made these regions free before every write issued
    /// after it, whichever handle wrote them: each one's own sync returned,
    /// or the writer open wrote it again and synced it (`rewrite_tail`).
    /// (Not on a macOS filesystem that refuses both sync calls, FORMAT-v6
    /// §7.) So no tombstone here reaches the disk before them, which is
    /// what §R7.2 and §R7.3 ask of §7's full sync. The full sync
    /// in [`Self::free_positions`] then comes before any punch.
    fn free_held(&mut self) {
        let mut to_free: Vec<u32> = std::mem::take(&mut self.rg_mut().held)
            .into_iter()
            .collect();
        let deferred = std::mem::take(&mut self.rg_mut().deferred_frees);
        let r = self.rg();
        to_free.extend(
            deferred
                .into_iter()
                .filter(|&(p, seq)| p != r.head && r.in_use.get(&p).is_some_and(|u| u.seq == seq))
                .map(|(p, _)| p),
        );
        to_free.sort_unstable();
        to_free.dedup();
        if to_free.is_empty() {
            return;
        }
        self.free_positions(&to_free);
    }

    /// Free `positions` (§R7.3): a tombstone over each header block, one
    /// full sync, then a punch of each region's rest. A region whose
    /// tombstone's write or sync failed is free and not punched.
    fn free_positions(&mut self, positions: &[u32]) {
        trace(|| {
            format!(
                "free {positions:?}; in use {:?}; named {:?}",
                self.rg().in_use,
                self.live_seqs()
            )
        });
        let mut written = Vec::new();
        for &p in positions {
            if p == self.rg().head {
                debug_assert!(false, "the head region is never freed");
                continue;
            }
            let Ok(n) = nonce() else { continue };
            let r = self.rg_mut();
            r.high_seq += 1;
            let t = RegionHeader {
                seq: r.high_seq,
                nonce: n,
                position: p,
                file_uuid: r.file_uuid,
                role: Role::Tombstone,
                head_seq: r.high_head_seq,
                prev: None,
            };
            if r.in_use.remove(&p).is_some_and(|u| u.role == Role::Cold) {
                note_part(PartNote::ColdFreed);
            }
            r.held.remove(&p);
            r.free.insert(p, false);
            // A punch queued for the region's use (its tail, after the
            // writer left it) goes: the free's own punch covers it when
            // the tombstone's sync returns, and when it does not, the
            // region is not punched at all, and the position may be
            // reused before the next full sync would run it.
            r.cancel_punches(p);
            let start = r.start(p);
            match self.media.write_at(&self.faults, &t.encode_block(), start) {
                Ok(()) => written.push(p),
                Err(e) => {
                    if is_enospc(&e) {
                        self.rg_mut().enospc = true;
                    }
                }
            }
        }
        self.rg_mut().rebuild_space();
        if written.is_empty() {
            return;
        }
        let rb = self.rg().region_bytes;
        let starts: Vec<u64> = written.iter().map(|&p| self.rg().start(p)).collect();
        for s in &starts {
            self.rg_mut().punches.push((s + HEADER_BLOCK, s + rb));
        }
        if self.full_sync().is_ok() {
            for p in written {
                if !self.rg().enospc {
                    self.rg_mut().free.insert(p, true);
                }
            }
        } else {
            // The punch waits for a sync that returns.
            let r = self.rg_mut();
            r.punches
                .retain(|(lo, _)| !starts.iter().any(|s| s + HEADER_BLOCK == *lo));
        }
    }

    // ---- sync and close ----

    /// [`LogWriter::sync_if_due`] in a region file. It does not check
    /// whether the writer stopped at the cap (§R6.3), as
    /// [`Self::region_commit`], [`Self::region_write_index`] and
    /// [`Self::region_change`] do: a stopped writer can still write an
    /// owed marker here when no change is owed, run a full sync, and issue
    /// the tail punches queued before it stopped.
    pub(super) fn region_sync_if_due(&mut self) -> Result<()> {
        if self.sync_markers && self.marker_due && self.rg().pending.is_none() {
            let _ = self.region_write_marker();
        }
        if self.unsynced
            && self
                .last_full_sync
                .is_none_or(|t| t.elapsed() >= DURABLE_INTERVAL)
        {
            if let Err(e) = self.full_sync() {
                // A failed sync may have dropped pages of the head region:
                // leave it (§R6.4).
                self.leave_after_failure(&e);
                return Err(io(&self.path, "sync")(e));
            }
        }
        self.stats_if_due();
        Ok(())
    }

    /// [`LogWriter::settle`] in a region file: a change owed after a
    /// failure is made now, so an empty commit does not report success
    /// while the failed record could still be in the log.
    pub(super) fn region_settle(&mut self) -> Result<()> {
        if self.rg().pending.is_some() {
            return self.region_change();
        }
        Ok(())
    }

    /// An `Index` inside the head region (§R4), on request. When a change
    /// is owed, the change is made instead, and its `Index` is the one
    /// written. A writer stopped at the cap (§R6.3) returns its error and
    /// writes nothing, as a commit does.
    pub(super) fn region_write_index(&mut self) -> Result<()> {
        if let Some(e) = self.stopped_error() {
            return Err(e);
        }
        self.write_index_in_region()
    }

    /// [`Self::region_write_index`] without the stopped check, for a close
    /// (§R6.5): a stopped writer's close writes its `Index` and `Closed`
    /// as it did before the cap stopped it, unless a change is owed, which
    /// returns the stopped error.
    fn write_index_in_region(&mut self) -> Result<()> {
        if self.rg().pending.is_some() {
            return self.region_change();
        }
        self.prepare_parts()?;
        if self.rg().pending.is_some() {
            // A full sync in `prepare_parts` (before freeing a closed cold
            // region) failed and the writer leaves the head region (§R6.4):
            // the `Index` goes after the change's header instead.
            return self.region_change();
        }
        if self.parts_cost_over() {
            // One more `Index` here would take the parts cost of the base's
            // log past the writer's share of a reader's limit: the change's
            // `Index` starts a log of its own (§R3.1, "The writer").
            return self.region_change();
        }
        let number = self.next_number;
        let at = self.end_file();
        // Measured with the owed marker before it.
        let marker = if self.sync_markers && self.marker_due {
            MARKER_LEN
        } else {
            0
        };
        let record = self.encode_index_record(number + u64::from(marker > 0), at + marker);
        if at + marker + record.len() as u64 + MARKER_LEN > self.rg().head_end() {
            return self.region_change();
        }
        if marker > 0 && self.region_write_marker().is_err() {
            return self.region_change();
        }
        debug_assert_eq!(self.end_file(), at + marker);
        let at = self.end_file();
        // In the base's log from its write, whether it returns or not
        // (§R7.2).
        if let Some(r) = self.regions.as_deref_mut() {
            r.note_index(&self.catalog);
        }
        if let Err(e) = self.head_write(&record, Durability::Commit) {
            self.leave_after_failure(&e);
            return Err(io(&self.path, "append to")(e));
        }
        let len = record.len() as u64;
        self.newest_index = self.end;
        self.end += len;
        self.next_number += 1;
        let r = self.rg_mut();
        r.index_file = at;
        r.synced_end = at + len;
        r.synced_number = number + u64::from(marker > 0);
        r.last_index_len = len;
        self.index_ends_log = Some(self.end);
        Ok(())
    }

    /// Whether an `Index` naming the writer's parts, written in the head
    /// region now, would take the parts cost of the base's log
    /// ([`Regions::parts_cost_with`]) past half the limit a reader sets
    /// from the file's length ([`log::search_budget`]). The file only
    /// grows while the writer holds it, so the limit an open sets later is
    /// no lower.
    fn parts_cost_over(&self) -> bool {
        let r = self.rg();
        if r.mutated(Mutation::IgnorePartsBudget) {
            return false;
        }
        let len = self.media.len_now().unwrap_or(0);
        r.parts_cost_with(&r.parts) > log::search_budget(len) / PARTS_COST_SHARE
    }

    /// A clean close (§R6.5): the owed marker, an `Index` and `Closed` in
    /// the head region, changing region first if they do not fit, then
    /// §7's full sync, then a punch of the zeros ahead of the log.
    pub(super) fn region_close(&mut self) -> Result<()> {
        if self.rg().pending.is_some() {
            // §R6.4: nothing more is written in a region the writer owes
            // leaving; `Closed` goes after the change's `Index`.
            self.region_change()?;
        }
        if self.closed_at_open != Some(self.end) {
            if self.index_ends_log != Some(self.end) {
                self.write_index_in_region()?;
            }
            let finished = self.catalog.sources.values().all(|s| s.complete);
            let meta = encode_closed(finished);
            let probe = encode(Kind::Closed as u8, 0, 0, &meta, &[]);
            if self.end_file() + probe.len() as u64 > self.rg().head_end() {
                self.region_change()?;
            }
            let record = encode_seeded(
                Some(self.rg().seed()),
                Kind::Closed as u8,
                self.next_number,
                self.rg().index_file,
                &meta,
                &[],
            );
            if let Err(e) = self.head_write(&record, Durability::Full) {
                self.leave_after_failure(&e);
                return Err(io(&self.path, "append to")(e));
            }
            self.end += record.len() as u64;
            self.next_number += 1;
        } else {
            self.full_sync().map_err(io(&self.path, "sync"))?;
        }
        self.after_full_sync_if(Durability::Full);
        // The zeros ahead of the log (§R7.5), after the sync.
        let lo = self.end_file();
        let hi = self.rg().head_end();
        self.rg_mut().punches.push((lo, hi));
        self.run_punches();
        Ok(())
    }

    // ---- writer open (§R6.4) ----

    /// The seqs of the regions the catalog names an item in.
    fn live_seqs(&self) -> BTreeSet<u64> {
        catalog_seqs(&self.catalog)
    }

    /// The records of the regions `seqs`, by log address, read forward from
    /// each region's first record, stepping over a lost marker (§R2.4). A
    /// read that fails is an error, so a caller never takes a log cut short
    /// by an I/O error for the whole log.
    fn region_frames(&self, seqs: &BTreeSet<u64>) -> std::io::Result<BTreeMap<u64, u64>> {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let mut out = BTreeMap::new();
        for &seq in seqs {
            let end = addr(seq, r.region_bytes);
            let mut at = addr(seq, HEADER_BLOCK);
            let mut skipped = false;
            while at < end {
                match read_framed(&m, at, end) {
                    Ok(Some(f)) => {
                        out.insert(f.offset, f.end() - f.offset);
                        at = f.end();
                        skipped = false;
                    }
                    Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => return Err(e),
                    _ if !skipped => {
                        at += MARKER_LEN;
                        skipped = true;
                    }
                    _ => break,
                }
            }
        }
        Ok(out)
    }

    /// Zero the header block of a last position the file holds only in
    /// part, and sync (§R6.4, "A position held in part"). A growth whose
    /// length change was lost while its header block landed leaves such a
    /// block: the header vector does not hold it, so its `seq` is not
    /// counted, and a later growth whose header is lost would show it
    /// again beside a header that reissued its `seq`. The zeros are
    /// written whatever the block reads: after an earlier open's failed
    /// sync of them, the page cache can read zeros while the disk holds
    /// the header. A failed write or sync fails the open.
    fn clear_partial_header(&mut self, region_bytes: u64) -> std::io::Result<()> {
        let len = self.media.len_now()?;
        let start = region_start(region::positions(len, region_bytes), region_bytes);
        if len <= start {
            return Ok(());
        }
        let n = (len - start).min(HEADER_BLOCK) as usize;
        trace(|| format!("open: zero the partly held header block at {start}, {n} bytes"));
        self.media.write_at(&self.faults, &vec![0u8; n], start)?;
        self.media.sync(&self.faults, Durability::Full)
    }

    /// Open a region file for writing once its lock is held (§R6.4).
    pub(super) fn adopt_regions(
        media: Media,
        path: &std::path::Path,
        faults: Faults,
        opened: Opened,
    ) -> Result<LogWriter> {
        let what = path.display().to_string();
        // A create killed between its rename and its directory sync leaves
        // a file whose name a power loss can remove (FORMAT-v6 §9). Sync
        // the directory before this writer reports any commit durable.
        // Windows does not sync directories (§7).
        #[cfg(unix)]
        sys::sync_dir(path, &faults).map_err(io(path, "sync the directory of"))?;
        let o_regions = opened.regions.clone().expect("a region file");
        let region_bytes = opened.header.region_bytes.expect("a region file");
        let file_uuid = opened.header.file_uuid;
        let last_kind = opened.last_kind;
        let last_number = opened.last_number;
        let mut w = Self::from_opened(media, path, faults, opened);
        // §R6.4: a header at a position the file holds only in part is
        // zeroed and synced before this writer issues any `seq`.
        w.clear_partial_header(region_bytes)
            .map_err(io(path, "clear the partly held region of"))?;
        let v = &o_regions.vector;
        // §R8.3: the next `seq` is one more than the highest in the vector,
        // tombstones included, and the newest `Index`'s `high_seq`.
        let mut high_seq = v.headers().map(|h| h.seq).max().unwrap_or(0);
        let high_head_seq = v.headers().map(|h| h.head_seq).max().unwrap_or(0);
        // The newest `Index`'s `end` of each left head region: its
        // successor's `prev_end`, kept when the successor has since been
        // freed and its header no longer says it (§R3).
        // The newest `Index` is read again here for its `Regions` section,
        // and a failure fails the open: without the section, the open
        // would lose the `end` of each left head region whose successor
        // has been freed, and the section's `high_seq`.
        let (section_ends, last_index_len, newest) = {
            let m = Mapped {
                inner: &w.media,
                space: &o_regions.space,
                check_headers: false,
            };
            let f = read_framed(&m, w.newest_index, w.newest_index + region_bytes)
                .map_err(io(path, "read the newest Index of"))?
                .ok_or_else(|| corrupt(&what, "the newest Index does not check"))?;
            let newest = decode_index_in(&f.meta, Some(&o_regions.space))
                .map_err(|e| corrupt(&what, format!("the newest Index: {e:?}")))?;
            let s = newest
                .regions
                .clone()
                .ok_or_else(|| corrupt(&what, "the newest Index has no Regions section"))?;
            high_seq = high_seq.max(s.high_seq);
            // The `end` of each left head region, and of each cold region
            // as of the newest `Index`.
            let ends: Vec<(u64, u64)> = s
                .regions
                .iter()
                .filter(|e| e.role != Role::Tombstone && e.end != 0)
                .map(|e| (e.seq, e.end))
                .collect();
            // The record's length: §R6.2's refusal of a commit larger than
            // an empty region less it.
            (ends, f.layout.record_len, newest)
        };
        let base = o_regions.base;
        trace(|| {
            format!(
                "open: base {base:?} in progress {:?} vector {:?}",
                o_regions.in_progress, o_regions.vector
            )
        });
        let mut in_use = BTreeMap::new();
        let mut ends = BTreeMap::new();
        for h in v.headers() {
            if h.in_use() {
                in_use.insert(
                    h.position,
                    InUse {
                        seq: h.seq,
                        nonce: h.nonce,
                        role: h.role,
                    },
                );
            }
            if let Some(p) = h.prev {
                if p.seq != 0 {
                    ends.entry(p.seq).or_insert(p.end);
                }
            }
        }
        for (seq, end) in section_ends {
            ends.entry(seq).or_insert(end);
        }
        // A region in use that the newest `Index` does not list and no
        // later header names: a cold region opened after that `Index` (an
        // attempt whose `Index` failed or was lost), or one whose header's
        // own sync failed before it (a held position, which no `Index`
        // lists), the head header of an earlier failed attempt of a
        // change, in progress or completed before its position was freed,
        // or a region freed before that `Index` whose tombstone did not
        // last, its successor's gone. Its `end` is its header block's end, whatever
        // records read there (§R3): they may be pages a failed sync
        // dropped, still in the page cache (§R6.4). The next `Index` lists
        // it until it is freed.
        {
            let skip = o_regions.in_progress.map(|h| h.position);
            for (&p, u) in &in_use {
                if p == o_regions.base.position || Some(p) == skip || ends.contains_key(&u.seq) {
                    continue;
                }
                trace(|| format!("open: region p{p} seq {} unlisted", u.seq));
                ends.insert(u.seq, region_start(p, region_bytes) + HEADER_BLOCK);
            }
        }
        let mut rg = Regions {
            region_bytes,
            file_uuid,
            in_use,
            ends,
            head: base.position,
            index_file: 0,
            zeros_to: 0,
            high_seq,
            high_head_seq,
            held: BTreeSet::new(),
            free: BTreeMap::new(),
            synced_end: 0,
            synced_number: 0,
            pending: None,
            deferred_frees: Vec::new(),
            space: Arc::clone(&o_regions.space),
            live: Live::default(),
            counted: VecDeque::new(),
            clean_counted: VecDeque::new(),
            stopped: None,
            enospc: false,
            punches: Vec::new(),
            last_index_len,
            part_t: part_limits(region_bytes).0,
            part_max: part_limits(region_bytes).1,
            cold_cap: cold_cap(region_bytes),
            parts: Vec::new(),
            cold: None,
            to_name: BTreeSet::new(),
            log_parts: BTreeMap::new(),
            index_named: BTreeSet::new(),
            index_check_cost: 0,
            regions_abandoned: 0,
            punch_failed: 0,
            clean: cleaner::CleanState::new(),
            #[cfg(any(test, feature = "test-support"))]
            mutation: Mutation::from_env(),
        };
        rg.index_file = rg.start(base.position) + within(w.newest_index);
        rg.zeros_to = rg.start(base.position) + within(w.end);
        rg.rebuild_space();
        w.regions = Some(Box::new(rg));
        // The base's last commit with operations or `Index`, where a change
        // from it would end its log (§R6.4 step 3).
        let (last_end, last_num, from) = w.last_synced_point(&what, last_kind, last_number)?;
        {
            let end_file = w.end_file();
            let r = w.rg_mut();
            r.synced_end = r.start(r.head) + within(last_end);
            r.synced_number = last_num;
            let _ = end_file;
        }
        // The positions the file holds that are free.
        let positions =
            region::positions(w.media.len_now().map_err(io(path, "stat"))?, region_bytes);
        if let Some(ip) = o_regions.in_progress {
            // §R6.4 step 1: complete the change at another position; the
            // in-progress position is held, not counted.
            let r = w.rg_mut();
            r.in_use.remove(&ip.position);
            r.held.insert(ip.position);
            r.rebuild_space();
            r.pending = Some(Pending::Header {
                prev: ip.prev.expect("a head header"),
                parts_done: false,
            });
        } else {
            // §R6.4 step 2: write the base's unsynced tail again, then sync.
            #[cfg(test)]
            BEFORE_REWRITE.with(|h| {
                if let Some(h) = h.borrow_mut().as_mut() {
                    h(path)
                }
            });
            w.rewrite_tail(from)
                .map_err(io(path, "rewrite the tail of"))?;
            if last_kind == Kind::Closed as u8 {
                // Step 3: continue after `Closed` in the same region.
                let end_file = w.end_file();
                let r = w.rg_mut();
                r.synced_end = end_file;
                r.synced_number = last_number;
                w.closed_at_open = Some(w.end);
            } else {
                // An unclean end: change region with `prev_abandoned`.
                w.rg_mut().pending = Some(Pending::Leave { abandoned: true });
            }
        }
        // The parts the newest `Index` names, which the next one names
        // again unless the rewrite rule drops them (§R3.1).
        w.adopt_parts(&newest)
            .map_err(io(path, "read the Index parts of"))?;
        // The regions to free: in use by a header that checks, neither
        // named by the catalog, nor by an `Index` in the base's log (a
        // part, or any reference, inline or in a part), nor the base
        // (§R6.4).
        let named = w.live_seqs();
        // A read that fails, or an `Index` or part that does not decode,
        // fails the open, as a failed read of the newest `Index`'s parts
        // does: without them the writer cannot tell which regions the
        // base's log holds, nor count its parts live (§R7.1, §R7.2).
        let parts::IndexNames {
            seqs: s,
            parts: log_parts,
            check,
            moved_to,
        } = w
            .index_names()
            .map_err(io(path, "read the Index records of the base region of"))?;
        let kept: BTreeSet<u64> = {
            let r = w.rg_mut();
            // §R8.3: a `MoveBlobs` in the base's log names a cold region by
            // its `seq`. That region may since have been freed and its
            // tombstone overwritten by a header a power loss tore, so that
            // neither the vector nor the newest `Index` shows the `seq`.
            // Issued again, it would give the `MoveBlobs` a region of
            // another role or position, and every open of the base's log
            // would be `Corrupt`. Nothing before this point issues a `seq`.
            if !r.mutated(Mutation::OpenForgetsMovedSeq) {
                r.high_seq = r.high_seq.max(moved_to);
            }
            r.index_named = s.clone();
            r.log_parts = log_parts;
            r.index_check_cost = if r.mutated(Mutation::OpenForgetsPartsCost) {
                0
            } else {
                check
            };
            if r.mutated(Mutation::OpenKeepsCatalogOnly) {
                named.clone()
            } else {
                named.union(&s).copied().collect()
            }
        };
        let orphans: Vec<(u32, u64)> = w
            .rg()
            .in_use
            .iter()
            .filter(|(&p, u)| p != base.position && !kept.contains(&u.seq))
            .map(|(&p, u)| (p, u.seq))
            .collect();
        {
            let r = w.rg_mut();
            for p in 0..positions {
                if !r.in_use.contains_key(&p) && !r.held.contains(&p) {
                    r.free.insert(p, true);
                }
            }
        }
        // Live counters, from the catalog and the records of the regions it
        // names.
        let frames = w
            .region_frames(&named)
            .map_err(io(path, "read the regions of"))?;
        w.rg_mut().live = Live::of_catalog(&w.catalog, &frames);
        w.rg_mut().refresh_part_live();
        // A `MoveBlobs` after the newest `Index` can name a blob of a cold
        // region past the `end` that `Index` gives it, or in one it does
        // not list. The base's log up to here is synced (step 2 wrote and
        // synced its tail; a change in progress names a synced
        // `prev_end`), and a `Blobs` record is synced before the
        // `MoveBlobs` that names it, so the end of the last record the
        // catalog names there is on the disk: the next `Index`'s `Regions`
        // section gives that end (§R3), and `verify` checks the records
        // to it.
        if !w.rg().mutated(Mutation::OpenColdEndAtHeader) {
            let r = w.rg_mut();
            let colds: Vec<(u32, u64)> = r
                .in_use
                .iter()
                .filter(|(_, u)| u.role == Role::Cold)
                .map(|(&p, u)| (p, u.seq))
                .collect();
            for (p, seq) in colds {
                if let Some(e) = r.live.last_end_in(seq) {
                    let file_end = r.start(p) + within(e);
                    let end = r.ends.entry(seq).or_insert(file_end);
                    *end = (*end).max(file_end);
                }
            }
        }
        if w.rg().pending.is_some() {
            if let Some(ip) = o_regions.in_progress {
                w.rg_mut().deferred_frees = orphans;
                // §R6.4 step 1: if completing fails, the open still returns
                // the writer, and each commit retries. The `Index` is built
                // from the base's catalog, its new parts written first, so
                // that a cold region they open does not take the change's
                // position; if they fail, each commit retries the change
                // from the parts.
                if w.prepare_parts().is_ok() {
                    let p = if w.rg().mutated(Mutation::OpenSamePosition) {
                        ip.position
                    } else {
                        w.take_position(Rule::NotChecking)
                    };
                    let prev = ip.prev.expect("a head header");
                    if w.rg().mutated(Mutation::OpenSamePosition) {
                        w.rg_mut().held.remove(&p);
                    }
                    let _ = w.change_at(p, prev);
                }
            } else {
                let _ = w.region_change();
                if w.rg().pending.is_none() {
                    // The change completed: free what is left over.
                    w.free_after_full_sync(orphans);
                } else {
                    w.rg_mut().deferred_frees = orphans;
                }
            }
        } else {
            w.free_after_full_sync(orphans);
        }
        Ok(w)
    }

    /// A writer open's frees (§R6.4): §7's full sync, then §R7.3. A full
    /// sync that fails may leave the commits that removed the regions'
    /// items short of the disk, so nothing is freed then: the regions wait
    /// for the next completed change, as a change's held positions do.
    fn free_after_full_sync(&mut self, positions: Vec<(u32, u64)>) {
        if self.full_sync().is_ok() {
            let r = self.rg();
            let now: Vec<u32> = positions
                .into_iter()
                .filter(|&(p, seq)| r.in_use.get(&p).is_some_and(|u| u.seq == seq))
                .map(|(p, _)| p)
                .collect();
            self.free_positions(&now);
        } else {
            self.rg_mut().deferred_frees.extend(positions);
        }
    }

    /// The end and number of the base's last commit with operations,
    /// `Index` or `Closed`, and where the bytes to write again at open
    /// start (§R6.4 steps 2 and 3).
    fn last_synced_point(
        &self,
        what: &str,
        last_kind: u8,
        last_number: u64,
    ) -> Result<(u64, u64, u64)> {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let read = |e: std::io::Error| Error::Message(format!("failed to read {what}: {e}"));
        let ending =
            |end: u64| -> Result<Option<Framed>> { log::record_ending_at(&m, end).map_err(read) };
        let mut end = self.end;
        let mut number = last_number;
        let _ = last_kind;
        // The log the open read steps over a lost marker before a record
        // that checks (§R2.4); so does this walk back, once per record.
        let mut skipped = false;
        loop {
            let Some(f) = ending(end)? else {
                let first = addr(seq_of(end), HEADER_BLOCK);
                if !skipped && end >= first + MARKER_LEN {
                    end -= MARKER_LEN;
                    number -= 1;
                    skipped = true;
                    continue;
                }
                return Err(corrupt(
                    what,
                    format!("the record ending at log address {end:#x} does not check"),
                ));
            };
            skipped = false;
            let marker = f.head.kind == Kind::Commit as u8
                && matches!(log::decode(&f), Ok((log::Decoded::Commit(c), _)) if c.ops.is_empty());
            if !marker {
                // The markers just before it were written after the
                // previous sync, and a failed sync of this record can have
                // dropped them too: write them again with it.
                let mut from = f.offset;
                if r.mutated(Mutation::TailFromLastRecord) {
                    return Ok((end, number, from));
                }
                let first = addr(seq_of(from), HEADER_BLOCK);
                while from > first {
                    let Some(g) = ending(from)? else { break };
                    let is_marker = g.head.kind == Kind::Commit as u8
                        && matches!(log::decode(&g), Ok((log::Decoded::Commit(c), _)) if c.ops.is_empty());
                    if !is_marker {
                        break;
                    }
                    from = g.offset;
                }
                return Ok((end, number, from));
            }
            end = f.offset;
            number -= 1;
        }
    }

    /// §R6.4 step 2: write the base's tail from `from` to the end of the
    /// log again, then sync. The bytes are read again and written only if
    /// they are still the records the open checked: each frames, its meta
    /// checks, and so does every blob of a commit, stepping over a lost
    /// marker as the open does. A page evicted after a failed writeback
    /// reads as what the disk holds; then the open fails with nothing
    /// written, and a later open reads the log the disk holds.
    fn rewrite_tail(&mut self, from: u64) -> std::io::Result<()> {
        let r = self.rg();
        let lo = r.start(r.head) + within(from);
        let hi = self.end_file();
        let mut buf = vec![0u8; (hi - lo) as usize];
        self.media.read_exact_at(&mut buf, lo)?;
        let read_again = Overlay {
            inner: &self.media,
            at: lo,
            buf: &buf,
        };
        let m = Mapped {
            inner: &read_again,
            space: &r.space,
            check_headers: false,
        };
        let changed = |at: u64| {
            std::io::Error::other(format!(
                "the log's tail at log address {at:#x} reads differently than when the open \
                 checked it"
            ))
        };
        let region_end = addr(seq_of(from), r.region_bytes);
        let mut at = from;
        let mut skipped = false;
        while at < self.end {
            let Some(f) = read_framed(&m, at, region_end)? else {
                if skipped || at + MARKER_LEN > self.end {
                    return Err(changed(at));
                }
                at += MARKER_LEN;
                skipped = true;
                continue;
            };
            if let Ok((log::Decoded::Commit(c), _)) = log::decode(&f) {
                let mut blobs = Vec::new();
                for op in &c.ops {
                    crate::archive::v6::ops::visit_blobs(op, |b| blobs.push(b));
                }
                for b in blobs {
                    let bytes = m.read_vec_at(f.body_start() + b.offset, b.len as usize)?;
                    if crc32c::crc32c(&bytes) != b.crc {
                        return Err(changed(at));
                    }
                }
            }
            at = f.end();
            skipped = false;
        }
        if at != self.end {
            return Err(changed(at));
        }
        self.media.write_at(&self.faults, &buf, lo)?;
        self.media.sync(&self.faults, Durability::Commit)
    }
}

/// `inner` with `buf` in place of its bytes from file offset `at`: the
/// bytes a writer open read again, as a reader of records reads them.
struct Overlay<'a, R: ReadAt + ?Sized> {
    inner: &'a R,
    at: u64,
    buf: &'a [u8],
}

impl<R: ReadAt + ?Sized> ReadAt for Overlay<'_, R> {
    fn len_now(&self) -> std::io::Result<u64> {
        self.inner.len_now()
    }

    fn read_exact_at(&self, out: &mut [u8], offset: u64) -> std::io::Result<()> {
        let end = offset + out.len() as u64;
        let buf_end = self.at + self.buf.len() as u64;
        if offset < self.at || end > buf_end {
            self.inner.read_exact_at(out, offset)?;
        }
        let lo = offset.max(self.at);
        let hi = end.min(buf_end);
        if lo < hi {
            let (o, b) = ((lo - offset) as usize, (lo - self.at) as usize);
            let n = (hi - lo) as usize;
            out[o..o + n].copy_from_slice(&self.buf[b..b + n]);
        }
        Ok(())
    }
}

impl Regions {
    /// The meta of an `Index` of `catalog` at log address `at`, in the
    /// head region at position `head`.
    fn encode_index_meta(&self, catalog: &Catalog, at: u64, head: u32) -> Vec<u8> {
        self.index_meta(catalog, at, head)
    }

    /// An `Index` record of `catalog` with `number` at file offset `at` in
    /// the head region.
    fn encode_index(&self, catalog: &Catalog, number: u64, at: u64) -> Vec<u8> {
        let meta = self.encode_index_meta(catalog, self.head_addr(at), self.head);
        encode_seeded(Some(self.seed()), Kind::Index as u8, number, at, &meta, &[])
    }
}

/// Whether `c` names an item in the region `seq`.
#[cfg(test)]
pub(crate) fn catalog_names_seq_for_test(c: &Catalog, seq: u64) -> bool {
    catalog_seqs(c).contains(&seq)
}

/// The seqs of the regions a catalog names an item in: every pin, each
/// stream's carry record, and each document's content. An `Index` of the
/// catalog encodes each of these as a reference (§R3).
fn catalog_seqs(c: &Catalog) -> BTreeSet<u64> {
    let mut seqs: BTreeSet<u64> = space::all_pins(c)
        .into_iter()
        .map(|(a, _)| seq_of(a))
        .collect();
    for s in c.sources.values() {
        for st in s.streams.values() {
            if let Some((at, _)) = st.carry {
                seqs.insert(seq_of(at));
            }
        }
    }
    for d in &c.documents {
        if let Some((_, r)) = &d.content {
            seqs.insert(seq_of(r.offset));
        }
    }
    seqs
}
