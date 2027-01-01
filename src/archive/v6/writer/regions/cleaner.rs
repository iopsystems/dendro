//! The cleaning pass of FORMAT-v6-regions §R7.4: after a commit's sync,
//! while the loop's test says the regions in use hold more than F times
//! the live bytes, clean one closed region (the *victim*) after another,
//! by restating its live items in the head and the open cold region with
//! the operations of [`super::clean`] and the `Index` parts of §R3.1.
//!
//! A cleaned victim *waits*: it is freed by §R7.2 and §R7.3, usually at the
//! next region change, once no `Index` in the base's log names it
//! ([`LogWriter::free_unkept_cold`]). A cleaning stops when one of its
//! writes or syncs fails, or before its next call when a write after an
//! earlier call's synced commit failed and left a change owed; the pass
//! ends with it. A call that is refused (what it would write does not
//! fit, or what it reads does not match its CRC), or a read that fails,
//! leaves the victim uncleaned for the rest of the pass and for later
//! passes until the head region changes. The pass goes on with the next
//! candidate.
//!
//! A cleaning holds in memory at most one commit's group of operations
//! ([`LogWriter::carry_limit`], at most 4 MiB or half a region) and the
//! one operation being read, which is at most an empty region's room, or,
//! in step 3, at most 4 MiB or half a region of blobs, or one blob alone
//! when larger. In step 4 it also holds the places of one batch of caller
//! names' rows, at most a carry limit's worth by their sizes, and one
//! record's meta at a time: the records that hold a batch's rows are each
//! read once for the batch, and once for the whole victim when its
//! carries' sizes are checked. All of it is dropped when the cleaning
//! returns, on every path.

#![cfg_attr(not(all(test, feature = "write")), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet};

use super::clean::row_need;
use super::{trace, LogWriter, Mutation, Pending, Regions, Role, HEADER_BLOCK, MARKER_LEN};
use crate::archive::v6::codec::Ref;
use crate::archive::v6::io::ReadAt;
use crate::archive::v6::ops::{CarryRowOp, Op, MOVE_DATA, MOVE_INDEX};
use crate::archive::v6::region::{seq_of, Mapped};
use crate::error::{Error, Result};

/// F of §R7.4 (choice 3), as a fraction: 1.2. A writer constant.
pub(crate) const CLEAN_F: (u64, u64) = (6, 5);

/// The most bytes in one commit of a cleaning's carries, besides half a
/// region (§R7.4 step 2); one stream's carry alone may be larger.
const CARRY_COMMIT_MAX: u64 = 4 << 20;

/// What a cleaning's group of carries leaves beside the newest `Index`
/// and a marker, in an empty region, for the framing and meta that
/// [`carry_len`] does not count.
const CARRY_SLACK: u64 = 4 << 10;

/// What one `MoveBlobs` entry adds to its commit (§R7.8): ids, `seq`,
/// `which` and a `ref`. The cleaner splits a victim's blobs over calls of
/// at most a commit's worth of entries.
const MOVE_ENTRY: u64 = 41;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static CLEANING: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[cfg(test)]
thread_local! {
    /// The cleaning passes run by region writers on this thread, whatever
    /// the writer: a test of a writer it cannot reach (a copy's) reads it.
    pub(crate) static PASSES_ON_THREAD: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Turn the cleaner on or off for region writers this thread creates or
/// opens from now on: on by default. Off, a test drives the cleaning
/// operations itself, or compares a run without cleaning.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn set_cleaning(on: bool) {
    CLEANING.with(|c| c.set(on));
}

/// The cleaner off for writers this thread creates or opens, until
/// dropped: for a test of another rule whose positions a cleaning would
/// change.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct NoCleaning;

#[cfg(any(test, feature = "test-support"))]
impl Drop for NoCleaning {
    fn drop(&mut self) {
        set_cleaning(true);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn no_cleaning() -> NoCleaning {
    set_cleaning(false);
    NoCleaning
}

/// Without test support the cleaner is always on.
#[cfg(not(any(test, feature = "test-support")))]
#[allow(dead_code)]
pub(crate) fn set_cleaning(_on: bool) {}

fn cleaning_default() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    return CLEANING.with(std::cell::Cell::get);
    #[cfg(not(any(test, feature = "test-support")))]
    true
}

/// How a cleaning pass ended (§R7.4, §R7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassEnd {
    /// The loop's test held.
    TestHolds,
    /// No candidate was left.
    NoCandidate,
    /// A cleaning stopped on a failed write or sync.
    Failed,
    /// The next `Index`, as planned, does not fit an empty region.
    IndexTooLarge,
    /// The pass cleaned as many victims as regions were in use at its
    /// start ([`CleanState::victims_max`]).
    VictimCap,
}

/// What the simulation counts of the cleaner, per run.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CleanNote {
    /// A victim's cleaning completed (step 6).
    Cleaned,
    /// A left head region was freed while the writer ran.
    HeadFreed,
    /// A pass ended on a failed write or sync.
    PassFailed,
    /// A victim's cleaning was refused.
    Refused,
}

pub(crate) fn note(n: CleanNote) {
    #[cfg(any(test, feature = "test-support"))]
    {
        use crate::archive::v6::sim::sched::{self, CleanEvent};
        sched::note_clean(match n {
            CleanNote::Cleaned => CleanEvent::Cleaned,
            CleanNote::HeadFreed => CleanEvent::HeadFreed,
            CleanNote::PassFailed => CleanEvent::PassFailed,
            CleanNote::Refused => CleanEvent::Refused,
        });
    }
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = n;
}

/// How the last pass ended, how many victims it cleaned, and §R7.5's bound
/// at its end (`None` after a pass that stopped on a failure, or because the
/// next `Index` does not fit).
pub(crate) type LastPass = (PassEnd, u64, Option<std::result::Result<(), String>>);

/// The cleaner's state in a region writer.
#[derive(Debug)]
pub(crate) struct CleanState {
    on: bool,
    /// Left head regions are freed while the writer runs (§R7.2); a test of
    /// the position rules turns it off to keep them for a writer open.
    pub(super) free_heads: bool,
    /// A pass is running: its own commits start none.
    pub(super) running: bool,
    /// The regions this handle has cleaned in their current use, by `seq`
    /// (§R7.4, *waits*). A region freed and used again has a new `seq`.
    cleaned: BTreeSet<u64>,
    /// The regions whose cleaning a call refused, by `seq`, with their
    /// live-byte count and the head region's `seq` then: not chosen again
    /// until the head region changes.
    refused: BTreeMap<u64, (u64, u64)>,
    /// The regions whose cleaning met a read that failed, by `seq`, with
    /// the head region's `seq` then: not chosen again until the head region
    /// changes.
    unread: BTreeMap<u64, u64>,
    /// The head region's `seq` when a pass last ended on a failure with the
    /// volume full: no pass runs until the head region changes.
    full_at: Option<u64>,
    /// A growth of the file failed in the present pass: a pass that ends
    /// on a failure then pauses as on a full volume.
    pub(super) growth_failed: bool,
    /// §R7.7: victims cleaned, and the live bytes they held when chosen
    /// less what they held after.
    pub(super) cleanings: u64,
    pub(super) bytes_cleaned: u64,
    /// Passes run, and how the last one ended with how many victims, and
    /// whether §R7.5's bound held at its end (`None` after a pass that
    /// stopped on a failure, where it need not hold).
    pub(super) passes: u64,
    pub(super) last: Option<LastPass>,
    /// The most victims any pass has had.
    pub(super) most_victims: u64,
    /// A test's limit on a group of carries, in place of
    /// [`LogWriter::carry_limit`].
    pub(super) carry_limit_for_test: Option<u64>,
    /// The step a cleaning is at, and the step and error of the last
    /// cleaning that stopped on a failure, for tests.
    step: &'static str,
    victim: u64,
    pub(super) last_failure: Option<(&'static str, u64, String)>,
    /// The first pass that reached the cap on its victims, or after which
    /// §R7.5's bound did not hold, for the simulation's check.
    pub(super) violation: Option<String>,
}

impl CleanState {
    pub(super) fn new() -> CleanState {
        CleanState {
            on: cleaning_default(),
            free_heads: true,
            running: false,
            cleaned: BTreeSet::new(),
            refused: BTreeMap::new(),
            unread: BTreeMap::new(),
            full_at: None,
            growth_failed: false,
            carry_limit_for_test: None,
            cleanings: 0,
            bytes_cleaned: 0,
            passes: 0,
            last: None,
            most_victims: 0,
            violation: None,
            step: "",
            victim: 0,
            last_failure: None,
        }
    }
}

/// Why a cleaning did not complete.
enum Stop {
    /// A write or sync failed: the pass ends (§R7.4).
    Failed(Error),
    /// A call was refused with nothing of it written: the victim is left
    /// uncleaned, and the pass goes on.
    Refused(Error),
    /// A read failed with nothing of the call written: the victim is left
    /// uncleaned until the next region change, and the pass goes on.
    Unread(Error),
}

/// A group of step 2's or step 4's operations not yet committed, and the
/// bytes they add to the commit, about.
#[derive(Default)]
struct Group {
    ops: Vec<Op<Vec<u8>>>,
    bytes: u64,
}

/// The bytes a carry of step 2 or 4 adds to its commit, about: its rows or body,
/// and their meta.
fn carry_len(op: &Op<Vec<u8>>) -> u64 {
    match op {
        Op::CarryCallerRows { name, rows, .. } => {
            64 + name.len() as u64 + rows.iter().map(|(_, b)| b.len() as u64 + 24).sum::<u64>()
        }
        Op::CarryDocument { uuid, body } => 64 + uuid.len() as u64 + body.len() as u64,
        Op::CarryRows { rows, .. } => {
            64 + rows.iter().map(|r| r.row.len() as u64 + 32).sum::<u64>()
        }
        _ => 64,
    }
}

impl Regions {
    /// A *closed* region (§R7.4): in use, not the base head region, not
    /// the open cold region. The region of a change in progress is in use
    /// only while a change is owed, when no pass runs.
    fn closed(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        let open = self.cold.map(|c| c.position);
        self.in_use
            .iter()
            .filter(move |(&p, _)| p != self.head && Some(p) != open)
            .map(|(&p, u)| (p, u.seq))
    }

    /// The bytes from the start of the region at `p` to the end of what is
    /// written in it: for the head region `head_end`, the end of its log.
    fn written(&self, p: u32, seq: u64, head_end: u64) -> u64 {
        let start = self.start(p);
        if p == self.head {
            head_end - start
        } else {
            self.ends.get(&seq).map_or(HEADER_BLOCK, |e| e - start)
        }
    }

    /// The bytes a candidate's live bytes are compared with (§R7.4): what is
    /// written in the region, or what an empty region of its role can hold
    /// if that is less. A head region opens with an `Index`, so its live
    /// items fill a new one in the room that `Index` leaves, and moving more
    /// than half of that room frees less than it writes.
    fn cleanable(&self, p: u32, seq: u64, head_end: u64) -> u64 {
        let room = if self.in_use[&p].role == Role::Head {
            (self.region_bytes - HEADER_BLOCK).saturating_sub(self.last_index_len)
        } else {
            self.cold_cap
        };
        if self.mutated(Mutation::CandidateIgnoresRoom) {
            return self.written(p, seq, head_end);
        }
        self.written(p, seq, head_end).min(room)
    }

    /// Whether region `seq` was left because a read failed while the
    /// present head region was the head.
    fn unread(&self, seq: u64) -> bool {
        if self.mutated(Mutation::UnreadForGood) {
            return self.clean.unread.contains_key(&seq);
        }
        self.clean.unread.get(&seq) == Some(&self.head_in_use().seq)
    }

    /// Whether region `seq`, with `live` live bytes, is left because a
    /// call refused its cleaning: until the head region changes. What
    /// makes a carry too large is mostly rows in other regions, since a
    /// victim is at most half live, and those can go with the victim's
    /// own count unchanged; and a refusal can come after large reads (a
    /// row that does not match its CRC, after the rows before it), so a
    /// retry at each commit would repeat them. A retry per head region
    /// costs at most one cleaning's reads for each region's worth of
    /// writes.
    fn refused_now(&self, seq: u64, live: u64) -> bool {
        if self.mutated(Mutation::RefusedRetriedEveryPass)
            || self.mutated(Mutation::RefusedChosenAgain)
        {
            return false;
        }
        self.clean.refused.get(&seq).is_some_and(|&(count, head)| {
            if self.mutated(Mutation::RefusedHeldUntilCountChanges) && count == live {
                return true;
            }
            head == self.head_in_use().seq
                && !(self.mutated(Mutation::RefusedRetriedOnCount) && count != live)
        })
    }

    fn live_in(&self, seq: u64) -> u64 {
        self.live.by_seq.get(&seq).copied().unwrap_or(0)
    }

    /// The bytes of the parts in region `seq` that §R7.1 counts live.
    fn live_parts_in(&self, seq: u64) -> u64 {
        self.live
            .parts
            .iter()
            .filter(|(&a, _)| seq_of(a) == seq)
            .map(|(_, &l)| l)
            .sum()
    }

    /// Whether the closed region `seq` *waits* (§R7.4): this handle has
    /// cleaned it in its current use, or its live-byte count is 0.
    pub(super) fn waits(&self, seq: u64) -> bool {
        (self.clean.cleaned.contains(&seq) && !self.mutated(Mutation::CleanedDoesNotWait))
            || self.live_in(seq) == 0
    }

    /// Whether region `seq` holds a blob or part the writer is still to
    /// name (§R7.2): a `Blobs` record synced for a `MoveBlobs` not yet
    /// committed, or a part synced for an `Index` not yet written.
    fn holds_to_name(&self, seq: u64) -> bool {
        self.to_name.contains(&seq)
            || self.parts.iter().any(|p| {
                seq_of(p.body.offset) == seq && !self.log_parts.contains_key(&p.body.offset)
            })
    }

    /// The two sums of the loop's test (§R7.4): the bytes of the regions in
    /// use, a region that waits counted at its live parts' bytes, and the
    /// live bytes.
    fn test_sums(&self, head_end: u64) -> (u64, u64) {
        let whole = self.mutated(Mutation::TestCountsWaitingWhole);
        let in_use = self
            .in_use
            .iter()
            .map(|(&p, u)| {
                let closed = p != self.head && self.cold.map(|c| c.position) != Some(p);
                if closed && self.waits(u.seq) && !whole {
                    self.live_parts_in(u.seq)
                } else {
                    self.written(p, u.seq, head_end)
                }
            })
            .sum();
        (in_use, self.live.total())
    }

    /// Whether the loop's test says to clean: the regions in use exceed F
    /// times the live bytes.
    fn over(&self, head_end: u64) -> bool {
        let (in_use, live) = self.test_sums(head_end);
        in_use.saturating_mul(CLEAN_F.1) > live.saturating_mul(CLEAN_F.0)
    }

    /// The next victim (§R7.4): of the candidates, the one with the fewest
    /// live bytes, the lowest `seq` on a tie. A candidate is a closed
    /// region whose live bytes are at most half of [`Self::cleanable`],
    /// that does not wait, that no read failed in under this head region,
    /// that holds no blob or part still to name, that no step has left
    /// uncleaned in this pass (`left`), that is not left by an earlier
    /// refusal ([`Self::refused_now`]), and that was in use when the pass
    /// began (`at_start`): a region the pass itself closed holds copies it
    /// has just written, and choosing it would let a pass chase its own
    /// copies from region to region.
    fn candidate(
        &self,
        head_end: u64,
        left: &BTreeSet<u64>,
        at_start: &BTreeSet<u64>,
    ) -> Option<u64> {
        self.closed()
            .filter(|&(p, seq)| {
                let live = self.live_in(seq);
                (at_start.contains(&seq) || self.mutated(Mutation::CandidateClosedInPass))
                    && !self.waits(seq)
                    && live.saturating_mul(2) <= self.cleanable(p, seq, head_end)
                    && !self.unread(seq)
                    && !self.holds_to_name(seq)
                    && (!left.contains(&seq) || self.mutated(Mutation::RefusedChosenAgain))
                    && !self.refused_now(seq, live)
            })
            .map(|(_, seq)| (self.live_in(seq), seq))
            .min()
            .map(|(_, seq)| seq)
    }

    /// §R7.5's bound at the end of a pass that did not stop on a failure:
    /// the closed regions that were in use when the pass began (`at_start`),
    /// that do not wait, that no step left uncleaned, and that hold no blob
    /// or part still to name, hold at most max(F, 2) times the live bytes,
    /// each counted at no more than an empty region's room.
    fn bound(
        &self,
        head_end: u64,
        left: &BTreeSet<u64>,
        at_start: &BTreeSet<u64>,
    ) -> std::result::Result<(), String> {
        let bytes: u64 = self
            .closed()
            .filter(|&(_, seq)| {
                at_start.contains(&seq)
                    && !self.waits(seq)
                    && !left.contains(&seq)
                    && !self.refused_now(seq, self.live_in(seq))
                    && !self.unread(seq)
                    && !self.holds_to_name(seq)
            })
            .map(|(p, seq)| self.cleanable(p, seq, head_end))
            .sum();
        let live = self.live.total();
        let f = CLEAN_F.0.max(2 * CLEAN_F.1);
        if bytes.saturating_mul(CLEAN_F.1) > live.saturating_mul(f) {
            return Err(format!(
                "the closed regions counted by §R7.5 hold {bytes} bytes, over max(F, 2) \
                 times the {live} live bytes"
            ));
        }
        Ok(())
    }

    /// The figures §R7.5 leaves out of its bound, and the regions that
    /// wait (§R7.7): `(waiting, uncleanable, stream_records)`, where
    /// `uncleanable` are closed regions left by a refusal or a failed
    /// read, and `stream_records` the closed regions that
    /// hold a stream's `rows_from` record, or its `carry` record with no
    /// live row of it, which cleaning does not restate (§R7.4 step 6).
    pub(super) fn outside_bound(
        &self,
        catalog: &crate::archive::v6::catalog::Catalog,
    ) -> (u64, u64, u64) {
        let mut stream_seqs = BTreeSet::new();
        for s in catalog.sources.values() {
            for st in s.streams.values() {
                if let Some(at) = st.rows_from {
                    stream_seqs.insert(seq_of(at));
                }
                if let Some((at, _)) = st.carry {
                    if !st.live.values().any(|r| r.record == at) {
                        stream_seqs.insert(seq_of(at));
                    }
                }
            }
        }
        let mut out = (0, 0, 0);
        for (_, seq) in self.closed() {
            if self.waits(seq) {
                out.0 += 1;
            }
            if self.refused_now(seq, self.live_in(seq)) || self.unread(seq) {
                out.1 += 1;
            }
            if stream_seqs.contains(&seq) {
                out.2 += 1;
            }
        }
        out
    }
}

impl LogWriter {
    /// No cleaning in this writer: for a dense copy (`snapshot_into`,
    /// `serialize`, a conversion), whose head regions must fill in order
    /// (§R9). A cleaning would move what the copy wrote, and its dead bytes
    /// are the source's, which the copy does not write.
    pub(crate) fn without_cleaning(mut self) -> Self {
        if let Some(r) = self.regions.as_deref_mut() {
            r.clean.on = r.mutated(Mutation::CopiesClean);
        }
        self
    }

    /// One cleaning pass (§R7.4), after a commit's sync. Nothing it meets
    /// fails the commit: a failed write or sync ends the pass, as §R7.4
    /// says, and leaves the head region or the open cold region as any such
    /// failure does; the next pass, after a later commit's sync, may choose
    /// the same victim again.
    pub(super) fn clean_pass(&mut self) {
        let Some(r) = self.regions.as_deref() else {
            return;
        };
        if !r.clean.on || r.clean.running || r.pending.is_some() || r.stopped.is_some() {
            return;
        }
        // §R7.4: on a full volume each pass would fail again, and take
        // another region or position.
        let paused = if r.mutated(Mutation::CleanPausedForGood) {
            r.clean.full_at.is_some()
        } else {
            r.clean.full_at == Some(r.head_in_use().seq)
        };
        if paused && !r.mutated(Mutation::CleanOnFullVolume) {
            return;
        }
        let head_end = self.end_file();
        if !r.over(head_end) {
            return;
        }
        // §R7.4: no pass while cleaning's own failures of the last hour are
        // past the cap's limit.
        if self.rg_mut().clean_failures_past_cap() {
            return;
        }
        let r = self.rg();
        let victims_max = r.in_use.len() as u64;
        let at_start: BTreeSet<u64> = r.in_use.values().map(|u| u.seq).collect();
        let r = self.rg_mut();
        r.clean.running = true;
        if !r.mutated(Mutation::GrowthFailedNeverReset) {
            r.clean.growth_failed = false;
        }
        let mut left = BTreeSet::new();
        let mut victims = 0u64;
        let end = loop {
            let head_end = self.end_file();
            let r = self.rg();
            if r.pending.is_some() || r.stopped.is_some() {
                // A failure of a cleaning's own commit that did not reach
                // this pass as an error (its marker, say) leaves the region.
                let v = r.clean.victim;
                self.rg_mut().clean.last_failure = Some((
                    "after",
                    v,
                    "a write after a cleaning's synced commit failed".into(),
                ));
                note(CleanNote::PassFailed);
                break PassEnd::Failed;
            }
            if !r.over(head_end) {
                break PassEnd::TestHolds;
            }
            let Some(v) = r.candidate(head_end, &left, &at_start) else {
                break PassEnd::NoCandidate;
            };
            if victims >= victims_max {
                break PassEnd::VictimCap;
            }
            // §R7.4: no region change can complete until the catalog shrinks,
            // so the head region's room is left to the caller's commits.
            if !r.mutated(Mutation::CleanWhileIndexTooLarge) && !r.next_index_fits(&self.catalog) {
                break PassEnd::IndexTooLarge;
            }
            victims += 1;
            let before = r.live_in(v);
            self.rg_mut().clean.victim = v;
            let outcome = self.clean_victim(v);
            let r = self.rg_mut();
            let after = r.live_in(v);
            match outcome {
                Ok(()) => {
                    r.clean.cleaned.insert(v);
                    r.clean.refused.remove(&v);
                    r.clean.cleanings += 1;
                    r.clean.bytes_cleaned += before.saturating_sub(after);
                    note(CleanNote::Cleaned);
                    trace(|| format!("clean: seq {v} cleaned, {before} live bytes to {after}"));
                }
                Err(Stop::Refused(e)) => {
                    r.clean.bytes_cleaned += before.saturating_sub(after);
                    let head = r.head_in_use().seq;
                    r.clean.refused.insert(v, (after, head));
                    left.insert(v);
                    note(CleanNote::Refused);
                    trace(|| format!("clean: seq {v} left uncleaned: {e}"));
                }
                Err(Stop::Unread(e)) => {
                    r.clean.bytes_cleaned += before.saturating_sub(after);
                    let head = r.head_in_use().seq;
                    r.clean.unread.insert(v, head);
                    left.insert(v);
                    note(CleanNote::Refused);
                    trace(|| format!("clean: seq {v} left uncleaned, not read: {e}"));
                }
                Err(Stop::Failed(e)) => {
                    r.clean.bytes_cleaned += before.saturating_sub(after);
                    r.clean.last_failure = Some((r.clean.step, v, e.to_string()));
                    note(CleanNote::PassFailed);
                    trace(|| format!("clean: seq {v} stopped: {e}"));
                    if r.mutated(Mutation::PassGoesOnAfterFailure) {
                        left.insert(v);
                        continue;
                    }
                    break PassEnd::Failed;
                }
            }
        };
        let head_end = self.end_file();
        let r = self.rg_mut();
        // A pass that ended on a failed growth, whatever its error
        // (`EFBIG`, a quota), would meet it again at each commit.
        let grew = r.clean.growth_failed && !r.mutated(Mutation::GrowthFailureNoPause);
        if end == PassEnd::Failed && (r.enospc || grew) {
            r.clean.full_at = Some(r.head_in_use().seq);
        }
        r.clean.passes += 1;
        #[cfg(test)]
        PASSES_ON_THREAD.with(|n| n.set(n.get() + 1));
        r.clean.most_victims = r.clean.most_victims.max(victims);
        let in_use: BTreeSet<u64> = r.in_use.values().map(|u| u.seq).collect();
        r.clean.cleaned.retain(|s| in_use.contains(s));
        r.clean.refused.retain(|s, _| in_use.contains(s));
        r.clean.unread.retain(|s, _| in_use.contains(s));
        let whole = !matches!(end, PassEnd::Failed | PassEnd::IndexTooLarge);
        let bound = whole.then(|| r.bound(head_end, &left, &at_start));
        if r.clean.violation.is_none() {
            r.clean.violation = match (&end, &bound) {
                (PassEnd::VictimCap, _) => Some(format!(
                    "a cleaning pass reached the cap of {victims} victims without ending"
                )),
                (_, Some(Err(e))) => Some(format!("after a cleaning pass, {e}")),
                _ => None,
            };
        }
        r.clean.last = Some((end, victims, bound));
        trace(|| format!("clean: pass ended {end:?} after {victims} victims"));
        // Free what nothing keeps now: a victim no `Index` in the base's
        // log names, and cold regions a cleaning closed. A failure here
        // counts as the pass's (`count_failure`).
        if self.rg().mutated(Mutation::FinalFreesAreCallers) {
            self.rg_mut().clean.running = false;
        }
        if victims > 0 {
            self.free_unkept_cold();
        }
        self.rg_mut().clean.running = false;
    }

    /// Clean the region `v` (§R7.4 steps 1 to 6).
    fn clean_victim(&mut self, v: u64) -> std::result::Result<(), Stop> {
        // Step 1: the victim is never the base, and the base's opening
        // `Index`, synced when it became the base, is after it: an `Index`
        // after a head victim is always durable here, and none is written.
        //
        // The refusals known before a row is read: a document revision
        // `CarryDocument` cannot restate, and a stream's or name's carry
        // that does not fit an empty region. A name's size is found from
        // the framing and meta of its runs; no row is read.
        self.rg_mut().clean.step = "check";
        self.refuse_restated_twice(v).map_err(Stop::Refused)?;
        let names = self.caller_names_in(v);
        let needs = if self.rg().mutated(Mutation::FitCheckedWhileReading) {
            None
        } else {
            Some(
                self.check_carries_fit(v, &names)
                    .map_err(|e| self.read_stop(e))?,
            )
        };
        let mut first_stop = None;
        let mut group = Group::default();
        // Step 2: its live WAL rows, one operation read at a time, grouped
        // into commits.
        self.rg_mut().clean.step = "rows";
        let streams = self.streams_in(v);
        if self.rg().mutated(Mutation::GroupsBuiltFirst) {
            let ops: Vec<_> = streams
                .iter()
                .map(|&(s, st, t)| self.stream_op(s, st, t))
                .collect();
            for op in ops {
                self.carry_one(op, &mut group, &mut first_stop)?;
            }
        } else {
            for (s, st, t) in streams {
                let op = self.stream_op(s, st, t);
                self.carry_one(op, &mut group, &mut first_stop)?;
            }
        }
        self.carry_flush(&mut group, &mut first_stop)?;
        // Step 3: its segment blobs, oldest `last_ts` first, over as many
        // `MoveBlobs` as their commits need, each of at most a commit's
        // worth of entries and 4 MiB or half a region of blobs (one blob
        // alone when larger).
        self.rg_mut().clean.step = "blobs";
        let per_call = (self.carry_limit() / MOVE_ENTRY).max(1);
        let per_bytes = CARRY_COMMIT_MAX.min(self.rg().region_bytes / 2);
        let mut chunks: Vec<Vec<(u32, u32, u64, u8)>> = Vec::new();
        let (mut n, mut bytes) = (0u64, 0u64);
        for (b, len) in self.blobs_in(v) {
            match chunks.last_mut() {
                Some(c)
                    if n < per_call
                        && (bytes + len <= per_bytes
                            || self.rg().mutated(Mutation::MoveChunkIgnoresBytes)) =>
                {
                    c.push(b);
                    n += 1;
                    bytes += len;
                }
                _ => {
                    chunks.push(vec![b]);
                    (n, bytes) = (1, len);
                }
            }
        }
        for chunk in chunks {
            let items = match self.read_blobs(&chunk) {
                Ok(items) => items,
                Err(e) => {
                    first_stop.get_or_insert(self.read_stop(e));
                    continue;
                }
            };
            if !self.rg().mutated(Mutation::MoveIgnoresOwed) {
                self.owed()?;
            }
            if let Err(e) = self.move_read_blobs(&chunk, items) {
                match self.stop(e) {
                    Stop::Failed(e) => return Err(Stop::Failed(e)),
                    stop => {
                        first_stop.get_or_insert(stop);
                    }
                }
            }
        }
        // Step 4: its caller rows, a `CarryCallerRows` for each name, and
        // its documents, a `CarryDocument` for each revision, grouped into
        // commits as step 2's are, the caller rows' first and the
        // documents' after them. An item that is refused or not read is
        // left, the others are still moved, and the victim is left
        // uncleaned after them.
        self.rg_mut().clean.step = "caller rows";
        if self.rg().mutated(Mutation::GroupsBuiltFirst) {
            let ops: Vec<_> = names
                .iter()
                .map(|(s, name, t)| self.caller_rows_op(*s, name, *t))
                .collect();
            for op in ops {
                self.carry_one(op, &mut group, &mut first_stop)?;
            }
        } else {
            self.carry_names(names, needs, &mut group, &mut first_stop)?;
        }
        self.carry_flush(&mut group, &mut first_stop)?;
        self.rg_mut().clean.step = "documents";
        for uuid in self.documents_in(v) {
            let op = self.document_op(&uuid);
            self.carry_one(op, &mut group, &mut first_stop)?;
        }
        self.carry_flush(&mut group, &mut first_stop)?;
        if let Some(stop) = first_stop {
            return Err(stop);
        }
        // Step 5: its parts that the newest `Index` names, written again
        // as new parts of their live entries, or stated inline, by the
        // next `Index`'s plan (§R3.1).
        if !self.rg().mutated(Mutation::PartsIgnoreOwed) {
            self.owed()?;
        }
        let r = self.rg_mut();
        r.clean.step = "parts";
        let n = r.parts.len();
        let before = r.parts.clone();
        r.parts.retain(|p| seq_of(p.body.offset) != v);
        if r.parts.len() != n {
            r.refresh_part_live();
            if let Err(e) = self.prepare_parts() {
                let stop = self.stop(e);
                if matches!(stop, Stop::Refused(_)) {
                    // Nothing is written: the old parts stay named.
                    let r = self.rg_mut();
                    r.parts = before;
                    r.refresh_part_live();
                }
                return Err(stop);
            }
            if self.rg().pending.is_some() {
                return Err(Stop::Failed(Error::Message(
                    "a full sync while writing parts failed".into(),
                )));
            }
        }
        // Step 6: every commit above returned after its sync.
        Ok(())
    }

    /// Stop the cleaning before its next call when a change is owed: a
    /// write after an earlier call's synced commit (its sync marker)
    /// failed and left the head region. The commit returned, so the call
    /// did not stop the cleaning; its next call would make the change and
    /// go on, in a region this cleaning's failure consumed (§R7.4: a
    /// cleaning stops at its first failed write or sync).
    fn owed(&self) -> std::result::Result<(), Stop> {
        let r = self.rg();
        if (r.pending.is_some() || r.stopped.is_some()) && !r.mutated(Mutation::FailedMarkerGoesOn)
        {
            return Err(Stop::Failed(Error::Message(
                "a write after an earlier commit of the cleaning failed".into(),
            )));
        }
        Ok(())
    }

    /// Add step 2's or step 4's operation `op` to `group`, committing the
    /// group first when `op` would take it past [`Self::carry_limit`], and
    /// after when the group reaches it. An
    /// operation that was refused or not read goes to `first` and is left
    /// out.
    fn carry_one(
        &mut self,
        op: Result<Op<Vec<u8>>>,
        group: &mut Group,
        first: &mut Option<Stop>,
    ) -> std::result::Result<(), Stop> {
        let op = match op {
            Ok(op) => op,
            Err(e) => {
                first.get_or_insert(self.read_stop(e));
                return Ok(());
            }
        };
        let n = carry_len(&op);
        let one_each = self.rg().mutated(Mutation::CarryOneCommitEach);
        if !group.ops.is_empty() && (one_each || group.bytes + n > self.carry_limit()) {
            self.carry_flush(group, first)?;
        }
        group.ops.push(op);
        group.bytes += n;
        // A full group is committed before the next operation is read.
        if group.bytes >= self.carry_limit() && !self.rg().mutated(Mutation::GroupsBuiltFirst) {
            self.carry_flush(group, first)?;
        }
        Ok(())
    }

    /// Commit `group`. A group that is refused is tried one operation at a
    /// time, so that one that does not fit does not hold back the others;
    /// each refused operation goes to `first`. A failed write or sync
    /// stops the cleaning.
    fn carry_flush(
        &mut self,
        group: &mut Group,
        first: &mut Option<Stop>,
    ) -> std::result::Result<(), Stop> {
        let ops = std::mem::take(&mut group.ops);
        group.bytes = 0;
        if ops.is_empty() {
            return Ok(());
        }
        self.owed()?;
        let Err(e) = self.region_commit(&ops) else {
            return Ok(());
        };
        match self.stop(e) {
            Stop::Refused(e) if ops.len() > 1 => {
                if self.rg().mutated(Mutation::RefusedGroupSkipsRest) {
                    return Err(Stop::Refused(e));
                }
                trace(|| {
                    format!(
                        "clean: a group of {} refused ({e}), one at a time",
                        ops.len()
                    )
                });
                for op in ops {
                    if !self.rg().mutated(Mutation::RetriesIgnoreOwed) {
                        self.owed()?;
                    }
                    if let Err(e) = self.region_commit(std::slice::from_ref(&op)) {
                        match self.stop(e) {
                            Stop::Failed(e) => return Err(Stop::Failed(e)),
                            stop => {
                                first.get_or_insert(stop);
                            }
                        }
                    }
                }
                Ok(())
            }
            Stop::Failed(e) => Err(Stop::Failed(e)),
            stop => {
                first.get_or_insert(stop);
                Ok(())
            }
        }
    }

    /// A call's error as a cleaning's stop: a failed write or sync (an I/O
    /// error, or a change now owed) ends the pass; any other is a refusal
    /// with nothing of the call written.
    ///
    /// A change that a call needed and could not start, with nothing
    /// written in the head region (the next `Index` does not fit an empty
    /// region, or the file cannot grow), is not owed for a cleaning: none
    /// was when the pass began, and the caller's next commit may still fit
    /// the head region.
    fn stop(&mut self, e: Error) -> Stop {
        let r = self.rg_mut();
        if matches!(r.pending, Some(Pending::Leave { abandoned: false }))
            && !r.mutated(Mutation::StopLeavesChangeOwed)
        {
            r.pending = None;
        }
        if matches!(e, Error::Io { .. }) || r.pending.is_some() || r.stopped.is_some() {
            Stop::Failed(e)
        } else {
            Stop::Refused(e)
        }
    }

    /// The stop of a call that only reads and checks, with nothing of it
    /// written: a read that failed, or a refusal.
    fn read_stop(&self, e: Error) -> Stop {
        if matches!(e, Error::Io { .. }) && !self.rg().mutated(Mutation::UnreadEndsPass) {
            Stop::Unread(e)
        } else if matches!(e, Error::Io { .. }) {
            Stop::Failed(e)
        } else {
            Stop::Refused(e)
        }
    }

    /// The most bytes in one commit of a cleaning's group (§R7.4 steps 2,
    /// 3 and 4): 4 MiB, half a region, or what an empty region holds beside
    /// the newest `Index` and a marker, whichever is least. Without the
    /// last, carries that each fit would be grouped into a commit that does
    /// not, beside a large `Index`.
    pub(super) fn carry_limit(&self) -> u64 {
        let r = self.rg();
        if r.mutated(Mutation::NoCarryLimit) {
            return u64::MAX;
        }
        if let Some(l) = r.clean.carry_limit_for_test {
            return l;
        }
        let limit = CARRY_COMMIT_MAX.min(r.region_bytes / 2);
        if r.mutated(Mutation::GroupIgnoresIndexRoom) {
            return limit;
        }
        let room = (r.region_bytes - HEADER_BLOCK)
            .saturating_sub(r.last_index_len)
            .saturating_sub(
                MARKER_LEN
                    + if r.mutated(Mutation::NoCarrySlack) {
                        0
                    } else {
                        CARRY_SLACK
                    },
            );
        limit.min(room)
    }

    /// Refuse, before a row is read, a victim holding rows of a stream or
    /// name whose carry does not fit an empty region (§R6.2). A name's
    /// size comes from the framing and meta of its runs, each record read
    /// once for all the names (`names`, [`Self::caller_names_in`]); the
    /// sizes are returned, in the order of `names`, for step 4's batches.
    fn check_carries_fit(&self, v: u64, names: &[(u32, String, i64)]) -> Result<Vec<u64>> {
        for (s, st, through) in self.streams_in(v) {
            if self.rg().mutated(Mutation::FitCheckSkipsStreams) {
                break;
            }
            self.check_commit_room(self.stream_need(s, st, through))?;
        }
        let needs = if self.rg().mutated(Mutation::CallerRowsReadPerName) {
            let mut needs = Vec::with_capacity(names.len());
            for (s, name, through) in names {
                needs.push(self.caller_rows_need(*s, name, *through)?);
            }
            needs
        } else {
            let mut needs = vec![0u64; names.len()];
            let errors = self.walk_caller_rows(names, |i, _, at| needs[i] += row_need(&at))?;
            if let Some(e) = errors.into_iter().flatten().next() {
                return Err(e);
            }
            needs
        };
        for &n in &needs {
            if self.rg().mutated(Mutation::FitCheckSkipsNames) {
                break;
            }
            self.check_commit_room(n)?;
        }
        Ok(needs)
    }

    /// Step 4's caller rows: a `CarryCallerRows` for each of `names`,
    /// grouped into commits as step 2's are. The names are taken in
    /// batches whose sizes (`needs`, from [`Self::check_carries_fit`]) sum
    /// to at most [`Self::carry_limit`], or one name alone when larger,
    /// and the records of a batch's runs are read once for the batch
    /// ([`LogWriter::walk_caller_rows`]). What a batch holds besides the
    /// group is the place of each of its rows, 24 bytes or so a row, which
    /// its sizes count at 24 bytes and the row's length: at most the
    /// carry limit, or one name's carry, which fits an empty region.
    fn carry_names(
        &mut self,
        names: Vec<(u32, String, i64)>,
        needs: Option<Vec<u64>>,
        group: &mut Group,
        first: &mut Option<Stop>,
    ) -> std::result::Result<(), Stop> {
        if self.rg().mutated(Mutation::CallerRowsReadPerName) {
            for (s, name, t) in names {
                let op = self.caller_rows_op(s, &name, t);
                self.carry_one(op, group, first)?;
            }
            return Ok(());
        }
        let needs = match needs {
            Some(n) => n,
            None => {
                // The fit is checked while reading (a mutation): the sizes
                // are found the same way, a failure left to the carry.
                let mut needs = vec![0u64; names.len()];
                let walked = self.walk_caller_rows(&names, |i, _, at| needs[i] += row_need(&at));
                if let Err(e) = walked {
                    first.get_or_insert(self.read_stop(e));
                    return Ok(());
                }
                needs
            }
        };
        let limit = self.carry_limit();
        let mut rest = names.into_iter().zip(needs).peekable();
        while rest.peek().is_some() {
            let mut batch = Vec::new();
            let mut bytes = 0u64;
            while let Some((_, n)) = rest.peek() {
                if !batch.is_empty() && bytes.saturating_add(*n) > limit {
                    break;
                }
                bytes = bytes.saturating_add(*n);
                batch.push(rest.next().expect("peeked").0);
            }
            let mut refs: Vec<Vec<(i64, Ref)>> = batch.iter().map(|_| Vec::new()).collect();
            let errors = match self.walk_caller_rows(&batch, |i, ts, at| refs[i].push((ts, at))) {
                Ok(errors) => errors,
                Err(e) => {
                    first.get_or_insert(self.read_stop(e));
                    continue;
                }
            };
            for (((s, name, t), refs), error) in batch.into_iter().zip(refs).zip(errors) {
                let op = match error {
                    Some(e) => Err(e),
                    None => self.caller_rows_op_at(s, &name, t, refs),
                };
                self.carry_one(op, group, first)?;
            }
        }
        Ok(())
    }

    /// Refuse, before anything is written, a victim holding the body of a
    /// document revision that `CarryDocument` cannot restate: one that is
    /// not the first revision with its uuid (§R7.8 finds the first).
    fn refuse_restated_twice(&self, v: u64) -> Result<()> {
        let mut seen = BTreeSet::new();
        for d in &self.catalog.documents {
            let first = seen.insert(d.uuid.as_str());
            if !first && d.content.as_ref().is_some_and(|c| seq_of(c.1.offset) == v) {
                return Err(Error::Message(format!(
                    "document revision {} is not the first with its uuid, and a \
                     CarryDocument cannot restate its body",
                    d.uuid
                )));
            }
        }
        Ok(())
    }

    /// Step 2's streams: each stream with a live row in region `v`, and
    /// its carry's `through_ts`, the newer of the stream's newest row there
    /// and its previous carry's `through_ts`.
    fn streams_in(&self, v: u64) -> Vec<(u32, u32, i64)> {
        let mut out = Vec::new();
        for (&source_id, s) in &self.catalog.sources {
            for (&stream_id, st) in &s.streams {
                let Some(newest) = st
                    .live
                    .iter()
                    .filter(|(_, l)| seq_of(l.record) == v)
                    .map(|(&ts, _)| ts)
                    .next_back()
                else {
                    continue;
                };
                let through = st.carry.map_or(newest, |(_, t)| t.max(newest));
                out.push((source_id, stream_id, through));
            }
        }
        out
    }

    /// The bytes a `CarryRows` of a stream through `through` adds to its
    /// commit, about: each live row at or below it and 32 bytes of meta.
    fn stream_need(&self, source_id: u32, stream_id: u32, through: i64) -> u64 {
        self.catalog.sources[&source_id].streams[&stream_id]
            .live
            .range(..=through)
            .map(|(_, l)| u64::from(l.row.len) + 32)
            .sum()
    }

    /// Step 2's `CarryRows` of one stream: every live row of the stream at
    /// or below `through`, read and checked against its CRC, refused
    /// before a row is read when the rows alone do not fit.
    fn stream_op(&self, source_id: u32, stream_id: u32, through: i64) -> Result<Op<Vec<u8>>> {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        if !r.mutated(Mutation::CarryReadsBeforeFitCheck) {
            self.check_commit_room(self.stream_need(source_id, stream_id, through))?;
        }
        let st = &self.catalog.sources[&source_id].streams[&stream_id];
        let mut rows = Vec::new();
        for (&ts, l) in st.live.range(..=through) {
            let row = m
                .read_vec_at(l.row.offset, l.row.len as usize)
                .map_err(super::io(&self.path, "read a row to carry from"))?;
            if crc32c::crc32c(&row) != l.row.crc {
                return Err(super::corrupt(
                    &self.path.display().to_string(),
                    format!("a live row at {:#x} does not match its CRC", l.row.offset),
                ));
            }
            rows.push(CarryRowOp {
                ts,
                wall_offset: l.wall_offset,
                row,
            });
        }
        if r.mutated(Mutation::CarryReadsBeforeFitCheck) {
            self.check_commit_room(self.stream_need(source_id, stream_id, through))?;
        }
        Ok(Op::CarryRows {
            source_id,
            stream_id,
            through_ts: through,
            rows,
        })
    }

    /// Step 3's blobs: each segment blob in region `v`, data or caller
    /// index, in order of the segment's `last_ts`, with its length.
    fn blobs_in(&self, v: u64) -> Vec<((u32, u32, u64, u8), u64)> {
        let mut out = Vec::new();
        for (&source_id, s) in &self.catalog.sources {
            for (&stream_id, st) in &s.streams {
                for (&seq, g) in &st.segments {
                    if seq_of(g.data.offset) == v {
                        let b = (source_id, stream_id, seq, MOVE_DATA);
                        out.push((g.last_ts, b, u64::from(g.data.len)));
                    }
                    if let Some(i) = g.index.filter(|i| seq_of(i.offset) == v) {
                        let b = (source_id, stream_id, seq, MOVE_INDEX);
                        out.push((g.last_ts, b, u64::from(i.len)));
                    }
                }
            }
        }
        out.sort_by_key(|&(t, b, _)| (t, b));
        out.into_iter().map(|(_, b, len)| (b, len)).collect()
    }

    /// Step 4's caller names: each name with a run in region `v`, and the
    /// newest `last_ts` of its runs there, the carry's `through_ts`.
    fn caller_names_in(&self, v: u64) -> Vec<(u32, String, i64)> {
        let mut out = Vec::new();
        for (&source_id, s) in &self.catalog.sources {
            for (name, n) in &s.caller {
                if let Some(t) = n
                    .runs
                    .iter()
                    .filter(|r| seq_of(r.record) == v)
                    .map(|r| r.last_ts)
                    .max()
                {
                    out.push((source_id, name.clone(), t));
                }
            }
        }
        out
    }

    /// Step 4's documents: the uuid of each revision whose body is in
    /// region `v`.
    fn documents_in(&self, v: u64) -> Vec<String> {
        self.catalog
            .documents
            .iter()
            .filter(|d| d.content.as_ref().is_some_and(|c| seq_of(c.1.offset) == v))
            .map(|d| d.uuid.clone())
            .collect()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl LogWriter {
    /// How the last cleaning pass ended, its victims, and whether §R7.5's
    /// bound held at its end; `None` before any pass.
    #[allow(clippy::type_complexity)]
    pub(crate) fn last_pass(&self) -> Option<LastPass> {
        self.regions.as_deref()?.clean.last.clone()
    }

    /// The step, victim and error of the last cleaning that stopped on a
    /// failure.
    pub(crate) fn last_clean_failure(&self) -> Option<(&'static str, u64, String)> {
        self.regions.as_deref()?.clean.last_failure.clone()
    }

    /// The first pass that reached its cap on victims, or after which
    /// §R7.5's bound did not hold.
    pub(crate) fn clean_violation(&self) -> Option<String> {
        self.regions.as_deref()?.clean.violation.clone()
    }

    /// Passes run, and the most victims one has had.
    pub(crate) fn clean_passes(&self) -> (u64, u64) {
        self.regions
            .as_deref()
            .map_or((0, 0), |r| (r.clean.passes, r.clean.most_victims))
    }

    /// The `seq`s this handle has cleaned in their current use.
    pub(crate) fn cleaned_seqs(&self) -> Vec<u64> {
        self.regions
            .as_deref()
            .map_or_else(Vec::new, |r| r.clean.cleaned.iter().copied().collect())
    }

    /// Write `b` at file offset `at`, past the writer: a test's damage.
    #[cfg(test)]
    pub(crate) fn overwrite_for_test(&mut self, at: u64, b: &[u8]) {
        self.media.write_at(&self.faults, b, at).unwrap();
    }

    /// The failures counted toward the cap (§R6.3) and cleaning's own
    /// count (§R7.4) within the last hour.
    pub(crate) fn failure_counts_for_test(&self) -> (usize, usize) {
        let r = self.rg();
        (r.counted.len(), r.clean_counted.len())
    }

    /// Limit a group of carries to `limit` bytes, whatever the room.
    pub(crate) fn set_carry_limit_for_test(&mut self, limit: Option<u64>) {
        self.rg_mut().clean.carry_limit_for_test = limit;
    }

    /// The number the next record of the log takes.
    pub(crate) fn next_number_for_test(&self) -> u64 {
        self.next_number
    }

    /// Turn this handle's cleaner on or off.
    pub(crate) fn set_cleaning_here(&mut self, on: bool) {
        if let Some(r) = self.regions.as_deref_mut() {
            r.clean.on = on;
        }
    }

    /// Keep left head regions for a writer open (`false`), as before the
    /// writer freed them while it ran.
    pub(crate) fn set_free_heads_for_test(&mut self, on: bool) {
        if let Some(r) = self.regions.as_deref_mut() {
            r.clean.free_heads = on;
        }
    }

    /// The loop's test's two sums (§R7.4).
    pub(crate) fn clean_test_sums(&self) -> Option<(u64, u64)> {
        let head_end = self.end_file();
        self.regions.as_deref().map(|r| r.test_sums(head_end))
    }

    /// Whether the region `seq`, closed, waits.
    pub(crate) fn waits_for_test(&self, seq: u64) -> bool {
        self.rg().waits(seq)
    }
}
