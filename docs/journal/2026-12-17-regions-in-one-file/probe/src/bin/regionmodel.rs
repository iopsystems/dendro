//! Option B of the segments-versus-rebase entry, fixed regions inside one
//! file, with each free region punched while it waits for reuse. A copy of
//! that entry's `segmodel.rs` with these changes, and no others:
//!
//! - every region starts with a 4,096-byte header, counted in its bytes;
//! - every head region starts with a full `Index` (and gets one every
//!   16 MiB inside it, §4.3's cadence, which a region of 16 MiB or less
//!   never reaches); cold regions start with none;
//! - a freed region holds no allocated bytes (it is punched), and the
//!   file never shrinks: `alloc` is the regions in use, `apparent` is the
//!   highest region ever used, whole;
//! - a copy record is at most 4 MiB or half a region, whichever is less.
//!
//! Options added in the design's second round, by environment variable.
//! Unset, the model is the first round's, byte for byte, so that
//! `model-results.txt` still reproduces:
//!
//! - `REGION_ZEROS_MIB=Z`: the zeros ahead of the log in the head region
//!   (draft §R7.5). After each commit in the head, when the zeros written
//!   so far end within Z MiB of the log's end, the next Z MiB (or the rest
//!   of the region) of zeros is written. They are allocated, so they count
//!   in the allocated figure, and are punched when the writer leaves the
//!   region. They do not count in the cleaner's trigger, which compares
//!   the bytes written into regions in use with F times the live bytes.
//! - `REGION_CARRY=stream`: cleaning restates every live row of a stream
//!   at or below the newest of its rows in the victim, wherever those rows
//!   are, as `CarryRows` under FORMAT-v6 §3.2 requires (a carry supersedes
//!   every earlier row of the stream at or below `through_ts`). The default,
//!   `victim`, restates only the victim's rows, which §3.2 does not allow.
//!   Its `CarryRows` commits are split between streams, each at most the
//!   copy batch (one stream's carry is one operation, whatever its size).
//! - `REGION_INDEX_SOURCES=k`: the `Index`'s fixed part is k times the
//!   fitted one-source figure, for a file with k sources of the recording's
//!   metadata (the rows are the same).
//!
//! Options added in the third round, for the long-recording `Index` limit.
//! Neither changes the `RESULT` line, and unset they change nothing:
//!
//! - `REGION_INDEX_SEQ=1`: each `Segments` entry is 72 bytes, not 64 (its
//!   data `ref` gains the region's `seq`, draft §R3), and every `Index`
//!   has a `Regions` section (`u32 count`, 29 bytes per region in use,
//!   `u64 high_seq`).
//! - `REGION_INDEX_LOG=N`: every N ticks, print a line
//!   `INDEX t <tick> live_segs <n> index_bytes <b> regions <r>` (the size
//!   an `Index` written then would have). A record that would overflow a
//!   region prints `OVERFLOW t <tick> bytes <b> written <w> live_segs <n>`
//!   and ends the run, in place of the assertion. The line also gives
//!   the `Index` bytes and all bytes appended since the previous line,
//!   and the allocated bytes and live bytes now.
//! - `REGION_INDEX_CHANGE=1`: an `Index` inside a head region (a
//!   cleaning's, §R7.4 step 1) that does not fit the rest of the region is
//!   written as the opening `Index` of a new head region, which covers the
//!   victim just as well. Unset, the model changes region and then writes
//!   both, so it needs two `Index` records to fit one region.
//! - `REGION_INDEX_PARTS=T`: the fix the third round recommends. Before
//!   an `Index` is written, while it would exceed T KiB,
//!   the oldest 14,563 live `Segments` entries (1 MiB at 72 bytes) are
//!   frozen into a part, and the `Index` names the part (32 bytes) in
//!   their place. A part's bytes are appended once and stay live; they are
//!   counted in the allocated, live and `Index` figures, but not placed
//!   in a region (2.3 MB a day for the recording, so a region or two a
//!   week). That is right only for a recording that drops nothing, which
//!   is the only kind it is run on.
//!
//! Options added in the fourth round, for the parts' frozen entries. Unset,
//! they change nothing:
//!
//! - `REGION_PART_EDITS=1` (with `REGION_INDEX_PARTS`): a part holds named
//!   segments, the oldest unfrozen live ones by `last_ts`. A segment of a
//!   part that retention drops or cleaning moves is an edit: the `Index`
//!   marks its entry dead in the part's bitmap (entries/8 bytes, written
//!   from a part's first edit on) and states a moved segment's entry
//!   inline again, 72 bytes, until a later part takes it. Each part's
//!   `Index` entry gains 4 bytes (its entry count). Fifth round: whether
//!   a part is dropped or rewritten is decided when an `Index` is
//!   written, as the draft's §R3.1 says, not at each edit. A part with
//!   every entry dead is dropped; a part whose dead entries, less those
//!   that form a prefix of the part by `last_ts` (retention's drops), are
//!   half or more of its entries is rewritten: its live entries go back
//!   inline, and the same `Index` freezes them into new parts (appended
//!   again). A dropped or rewritten part's bytes stop counting at that
//!   `Index`, where the draft holds them until the next region change, a
//!   few minutes at most in these runs.
//! - `REGION_META_PARTS=1` (with `REGION_INDEX_PARTS`): after segment
//!   entries, while the `Index` exceeds the cap, a source's metadata (the
//!   recording's map, keys and values, 8 bytes each of framing) moves into
//!   a part of its own, one source at a time; the `Index` names it in
//!   36 bytes. The metadata never changes in the model, so such a part
//!   stays live. With `REGION_INDEX_SOURCES=k`, k sources' metadata can
//!   move.
//!
//! Option added in the sixth round. Unset, it changes nothing:
//!
//! - `REGION_PART_NOPREFIX=1` (with `REGION_PART_EDITS`): round 4's rule,
//!   for comparison. Every dead entry counts toward a part's rewrite,
//!   including those that form its dead prefix by `last_ts`; the draft's
//!   §R3.1 (choice 12) exempts the prefix.
//!
//! With any option set, the `RESULT` line gains `vec_changes_h` (region
//! headers written or punched per hour, each a change of the header vector
//! a reader sees), `vec_change_ticks_h` (ticks per hour with at least one)
//! and `vec_max_tick` (the most in one tick), and `max_carry_record`
//! (the largest `CarryRows` record, in bytes), and `carry_outside_h` (bytes
//! an hour of rows carried from outside the victim, which the stream-wide
//! carry adds), and `vec_ticks_ge4_h` (ticks an hour with four or more
//! header changes, enough to exhaust an open's three restarts).
//!
//! What follows is `segmodel.rs`'s own description.
//!
//! A byte-level model of a segmented v6 log (options A and B of the
//! segments-versus-rebase entry), driven by the same workload as
//! `replay_carry` in the hindsight-carry entry's probe.
//!
//! Nothing here runs dendro's writer. The recording gives the workload's
//! shape (streams, rows per second, bytes per row, segment sizes), derived
//! exactly as `replay_carry` derives it. The model then appends records:
//! one tick commit of every row due at the tick, a seal commit of the
//! segments due, a drop commit when retention drops segments, a 64-byte
//! sync marker after each commit, and an `Index` whenever 16 MiB has been
//! appended since the last one. Record sizes follow FORMAT-v6 §2.2 and §3.2;
//! the `Index` size is fitted to the replay's measured indexes.
//!
//! Records go into log segments of `S` bytes (a file in A, a region in B).
//! A record is live while it holds a live row, a live segment blob, or is
//! the newest `Index`, and until an `Index` follows it (its state
//! operations). A log segment with no live record is freed. While the log
//! segments in use total more than `F` times the live bytes, the closed log
//! segment with the fewest live bytes (oldest on a tie), if at most half
//! live, is cleaned: its live rows are restated as `CarryRows` in the head,
//! its live blobs are copied in `last_ts` order into "cold" log segments in
//! records of at most 4 MiB, and it is freed. `F` of `inf` never cleans.
//!
//! Usage: regionmodel <recording> <ticks> <tick_target> <window> <S MiB> <F|inf> [sample=60] [from=ticks/2]
//!
//! Means and per-hour figures cover the ticks after `from`.
//!
//! Prints one `RESULT` line of `key value` pairs.
use dendro::archive::{Archive, SourceMeta};
use std::collections::{BTreeMap, VecDeque};

const SEC: i64 = 1_000_000_000;
const SEAL_EVERY: i64 = 300;
const OCCUPANT_LAG: i64 = 300;
const MIB: u64 = 1 << 20;
const INDEX_EVERY: u64 = 16 * MIB;
const COPY_BATCH: u64 = 4 * MIB;
const MARKER: u64 = 64;
/// A region header: one block of its own (the ring draft's slot header).
const HEADER: u64 = 4096;
/// An `Index`: a fixed part (the source's metadata dominates it) and one
/// `Segments` entry per live segment. Fitted to the replay's indexes:
/// 745,814 bytes mean at about 380 segments, 1,066,760 at about 5,376.
const INDEX_BASE: u64 = 721_500;
const INDEX_PER_SEG: u64 = 64;
/// `REGION_INDEX_PARTS`: entries in a part (1 MiB at 72 bytes), and the
/// bytes of a part's entry in the `Index` (a `ref` with its `seq`).
const PART_SEGS: u64 = 14_563;
const PART_REF: u64 = 32;

fn pad8(n: u64) -> u64 {
    (n + 7) & !7
}

/// FORMAT-v6 §2.2: head 40, meta, meta_crc 4, pad, body, pad, tail 16.
fn record(meta: u64, body: u64) -> u64 {
    pad8(40 + meta + 4) + pad8(body) + 16
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tick,
    Seal,
    Drop,
    Marker,
    Index,
    CarryRows,
    CopyBlobs,
}

struct Rec {
    seg: usize,
    bytes: u64,
    /// Live rows and blobs in it.
    pieces: u32,
    covered: bool,
    live: bool,
}

struct LogSeg {
    cold: bool,
    written: u64,
    closed: bool,
    freed: bool,
    live: u64,
    recs: Vec<usize>,
    born: i64,
    region: usize,
    /// Where the zeros ahead of the log end (head regions only).
    zeros_end: u64,
}

struct Row {
    rec: usize,
    bytes: u64,
    copies: u32,
}

struct Blob {
    rec: usize,
    bytes: u64,
    last_ts: i64,
    copies: u32,
    /// `REGION_PART_EDITS`: the part that holds the segment's entry, and
    /// the entry's ordinal in it (parts list entries by `last_ts`).
    part: Option<(usize, usize)>,
}

/// `REGION_PART_EDITS`: a part of segment entries.
struct Part {
    entries: u64,
    dead: u64,
    bytes: u64,
    gone: bool,
    /// Which ordinals are dead.
    dead_at: Vec<bool>,
    /// The number of leading ordinals that are all dead: the dead prefix
    /// by `last_ts`, which the rewrite rule does not count.
    prefix: u64,
}

struct Model {
    s: u64,
    copy_batch: u64,
    f: f64,
    recs: Vec<Rec>,
    segs: Vec<LogSeg>,
    hot: usize,
    cold: Option<usize>,
    uncovered: Vec<usize>,
    newest_index: Option<usize>,
    since_index: u64,
    live_total: u64,
    in_use: u64,
    regions_free: std::collections::BTreeSet<usize>,
    regions_hwm: usize,
    regions_used: std::collections::BTreeSet<usize>,
    rows: Vec<VecDeque<Row>>,
    blobs: Vec<VecDeque<Blob>>,
    t: i64,
    measuring: bool,
    appended: BTreeMap<&'static str, u64>,
    // Rewrite counts.
    row_bytes_born: u64,
    row_bytes_carried: u64,
    max_row_copies: u32,
    blob_bytes_born: u64,
    blob_bytes_copied: u64,
    max_blob_copies: u32,
    cleans: u64,
    closed_hot: u64,
    closed_cold: u64,
    closed_hot_bytes: u64,
    closed_cold_bytes: u64,
    hot_bytes_measured: u64,
    zeros: u64,
    carry_stream: bool,
    index_base: u64,
    index_per_seg: u64,
    regions_section: bool,
    overflow_exit: bool,
    index_change: bool,
    index_cap: u64,
    frozen_segs: u64,
    parts: u64,
    max_carry: u64,
    carry_outside: u64,
    part_edits: bool,
    part_list: Vec<Part>,
    part_edit_count: u64,
    part_rewrites: u64,
    part_deaths: u64,
    max_index: u64,
    meta_parts: bool,
    no_prefix: bool,
    meta_bytes: u64,
    meta_sources: u64,
    meta_frozen: u64,
    vec_changes: u64,
    vec_ticks: BTreeMap<i64, u64>,
}

impl Model {
    fn new(s: u64, f: f64, streams: usize) -> Model {
        let mut m = Model {
            s,
            copy_batch: COPY_BATCH.min((s - HEADER) / 2),
            f,
            recs: vec![],
            segs: vec![],
            hot: 0,
            cold: None,
            uncovered: vec![],
            newest_index: None,
            since_index: 0,
            live_total: 0,
            in_use: 0,
            regions_free: Default::default(),
            regions_hwm: 0,
            regions_used: Default::default(),
            rows: (0..streams).map(|_| VecDeque::new()).collect(),
            blobs: (0..streams).map(|_| VecDeque::new()).collect(),
            t: 0,
            measuring: false,
            appended: BTreeMap::new(),
            row_bytes_born: 0,
            row_bytes_carried: 0,
            max_row_copies: 0,
            blob_bytes_born: 0,
            blob_bytes_copied: 0,
            max_blob_copies: 0,
            cleans: 0,
            closed_hot: 0,
            closed_cold: 0,
            closed_hot_bytes: 0,
            closed_cold_bytes: 0,
            hot_bytes_measured: 0,
            zeros: 0,
            carry_stream: false,
            index_base: INDEX_BASE,
            index_per_seg: INDEX_PER_SEG,
            regions_section: false,
            overflow_exit: false,
            index_change: false,
            index_cap: 0,
            frozen_segs: 0,
            parts: 0,
            max_carry: 0,
            carry_outside: 0,
            part_edits: false,
            part_list: vec![],
            part_edit_count: 0,
            part_rewrites: 0,
            part_deaths: 0,
            max_index: 0,
            meta_parts: false,
            no_prefix: false,
            meta_bytes: 0,
            meta_sources: 0,
            meta_frozen: 0,
            vec_changes: 0,
            vec_ticks: BTreeMap::new(),
        };
        m.hot = m.new_seg(false);
        m
    }

    fn new_seg(&mut self, cold: bool) -> usize {
        let region = match self.regions_free.iter().next().copied() {
            Some(r) => {
                self.regions_free.remove(&r);
                r
            }
            None => {
                self.regions_hwm += 1;
                self.regions_hwm - 1
            }
        };
        self.regions_used.insert(region);
        self.vec_change();
        self.in_use += HEADER;
        self.segs.push(LogSeg {
            cold,
            written: HEADER,
            closed: false,
            freed: false,
            live: 0,
            recs: vec![],
            born: self.t,
            region,
            zeros_end: 0,
        });
        self.segs.len() - 1
    }

    fn close_seg(&mut self, i: usize) {
        let s = &mut self.segs[i];
        s.closed = true;
        if self.measuring {
            if s.cold {
                self.closed_cold += 1;
                self.closed_cold_bytes += s.written;
            } else {
                self.closed_hot += 1;
                self.closed_hot_bytes += s.written;
            }
        }
        if s.live == 0 {
            self.free_seg(i);
        }
    }

    fn free_seg(&mut self, i: usize) {
        let s = &mut self.segs[i];
        if s.freed {
            return;
        }
        assert!(s.live == 0);
        s.freed = true;
        self.in_use -= s.written;
        self.regions_used.remove(&s.region);
        self.regions_free.insert(s.region);
        self.vec_change();
    }

    fn vec_change(&mut self) {
        if self.measuring {
            self.vec_changes += 1;
            *self.vec_ticks.entry(self.t).or_default() += 1;
        }
    }

    /// The zeros ahead in the head region beyond what is written: the
    /// allocated figure adds them; closed head regions have had theirs
    /// punched.
    fn zeros_ahead(&self) -> u64 {
        let h = &self.segs[self.hot];
        h.zeros_end.saturating_sub(h.written)
    }

    fn write_zeros(&mut self) {
        if self.zeros == 0 {
            return;
        }
        let (z, s) = (self.zeros, self.s);
        let h = &mut self.segs[self.hot];
        h.zeros_end = h.zeros_end.max(h.written);
        if h.zeros_end - h.written < z {
            h.zeros_end = (h.zeros_end + z).min(s);
        }
    }

    /// The file's length: every region up to the highest ever used, whole.
    /// It never shrinks.
    fn b_size(&self) -> u64 {
        self.regions_hwm as u64 * self.s
    }

    fn append(&mut self, kind: Kind, bytes: u64, pieces: u32) -> usize {
        let cold = kind == Kind::CopyBlobs;
        let target = if cold {
            match self.cold {
                Some(c) if self.segs[c].written + bytes <= self.s => c,
                other => {
                    if let Some(c) = other {
                        self.close_seg(c);
                    }
                    let c = self.new_seg(true);
                    self.cold = Some(c);
                    c
                }
            }
        } else {
            if self.segs[self.hot].written > HEADER && self.segs[self.hot].written + bytes > self.s {
                let h = self.hot;
                self.close_seg(h);
                self.hot = self.new_seg(false);
                // A head region starts with a full Index.
                self.write_index();
            }
            self.hot
        };
        let id = self.recs.len();
        self.recs.push(Rec { seg: target, bytes, pieces, covered: false, live: true });
        if self.overflow_exit && self.segs[target].written + bytes > self.s {
            println!(
                "OVERFLOW t {} bytes {bytes} written {} live_segs {}",
                self.t,
                self.segs[target].written,
                self.live_segs()
            );
            std::process::exit(0);
        }
        let s = &mut self.segs[target];
        s.written += bytes;
        assert!(s.written <= self.s, "a record of {bytes} bytes overflows a region");
        s.live += bytes;
        s.recs.push(id);
        self.in_use += bytes;
        self.live_total += bytes;
        self.uncovered.push(id);
        if kind != Kind::Index {
            self.since_index += bytes;
        }
        if self.measuring {
            let k = match kind {
                Kind::Tick | Kind::Seal | Kind::Drop | Kind::Marker => "commits",
                Kind::Index => "index",
                Kind::CarryRows => "carry",
                Kind::CopyBlobs => "copy",
            };
            *self.appended.entry(k).or_default() += bytes;
            if !cold {
                self.hot_bytes_measured += bytes;
            }
        }
        id
    }

    fn check_dead(&mut self, id: usize) {
        let r = &self.recs[id];
        if !r.live || r.pieces > 0 || !r.covered || self.newest_index == Some(id) {
            return;
        }
        let (seg, bytes) = (r.seg, r.bytes);
        self.recs[id].live = false;
        self.live_total -= bytes;
        let s = &mut self.segs[seg];
        s.live -= bytes;
        if s.live == 0 && s.closed {
            self.free_seg(seg);
        }
    }

    fn drop_piece(&mut self, id: usize) {
        self.recs[id].pieces -= 1;
        self.check_dead(id);
    }

    fn live_segs(&self) -> u64 {
        self.blobs.iter().map(|b| b.len() as u64).sum()
    }

    fn index_bytes(&self) -> u64 {
        let regions = if self.regions_section { 4 + 29 * self.regions_used.len() as u64 + 8 } else { 0 };
        let edits: u64 = self
            .part_list
            .iter()
            .filter(|p| !p.gone)
            .map(|p| 4 + if p.dead > 0 { p.entries.div_ceil(8) } else { 0 })
            .sum();
        // A source's metadata in a part leaves the Index; its part's entry
        // (a ref and the source id) comes in.
        self.index_base - self.meta_frozen * self.meta_bytes
            + self.meta_frozen * (PART_REF + 4)
            + self.index_per_seg * (self.live_segs() - self.frozen_segs)
            + PART_REF * self.parts
            + regions
            + edits
    }

    /// `REGION_PART_EDITS`: a segment of a part is dropped or moved. Its
    /// entry is marked dead; `settle_parts` decides at the next `Index`.
    fn part_edit(&mut self, si: usize, k: usize) {
        let Some((p, ord)) = self.blobs[si][k].part.take() else { return };
        self.frozen_segs -= 1;
        if self.measuring {
            self.part_edit_count += 1;
        }
        let part = &mut self.part_list[p];
        part.dead += 1;
        part.dead_at[ord] = true;
        while part.prefix < part.entries && part.dead_at[part.prefix as usize] {
            part.prefix += 1;
        }
    }

    /// `REGION_PART_EDITS`, before an `Index` is written: a part whose
    /// every entry is dead is not named again (dropped); a part whose dead
    /// entries outside its dead prefix are half or more of its entries is
    /// rewritten: its live entries go back inline, for this `Index` to
    /// freeze again.
    fn settle_parts(&mut self) {
        for p in 0..self.part_list.len() {
            let part = &self.part_list[p];
            if part.gone || part.dead == 0 {
                continue;
            }
            let all = part.dead == part.entries;
            let prefix = if self.no_prefix { 0 } else { part.prefix };
            if !all && (part.dead - prefix) * 2 < part.entries {
                continue;
            }
            let bytes = part.bytes;
            self.part_list[p].gone = true;
            self.parts -= 1;
            self.live_total -= bytes;
            self.in_use -= bytes;
            if self.measuring {
                if all {
                    self.part_deaths += 1;
                } else {
                    self.part_rewrites += 1;
                }
            }
            if !all {
                for q in self.blobs.iter_mut() {
                    for b in q.iter_mut() {
                        if b.part.is_some_and(|(bp, _)| bp == p) {
                            b.part = None;
                            self.frozen_segs -= 1;
                        }
                    }
                }
            }
        }
    }

    /// `REGION_INDEX_PARTS`: freeze the oldest entries while the `Index`
    /// would exceed the cap.
    fn freeze_parts(&mut self) {
        while self.index_cap > 0 && self.index_bytes() > self.index_cap && self.live_segs() - self.frozen_segs >= PART_SEGS {
            let bytes = record(8, PART_SEGS * self.index_per_seg);
            if self.part_edits {
                let mut cand: Vec<(i64, usize, usize)> = vec![];
                for (si, q) in self.blobs.iter().enumerate() {
                    for (k, b) in q.iter().enumerate() {
                        if b.part.is_none() {
                            cand.push((b.last_ts, si, k));
                        }
                    }
                }
                cand.sort();
                let p = self.part_list.len();
                self.part_list.push(Part {
                    entries: PART_SEGS,
                    dead: 0,
                    bytes,
                    gone: false,
                    dead_at: vec![false; PART_SEGS as usize],
                    prefix: 0,
                });
                for (ord, &(_, si, k)) in cand[..PART_SEGS as usize].iter().enumerate() {
                    self.blobs[si][k].part = Some((p, ord));
                }
            }
            self.frozen_segs += PART_SEGS;
            self.parts += 1;
            self.in_use += bytes;
            self.live_total += bytes;
            if self.measuring {
                *self.appended.entry("index").or_default() += bytes;
            }
        }
        while self.meta_parts && self.index_cap > 0 && self.index_bytes() > self.index_cap && self.meta_frozen < self.meta_sources {
            let bytes = record(8, self.meta_bytes);
            self.meta_frozen += 1;
            self.in_use += bytes;
            self.live_total += bytes;
            if self.measuring {
                *self.appended.entry("index").or_default() += bytes;
            }
        }
    }

    fn write_index(&mut self) {
        if self.part_edits {
            self.settle_parts();
        }
        self.freeze_parts();
        let bytes = self.index_bytes();
        if self.measuring {
            self.max_index = self.max_index.max(bytes);
        }
        let h = self.hot;
        if self.index_change && self.segs[h].written > HEADER && self.segs[h].written + bytes > self.s {
            self.close_seg(h);
            self.hot = self.new_seg(false);
            return self.write_index();
        }
        let id = self.append(Kind::Index, bytes, 0);
        let old = self.newest_index.replace(id);
        self.since_index = 0;
        let unc = std::mem::take(&mut self.uncovered);
        for r in unc {
            if r == id {
                continue;
            }
            self.recs[r].covered = true;
            self.check_dead(r);
        }
        self.uncovered.push(id);
        self.recs[id].covered = true;
        if let Some(o) = old {
            self.check_dead(o);
        }
    }

    fn commit(&mut self, kind: Kind, bytes: u64, pieces: u32) -> usize {
        let id = self.append(kind, bytes, pieces);
        self.append(Kind::Marker, MARKER, 0);
        self.write_zeros();
        id
    }

    fn after_commit(&mut self) {
        if self.since_index >= INDEX_EVERY {
            self.write_index();
        }
        self.clean();
    }

    fn clean(&mut self) {
        if !self.f.is_finite() {
            return;
        }
        while self.in_use as f64 > self.f * self.live_total as f64 {
            let victim = self
                .segs
                .iter()
                .enumerate()
                .filter(|(_, s)| s.closed && !s.freed && s.live * 2 <= s.written)
                .min_by_key(|(i, s)| (s.live, *i))
                .map(|(i, _)| i);
            let Some(v) = victim else { break };
            self.clean_one(v);
        }
    }

    fn clean_one(&mut self, v: usize) {
        self.cleans += 1;
        let recs: Vec<usize> = self.segs[v].recs.clone();
        let in_victim = |m: &Model, id: usize| m.recs[id].seg == v;
        // Its state operations and its newest Index must be covered by a
        // newer Index outside it first.
        if recs.iter().any(|&r| !self.recs[r].covered || self.newest_index == Some(r)) {
            self.write_index();
        }
        // Live rows: one CarryRows commit, an operation per stream. With
        // REGION_CARRY=stream, several commits of at most the copy batch
        // each, split between streams (a stream's carry is one operation,
        // since under §3.2 it must restate all of the stream's rows at or
        // below its through_ts).
        let mut batches: Vec<(u64, u64, Vec<(usize, usize)>)> = vec![(8, 0, vec![])];
        let mut outside = 0u64;
        for (si, q) in self.rows.iter().enumerate() {
            // Under §3.2 a carry supersedes every row of the stream at or
            // below through_ts: with REGION_CARRY=stream, restate them all.
            // Rows are queued in ts order, carried or not.
            let through = if self.carry_stream {
                q.iter().rposition(|r| in_victim(self, r.rec))
            } else {
                None
            };
            let (mut meta, mut body, mut rows) = (0u64, 0u64, vec![]);
            for (k, row) in q.iter().enumerate() {
                if in_victim(self, row.rec) || through.is_some_and(|t| k <= t) {
                    if !in_victim(self, row.rec) {
                        outside += row.bytes;
                    }
                    if rows.is_empty() {
                        meta += 25 + 5;
                    }
                    meta += 32;
                    body += row.bytes;
                    rows.push((si, k));
                }
            }
            if rows.is_empty() {
                continue;
            }
            let last = batches.last_mut().unwrap();
            if self.carry_stream && !last.2.is_empty() && last.0 + last.1 + meta + body > self.copy_batch {
                batches.push((8, 0, vec![]));
            }
            let last = batches.last_mut().unwrap();
            last.0 += meta;
            last.1 += body;
            last.2.extend(rows);
        }
        if self.measuring {
            self.carry_outside += outside;
        }
        for (meta, body, moved_rows) in batches {
            if moved_rows.is_empty() {
                continue;
            }
            let id = self.commit(Kind::CarryRows, record(meta, body), moved_rows.len() as u32);
            self.max_carry = self.max_carry.max(record(meta, body));
            for (si, k) in moved_rows {
                let row = &mut self.rows[si][k];
                let old = row.rec;
                row.rec = id;
                row.copies += 1;
                let c = row.copies;
                let b = row.bytes;
                self.max_row_copies = self.max_row_copies.max(c);
                if self.measuring {
                    self.row_bytes_carried += b;
                }
                self.drop_piece(old);
            }
        }
        // Live blobs: into cold segments, in last_ts order, 4 MiB records.
        let mut moved: Vec<(i64, usize, usize)> = vec![];
        for (si, q) in self.blobs.iter().enumerate() {
            for (k, b) in q.iter().enumerate() {
                if in_victim(self, b.rec) {
                    moved.push((b.last_ts, si, k));
                }
            }
        }
        moved.sort();
        let mut i = 0;
        while i < moved.len() {
            let (mut meta, mut body, mut j) = (8u64, 0u64, i);
            while j < moved.len() {
                let (_, si, k) = moved[j];
                let b = self.blobs[si][k].bytes;
                if j > i && body + b > self.copy_batch {
                    break;
                }
                meta += 70;
                body += b;
                j += 1;
            }
            let id = self.commit(Kind::CopyBlobs, record(meta, body), (j - i) as u32);
            for &(_, si, k) in &moved[i..j] {
                self.part_edit(si, k);
                let bl = &mut self.blobs[si][k];
                let old = bl.rec;
                bl.rec = id;
                bl.copies += 1;
                let (c, b) = (bl.copies, bl.bytes);
                self.max_blob_copies = self.max_blob_copies.max(c);
                if self.measuring {
                    self.blob_bytes_copied += b;
                }
                self.drop_piece(old);
            }
            i = j;
        }
        // A commit recording the relocation is durable before the free;
        // the Index the next commits bring covers it.
        let s = &self.segs[v];
        assert!(s.live == 0 || s.freed, "victim still live: {}", s.live);
        self.free_seg(v);
    }
}

struct Info {
    name: String,
    rate: f64,
    row: u64,
    first_seal: i64,
    seg: u64,
    occupants: bool,
}

fn arg<T: std::str::FromStr>(n: usize) -> Option<T> {
    std::env::args().nth(n).map(|s| s.parse().ok().expect("argument"))
}

fn main() {
    let src: String = arg(1).expect("recording");
    let ticks: i64 = arg(2).expect("ticks");
    let tick_target: f64 = arg(3).expect("tick_target");
    let window: i64 = arg(4).expect("window");
    let s_mib: u64 = arg(5).expect("S MiB");
    let f_arg: String = arg(6).expect("F");
    let f: f64 = if f_arg == "inf" { f64::INFINITY } else { f_arg.parse().unwrap() };
    let sample: i64 = arg(7).unwrap_or(60);
    let from: i64 = arg(8).unwrap_or(ticks / 2);

    // The workload's shape, as replay_carry derives it.
    let db0 = Archive::open(std::path::Path::new(&src)).unwrap();
    let md = db0.source_metadata(1).unwrap();
    let md_bytes: u64 = md.iter().map(|(k, v)| 8 + k.len() as u64 + v.len() as u64).sum::<u64>() + 4;
    let streams = db0.all_streams(1).unwrap();
    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
    let mut raw = vec![];
    for st in &streams {
        let segs = db0.read_segment_meta(1, st).unwrap();
        if segs.is_empty() {
            continue;
        }
        for m in &segs {
            lo = lo.min(m.1.first_ts);
            hi = hi.max(m.1.last_ts);
        }
        let rows: u64 = segs.iter().map(|m| m.1.rows).sum();
        let bytes = db0.stream_bytes(1, st).unwrap();
        raw.push((st.clone(), rows as f64, bytes as f64 / rows as f64, bytes / segs.len() as u64));
    }
    let span = ((hi - lo) / SEC + 1) as f64;
    let w: f64 = raw.iter().map(|r| r.1 / span * r.2).sum();
    let k = tick_target / w;
    let meta = SourceMeta {
        labels: BTreeMap::from([("host".into(), "ip-172-31-0-1".into())]),
        metadata: md,
        clock_anchor_wall_ns: 0,
    };
    let stagger_key = dendro::seal::source_stagger_key(&meta.labels);
    let info: Vec<Info> = raw
        .into_iter()
        .map(|(name, rows, bpr, seg)| {
            let b = dendro::seal::stagger_bucket(&name, &stagger_key) as f64;
            Info {
                rate: rows / span,
                row: ((bpr * k) as usize).max(1) as u64,
                first_seal: 1 + (SEAL_EVERY as f64 - SEAL_EVERY as f64 / 128.0 * b).ceil() as i64,
                seg,
                occupants: name.ends_with("/occupants"),
                name,
            }
        })
        .collect();
    let n = info.len();
    let _ = &info[0].name;

    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let zeros_mib: u64 = env("REGION_ZEROS_MIB").map_or(0, |v| v.parse().unwrap());
    let carry = env("REGION_CARRY").unwrap_or_else(|| "victim".into());
    assert!(carry == "victim" || carry == "stream", "REGION_CARRY is victim or stream");
    let sources: u64 = env("REGION_INDEX_SOURCES").map_or(1, |v| v.parse().unwrap());
    let v2 = zeros_mib > 0 || carry != "victim" || sources != 1;
    let mut m = Model::new(s_mib * MIB, f, n);
    m.zeros = zeros_mib * MIB;
    m.carry_stream = carry == "stream";
    m.index_base = INDEX_BASE * sources;
    if env("REGION_INDEX_SEQ").is_some_and(|v| v == "1") {
        m.index_per_seg = INDEX_PER_SEG + 8;
        m.regions_section = true;
    }
    let index_log: i64 = env("REGION_INDEX_LOG").map_or(0, |v| v.parse().unwrap());
    m.overflow_exit = index_log > 0;
    m.index_change = env("REGION_INDEX_CHANGE").is_some_and(|v| v == "1");
    m.index_cap = env("REGION_INDEX_PARTS").map_or(0, |v| v.parse::<u64>().unwrap() * 1024);
    m.part_edits = env("REGION_PART_EDITS").is_some_and(|v| v == "1");
    m.meta_parts = env("REGION_META_PARTS").is_some_and(|v| v == "1");
    m.no_prefix = env("REGION_PART_NOPREFIX").is_some_and(|v| v == "1");
    m.meta_sources = sources;
    m.meta_bytes = md_bytes;
    let (mut last_index_app, mut last_total_app) = (0u64, 0u64);
    // Create: header and the first Index.
    m.append(Kind::Index, 4096, 0);
    m.write_index();
    let mut emitted = vec![0f64; n];
    let mut last_row_ts = vec![0i64; n];
    let mut unsealed = vec![false; n];
    let (mut sum_a, mut max_a, mut sum_b, mut max_b, mut sum_live, mut max_live) = (0u64, 0, 0u64, 0, 0u64, 0);
    let (mut sum_files, mut max_files, mut sum_rows, mut sum_blobs, mut samples) = (0u64, 0, 0u64, 0u64, 0u64);
    for t in 1..=ticks {
        m.t = t;
        if t == from + 1 {
            m.measuring = true;
        }
        // Tick commit.
        let (mut meta, mut body, mut nrows) = (8u64 + 5 + 8, 0u64, 0u32);
        let mut who = vec![];
        for (i, inf) in info.iter().enumerate() {
            emitted[i] += inf.rate;
            if emitted[i] >= 1.0 {
                emitted[i] -= 1.0;
                meta += 36;
                body += inf.row;
                nrows += 1;
                who.push(i);
            }
        }
        if nrows > 0 {
            let id = m.commit(Kind::Tick, record(meta, body), nrows);
            for &i in &who {
                m.rows[i].push_back(Row { rec: id, bytes: info[i].row, copies: 0 });
                last_row_ts[i] = t;
                unsealed[i] = true;
                if m.measuring {
                    m.row_bytes_born += info[i].row;
                }
            }
            m.after_commit();
        }
        // Seal commit.
        let due: Vec<usize> = (0..n)
            .filter(|&i| {
                let f = info[i].first_seal;
                t >= f && (t - f) % SEAL_EVERY == 0 && unsealed[i]
            })
            .collect();
        if !due.is_empty() {
            let meta = 8 + 70 * due.len() as u64;
            let body: u64 = due.iter().map(|&i| info[i].seg).sum();
            let id = m.commit(Kind::Seal, record(meta, body), due.len() as u32);
            for &i in &due {
                m.blobs[i].push_back(Blob { rec: id, bytes: info[i].seg, last_ts: last_row_ts[i], copies: 0, part: None });
                if m.measuring {
                    m.blob_bytes_born += info[i].seg;
                }
                unsealed[i] = false;
                while let Some(r) = m.rows[i].pop_front() {
                    m.drop_piece(r.rec);
                }
            }
            m.after_commit();
        }
        // Retention, two passes as in replay_carry.
        if t > window {
            for occ in [false, true] {
                let cut = if occ { (t - window - OCCUPANT_LAG).max(0) } else { t - window };
                let mut dropped = 0u64;
                for i in 0..n {
                    if info[i].occupants != occ {
                        continue;
                    }
                    while m.blobs[i].front().is_some_and(|b| b.last_ts < cut) {
                        m.part_edit(i, 0);
                        let b = m.blobs[i].pop_front().unwrap();
                        m.drop_piece(b.rec);
                        dropped += 1;
                    }
                }
                if dropped > 0 {
                    m.commit(Kind::Drop, record(8 + 5 + 8 + 12 * dropped, 0), 0);
                    m.after_commit();
                }
            }
        }
        if index_log > 0 && t % index_log == 0 {
            let idx = *m.appended.get("index").unwrap_or(&0);
            let tot: u64 = m.appended.values().sum();
            println!(
                "INDEX t {t} live_segs {} index_bytes {} regions {} app_index {} app_total {} alloc {} live {}",
                m.live_segs(),
                m.index_bytes(),
                m.regions_used.len(),
                idx - last_index_app,
                tot - last_total_app,
                m.in_use + m.zeros_ahead(),
                m.live_total,
            );
            (last_index_app, last_total_app) = (idx, tot);
        }
        if m.measuring && t % sample == 0 {
            let a = m.in_use + m.zeros_ahead();
            let b = m.b_size();
            let files = m.segs.iter().filter(|s| !s.freed).count() as u64;
            samples += 1;
            sum_a += a;
            max_a = max_a.max(a);
            sum_b += b;
            max_b = max_b.max(b);
            sum_live += m.live_total;
            max_live = max_live.max(m.live_total);
            sum_files += files;
            max_files = max_files.max(files);
            sum_rows += m.rows.iter().flatten().map(|r| r.bytes).sum::<u64>();
            sum_blobs += m.blobs.iter().flatten().map(|b| b.bytes).sum::<u64>();
        }
    }
    let hours = (ticks - from) as f64 / 3600.0;
    let per_h = |k: &str| *m.appended.get(k).unwrap_or(&0) as f64 / hours;
    let total: f64 = m.appended.values().sum::<u64>() as f64 / hours;
    let mean = |s: u64| s as f64 / samples.max(1) as f64;
    // The oldest log segment in use at the end, in ticks.
    let oldest = m.segs.iter().filter(|s| !s.freed).map(|s| s.born).min().unwrap_or(ticks);
    let extra = if v2 {
        format!(
            " zeros_MiB {zeros_mib} carry {carry} index_sources {sources} vec_changes_h {:.1} vec_change_ticks_h {:.1} vec_max_tick {} max_carry_record {} carry_outside_h {:.0} vec_ticks_ge4_h {:.2}",
            m.vec_changes as f64 / hours,
            m.vec_ticks.len() as f64 / hours,
            m.vec_ticks.values().max().copied().unwrap_or(0),
            m.max_carry,
            m.carry_outside as f64 / hours,
            m.vec_ticks.values().filter(|&&n| n >= 4).count() as f64 / hours,
        ) + &if m.part_edits || m.meta_parts {
            format!(
                " part_edits {} part_rewrites {} part_deaths {} parts_end {} max_index {} meta_bytes {} meta_parts {}",
                m.part_edit_count, m.part_rewrites, m.part_deaths, m.parts, m.max_index, m.meta_bytes, m.meta_frozen
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    println!(
        "RESULT S_MiB {s_mib} F {f_arg} ticks {ticks} window {window} \
         a_alloc_mean {:.0} a_alloc_max {max_a} b_file_mean {:.0} b_file_max {max_b} \
         live_mean {:.0} live_max {max_live} live_rows_mean {:.0} live_blobs_mean {:.0} \
         files_mean {:.1} files_max {max_files} \
         app_commits_h {:.0} app_index_h {:.0} app_carry_h {:.0} app_copy_h {:.0} app_total_h {:.0} \
         row_rewrites_per_byte {:.3} max_row_copies {} blob_rewrites_per_byte {:.3} max_blob_copies {} \
         cleans {} closed_hot {} closed_hot_bytes {} closed_cold {} closed_cold_bytes {} \
         hot_bytes_h {:.0} end_in_use {} end_b_file {} end_live {} oldest_seg_age {}{extra}",
        mean(sum_a),
        mean(sum_b),
        mean(sum_live),
        mean(sum_rows),
        mean(sum_blobs),
        sum_files as f64 / samples.max(1) as f64,
        per_h("commits"),
        per_h("index"),
        per_h("carry"),
        per_h("copy"),
        total,
        m.row_bytes_carried as f64 / m.row_bytes_born.max(1) as f64,
        m.max_row_copies,
        m.blob_bytes_copied as f64 / m.blob_bytes_born.max(1) as f64,
        m.max_blob_copies,
        m.cleans,
        m.closed_hot,
        m.closed_hot_bytes,
        m.closed_cold,
        m.closed_cold_bytes,
        m.hot_bytes_measured as f64 / hours,
        m.in_use,
        m.b_size(),
        m.live_total,
        ticks - oldest,
    );
}
