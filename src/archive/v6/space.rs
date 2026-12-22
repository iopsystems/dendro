//! The writer's space accounting (FORMAT-v6.md §10): which records are dead
//! (§10.2), which runs of them to punch (§10.3), and what `space_stats`
//! reports (§10.7).
//!
//! A record's live content is counted as pins: a byte offset inside the
//! record that the catalog still names. A live row's `ref`, a segment's data
//! and caller index `ref`s, a caller-row run's record offset, and a
//! stream's `rows_from` record offset are pins; a stream's `carry` offset
//! is not (§10.4). A record with
//! no pin, no `PutDocument` and not the header or the newest index holds
//! nothing the catalog needs; it is "content-dead", and that never reverses,
//! because every later pin is in a later record. A content-dead record is
//! dead once it lies before the newest durable index and that index's
//! `LiveRecords` does not list it; until then it is awaiting an index.
//!
//! The writer adds each record it appends to the table. A writer that opens a file
//! learns the records before the newest index by walking the file from the
//! header ([`walk`]), stepping over punched holes and the dead fragments
//! beside them.

use std::collections::{BTreeMap, BTreeSet};

use super::catalog::{Catalog, Stream};
use super::io::ReadAt;
use super::ops::Op;
use super::record::{read_framed, Framed, Kind, SYNC};

/// §10.1: the preallocation chunk of a copy (conversion, snapshot, the
/// rebase before its rename).
pub(crate) const CHUNK: u64 = 16 << 20;
/// §10.1: a live writer extends the file's length to the next multiple of
/// this past an append that crosses it, with zeros. A reader's backward
/// search steps over the zeros at the end of the file (§4.2 step 2); §10.5
/// bounds them.
pub(crate) const EXTEND_CHUNK: u64 = 8 << 20;
/// §10.3: after a commit that kills records, a run is punched once its whole
/// blocks not yet punched total this much.
pub(crate) const PUNCH_RUN: u64 = 1 << 20;
/// §4.3: an index once `punchable_bytes` reaches this.
pub(crate) const INDEX_PUNCHABLE: u64 = 4 << 20;
/// §10.4: rows are carried forward once the records holding live rows total
/// more than this and more than [`CARRY_FACTOR_HALVES`] / 2 times what a
/// carry of those rows would write.
pub(crate) const CARRY_FLOOR: u64 = 8 << 20;
/// §10.4: the factor, in halves: 3 is 1.5x.
pub(crate) const CARRY_FACTOR_HALVES: u64 = 3;
/// §10.4: what a `CarryRows` writes for a row besides its bytes: `ts`,
/// `wall_offset` and the blob reference (offset, length, CRC).
pub(crate) const CARRY_ROW_OVERHEAD: u64 = 32;
/// §10.4: what a `CarryRows` writes for a stream besides its rows: the
/// operation's code and length, `source_id`, `stream_id`, `through_ts` and
/// `count`.
pub(crate) const CARRY_STREAM_OVERHEAD: u64 = 25;

fn round_up(n: u64, block: u64) -> u64 {
    n.div_ceil(block).saturating_mul(block)
}

fn round_down(n: u64, block: u64) -> u64 {
    n / block * block
}

/// Disjoint byte ranges, merged when they touch, with the total of their
/// lengths and of the whole blocks inside each.
#[derive(Debug, Clone, Default)]
pub(crate) struct RangeSet {
    map: BTreeMap<u64, u64>,
    block: u64,
    len: u64,
    whole: u64,
}

impl RangeSet {
    pub(crate) fn new(block: u64) -> Self {
        RangeSet {
            map: BTreeMap::new(),
            block,
            len: 0,
            whole: 0,
        }
    }

    fn whole_of(&self, lo: u64, hi: u64) -> u64 {
        round_down(hi, self.block).saturating_sub(round_up(lo, self.block))
    }

    /// Add `[lo, hi)`, merging it with every range it overlaps or touches.
    pub(crate) fn insert(&mut self, mut lo: u64, mut hi: u64) {
        if lo >= hi {
            return;
        }
        let touching: Vec<(u64, u64)> = self
            .map
            .range(..=hi)
            .rev()
            .take_while(|(_, &e)| e >= lo)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in touching {
            self.map.remove(&s);
            self.len -= e - s;
            self.whole -= self.whole_of(s, e);
            lo = lo.min(s);
            hi = hi.max(e);
        }
        self.add(lo, hi);
    }

    fn add(&mut self, lo: u64, hi: u64) {
        if lo < hi {
            self.map.insert(lo, hi);
            self.len += hi - lo;
            self.whole += self.whole_of(lo, hi);
        }
    }

    /// Take `[lo, hi)` out.
    pub(crate) fn remove(&mut self, lo: u64, hi: u64) {
        if lo >= hi {
            return;
        }
        let overlapping: Vec<(u64, u64)> = self
            .map
            .range(..hi)
            .rev()
            .take_while(|(_, &e)| e > lo)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in overlapping {
            self.map.remove(&s);
            self.len -= e - s;
            self.whole -= self.whole_of(s, e);
            self.add(s, lo.min(e));
            self.add(hi.max(s), e);
        }
    }

    /// The total length.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// The bytes of whole blocks inside the ranges.
    pub(crate) fn whole(&self) -> u64 {
        self.whole
    }

    /// The whole-block span of each range holding at least `min` bytes of
    /// whole blocks, as `[lo, hi)`.
    pub(crate) fn whole_spans(&self, min: u64) -> Vec<(u64, u64)> {
        let min = min.max(1);
        self.map
            .iter()
            .filter(|&(&s, &e)| self.whole_of(s, e) >= min)
            .map(|(&s, &e)| (round_up(s, self.block), round_down(e, self.block)))
            .collect()
    }
}

/// A content pin's kind: a live row counts toward §10.4 and §10.7's
/// `wal_record_bytes`; anything else keeps the record live outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Pin {
    Row(u32),
    Other,
}

/// Every pin of one stream, as `(file offset, pin)`.
fn stream_pins(st: &Stream, out: &mut Vec<(u64, Pin)>) {
    for seg in st.segments.values() {
        out.push((seg.data.offset, Pin::Other));
        if let Some(i) = seg.index {
            out.push((i.offset, Pin::Other));
        }
    }
    for r in st.live.values() {
        out.push((r.row.offset, Pin::Row(r.row.len)));
    }
    // `st.carry` is not a pin: open applies its offset and `through_ts`
    // to the rows `LiveRecords` lists (§5.1), from the index, without
    // reading the carry's record. That record is live while it holds a
    // live row, like any other (§10.4).
    if let Some(at) = st.rows_from {
        out.push((at, Pin::Other));
    }
}

/// What a commit can change the pins of.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Touched {
    Stream(u32, u32),
    Caller(u32, String),
}

fn touched_pins(c: &Catalog, t: &Touched, out: &mut Vec<(u64, Pin)>) {
    match t {
        Touched::Stream(source, stream) => {
            if let Some(st) = c.sources.get(source).and_then(|s| s.streams.get(stream)) {
                stream_pins(st, out);
            }
        }
        Touched::Caller(source, name) => {
            if let Some(n) = c.sources.get(source).and_then(|s| s.caller.get(name)) {
                out.extend(n.runs.iter().map(|r| (r.record, Pin::Other)));
            }
        }
    }
}

/// The pins a commit can change, as they are before it: what
/// [`Space::on_commit`] compares the catalog after the commit with. Taken
/// before the writer applies the commit in place.
#[derive(Debug)]
pub(crate) struct PinsBefore {
    touched: BTreeSet<Touched>,
    pins: Vec<(u64, Pin)>,
}

impl PinsBefore {
    pub(crate) fn of<B>(ops: &[Op<B>], before: &Catalog) -> Self {
        let touched = touched_by(ops);
        let mut pins = Vec::new();
        for t in &touched {
            touched_pins(before, t, &mut pins);
        }
        PinsBefore { touched, pins }
    }
}

/// Every pin of a catalog.
pub(crate) fn all_pins(c: &Catalog) -> Vec<(u64, Pin)> {
    let mut out = Vec::new();
    for s in c.sources.values() {
        for st in s.streams.values() {
            stream_pins(st, &mut out);
        }
        for n in s.caller.values() {
            out.extend(n.runs.iter().map(|r| (r.record, Pin::Other)));
        }
    }
    out
}

fn touched_by<B>(ops: &[Op<B>]) -> BTreeSet<Touched> {
    let mut t = BTreeSet::new();
    for op in ops {
        match op {
            Op::WalRows { source_id, rows } => {
                for r in rows {
                    t.insert(Touched::Stream(*source_id, r.stream_id));
                }
            }
            Op::CarryRows {
                source_id,
                stream_id,
                ..
            }
            | Op::SegmentIndex {
                source_id,
                stream_id,
                ..
            }
            | Op::RetireRows {
                source_id,
                stream_id,
                ..
            }
            | Op::ResetStream {
                source_id,
                stream_id,
                ..
            } => {
                t.insert(Touched::Stream(*source_id, *stream_id));
            }
            Op::Segment(s) => {
                t.insert(Touched::Stream(s.source_id, s.stream_id));
            }
            Op::DropSegments {
                source_id,
                segments,
            } => {
                for (stream_id, _) in segments {
                    t.insert(Touched::Stream(*source_id, *stream_id));
                }
            }
            Op::CallerRows {
                source_id, name, ..
            }
            | Op::DropCallerRows {
                source_id, name, ..
            } => {
                t.insert(Touched::Caller(*source_id, name.clone()));
            }
            _ => {}
        }
    }
    t
}

/// Whether a record holds a `PutDocument`: document revisions are kept
/// forever (§10.2).
pub(crate) fn holds_document<B>(ops: &[Op<B>]) -> bool {
    ops.iter().any(|op| matches!(op, Op::PutDocument(_)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Live,
    Awaiting,
}

#[derive(Debug, Clone)]
struct Rec {
    len: u64,
    kind: u8,
    keep: bool,
    rows: u32,
    others: u32,
    status: Status,
}

impl Rec {
    fn pinned(&self) -> bool {
        self.rows > 0 || self.others > 0 || self.keep || self.kind == Kind::Header as u8
    }

    /// Whether the record holds live rows and nothing else, so that
    /// carrying its rows frees it (§10.4).
    fn rows_only(&self) -> bool {
        self.rows > 0 && self.others == 0 && !self.keep
    }
}

/// Counts of refused and failed space calls, rebases, and the reason the
/// last rebase at close was skipped (§10.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) preallocations_refused: u64,
    pub(crate) preallocations_failed: u64,
    pub(crate) punches_refused: u64,
    pub(crate) punches_failed: u64,
    pub(crate) rebases: u64,
    pub(crate) rebases_skipped: u64,
    pub(crate) last_rebase_skipped: Option<String>,
}

/// The writer's space state between steps (§10.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stats {
    pub(crate) live_bytes: u64,
    pub(crate) wal_record_bytes: u64,
    pub(crate) oldest_wal_record_ts: Option<i64>,
    pub(crate) awaiting_index_bytes: u64,
    pub(crate) dead_bytes: u64,
    pub(crate) punched_bytes: u64,
    pub(crate) punchable_bytes: u64,
    pub(crate) last_commit_punchable_increase: u64,
    pub(crate) block: u64,
    pub(crate) counts: Counts,
}

/// The writer's record table and dead-record state for one file.
#[derive(Debug, Clone)]
pub(crate) struct Space {
    pub(crate) block: u64,
    /// Every record not yet dead, by offset.
    records: BTreeMap<u64, Rec>,
    awaiting: BTreeSet<u64>,
    /// Dead bytes not yet punched.
    dead: RangeSet,
    /// Dead or awaiting bytes not yet punched.
    gone: RangeSet,
    newest_index: u64,
    /// The newest durable index's `LiveRecords`.
    durable_live: BTreeSet<u64>,
    punched: u64,
    live_bytes: u64,
    awaiting_bytes: u64,
    /// Bytes of the records that hold live rows and nothing else
    /// ([`Rec::rows_only`]), and of every live row (§10.4). A record that
    /// also holds a segment, a document or a stream's newest reset stays
    /// live after its rows are carried, so it is not counted.
    row_record_bytes: u64,
    row_bytes: u64,
    /// The number of live rows.
    row_count: u64,
    /// The records that hold live rows and nothing else, oldest first.
    row_records: BTreeSet<u64>,
    /// Where the preallocated range ends (§10.1).
    pub(crate) prealloc_end: u64,
    pub(crate) can_prealloc: bool,
    pub(crate) can_punch: bool,
    pub(crate) counts: Counts,
    last_increase: u64,
}

/// A record the walk or an append adds to the table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Added {
    pub(crate) offset: u64,
    pub(crate) len: u64,
    pub(crate) kind: u8,
    pub(crate) keep: bool,
}

impl Space {
    /// The state of a new file: the header and the empty index after it.
    pub(crate) fn fresh(block: u64, header_len: u64, index_at: u64, index_len: u64) -> Space {
        let mut s = Space::empty(block, index_at + index_len);
        s.add(Added {
            offset: index_at - header_len,
            len: header_len,
            kind: Kind::Header as u8,
            keep: true,
        });
        s.add(Added {
            offset: index_at,
            len: index_len,
            kind: Kind::Index as u8,
            keep: false,
        });
        s.newest_index = index_at;
        s
    }

    /// The state of a file holding only its header, as a rebase starts one
    /// (§10.6 step 2).
    pub(crate) fn header_only(block: u64, header_len: u64) -> Space {
        let mut s = Space::empty(block, super::record::HEADER_OFFSET + header_len);
        s.add(Added {
            offset: super::record::HEADER_OFFSET,
            len: header_len,
            kind: Kind::Header as u8,
            keep: true,
        });
        s
    }

    fn empty(block: u64, end: u64) -> Space {
        Space {
            block,
            records: BTreeMap::new(),
            awaiting: BTreeSet::new(),
            dead: RangeSet::new(block),
            gone: RangeSet::new(block),
            newest_index: 0,
            durable_live: BTreeSet::new(),
            punched: 0,
            live_bytes: 0,
            awaiting_bytes: 0,
            row_record_bytes: 0,
            row_bytes: 0,
            row_count: 0,
            row_records: BTreeSet::new(),
            prealloc_end: end,
            can_prealloc: true,
            can_punch: true,
            counts: Counts::default(),
            last_increase: 0,
        }
    }

    /// The state of an opened file: `walked` is every record the walk found
    /// from the header to the end of the log, in order; `gaps` the byte
    /// ranges between them, each split into the parts that are holes and
    /// the parts that hold bytes; `pins` the catalog's pins; `index_at` and
    /// `durable_live` the newest index and its `LiveRecords`.
    ///
    /// A gap is left alone (neither dead nor counted as punched, and
    /// nothing in it is punched) when it holds a pin, when it ends after
    /// the newest index starts, or when it holds an offset the newest
    /// index lists in `LiveRecords`. In each case the walk could not frame
    /// bytes the archive may still need.
    pub(crate) fn opened(
        block: u64,
        end: u64,
        walked: &[Added],
        gaps: &[Gap],
        pins: &[(u64, Pin)],
        index_at: u64,
        durable_live: BTreeSet<u64>,
    ) -> Space {
        let mut s = Space::empty(block, end);
        s.newest_index = index_at;
        s.durable_live = durable_live;
        for a in walked {
            s.add(*a);
        }
        let mut sorted: Vec<u64> = pins.iter().map(|p| p.0).collect();
        sorted.sort_unstable();
        let holds_pin = |lo: u64, hi: u64| {
            let i = sorted.partition_point(|&p| p < lo);
            sorted.get(i).is_some_and(|&p| p < hi)
        };
        for g in gaps {
            if holds_pin(g.lo, g.hi)
                || g.hi > index_at
                || s.durable_live.range(g.lo..g.hi).next().is_some()
            {
                continue;
            }
            for &(lo, hi, hole) in &g.parts {
                if hole {
                    s.punched += hi - lo;
                } else {
                    s.dead.insert(lo, hi);
                    s.gone.insert(lo, hi);
                }
            }
        }
        for &(at, pin) in pins {
            s.pin(at, pin, 1);
        }
        let offsets: Vec<u64> = s.records.keys().copied().collect();
        for at in offsets {
            s.evaluate(at);
        }
        s
    }

    /// Count the 64 bytes at `at`, where the open stepped over a lost sync marker
    /// (FORMAT-v6 §2.4), as dead. They hold no record, so they are dead at once
    /// instead of awaiting an index. A block holding them is punched once the rest
    /// of the block is dead; the commits around them die only after a newer index.
    pub(crate) fn lost_marker(&mut self, at: u64) {
        let end = at + super::log::MARKER_LEN;
        self.dead.insert(at, end);
        self.gone.insert(at, end);
    }

    fn add(&mut self, a: Added) {
        self.records.insert(
            a.offset,
            Rec {
                len: a.len,
                kind: a.kind,
                keep: a.keep,
                rows: 0,
                others: 0,
                status: Status::Live,
            },
        );
        self.live_bytes += a.len;
    }

    /// The offset of the record holding byte `at`, if the table has one.
    fn holder(&self, at: u64) -> Option<u64> {
        let (&off, r) = self.records.range(..=at).next_back()?;
        (at < off + r.len).then_some(off)
    }

    /// Add (`n == 1`) or remove (`n == -1`) a pin.
    fn pin(&mut self, at: u64, pin: Pin, n: i32) {
        if let Pin::Row(len) = pin {
            if n > 0 {
                self.row_bytes += u64::from(len);
                self.row_count += 1;
            } else {
                self.row_bytes = self.row_bytes.saturating_sub(u64::from(len));
                self.row_count = self.row_count.saturating_sub(1);
            }
        }
        let Some(off) = self.holder(at) else { return };
        let r = self.records.get_mut(&off).expect("holder is in the table");
        let was = r.rows_only();
        match pin {
            Pin::Row(_) => r.rows = r.rows.saturating_add_signed(n),
            Pin::Other => r.others = r.others.saturating_add_signed(n),
        }
        // A record enters or leaves the set as its rows or its other pins
        // change: a record holding a row and a segment joins once the
        // segment is dropped.
        match (was, r.rows_only()) {
            (false, true) => {
                self.row_record_bytes += r.len;
                self.row_records.insert(off);
            }
            (true, false) => {
                self.row_record_bytes -= r.len;
                self.row_records.remove(&off);
            }
            _ => {}
        }
    }

    /// Classify the record at `at` after its pins changed.
    fn evaluate(&mut self, at: u64) {
        let Some(r) = self.records.get(&at) else {
            return;
        };
        if r.pinned() || at == self.newest_index {
            return;
        }
        let len = r.len;
        let was = r.status;
        if at < self.newest_index && !self.durable_live.contains(&at) {
            self.records.remove(&at);
            match was {
                Status::Live => self.live_bytes -= len,
                Status::Awaiting => {
                    self.awaiting_bytes -= len;
                    self.awaiting.remove(&at);
                }
            }
            self.dead.insert(at, at + len);
            self.gone.insert(at, at + len);
        } else if was == Status::Live {
            self.records.get_mut(&at).expect("present").status = Status::Awaiting;
            self.live_bytes -= len;
            self.awaiting_bytes += len;
            self.awaiting.insert(at);
            self.gone.insert(at, at + len);
        }
    }

    /// Account for a commit appended at `offset`: its record, then the pins
    /// it added and removed between `before`, taken before it was applied,
    /// and `after`.
    pub(crate) fn on_commit(&mut self, added: Added, before: PinsBefore, after: &Catalog) {
        let start = self.gone.whole();
        self.add(added);
        let PinsBefore {
            touched,
            pins: mut old,
        } = before;
        let mut new = Vec::new();
        for t in &touched {
            touched_pins(after, t, &mut new);
        }
        old.sort_unstable();
        new.sort_unstable();
        let (mut i, mut j) = (0, 0);
        let mut removed = Vec::new();
        while i < old.len() || j < new.len() {
            match (old.get(i), new.get(j)) {
                (Some(a), Some(b)) if a == b => {
                    i += 1;
                    j += 1;
                }
                (Some(a), Some(b)) if a < b => {
                    removed.push(*a);
                    i += 1;
                }
                (Some(a), None) => {
                    removed.push(*a);
                    i += 1;
                }
                (_, Some(b)) => {
                    self.pin(b.0, b.1, 1);
                    j += 1;
                }
                (None, None) => unreachable!(),
            }
        }
        let mut check = vec![added.offset];
        for (at, pin) in removed {
            self.pin(at, pin, -1);
            if let Some(off) = self.holder(at) {
                check.push(off);
            }
        }
        for at in check {
            self.evaluate(at);
        }
        self.last_increase = self.gone.whole().saturating_sub(start);
    }

    /// Account for a record that holds nothing the catalog names: a sync
    /// marker, `Closed`, `Superseded`.
    pub(crate) fn on_empty(&mut self, added: Added) {
        let start = self.gone.whole();
        self.add(added);
        self.evaluate(added.offset);
        self.last_increase = self.gone.whole().saturating_sub(start);
    }

    /// Account for an index appended and synced at `added.offset` whose
    /// `LiveRecords` is `live`: the index before it, and every record
    /// awaiting an index that `live` does not list, are now dead.
    pub(crate) fn on_index(&mut self, added: Added, live: BTreeSet<u64>) {
        let start = self.gone.whole();
        self.add(added);
        let old = std::mem::replace(&mut self.newest_index, added.offset);
        self.durable_live = live;
        self.evaluate(old);
        let waiting: Vec<u64> = self.awaiting.iter().copied().collect();
        for at in waiting {
            self.evaluate(at);
        }
        self.last_increase = self.gone.whole().saturating_sub(start);
    }

    /// The runs to punch now: after a commit, those with at least
    /// [`PUNCH_RUN`] bytes of whole blocks not yet punched; after an index,
    /// every run with a whole block (§10.3).
    pub(crate) fn to_punch(&self, after_index: bool) -> Vec<(u64, u64)> {
        // `whole` is kept as ranges change, so a commit with less than a
        // run of whole blocks dead skips the scan of every range.
        if !self.can_punch || (!after_index && self.dead.whole() < PUNCH_RUN) {
            return Vec::new();
        }
        self.dead
            .whole_spans(if after_index { self.block } else { PUNCH_RUN })
    }

    /// Record that `[lo, hi)` was punched.
    pub(crate) fn punched(&mut self, lo: u64, hi: u64) {
        self.dead.remove(lo, hi);
        self.gone.remove(lo, hi);
        self.punched += hi - lo;
    }

    /// After an index whose punching ran, §10.7's increase is zero.
    pub(crate) fn index_punched(&mut self) {
        self.last_increase = 0;
    }

    /// §10.7's `punchable_bytes`.
    pub(crate) fn punchable(&self) -> u64 {
        self.gone.whole()
    }

    pub(crate) fn punched_bytes(&self) -> u64 {
        self.punched
    }

    /// §10.7's `live_bytes`: records not dead and not awaiting an index.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn live_bytes(&self) -> u64 {
        self.live_bytes
    }

    /// Whether the records holding live rows and nothing else exceed
    /// `floor`: the first half of §10.4's test, which needs no count of
    /// streams.
    pub(crate) fn carry_over_floor(&self, floor: u64) -> bool {
        self.row_record_bytes > floor
    }

    /// §10.4's test, given the number of streams with a live row: the
    /// records holding live rows and nothing else exceed the floor and
    /// [`CARRY_FACTOR_HALVES`] / 2 times what carrying every live row would
    /// write, with [`CARRY_ROW_OVERHEAD`] per row and
    /// [`CARRY_STREAM_OVERHEAD`] per stream. A carry of every live row
    /// writes that estimate plus one record's framing, which the floor
    /// covers, so a carry does not by itself make the next one due.
    pub(crate) fn carry_due(&self, floor: u64, streams: u64) -> bool {
        let carried = self
            .row_bytes
            .saturating_add(self.row_count.saturating_mul(CARRY_ROW_OVERHEAD))
            .saturating_add(streams.saturating_mul(CARRY_STREAM_OVERHEAD));
        self.carry_over_floor(floor)
            && u128::from(self.row_record_bytes) * 2
                > u128::from(carried) * u128::from(CARRY_FACTOR_HALVES)
    }

    /// The oldest record holding live rows and nothing else.
    pub(crate) fn oldest_row_record(&self) -> Option<u64> {
        self.row_records.first().copied()
    }

    /// §10.7's fields, from this state and `catalog`.
    pub(crate) fn stats(&self, catalog: &Catalog) -> Stats {
        let wal_bytes = self.row_record_bytes;
        let oldest = self.row_records.first().copied();
        let oldest_wal_record_ts = oldest.and_then(|at| {
            catalog
                .sources
                .values()
                .flat_map(|s| s.streams.values())
                .flat_map(|st| st.live.iter())
                .filter(|(_, r)| r.record == at)
                .map(|(&ts, _)| ts)
                .max()
        });
        Stats {
            live_bytes: self.live_bytes,
            wal_record_bytes: wal_bytes,
            oldest_wal_record_ts,
            awaiting_index_bytes: self.awaiting_bytes,
            dead_bytes: self.dead.len(),
            punched_bytes: self.punched,
            punchable_bytes: self.gone.whole(),
            last_commit_punchable_increase: self.last_increase,
            block: self.block,
            counts: self.counts.clone(),
        }
    }
}

/// A byte range between two records the walk framed, as `(lo, hi, hole)`
/// parts: `hole` when the filesystem reports no data there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Gap {
    pub(crate) lo: u64,
    pub(crate) hi: u64,
    pub(crate) parts: Vec<(u64, u64, bool)>,
}

/// What [`walk`] found.
#[derive(Debug, Default)]
pub(crate) struct Walked {
    pub(crate) records: Vec<Framed>,
    pub(crate) gaps: Vec<Gap>,
}

/// How far a walk scans for the next record in one read.
const SCAN_CHUNK: usize = 1 << 20;

/// Walk the records from `from` to `end`, stepping over what does not
/// frame: punched holes (found with [`ReadAt::data_from`]) and the dead fragments
/// a punch leaves at a run's ends (§10.3). After a byte range that does
/// not frame, the next record is the first 8-aligned offset holding a
/// record that frames and is numbered above the last one found.
///
/// Used by the writer's open to rebuild its record table (§8.1) and by
/// `verify(Full)` (§12.5). The writer punches nothing in a gap that holds a
/// byte the catalog names, and `verify` reports a gap whose whole blocks
/// are not all holes or zeros.
pub(crate) fn walk<R: ReadAt + ?Sized>(r: &R, from: u64, end: u64) -> std::io::Result<Walked> {
    let mut out = Walked::default();
    let mut at = from;
    let mut last: Option<u64> = None;
    while at < end {
        if let Some(f) = read_framed(r, at, end)? {
            if last.is_none_or(|n| f.head.number > n) {
                last = Some(f.head.number);
                at = f.end();
                out.records.push(f);
                continue;
            }
        }
        let lo = at;
        let mut parts = Vec::new();
        let found = scan(r, at, end, last, &mut parts)?;
        let hi = found.as_ref().map_or(end, |f| f.offset);
        out.gaps.push(Gap { lo, hi, parts });
        match found {
            Some(f) => {
                last = Some(f.head.number);
                at = f.end();
                out.records.push(f);
            }
            None => break,
        }
    }
    Ok(out)
}

/// The first 8-aligned offset at or after `from` holding a record that
/// frames and is numbered above `last`, stepping over holes. Each byte range
/// it passes is pushed to `parts`: `true` for a hole, `false` for bytes.
fn scan<R: ReadAt + ?Sized>(
    r: &R,
    from: u64,
    end: u64,
    last: Option<u64>,
    parts: &mut Vec<(u64, u64, bool)>,
) -> std::io::Result<Option<Framed>> {
    let sync = SYNC.to_le_bytes();
    let mut at = from.next_multiple_of(8).min(end);
    let mut bytes_from = from;
    let mut buf = vec![0u8; SCAN_CHUNK];
    while at < end {
        let d = r.data_from(at)?.next_multiple_of(8).min(end).max(at);
        if d > at {
            if at > bytes_from {
                parts.push((bytes_from, at, false));
            }
            parts.push((at, d, true));
            at = d;
            bytes_from = d;
            continue;
        }
        let n = usize::try_from((end - at).min(SCAN_CHUNK as u64)).expect("at most a chunk");
        r.read_exact_at(&mut buf[..n], at)?;
        let mut i = 0;
        while i + 4 <= n {
            if buf[i..i + 4] == sync {
                let off = at + i as u64;
                if let Some(f) = read_framed(r, off, end)? {
                    if last.is_none_or(|l| f.head.number > l) {
                        if off > bytes_from {
                            parts.push((bytes_from, off, false));
                        }
                        return Ok(Some(f));
                    }
                }
            }
            i += 8;
        }
        at += n as u64;
    }
    if end > bytes_from {
        parts.push((bytes_from, end, false));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_set_merges_touching_ranges_and_counts_whole_blocks() {
        let mut s = RangeSet::new(4096);
        s.insert(100, 5000);
        assert_eq!((s.len(), s.whole()), (4900, 0));
        s.insert(5000, 9000);
        assert_eq!((s.len(), s.whole()), (8900, 4096));
        s.insert(9000, 9000);
        assert_eq!(s.whole_spans(1), vec![(4096, 8192)]);
        s.remove(4096, 8192);
        assert_eq!((s.len(), s.whole()), (8900 - 4096, 0));
        // A later range beside a leftover fragment brings its block back.
        s.insert(9000, 12288);
        assert_eq!(s.whole_spans(1), vec![(8192, 12288)]);
        s.insert(0, 20000);
        assert_eq!((s.len(), s.whole()), (20000, 16384));
    }

    #[test]
    fn removing_from_the_middle_of_a_range_leaves_both_ends() {
        let mut s = RangeSet::new(10);
        s.insert(0, 100);
        s.remove(20, 50);
        assert_eq!(s.len(), 70);
        assert_eq!(s.whole_spans(1), vec![(0, 20), (50, 100)]);
    }

    /// A file of block 4096 with a header at 0, an index at `index_at`,
    /// and a gap of bytes (no holes) over blocks 1 and 2.
    fn opened_with_gap(index_at: u64, pins: &[(u64, Pin)], live: &[u64]) -> Space {
        let walked = [
            Added {
                offset: 0,
                len: 100,
                kind: Kind::Header as u8,
                keep: true,
            },
            Added {
                offset: index_at,
                len: 100,
                kind: Kind::Index as u8,
                keep: false,
            },
        ];
        let gaps = [Gap {
            lo: 4096,
            hi: 3 * 4096,
            parts: vec![(4096, 3 * 4096, false)],
        }];
        Space::opened(
            4096,
            4 * 4096 + 100,
            &walked,
            &gaps,
            pins,
            index_at,
            live.iter().copied().collect(),
        )
    }

    #[test]
    fn an_opened_gap_before_the_index_holding_nothing_named_is_dead() {
        let s = opened_with_gap(4 * 4096, &[], &[]);
        assert_eq!(s.to_punch(true), vec![(4096, 3 * 4096)]);
        assert_eq!(s.punchable(), 2 * 4096);
    }

    #[test]
    fn an_opened_gap_holding_a_pinned_byte_is_not_dead() {
        let s = opened_with_gap(4 * 4096, &[(5000, Pin::Row(10))], &[]);
        assert_eq!(s.to_punch(true), Vec::<(u64, u64)>::new());
        assert_eq!(s.punchable(), 0);
        let s = opened_with_gap(4 * 4096, &[(5000, Pin::Other)], &[]);
        assert_eq!(s.to_punch(true), Vec::<(u64, u64)>::new());
    }

    #[test]
    fn an_opened_gap_after_the_newest_index_is_not_dead() {
        let s = opened_with_gap(1000, &[], &[]);
        assert_eq!(s.to_punch(true), Vec::<(u64, u64)>::new());
        assert_eq!(s.punchable(), 0);
    }

    #[test]
    fn an_opened_gap_holding_a_listed_live_record_is_not_dead() {
        let s = opened_with_gap(4 * 4096, &[], &[8192]);
        assert_eq!(s.to_punch(true), Vec::<(u64, u64)>::new());
        assert_eq!(s.punchable(), 0);
    }
}
