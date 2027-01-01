//! Random runs of the cleaning operations, harsher than
//! `random_work_with_verify_after_every_end`: every blob, caller row,
//! live WAL row of two streams and document is read and compared, through readers that refresh across the
//! work and views held during it, and the live counters are compared with
//! a rebuild after every step.

use super::*;
use crate::archive::v6::ops::{PutDocument, MOVE_DATA, MOVE_INDEX};
use crate::archive::Revision;
use crate::error::Error;
use std::collections::BTreeMap;

mod clean_rules;

/// Everything a reader returns: segments (data, caller index), the caller
/// rows of `c` in read order, the live WAL rows of `w` and `x`, and each
/// document name's revisions.
#[derive(Clone, Debug, Default, PartialEq)]
struct Model {
    segs: BTreeMap<u64, (u32, usize, Option<Vec<u8>>)>,
    caller: Vec<(i64, Vec<u8>)>,
    docs: Vec<(String, String, Option<String>)>,
    /// Live WAL rows of the streams `w` (0) and `x` (1).
    rows: BTreeMap<(u8, i64), Vec<u8>>,
}

thread_local! {
    /// The stream ids of `w` and `x` in this thread's run.
    static WX: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// The index in [`Model::rows`] of the stream with id `id`: 0 for `w`, 1
/// for `x`.
fn stream_ix(id: u32) -> u8 {
    u8::from(WX.with(std::cell::Cell::get).1 == id)
}

fn payload(seq: u64, len: usize) -> Vec<u8> {
    let mut v = vec![(seq % 251) as u8; len];
    for (i, b) in seq.to_le_bytes().iter().enumerate() {
        if i < v.len() {
            v[i] = *b;
        }
    }
    v
}

fn apply_model(m: &Model, ops: &[Op<Vec<u8>>]) -> Model {
    let mut m = m.clone();
    for op in ops {
        match op {
            Op::Segment(g) => {
                m.segs.insert(
                    g.seq,
                    (crc32c::crc32c(&g.data), g.data.len(), g.index.clone()),
                );
            }
            Op::DropSegments { segments, .. } => {
                for x in segments {
                    m.segs.remove(&x.1);
                }
            }
            Op::CallerRows { rows, .. } => {
                m.caller.extend(rows.iter().cloned());
                m.caller.sort_by_key(|r| r.0);
            }
            Op::WalRows { rows, .. } => {
                for x in rows {
                    m.rows.insert((stream_ix(x.stream_id), x.ts), x.row.clone());
                }
            }
            Op::RetireRows {
                stream_id,
                through_ts,
                ..
            } => {
                let i = stream_ix(*stream_id);
                m.rows.retain(|k, _| k.0 != i || k.1 > *through_ts);
            }
            Op::ResetStream { stream_id, .. } => {
                let i = stream_ix(*stream_id);
                m.rows.retain(|k, _| k.0 != i);
            }
            Op::DropCallerRows { below_ts, .. } => m.caller.retain(|r| r.0 >= *below_ts),
            Op::PutDocument(d) => m.docs.push((
                d.name.clone(),
                d.uuid.clone(),
                d.content
                    .as_ref()
                    .map(|c| String::from_utf8(c.1.clone()).unwrap()),
            )),
            _ => {}
        }
    }
    m
}

/// `db`'s contents through one view.
fn read_all(db: &Archive, src: u32) -> crate::error::Result<Model> {
    db.read_snapshot(|db| {
        let mut m = Model::default();
        for (q, index) in db.read_segment_indexes(i64::from(src), "s")? {
            let b = db
                .read_segment_bytes(i64::from(src), "s", q)?
                .expect("a segment the view holds");
            m.segs.insert(q, (crc32c::crc32c(&b), b.len(), index));
        }
        m.caller = db
            .read_caller_rows(i64::from(src), "c", i64::MIN, i64::MAX)?
            .into_iter()
            .map(|r| (r.ts, r.blob))
            .collect();
        for (i, s) in ["w", "x"].into_iter().enumerate() {
            for r in db.live_wal(i64::from(src), s)? {
                m.rows.insert((i as u8, r.ts), r.row);
            }
        }
        for n in 0..3 {
            for r in db.document_history("k", &format!("d{n}"))? {
                m.docs.push(match r {
                    Revision::Put(d) => (d.name, d.uuid, Some(d.body)),
                    Revision::Delete(d) => (d.name, d.uuid, None),
                });
            }
        }
        Ok(m)
    })
}

/// `m` with its documents in the order [`read_all`] reads them.
fn by_name(m: &Model) -> Model {
    let mut m = m.clone();
    m.docs.sort_by(|a, b| a.0.cmp(&b.0));
    m
}

#[derive(Default, Debug, Clone)]
struct Counts {
    moves: u64,
    caller: u64,
    docs: u64,
    ends: u64,
    losses_in_open: u64,
    evicted: u64,
    held: u64,
    held_evicted: u64,
    reads: u64,
    lost_marker_synced: u64,
    /// Victims the writer's cleaner cleaned, and the most victims one
    /// pass had (FORMAT-v6-regions §R7.4).
    cleanings: u64,
    most_victims: u64,
    /// The cleanings the current handle had reported at the last check.
    handle_cleanings: u64,
}

/// How many of the states a commit may have left [`Run::hist`] keeps.
/// Failed commits count, so a synced view can be many states back. The
/// check shows that a synced read returns a state that was written, not
/// that it is a recent one.
const HIST: usize = 150;

struct Run {
    s: Sim,
    rng: Rng,
    alts: Vec<Model>,
    q: u64,
    caller_ts: i64,
    row_ts: i64,
    doc: u64,
    log: Vec<String>,
    n: Counts,
    /// The last [`HIST`] states a commit may have left (`alts` over time,
    /// each once), for a synced reader, which may lag `alts`.
    hist: Vec<Model>,
}

fn sim(mode: CrashMode) -> Sim {
    let l = limits();
    let fs = SimFs::new(mode, FullVolume::Linux);
    let path = fs.path("r.dendro");
    let faults = Faults::none();
    let mut w = ArchiveMut::create_with_layout_faults(&path, LAYOUT, faults.clone()).unwrap();
    let meta = SourceMeta {
        labels: [("n".to_string(), "a".to_string())].into(),
        metadata: Default::default(),
        clock_anchor_wall_ns: 0,
    };
    let id = w.insert_source(&meta).unwrap();
    let m = SegmentMeta {
        rows: 1,
        first_ts: 0,
        last_ts: 5,
    };
    // The rows first: a synced view may leave out the setup's last commit,
    // the segment's, and the run's first history entry is the model
    // before it.
    let row = |s: &str| crate::archive::WalRow {
        stream: s.into(),
        ts: 1,
        wall_offset: 0,
        row: vec![9; 5],
    };
    w.insert_wal_rows(id, &[row("w"), row("x")]).unwrap();
    w.insert_segment(id, "s", 0, &m, &payload(0, 30)).unwrap();
    w.with_log_writer(|lw| {
        let s = lw.catalog().sources.values().next().unwrap();
        WX.with(|c| c.set((s.stream_id("w").unwrap(), s.stream_id("x").unwrap())));
    });
    let (src, stream) = w.with_log_writer(|lw| {
        let (&src, s) = lw.catalog().sources.iter().next().unwrap();
        (src, s.stream_id("s").unwrap())
    });
    Sim {
        _l: l,
        fs,
        path,
        faults,
        w: Some(w),
        src,
        stream,
    }
}

impl Run {
    fn seg(&self, q: u64, len: usize, index: bool) -> Op<Vec<u8>> {
        Op::Segment(SegmentOp {
            source_id: self.s.src,
            stream_id: self.s.stream,
            seq: q,
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
            dropped_leading: 0,
            data: payload(q, len),
            index: index.then(|| format!("index {q}").into_bytes()),
        })
    }

    /// Segments of the writer's catalog, those in cold regions first.
    fn held(&self) -> (Vec<u64>, Vec<(u64, bool)>) {
        let cold: std::collections::BTreeSet<u64> = self
            .s
            .lw(|w| w.regions_in_use_for_test())
            .into_iter()
            .filter(|u| u.2 == Role::Cold)
            .map(|u| u.1)
            .collect();
        let c = self.s.catalog();
        let segs = &c.sources[&self.s.src].streams[&self.s.stream].segments;
        (
            segs.iter()
                .filter(|(_, g)| cold.contains(&crate::archive::v6::region::seq_of(g.data.offset)))
                .map(|x| *x.0)
                .collect(),
            segs.iter().map(|(q, g)| (*q, g.index.is_some())).collect(),
        )
    }

    /// One random operation of the writer.
    fn op(&mut self) {
        let src = self.s.src;
        let mut ops: Vec<Op<Vec<u8>>> = vec![];
        let (wid, xid) = WX.with(std::cell::Cell::get);
        let pick = if self.rng.n(100) < 45 {
            1000 + self.rng.n(20)
        } else {
            self.rng.n(100)
        };
        match pick {
            1000..=1012 => {
                let mut rows = vec![];
                for _ in 0..1 + self.rng.n(4) {
                    self.row_ts += 1;
                    let big = self.rng.n(12) == 0;
                    let len = self.rng.n(if big { 900 << 10 } else { 90 << 10 }) as usize;
                    let len = if self.rng.n(5) == 0 { 0 } else { len };
                    rows.push(crate::archive::v6::ops::WalRowOp {
                        stream_id: if self.rng.n(4) == 0 { wid } else { xid },
                        ts: self.row_ts,
                        wall_offset: 0,
                        row: payload(self.row_ts as u64, len),
                    });
                }
                ops = vec![Op::WalRows {
                    source_id: src,
                    rows,
                }];
            }
            1013..=1018 => {
                let w = self.rng.n(4) == 0;
                let back = self.rng.n(if w { 40 } else { 6 }) as i64;
                ops = vec![Op::RetireRows {
                    source_id: src,
                    stream_id: if w { wid } else { xid },
                    through_ts: self.row_ts - back,
                }];
            }
            1019 => {
                ops = vec![Op::ResetStream {
                    source_id: src,
                    stream_id: if self.rng.n(3) == 0 { wid } else { xid },
                    floor: None,
                }];
            }
            0..=14 => {
                let k = 1 + self.rng.n(20);
                let index = self.rng.n(2) == 0;
                ops = (self.q..self.q + k)
                    .map(|x| self.seg(x, (x % 30) as usize, index))
                    .collect();
                self.q += k;
            }
            15..=22 => {
                let len = 1 + self.rng.n(3 << 19) as usize;
                ops = vec![self.seg(self.q, len, false)];
                self.q += 1;
            }
            23..=34 => {
                let (cold, all) = self.held();
                let from: Vec<u64> = if self.rng.n(3) > 0 && !cold.is_empty() {
                    cold
                } else {
                    all.iter().map(|x| x.0).collect()
                };
                let keep = self.rng.n(4);
                let mut d: Vec<u64> = from.into_iter().filter(|x| x % 4 != keep).collect();
                let most = 1 + self.rng.n(40) as usize;
                d.truncate(most.min(all.len().saturating_sub(3)));
                if !d.is_empty() {
                    ops = vec![Op::DropSegments {
                        source_id: src,
                        segments: d.into_iter().map(|q| (self.s.stream, q)).collect(),
                    }];
                }
            }
            35..=41 => {
                let r = self.s.index().map_err(|e| e.to_string());
                self.log.push(format!("index {r:?}"));
            }
            42..=63 => {
                let (_, all) = self.held();
                let list: Vec<(u32, u32, u64, u8)> = (0..1 + self.rng.n(8))
                    .filter_map(|_| {
                        let (q, ix) = *all.get(self.rng.n(all.len() as u64) as usize)?;
                        let which = if ix && self.rng.n(2) == 0 {
                            MOVE_INDEX
                        } else {
                            MOVE_DATA
                        };
                        Some((src, self.s.stream, q, which))
                    })
                    .collect();
                // Without repeats: `a_blob_named_twice_in_one_move` has them.
                let mut list = list;
                list.sort_unstable();
                list.dedup();
                let r = self.s.lw(|w| w.move_blobs(&list));
                self.n.moves += u64::from(r.is_ok());
                self.log.push(format!("move {list:?}: {r:?}"));
            }
            64..=71 => {
                let rows: Vec<(i64, Vec<u8>)> = (0..1 + self.rng.n(5))
                    .map(|k| {
                        let ts = if self.rng.n(3) == 0 {
                            self.rng.n(self.caller_ts as u64 + 1) as i64
                        } else {
                            self.caller_ts += 1;
                            self.caller_ts
                        };
                        (
                            ts,
                            format!("row {ts} {k} {}", self.rng.n(1 << 40)).into_bytes(),
                        )
                    })
                    .collect();
                ops = vec![Op::CallerRows {
                    source_id: src,
                    name: "c".into(),
                    rows,
                }];
            }
            72..=79 => {
                let through = match self.rng.n(6) {
                    0 => i64::MAX,
                    1 => i64::MIN,
                    _ => self.rng.n(self.caller_ts as u64 + 3) as i64,
                };
                let r = self.s.lw(|w| w.carry_caller_rows(src, "c", through));
                self.n.caller += u64::from(r.is_ok());
                self.log.push(format!("carry rows {through}: {r:?}"));
            }
            80..=82 => {
                ops = vec![Op::DropCallerRows {
                    source_id: src,
                    name: "c".into(),
                    below_ts: self.rng.n(self.caller_ts as u64 + 2) as i64 - 1,
                }];
            }
            83..=86 => {
                self.doc += 1;
                let d = self.doc;
                ops = vec![Op::PutDocument(PutDocument {
                    uuid: format!("doc {d}"),
                    kind: "k".into(),
                    name: format!("d{}", self.rng.n(3)),
                    content: (self.rng.n(4) > 0)
                        .then(|| ("s".into(), format!("\"body {d}\"").into_bytes())),
                    created_wall_ns: d as i64,
                    supersedes: None,
                })];
            }
            87..=93 => {
                let c = self.s.catalog();
                let live: Vec<&String> = c
                    .documents
                    .iter()
                    .filter(|d| d.content.is_some())
                    .map(|d| &d.uuid)
                    .collect();
                if !live.is_empty() {
                    let u = live[self.rng.n(live.len() as u64) as usize].clone();
                    let r = self.s.lw(|w| w.carry_document(&u));
                    self.n.docs += u64::from(r.is_ok());
                    self.log.push(format!("carry {u}: {r:?}"));
                }
            }
            94..=96 => {
                self.s.lw(|w| w.force_region_change());
                self.log.push("change owed".into());
            }
            _ => {
                self.s.lw(|w| w.close_cold_for_test());
                self.log.push("cold closed".into());
            }
        }
        if !ops.is_empty() {
            let before = self.alts[0].clone();
            for a in &self.alts {
                if !self.hist.contains(a) {
                    self.hist.push(a.clone());
                }
            }
            let k = self.hist.len().saturating_sub(HIST);
            self.hist.drain(..k);
            let what = format!("{} ops, first code {}", ops.len(), ops[0].code());
            match self.s.lw(|w| w.commit(&ops)) {
                Ok(()) => {
                    self.alts = vec![apply_model(&before, &ops)];
                    self.log.push(what);
                }
                Err(e) => {
                    self.alts.push(apply_model(&before, &ops));
                    self.log.push(format!("{what}: {e}"));
                }
            }
        }
    }

    /// `m` is what the file may hold.
    fn known(&self, m: &Model) -> bool {
        self.alts.iter().any(|a| by_name(a) == *m)
    }

    /// `m` is what the file may hold, or held after a recent commit: what
    /// a synced view may read.
    fn written(&self, m: &Model) -> bool {
        self.known(m) || self.hist.iter().any(|a| by_name(a) == *m)
    }

    /// Read through `db`: what it returns is known, or it reports
    /// `Evicted`.
    fn reader(&mut self, db: &Archive, who: &str) -> Result<(), String> {
        self.n.reads += 1;
        match read_all(db, self.s.src) {
            Ok(m) if self.known(&m) => Ok(()),
            Ok(_) => Err(format!("{who}: a read of contents never written")),
            Err(Error::Evicted { .. }) => {
                self.n.evicted += 1;
                Ok(())
            }
            Err(e) => Err(format!("{who}: {e}")),
        }
    }

    fn verify(&self, when: &str) -> Result<(), String> {
        let found: Vec<_> = problems(&self.s.path)
            .into_iter()
            .filter(|p| !matches!(p, crate::archive::Problem::LostSyncMarker { .. }))
            .collect();
        if found.is_empty() {
            Ok(())
        } else {
            Err(format!("{when}: verify {found:?}"))
        }
    }

    fn writer_state(&mut self) -> Result<(), String> {
        // The cleaner's passes (§R7.4, §R7.5): none reached its cap on
        // victims, and the bound held at the end of each that did not stop
        // on a failure.
        let (cleanings, most, violation) = self.s.lw(|w| {
            (
                w.region_stats().map_or(0, |r| r.cleanings),
                w.clean_passes().1,
                w.clean_violation(),
            )
        });
        if let Some(v) = violation {
            return Err(v);
        }
        // A new handle starts its counts again.
        if cleanings < self.n.handle_cleanings {
            self.n.handle_cleanings = 0;
        }
        self.n.cleanings += cleanings - self.n.handle_cleanings;
        self.n.handle_cleanings = cleanings;
        self.n.most_victims = self.n.most_victims.max(most);
        self.s.lw(|w| {
            if w.holds_to_name_for_test() {
                return Err("to_name is not empty after a call".to_string());
            }
            if *w.region_live() != w.region_live_rebuilt() {
                return Err(format!(
                    "live counters {:?} differ from a rebuild {:?}",
                    w.region_live(),
                    w.region_live_rebuilt()
                ));
            }
            Ok(())
        })
    }
}

/// One seed. Readers: one that reads the newest records and one that
/// reads synced views, both kept across the work until a power loss, and
/// a view held over a few operations now and then.
fn random_clean(seed: u64, steps: u64, mode: CrashMode) -> Result<Counts, String> {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let caps = [Some(1 << 10), Some(4 << 10), Some(60 << 10), None];
    let _cap = ColdCap;
    crate::archive::v6::writer::regions::set_cold_cap(caps[rng.n(4) as usize]);
    let s = sim(mode);
    let mut first = Model::default();
    first
        .segs
        .insert(0, (crc32c::crc32c(&payload(0, 30)), 30, None));
    first.rows.insert((0, 1), vec![9; 5]);
    first.rows.insert((1, 1), vec![9; 5]);
    let before_segment = Model {
        segs: BTreeMap::new(),
        ..first.clone()
    };
    let mut r = Run {
        s,
        rng,
        alts: vec![first],
        q: 1,
        caller_ts: 0,
        row_ts: 1,
        doc: 0,
        log: vec![],
        n: Counts::default(),
        // Before segment 0's commit: a synced view leaves out a final
        // commit not yet marked as synced.
        hist: vec![before_segment],
    };
    let mut plain = Archive::open(&r.s.path).map_err(|e| e.to_string())?;
    let mut synced = Archive::open(&r.s.path).map_err(|e| e.to_string())?;
    let context = |r: &Run, step: u64, what: String| {
        let from = r.log.len().saturating_sub(25);
        Err(format!(
            "step {step}: {what}\n   {}",
            r.log[from..].join("\n   ")
        ))
    };
    for step in 0..steps {
        let mut armed = false;
        if r.s.fs.hooks_pending() == 0 {
            match r.rng.n(30) {
                0..=4 => {
                    let n = 1 + r.rng.n(6);
                    r.s.fs.fail_nth_sync(Who::Writer, n);
                    r.log.push(format!("fail sync {n}"));
                }
                5..=6 => {
                    let n = 1 + r.rng.n(8);
                    r.s.fail_in(n);
                    r.log.push(format!("fail call {n}"));
                }
                7..=8 => {
                    let (n, m, x) = (1 + r.rng.n(6), r.rng.n(4), r.rng.n(u64::MAX) | 1);
                    power_loss_before_sync(&r.s.fs, n, m, x);
                    armed = true;
                    r.log.push(format!("power loss at sync {n}, mode {m}"));
                }
                _ => {}
            }
        }
        let crashes = r.s.fs.stats().crashes;
        if !armed && r.rng.n(6) == 0 {
            // A view held over a few operations: what it reads does not
            // change, or is `Evicted`.
            let held = Archive::open(&r.s.path).map_err(|e| e.to_string())?;
            let src = r.s.src;
            let bad = held
                .read_snapshot(|db| {
                    let was = match read_all(db, src) {
                        Ok(m) => m,
                        Err(Error::Evicted { .. }) => return Ok(None),
                        Err(e) => return Ok(Some(format!("held view: {e}"))),
                    };
                    r.log.push("view held".into());
                    for _ in 0..1 + r.rng.n(8) {
                        r.op();
                        if r.s.fs.stats().crashes > crashes {
                            // The power failed: no view outlives it.
                            return Ok(None);
                        }
                        r.n.held += 1;
                        match read_all(db, src) {
                            Ok(m) if m == was => {}
                            Ok(_) => return Ok(Some("a held view changed".into())),
                            Err(Error::Evicted { .. }) => r.n.held_evicted += 1,
                            Err(e) => return Ok(Some(format!("held view: {e}"))),
                        }
                    }
                    r.log.push("view released".into());
                    Ok(None)
                })
                .map_err(|e| e.to_string());
            match bad {
                Ok(None) => {}
                Ok(Some(e)) | Err(e) => return context(&r, step, e),
            }
        } else {
            r.op();
        }
        let crashed = r.s.fs.stats().crashes > crashes;
        if !crashed {
            if let Err(e) = r.writer_state() {
                return context(&r, step, e);
            }
            if let Err(e) = r.reader(&plain, "plain reader") {
                return context(&r, step, e);
            }
            let s2 = synced.read_synced(|db| read_all(db, r.s.src));
            match s2 {
                // A synced view may leave out the last commit.
                Ok(m) if !r.written(&m) => {
                    return context(&r, step, "synced reader: contents never written".into())
                }
                Ok(_) | Err(Error::Evicted { .. }) => {}
                Err(e) => return context(&r, step, format!("synced reader: {e}")),
            }
            if r.s.lw(|w| w.pending_for_test()) == "none" {
                if let Err(e) = r.verify("with the writer open") {
                    return context(&r, step, e);
                }
            }
            if r.rng.n(12) > 0 {
                continue;
            }
            match r.rng.n(4) {
                0 => {
                    drop(r.s.w.take());
                    r.log.push("close".into());
                }
                1 => {
                    r.s.kill();
                    r.log.push("kill".into());
                }
                k => {
                    let mut g = Rng(r.rng.n(u64::MAX) | 1);
                    if k == 2 {
                        r.s.fs.crash(&mut |_| 0);
                    } else {
                        r.s.fs.crash(&mut |k| g.n(k as u64) as usize);
                    }
                    drop(r.s.w.take());
                    r.log.push(format!("power loss {k}"));
                }
            }
        } else {
            drop(r.s.w.take());
            r.log.push("the power failed".into());
        }
        r.n.ends += 1;
        let mut opened = false;
        for _ in 0..12 {
            // Fresh readers: no view outlives a power loss.
            plain = match Archive::open(&r.s.path) {
                Ok(a) => a,
                Err(e) => return context(&r, step, format!("a reader's open: {e}")),
            };
            synced = Archive::open(&r.s.path).map_err(|e| e.to_string())?;
            if let Err(e) = r.reader(&plain, "after an end") {
                return context(&r, step, e);
            }
            match synced.read_synced(|db| read_all(db, r.s.src)) {
                Ok(m) if !r.written(&m) => {
                    return context(
                        &r,
                        step,
                        "synced after an end: contents never written".into(),
                    )
                }
                Ok(_) => {}
                // Not of these operations: a synced read after a lost
                // marker (§R2.4) can refuse the base's log as ending short
                // of its successor's `prev_end`, with or without them.
                // `verify` must report the lost marker.
                Err(e) if e.to_string().contains("not at the prev_end") => {
                    let lost = problems(&r.s.path)
                        .iter()
                        .any(|p| matches!(p, crate::archive::Problem::LostSyncMarker { .. }));
                    if !lost {
                        return context(
                            &r,
                            step,
                            format!("synced after an end: {e}, with no lost marker"),
                        );
                    }
                    r.n.lost_marker_synced += 1;
                }
                Err(e) => return context(&r, step, format!("synced after an end: {e}")),
            }
            if let Err(e) = r.verify("after an end") {
                return context(&r, step, e);
            }
            r.s.fs.clear_hooks();
            match r.rng.n(6) {
                0 | 1 => {
                    let (n, m, x) = (1 + r.rng.n(8), r.rng.n(4), r.rng.n(u64::MAX) | 1);
                    power_loss_before_sync(&r.s.fs, n, m, x);
                }
                2 => {
                    let n = 1 + r.rng.n(8);
                    r.s.fs.fail_nth_sync(Who::Writer, n);
                }
                _ => {}
            }
            let crashes = r.s.fs.stats().crashes;
            r.s.faults = Faults::none();
            let o = ArchiveMut::open_with_layout_faults(&r.s.path, LAYOUT, r.s.faults.clone());
            if r.s.fs.stats().crashes > crashes {
                r.n.losses_in_open += 1;
                r.log.push("the power failed in a writer open".into());
                continue;
            }
            match o {
                Ok(w) => {
                    r.s.w = Some(w);
                    opened = true;
                    break;
                }
                Err(e) => r.log.push(format!("open: {e}")),
            }
        }
        if !opened {
            return context(&r, step, "no writer open in 12".into());
        }
        r.log.push("opened".into());
        let own = read_all(r.s.w.as_ref().unwrap(), r.s.src).map_err(|e| e.to_string())?;
        let Some(m) = r.alts.iter().find(|a| by_name(a) == own).cloned() else {
            return context(&r, step, "the writer's contents were never written".into());
        };
        r.alts = vec![m];
        if let Err(e) = r.writer_state() {
            return context(&r, step, format!("after an open: {e}"));
        }
    }
    Ok(r.n)
}

/// Seeds `from` to `to`, `steps` steps each, in each of `modes`. The
/// counts must show each operation written, and, when `all`, a held view
/// evicted.
fn run_seeds(from: u64, to: u64, steps: u64, modes: &[CrashMode], all: bool) {
    let mut bad = vec![];
    let mut n = Counts::default();
    for seed in from..to {
        for &mode in modes {
            let r = std::panic::catch_unwind(|| random_clean(seed, steps, mode));
            match r {
                Ok(Ok(c)) => {
                    n.moves += c.moves;
                    n.caller += c.caller;
                    n.docs += c.docs;
                    n.ends += c.ends;
                    n.losses_in_open += c.losses_in_open;
                    n.evicted += c.evicted;
                    n.held += c.held;
                    n.held_evicted += c.held_evicted;
                    n.reads += c.reads;
                    n.lost_marker_synced += c.lost_marker_synced;
                    n.cleanings += c.cleanings;
                    n.most_victims = n.most_victims.max(c.most_victims);
                }
                Ok(Err(e)) => {
                    println!("seed {seed} {mode:?}: {e}");
                    bad.push((seed, mode));
                }
                Err(p) => {
                    println!(
                        "seed {seed} {mode:?}: panic {}",
                        p.downcast_ref::<String>()
                            .cloned()
                            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_default()
                    );
                    bad.push((seed, mode));
                }
            }
        }
    }
    println!("{n:?}");
    assert!(n.moves > 0 && n.caller > 0 && n.docs > 0 && (n.held_evicted > 0 || !all));
    assert!(n.cleanings > 0 || !all, "the cleaner cleaned nothing");
    assert!(bad.is_empty(), "{} bad: {bad:?}", bad.len());
}

/// Seeds `FROM` to `TO` (1 and 301 when unset), `STEPS` steps each (120),
/// in each crash mode.
#[test]
#[ignore = "random; run with FROM, TO and STEPS"]
fn random_cleaning_with_readers() {
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    run_seeds(
        env("FROM", 1),
        env("TO", 301),
        env("STEPS", 120),
        &ALL_MODES,
        true,
    );
}

/// [`random_cleaning_with_readers`] over two seeds of 40 steps, in one
/// crash mode.
#[test]
fn random_cleaning_with_readers_few_seeds() {
    run_seeds(1, 3, 40, &[CrashMode::Adversarial], false);
}

/// A blob named twice in one `move_blobs`, its copies in two `Blobs`
/// records: only the last copy is live.
#[test]
fn a_blob_named_twice_in_one_move() {
    let _c = cold_cap(4 << 10);
    let s = sim(CrashMode::Adversarial);
    let op = Op::Segment(SegmentOp {
        source_id: s.src,
        stream_id: s.stream,
        seq: 1,
        rows: 1,
        first_ts: 10,
        last_ts: 15,
        dropped_leading: 0,
        data: payload(1, 3000),
        index: None,
    });
    s.lw(|w| w.commit(&[op])).unwrap();
    let one = (s.src, s.stream, 1, MOVE_DATA);
    s.lw(|w| w.move_blobs(&[one, one])).unwrap();
    assert_eq!(problems(&s.path), vec![]);
    s.live_checks();
}

/// A segment moved, dropped, and its cold region freed with no `Index`
/// since; the position reused by a cold header that a power loss tore
/// (§R2.7: "A power loss can tear a header or tombstone write"). The next
/// writer open must not issue the freed region's `seq` again while the
/// base's log names it: its own change, stopped after its header, leaves
/// that log the one every open reads.
#[test]
fn a_torn_header_after_a_free_does_not_reissue_a_seq_the_log_names() {
    use crate::archive::v6::region::{self, seq_of};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let faults = Faults::none();
    let mut w = ArchiveMut::create_with_layout_faults(&path, LAYOUT, faults.clone()).unwrap();
    let meta = SourceMeta {
        labels: [("n".to_string(), "a".to_string())].into(),
        metadata: Default::default(),
        clock_anchor_wall_ns: 0,
    };
    let id = w.insert_source(&meta).unwrap();
    for q in 0..4u64 {
        let m = SegmentMeta {
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
        };
        w.insert_segment(id, "s", q, &m, &payload(q, 30)).unwrap();
    }
    let (src, stream) = w.with_log_writer(|lw| {
        let (&src, s) = lw.catalog().sources.iter().next().unwrap();
        (src, s.stream_id("s").unwrap())
    });
    let mv = |w: &ArchiveMut, q: u64| {
        w.with_log_writer(|lw| lw.move_blobs(&[(src, stream, q, MOVE_DATA)]))
    };
    mv(&w, 1).unwrap();
    let cold = w.with_log_writer(|lw| {
        seq_of(
            lw.catalog().sources[&src].streams[&stream].segments[&1]
                .data
                .offset,
        )
    });
    let p = w.with_log_writer(|lw| {
        lw.regions_in_use_for_test()
            .into_iter()
            .find(|u| u.1 == cold)
            .unwrap()
            .0
    });
    w.with_log_writer(|lw| {
        lw.commit(&[Op::<Vec<u8>>::DropSegments {
            source_id: src,
            segments: vec![(stream, 1)],
        }])
    })
    .unwrap();
    // The next `Blobs` write fails: the cold region is closed and freed.
    faults.set(Some(Fault::Fail {
        at: faults.count() + 1,
    }));
    assert!(mv(&w, 2).is_err());
    faults.set(None);
    assert!(!w.with_log_writer(|lw| lw.regions_in_use_for_test().iter().any(|u| u.1 == cold)));
    let mut image = std::fs::read(&path).unwrap();
    // The next move writes a cold header at the freed position: the image
    // is the file at a power loss during that write, the header torn.
    mv(&w, 2).unwrap();
    let after = std::fs::read(&path).unwrap();
    let at = region::region_start(p, 4 << 20) as usize;
    assert_ne!(
        image[at..at + 4096],
        after[at..at + 4096],
        "position reused"
    );
    image[at..at + 100].copy_from_slice(&after[at..at + 100]);
    // The head headers that check in the file at `path`.
    let heads = |path: &std::path::Path| {
        let f =
            crate::archive::v6::sys::open(path, crate::archive::v6::sys::OpenHow::Read).unwrap();
        let o = crate::archive::v6::log::open(&f, "t").unwrap();
        let r = o.regions.as_ref().unwrap();
        r.vector.headers().filter(|h| h.role == Role::Head).count()
    };
    // The opens killed after their own change's header was written: the
    // case the test is for.
    let mut stopped = 0;
    for k in 1..12u64 {
        let copy = dir.path().join(format!("c{k}.dendro"));
        std::fs::write(&copy, &image).unwrap();
        assert_eq!(problems(&copy), vec![], "the torn header itself is free");
        // The writer open is killed at its `k`th call.
        let f = Faults::none();
        f.set(Some(Fault::FailFrom { at: k }));
        let heads_before = heads(&copy);
        let o = ArchiveMut::open_with_layout_faults(&copy, LAYOUT, f.clone());
        drop(o);
        // The kill fired (an open that fails to complete its change still
        // returns the writer, §R6.4), after the header landed.
        stopped += u64::from(f.count() >= k && heads(&copy) > heads_before);
        let db = Archive::open(&copy).unwrap_or_else(|e| panic!("killed at call {k}: {e}"));
        assert!(db.verify(Depth::Full).unwrap().problems.is_empty());
    }
    assert!(stopped > 0);
}

/// Moves of several regions of blobs in one call, one blob near a
/// region's size, a carry larger than a region.
#[test]
fn moves_and_carries_near_and_above_a_region() {
    let s = sim(CrashMode::Adversarial);
    let room = (4usize << 20) - 4096;
    for q in 1..12u64 {
        let op = Op::Segment(SegmentOp {
            source_id: s.src,
            stream_id: s.stream,
            seq: q,
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
            dropped_leading: 0,
            data: payload(q, if q == 5 { room - 4096 } else { 1500 << 10 }),
            index: None,
        });
        s.lw(|w| w.commit(&[op])).unwrap();
    }
    let all: Vec<_> = (1..12).map(|q| (s.src, s.stream, q, MOVE_DATA)).collect();
    s.lw(|w| w.move_blobs(&all)).unwrap();
    s.live_checks();
    assert_eq!(problems(&s.path), vec![]);
    let before = read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
    assert_eq!(before.segs.len(), 12);
    // Caller rows of more than a region in all.
    for k in 0..6i64 {
        let op: Op<Vec<u8>> = Op::CallerRows {
            source_id: s.src,
            name: "c".into(),
            rows: vec![(k, vec![k as u8; 900 << 10])],
        };
        s.lw(|w| w.commit(&[op])).unwrap();
    }
    let catalog = s.catalog();
    let regions = s.lw(|w| w.regions_in_use_for_test());
    let e = s
        .lw(|w| w.carry_caller_rows(s.src, "c", i64::MAX))
        .unwrap_err()
        .to_string();
    assert!(e.contains("does not fit a region"), "{e}");
    assert_eq!(s.catalog(), catalog);
    assert_eq!(s.lw(|w| w.regions_in_use_for_test()), regions);
    assert_eq!(s.lw(|w| w.pending_for_test()), "none");
    s.lw(|w| w.carry_caller_rows(s.src, "c", 2)).unwrap();
    // A document near the region's size.
    let body = vec![b'7'; 3 << 20];
    let op = Op::PutDocument(PutDocument {
        uuid: "big".into(),
        kind: "k".into(),
        name: "d0".into(),
        content: Some(("s".into(), body)),
        created_wall_ns: 0,
        supersedes: None,
    });
    s.lw(|w| w.commit(&[op])).unwrap();
    s.lw(|w| w.carry_document("big")).unwrap();
    s.live_checks();
    assert_eq!(problems(&s.path), vec![]);
    let now = read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
    assert_eq!(now.segs, before.segs);
    assert_eq!(now.caller.len(), 6);
}

fn commit_segment(s: &Sim, q: u64) -> crate::error::Result<()> {
    s.segment(q)
}

/// Each counted call of a move and of the commit after it (which changes
/// region when the move failed) fails in turn; the writer is killed; the
/// power is lost before each read, write and sync of the next writer
/// open; `verify(Full)` and a full read run before any later open. In
/// each crash mode, keeping nothing unsynced, everything or a random
/// part.
#[test]
#[ignore = "about five minutes; the reduced form below runs in the gate"]
fn a_failed_call_a_kill_and_a_power_loss_before_any_call_of_the_next_open() {
    let (losses, failed_moves, failed_changes, adopted) = failed_call_sweep(
        &ALL_MODES,
        &[0, 1, 2],
        1,
        &[0, 1, 2],
        &(1..40).collect::<Vec<_>>(),
    );
    println!("{losses} {failed_moves} {failed_changes} {adopted}");
    assert!(losses > 1000 && failed_moves > 0 && failed_changes == 0 && adopted > 0);
}

/// [`a_failed_call_a_kill_and_a_power_loss_before_any_call_of_the_next_open`]
/// in one crash mode, with an open cold region no `Index` lists, keeping
/// a random part of what is unsynced, the move failing at every third
/// call, and a power loss before the open's second call.
#[test]
fn a_failed_call_a_kill_and_a_power_loss_in_the_next_open_reduced() {
    let (losses, failed_moves, failed_changes, adopted) =
        failed_call_sweep(&[CrashMode::Adversarial], &[1], 3, &[2], &[2]);
    println!("{losses} {failed_moves} {failed_changes} {adopted}");
    assert!(losses > 2 && failed_moves > 0 && failed_changes == 0 && adopted > 0);
}

/// The crash modes of the long sweeps.
const ALL_MODES: [CrashMode; 3] = [
    CrashMode::Adversarial,
    CrashMode::Xfs,
    CrashMode::Ext4Ordered,
];

/// The sweep of the two tests above, over `modes`, the cold regions
/// `listed` (0 none open, 1 one open that no `Index` lists, 2 one listed
/// with an earlier `end`), the amounts of unsynced data kept `keeps` (0
/// none, 1 all but one, 2 a random part), and a power loss before the
/// open's `ns`th calls; the move fails at every `k_step`th call. Returns
/// the power losses run, the moves that failed, the moves after which the
/// next commit failed too, and the opens that adopted a cold region.
fn failed_call_sweep(
    modes: &[CrashMode],
    listed: &[u8],
    k_step: usize,
    keeps: &[u64],
    ns: &[u64],
) -> (u64, u64, u64, u64) {
    let mut losses = 0u64;
    let mut failed_moves = 0u64;
    let mut adopted = 0u64;
    let mut failed_changes = 0u64;
    for &mode in modes {
        for &listed in listed {
            for k in (1..14u64).step_by(k_step) {
                for &keep in keeps {
                    for &n in ns {
                        let mut s = sim(mode);
                        for q in 1..6 {
                            commit_segment(&s, q).unwrap();
                        }
                        let one = |s: &Sim, q: u64| {
                            let b = (s.src, s.stream, q, MOVE_DATA);
                            s.lw(|w| w.move_blobs(&[b]))
                        };
                        if listed > 0 {
                            // An open cold region no `Index` lists, or one
                            // listed with an earlier `end`.
                            one(&s, 1).unwrap();
                        }
                        if listed == 2 {
                            s.index().unwrap();
                        }
                        let m0 = read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
                        s.faults.set(Some(Fault::Fail {
                            at: s.faults.count() + k,
                        }));
                        let moved = one(&s, 3);
                        let next = commit_segment(&s, 6);
                        s.faults.set(None);
                        let mut allowed = vec![m0.clone()];
                        let mut m1 = m0.clone();
                        let data = b"segment 6".to_vec();
                        m1.segs.insert(6, (crc32c::crc32c(&data), data.len(), None));
                        if next.is_ok() {
                            allowed.clear();
                        }
                        allowed.push(m1);
                        failed_moves += u64::from(moved.is_err());
                        failed_changes += u64::from(moved.is_err() && next.is_err());
                        let what = format!("{mode:?} listed {listed} k {k} keep {keep} n {n}");
                        s.kill();
                        assert_eq!(problems(&s.path), vec![], "{what}: killed");
                        let fs = s.fs.clone();
                        let mut seen = 0;
                        s.fs.before_call(
                            move |who, _| {
                                seen += u64::from(who == Who::Writer);
                                seen == n
                            },
                            move || {
                                let mut r = Rng(keep * 7919 + n * 31 + k + 1);
                                fs.crash(&mut |x| match keep {
                                    0 => 0,
                                    1 => x - 1,
                                    _ => r.n(x as u64) as usize,
                                })
                            },
                        );
                        let o = ArchiveMut::open_with_layout(&s.path, LAYOUT);
                        let ran = s.fs.hooks_pending() == 0;
                        s.fs.clear_hooks();
                        drop(o);
                        if !ran {
                            break;
                        }
                        losses += 1;
                        assert_eq!(problems(&s.path), vec![], "{what}: lost");
                        let got = read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
                        assert!(allowed.contains(&got), "{what}: {got:?}");
                        s.reopen();
                        s.live_checks();
                        adopted += u64::from(!cold(&s).is_empty());
                        assert_eq!(problems(&s.path), vec![], "{what}: reopened");
                        s.index().unwrap();
                        one(&s, 4).unwrap();
                        s.live_checks();
                        assert_eq!(problems(&s.path), vec![], "{what}: moved again");
                        assert_eq!(
                            read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap(),
                            got,
                            "{what}"
                        );
                    }
                }
            }
        }
    }
    (losses, failed_moves, failed_changes, adopted)
}

/// Several operations in one commit: a segment moved and dropped, moved
/// twice, moved to the copy another segment's equal bytes have; a
/// document put and carried; caller rows carried beside new ones.
#[test]
fn operations_together_in_one_commit_keep_the_counters() {
    let mut s = sim(CrashMode::Adversarial);
    for q in 1..8 {
        commit_segment(&s, q).unwrap();
    }
    let (src, stream) = (s.src, s.stream);
    let b = |q: u64| (src, stream, q, MOVE_DATA);
    s.lw(|w| w.move_blobs(&[b(1), b(2), b(3)])).unwrap();
    let at = |s: &Sim, q: u64| s.catalog().sources[&src].streams[&stream].segments[&q].data;
    let to = |s: &Sim, q: u64| Op::<Vec<u8>>::MoveBlobs {
        moves: vec![crate::archive::v6::ops::MoveBlob {
            source_id: src,
            stream_id: stream,
            seq: q,
            which: MOVE_DATA,
            to: at(s, q),
        }],
    };
    let drop_one = |q: u64| Op::<Vec<u8>>::DropSegments {
        source_id: src,
        segments: vec![(stream, q)],
    };
    let rows = |ts: &[i64]| Op::CallerRows {
        source_id: src,
        name: "c".into(),
        rows: ts
            .iter()
            .map(|t| (*t, format!("r{t}").into_bytes()))
            .collect(),
    };
    s.lw(|w| w.commit(&[rows(&[1, 2, 3])])).unwrap();
    s.lw(|w| w.commit(&[rows(&[2, 9])])).unwrap();
    let doc = |u: &str| {
        Op::PutDocument(PutDocument {
            uuid: u.into(),
            kind: "k".into(),
            name: "d0".into(),
            content: Some(("s".into(), b"\"x\"".to_vec())),
            created_wall_ns: 0,
            supersedes: None,
        })
    };
    let carry = |u: &str| Op::CarryDocument {
        uuid: u.into(),
        body: b"\"x\"".to_vec(),
    };
    for ops in [
        vec![to(&s, 1), to(&s, 1)],
        vec![to(&s, 1), drop_one(1)],
        vec![doc("a"), carry("a"), carry("a")],
        vec![carry("a"), doc("b"), carry("b")],
        vec![
            rows(&[1, 2, 20]),
            Op::CarryCallerRows {
                source_id: src,
                name: "c".into(),
                through_ts: 2,
                rows: vec![
                    (1, b"r1".to_vec()),
                    (2, b"r2".to_vec()),
                    (2, b"r2".to_vec()),
                ],
            },
            rows(&[2]),
        ],
    ] {
        s.lw(|w| w.commit(&ops)).unwrap();
        s.live_checks();
        assert_eq!(problems(&s.path), vec![]);
    }
    let want = read_all(&Archive::open(&s.path).unwrap(), src).unwrap();
    let ts: Vec<i64> = want.caller.iter().map(|r| r.0).collect();
    assert_eq!(ts, [1, 1, 2, 2, 2, 2, 3, 9, 20]);
    s.lw(|w| w.carry_caller_rows(src, "c", 5)).unwrap();
    s.lw(|w| w.carry_caller_rows(src, "c", 9)).unwrap();
    s.lw(|w| {
        w.commit(&[Op::<Vec<u8>>::DropCallerRows {
            source_id: src,
            name: "c".into(),
            below_ts: 2,
        }])
    })
    .unwrap();
    s.lw(|w| w.commit(&[rows(&[1, 4])])).unwrap();
    s.lw(|w| w.carry_caller_rows(src, "c", i64::MAX)).unwrap();
    s.live_checks();
    let got = read_all(&Archive::open(&s.path).unwrap(), src).unwrap();
    let ts: Vec<i64> = got.caller.iter().map(|r| r.0).collect();
    assert_eq!(ts, [1, 2, 2, 2, 2, 3, 4, 9, 20]);
    drop(s.w.take());
    s.reopen();
    s.live_checks();
    assert_eq!(
        read_all(&Archive::open(&s.path).unwrap(), src).unwrap(),
        got
    );
    assert_eq!(problems(&s.path), vec![]);
}

/// Two revisions with one uuid: `verify` accepts a file that holds them,
/// and two calls of `CarryDocument` of that uuid restate the first and never
/// the second.
#[test]
fn a_second_revision_with_a_uuid_already_held() {
    let s = sim(CrashMode::Adversarial);
    let doc = |body: &str| {
        Op::PutDocument(PutDocument {
            uuid: "same".into(),
            kind: "k".into(),
            name: "d0".into(),
            content: Some(("s".into(), body.as_bytes().to_vec())),
            created_wall_ns: 0,
            supersedes: None,
        })
    };
    s.lw(|w| w.commit(&[doc("\"one\"")])).unwrap();
    s.lw(|w| w.commit(&[doc("\"two, longer\"")])).unwrap();
    assert_eq!(problems(&s.path), vec![], "verify accepts the two");
    let before: Vec<u64> = s
        .catalog()
        .documents
        .iter()
        .map(|d| d.content.as_ref().unwrap().1.offset)
        .collect();
    s.lw(|w| w.carry_document("same")).unwrap();
    s.lw(|w| w.carry_document("same")).unwrap();
    let after: Vec<u64> = s
        .catalog()
        .documents
        .iter()
        .map(|d| d.content.as_ref().unwrap().1.offset)
        .collect();
    assert_ne!(before[0], after[0]);
    assert_eq!(before[1], after[1], "the second is never restated");
    s.live_checks();
}

/// Bytes changed at random in the metas of the three operations: decoding
/// them and applying them to a catalog neither panics nor asks for memory
/// by a count the meta does not hold.
#[test]
fn damaged_operations_are_refused_without_a_panic() {
    use crate::archive::v6::codec::Ref;
    use crate::archive::v6::ops::{decode_commit_in, encode_commit_in, MoveBlob};
    let s = sim(CrashMode::Adversarial);
    for q in 1..4 {
        commit_segment(&s, q).unwrap();
    }
    s.lw(|w| w.move_blobs(&[(s.src, s.stream, 1, MOVE_DATA)]))
        .unwrap();
    s.lw(|w| {
        w.commit(&[Op::CallerRows {
            source_id: 1,
            name: "c".into(),
            rows: vec![(1, b"a".to_vec()), (2, b"b".to_vec())],
        }])
    })
    .unwrap();
    let c = s.catalog();
    let f = crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read).unwrap();
    let o = crate::archive::v6::log::open(&f, "t").unwrap();
    let space = o.regions.as_ref().unwrap().space.clone();
    let d = c.sources[&1].streams[&s.stream].segments[&1].data;
    let ops: Vec<Op<Vec<u8>>> = vec![
        Op::MoveBlobs {
            moves: vec![MoveBlob {
                source_id: 1,
                stream_id: s.stream,
                seq: 1,
                which: 0,
                to: d,
            }],
        },
        Op::CarryCallerRows {
            source_id: 1,
            name: "c".into(),
            through_ts: i64::MAX,
            rows: vec![(1, b"a".to_vec()), (2, b"b".to_vec())],
        },
        Op::CarryDocument {
            uuid: "u".into(),
            body: b"x".to_vec(),
        },
    ];
    let _: Ref = d;
    let mut rng = Rng(77);
    let (mut decoded, mut applied) = (0, 0);
    for op in ops {
        let (meta, body) = encode_commit_in(std::slice::from_ref(&op), Some(&space));
        for _ in 0..200_000 {
            let mut m = meta.clone();
            for _ in 0..1 + rng.n(4) {
                let at = rng.n(m.len() as u64) as usize;
                m[at] = match rng.n(4) {
                    0 => 0,
                    1 => 0xff,
                    2 => 0x7f,
                    _ => rng.n(256) as u8,
                };
            }
            if rng.n(8) == 0 {
                m.truncate(rng.n(m.len() as u64 + 1) as usize);
            }
            for sp in [Some(&*space), None] {
                if let Ok(x) = decode_commit_in(&m, body.len() as u64, sp) {
                    decoded += 1;
                    let mut c = c.clone();
                    applied += u32::from(c.try_commit(1 << 40, (1 << 40) + 64, &x.ops).is_ok());
                }
            }
        }
    }
    assert!(decoded > 1000 && applied > 100, "{decoded} {applied}");
}

/// A move whose commit fails, then the region change after it failing at
/// each of its calls (a second fault), a kill, and a power loss before
/// each call of the next writer open.
#[test]
#[ignore = "about five minutes; the reduced form below runs in the gate"]
fn a_failed_move_a_failed_change_a_kill_and_a_power_loss_in_the_open() {
    let (losses, failed_changes) =
        failed_change_sweep(&ALL_MODES, 1, &[0, 1, 2], &(1..40).collect::<Vec<_>>());
    assert!(
        losses > 1000 && failed_changes > 0,
        "{losses} {failed_changes}"
    );
}

/// [`a_failed_move_a_failed_change_a_kill_and_a_power_loss_in_the_open`]
/// in one crash mode, keeping a random part of what is unsynced, the move
/// failing at every second call, and a power loss before the open's third
/// call.
#[test]
fn a_failed_move_a_failed_change_a_kill_and_a_power_loss_in_the_open_reduced() {
    let (losses, failed_changes) = failed_change_sweep(&[CrashMode::Xfs], 2, &[2], &[3]);
    assert!(
        losses > 2 && failed_changes > 0,
        "{losses} {failed_changes}"
    );
}

/// The sweep of the two tests above, with the arguments of
/// [`failed_call_sweep`] but `listed`. Returns the power losses run and
/// the moves whose region change failed too.
fn failed_change_sweep(
    modes: &[CrashMode],
    k_step: usize,
    keeps: &[u64],
    ns: &[u64],
) -> (u64, u64) {
    let (mut losses, mut failed_changes) = (0u64, 0u64);
    for &mode in modes {
        for k in (1..8u64).step_by(k_step) {
            for j in 1..9u64 {
                for &keep in keeps {
                    for &n in ns {
                        let mut s = sim(mode);
                        for q in 1..6 {
                            commit_segment(&s, q).unwrap();
                        }
                        let one = |s: &Sim, q: u64| {
                            let b = (s.src, s.stream, q, MOVE_DATA);
                            s.lw(|w| w.move_blobs(&[b]))
                        };
                        one(&s, 1).unwrap();
                        let m0 = read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
                        let at = |j: u64| Fault::Fail {
                            at: s.faults.count() + j,
                        };
                        s.faults.set(Some(at(k)));
                        let moved = one(&s, 3);
                        s.faults.set(Some(at(j)));
                        let next = commit_segment(&s, 6);
                        s.faults.set(None);
                        if moved.is_ok() || next.is_ok() {
                            break;
                        }
                        failed_changes += 1;
                        let what = format!("{mode:?} k {k} j {j} keep {keep} n {n}");
                        s.kill();
                        assert_eq!(problems(&s.path), vec![], "{what}: killed");
                        let fs = s.fs.clone();
                        let mut seen = 0;
                        s.fs.before_call(
                            move |who, _| {
                                seen += u64::from(who == Who::Writer);
                                seen == n
                            },
                            move || {
                                let mut r = Rng(keep * 7919 + n * 31 + k + j * 5 + 1);
                                fs.crash(&mut |x| match keep {
                                    0 => 0,
                                    1 => x - 1,
                                    _ => r.n(x as u64) as usize,
                                })
                            },
                        );
                        let o = ArchiveMut::open_with_layout(&s.path, LAYOUT);
                        let ran = s.fs.hooks_pending() == 0;
                        s.fs.clear_hooks();
                        drop(o);
                        if !ran {
                            break;
                        }
                        losses += 1;
                        assert_eq!(problems(&s.path), vec![], "{what}: lost");
                        let read = || read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
                        let mut got = read();
                        let after = got.clone();
                        got.segs.remove(&6);
                        assert_eq!(got, m0, "{what}");
                        s.reopen();
                        s.live_checks();
                        assert_eq!(problems(&s.path), vec![], "{what}: reopened");
                        one(&s, 4).unwrap();
                        s.live_checks();
                        assert_eq!(problems(&s.path), vec![], "{what}: moved again");
                        let now = read_all(&Archive::open(&s.path).unwrap(), s.src).unwrap();
                        assert_eq!(now, after, "{what}");
                    }
                }
            }
        }
    }
    (losses, failed_changes)
}

/// The cold region segment `q`'s data is read from, by `seq`.
fn data_seq(s: &Sim, q: u64) -> u64 {
    use crate::archive::v6::region::seq_of;
    s.lw(|w| {
        seq_of(
            w.catalog().sources[&s.src].streams[&s.stream].segments[&q]
                .data
                .offset,
        )
    })
}

/// A `Blobs` record written into a cold region an `Index` lists, whose
/// sync fails: the region keeps the `end` it had (§R7.4: a failed `Blobs`
/// record is never named), so the next `Index` lists no record past what
/// is on the disk, and `verify` reports nothing.
#[test]
fn a_failed_blobs_sync_leaves_the_cold_regions_end() {
    let s = sim(CrashMode::Adversarial);
    for q in 1..4 {
        commit_segment(&s, q).unwrap();
    }
    let one = |q: u64| s.lw(|w| w.move_blobs(&[(s.src, s.stream, q, MOVE_DATA)]));
    one(1).unwrap();
    s.index().unwrap();
    let c = data_seq(&s, 1);
    let end = |s: &Sim| {
        s.lw(|w| w.newest_regions_section_for_test())
            .regions
            .iter()
            .find(|e| e.seq == c)
            .map(|e| e.end)
    };
    let listed = end(&s).expect("the cold region is listed");
    // The record is written into the open cold region, whose `end` moves
    // past it; its sync fails.
    s.fs.fail_nth_sync(Who::Writer, 1);
    assert!(one(2).is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    s.index().unwrap();
    assert_eq!(end(&s), Some(listed));
    assert_eq!(problems(&s.path), vec![]);
    s.live_checks();
}

/// A `Blobs` write that fails keeps no cold region for blobs still to
/// name: one whose only segment was dropped, before any `Index` named it
/// there, is freed.
#[test]
fn a_failed_blobs_write_keeps_no_region_for_blobs_to_name() {
    let s = sim(CrashMode::Adversarial);
    for q in 1..4 {
        commit_segment(&s, q).unwrap();
    }
    let one = |q: u64| s.lw(|w| w.move_blobs(&[(s.src, s.stream, q, MOVE_DATA)]));
    one(1).unwrap();
    let c = data_seq(&s, 1);
    s.lw(|w| {
        w.commit(&[Op::<Vec<u8>>::DropSegments {
            source_id: s.src,
            segments: vec![(s.stream, 1)],
        }])
    })
    .unwrap();
    s.faults.set(Some(Fault::Fail {
        at: s.faults.count() + 1,
    }));
    assert!(one(2).is_err());
    s.faults.set(None);
    assert!(!s.lw(|w| w.holds_to_name_for_test()));
    assert!(
        !s.lw(|w| w.regions_in_use_for_test())
            .iter()
            .any(|u| u.1 == c),
        "the cold region is freed"
    );
    assert_eq!(problems(&s.path), vec![]);
    s.live_checks();
}

/// A blob larger than an empty cold region is refused before anything is
/// written, the blobs listed before it included.
#[test]
fn a_blob_larger_than_a_cold_region_is_refused_with_nothing_written() {
    let _c = cold_cap(4 << 10);
    let s = sim(CrashMode::Adversarial);
    for (q, len) in [(1, 100), (2, 5000)] {
        let op = Op::Segment(SegmentOp {
            source_id: s.src,
            stream_id: s.stream,
            seq: q,
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
            dropped_leading: 0,
            data: payload(q, len),
            index: None,
        });
        s.lw(|w| w.commit(&[op])).unwrap();
    }
    let image = |path: &std::path::Path| {
        let f = crate::archive::v6::sim::fs::open(path, crate::archive::v6::sim::fs::OpenHow::Read)
            .unwrap();
        let mut b = vec![0; f.len().unwrap() as usize];
        f.read_exact_at(&mut b, 0).unwrap();
        b
    };
    let before = image(&s.path);
    let catalog = s.lw(|w| w.catalog().clone());
    let calls = s.faults.count();
    let e = s
        .lw(|w| {
            w.move_blobs(&[
                (s.src, s.stream, 1, MOVE_DATA),
                (s.src, s.stream, 2, MOVE_DATA),
            ])
        })
        .unwrap_err();
    assert!(e.to_string().contains("does not fit a cold region"), "{e}");
    assert_eq!(s.faults.count(), calls, "no write or sync");
    assert!(image(&s.path) == before, "the file is unchanged");
    assert_eq!(s.lw(|w| w.catalog().clone()), catalog);
    assert!(cold(&s).is_empty());
    s.live_checks();
}
