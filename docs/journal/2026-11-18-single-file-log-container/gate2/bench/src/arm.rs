// One arm of the Gate 2 bench. Included twice by main.rs: once with
// `dendro` = dendro at 3dc5c1b (v5) and once with `dendro` = this tree (v6).
// The two crates have the same public API for everything used here, so the
// arms run the same code.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::seal::{source_stagger_key, SealPolicy, SegmentAccount};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

use crate::common::{fnv, TickOut, STREAMS};
use rows::tick_rows;

/// I1's encoder: a Parquet file of `ts` Int64 and `row` Binary, written with
/// `segment::writer_props()`.
pub struct Enc;

impl SegmentEncoder for Enc {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        use arrow::array::{BinaryArray, Int64Array};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        let schema = Arc::new(Schema::new(vec![
            Field::new("ts", DataType::Int64, false),
            Field::new("row", DataType::Binary, false),
        ]));
        let ts = Int64Array::from(rows.iter().map(|r| r.ts).collect::<Vec<_>>());
        let row = BinaryArray::from(rows.iter().map(|r| r.row.as_slice()).collect::<Vec<_>>());
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(ts), Arc::new(row)])?;
        let mut buf = Vec::new();
        let mut w = parquet::arrow::ArrowWriter::try_new(
            &mut buf,
            schema,
            Some(dendro::segment::writer_props()),
        )?;
        w.write(&batch)?;
        w.close()?;
        Ok(Some(Segment {
            bytes: buf,
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

/// Take the hooks' records (and reset them).
pub fn take_hooks() -> (Vec<(u8, u64)>, Vec<u64>, u64, u64, u64) {
    dendro::gate2::take()
}

/// I1 for one arm: create a fresh archive at `path`, run `warm` untimed and
/// `ticks` timed ticks paced at `pace`, sealing per `SealPolicy::default()`.
pub fn tick_trial(
    path: &Path,
    warm: usize,
    ticks: usize,
    pace: Duration,
    commit_sync: u8,
    no_markers: bool,
    no_prealloc: bool,
) -> TickOut {
    dendro::gate2::COMMIT_SYNC.store(commit_sync, Ordering::Relaxed);
    dendro::gate2::NO_MARKERS.store(no_markers, Ordering::Relaxed);
    dendro::gate2::NO_PREALLOC.store(no_prealloc, Ordering::Relaxed);
    dendro::gate2::ON.store(false, Ordering::Relaxed);
    let mut w = Writer::create(path, Box::new(Enc)).expect("create");
    let mut labels = BTreeMap::new();
    labels.insert("source".to_string(), "gate2".to_string());
    let key = source_stagger_key(&labels);
    let mut src = w
        .add_source(SourceMeta {
            labels,
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .expect("add_source");
    let policy = SealPolicy::default();
    let names: Vec<String> = (0..STREAMS).map(crate::common::stream_name).collect();
    let mut accts: Vec<SegmentAccount> = names
        .iter()
        .map(|s| SegmentAccount::open_first(s, &key, &policy))
        .collect();
    let mut seal_e2e: Vec<f64> = Vec::new();
    let start = Instant::now();
    for i in 0..(warm + ticks) {
        if i == warm {
            src.sync().expect("sync");
            let _ = dendro::gate2::take();
            dendro::gate2::ON.store(true, Ordering::Relaxed);
        }
        // Pace on a fixed schedule from the start.
        let due = start + pace * i as u32;
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
        let rows = tick_rows(i as u64);
        let ts = rows[0].ts;
        for (a, r) in accts.iter_mut().zip(&rows) {
            a.add_row(r.row.len(), ts);
        }
        src.wal(rows).expect("wal");
        let now = Instant::now();
        let mut batch = Vec::new();
        for (k, a) in accts.iter_mut().enumerate() {
            if a.is_due(now) {
                batch.push(names[k].clone());
                a.rotate(&policy, now);
            }
        }
        if !batch.is_empty() {
            let t = Instant::now();
            src.seal_capped(batch, policy.max_rows).expect("seal");
            src.sync().expect("sync");
            if i >= warm {
                seal_e2e.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
    }
    src.sync().expect("sync");
    dendro::gate2::ON.store(false, Ordering::Relaxed);
    let (iters, seals, punch_ns, punches, timer_syncs) = dendro::gate2::take();
    let timer_work = dendro::gate2::take_timer_work();
    drop(src);
    w.join().expect("join");
    TickOut::from_hooks(iters, seals, seal_e2e, punch_ns, punches, timer_syncs, timer_work)
}

/// R1 and R2: `Archive::open` + `read::catalog`. Returns the seconds taken
/// and the number of segments the catalog lists.
pub fn open_catalog(path: &Path) -> (f64, u64) {
    let t = Instant::now();
    let a = Archive::open(path).expect("open");
    let cat = dendro::read::catalog(&a).expect("catalog");
    let dt = t.elapsed().as_secs_f64();
    let segs = cat.iter().flat_map(|s| &s.streams).map(|s| s.segments).sum();
    (dt, segs)
}

/// Every (source, stream) in the archive.
fn streams(a: &Archive) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    for s in a.read_sources().expect("sources") {
        for st in a.all_streams(s.id).expect("streams") {
            out.push((s.id, st));
        }
    }
    out
}

/// R3: every segment's bytes and every live row, every stream, `seq` order.
/// Returns seconds, segment bytes, live-row bytes.
pub fn scan(path: &Path) -> (f64, u64, u64) {
    let t = Instant::now();
    let a = Archive::open(path).expect("open");
    let mut seg_bytes = 0u64;
    let mut live_bytes = 0u64;
    for (sid, st) in streams(&a) {
        for (seq, _) in a.read_segment_meta(sid, &st).expect("meta") {
            seg_bytes += a.read_segment_bytes(sid, &st, seq).expect("bytes").map_or(0, |b| b.len() as u64);
        }
        for r in a.live_wal(sid, &st).expect("live") {
            live_bytes += r.row.len() as u64;
        }
    }
    (t.elapsed().as_secs_f64(), seg_bytes, live_bytes)
}

/// Every segment of the archive, (source, stream, seq), sorted.
pub fn all_segments(path: &Path) -> Vec<(i64, String, u64)> {
    let a = Archive::open(path).expect("open");
    let mut out = Vec::new();
    for (sid, st) in streams(&a) {
        for (seq, _) in a.read_segment_meta(sid, &st).expect("meta") {
            out.push((sid, st.clone(), seq));
        }
    }
    out.sort();
    out
}

/// R4: fetch `picks` one at a time from one open handle. Returns per fetch
/// (seconds, size).
pub fn fetch(path: &Path, picks: &[(i64, String, u64)]) -> Vec<(f64, usize)> {
    let a = Archive::open(path).expect("open");
    let mut out = Vec::with_capacity(picks.len());
    for (sid, st, seq) in picks {
        let t = Instant::now();
        let b = a.read_segment_bytes(*sid, st, *seq).expect("bytes").expect("segment present");
        out.push((t.elapsed().as_secs_f64(), b.len()));
    }
    out
}

/// The correctness checks' view of an archive: one line per fact, with
/// bytes as FNV-1a hashes. Source ids are left out (a copy may renumber
/// them); sources are keyed by uuid, else by labels.
pub fn fingerprint(path: &Path) -> Vec<String> {
    let a = Archive::open(path).expect("open");
    let mut out = Vec::new();
    for s in a.read_sources().expect("sources") {
        let key = s.uuid.clone().unwrap_or_else(|| format!("{:?}", s.meta.labels));
        out.push(format!(
            "source {key} labels={:?} metadata={:?} anchor={} complete={}",
            s.meta.labels, s.meta.metadata, s.meta.clock_anchor_wall_ns, s.complete
        ));
        out.push(format!("clock {key} {:?}", a.read_clock_offsets(s.id).expect("clock")));
        for st in a.all_streams(s.id).expect("streams") {
            let idx: BTreeMap<u64, Option<Vec<u8>>> =
                a.read_segment_indexes(s.id, &st).expect("indexes").into_iter().collect();
            for (seq, m) in a.read_segment_meta(s.id, &st).expect("meta") {
                let b = a.read_segment_bytes(s.id, &st, seq).expect("bytes").unwrap_or_default();
                out.push(format!(
                    "segment {key} {st} {seq} rows={} first={} last={} len={} fnv={:016x} index={:?}",
                    m.rows,
                    m.first_ts,
                    m.last_ts,
                    b.len(),
                    fnv(&b),
                    idx.get(&seq).map(|i| i.as_deref().map(fnv))
                ));
            }
            for r in a.live_wal(s.id, &st).expect("live") {
                out.push(format!("live {key} {st} {} {} {:016x}", r.ts, r.wall_offset, fnv(&r.row)));
            }
        }
        for name in a.caller_row_streams(s.id).expect("caller streams") {
            for r in a.read_caller_rows(s.id, &name, i64::MIN, i64::MAX).expect("caller rows") {
                out.push(format!("caller {key} {name} {r:?}"));
            }
        }
    }
    out
}

/// S2's L, from the catalog: segment bytes and live-row bytes, and the
/// number of segments and live rows.
pub fn live_payload(path: &Path) -> (u64, u64, u64, u64) {
    let a = Archive::open(path).expect("open");
    let (mut seg, mut live, mut nseg, mut nlive) = (0u64, 0u64, 0u64, 0u64);
    for (sid, st) in streams(&a) {
        for (seq, _) in a.read_segment_meta(sid, &st).expect("meta") {
            seg += a.read_segment_bytes(sid, &st, seq).expect("bytes").map_or(0, |b| b.len() as u64);
            nseg += 1;
        }
        for r in a.live_wal(sid, &st).expect("live") {
            live += r.row.len() as u64;
            nlive += 1;
        }
    }
    (seg, live, nseg, nlive)
}

/// The last open's (index length, records after the index, bytes after
/// it, restarts). Only v6 records it; v5 returns zeros.
pub fn last_open() -> (u64, u64, u64, u64) {
    dendro::gate2::last_open()
}
