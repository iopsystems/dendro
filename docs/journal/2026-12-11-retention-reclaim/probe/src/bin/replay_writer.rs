//! Replay hindsight's shape through the background `Writer` on a real file,
//! with the stream count, source metadata and per-stream segment sizes of a
//! real rezolus recording, and tick rows scaled so a tick commit is about
//! `tick_target` bytes. Prints the log growth in the second half of the run
//! and, per call (tick, seal, retention), the bytes it appended and how many
//! calls appended more than 600 kB (an `Index`, at this metadata size).
//!
//! Usage: replay_writer <recording> [ticks=2700] [tick_target=108000] [window=900] [out]
use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;
use std::collections::BTreeMap;
const SEC: i64 = 1_000_000_000;
struct Enc(BTreeMap<String, usize>);
impl SegmentEncoder for Enc {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let n = *self.0.get(ctx.stream).unwrap_or(&1000);
        Ok(Some(Segment { bytes: vec![7u8; n], rows: rows.len() as u64, first_ts: rows[0].ts, last_ts: rows[rows.len()-1].ts, index: None }))
    }
}
fn main() {
    let src = std::env::args().nth(1).unwrap();
    let ticks: i64 = std::env::args().nth(2).map(|s| s.parse().unwrap()).unwrap_or(2700);
    let tick_target: usize = std::env::args().nth(3).map(|s| s.parse().unwrap()).unwrap_or(108_000);
    let window: i64 = std::env::args().nth(4).map(|s| s.parse().unwrap()).unwrap_or(900);
    let out = std::env::args().nth(5).unwrap_or("replay.dendro".into());
    let db0 = Archive::open(std::path::Path::new(&src)).unwrap();
    let md = db0.source_metadata(1).unwrap();
    let streams = db0.all_streams(1).unwrap();
    let mut info = vec![]; let mut segsz = BTreeMap::new();
    for st in &streams {
        let segs = db0.read_segment_meta(1, st).unwrap();
        let rows: u64 = segs.iter().map(|m| m.1.rows).sum();
        let bytes = db0.stream_bytes(1, st).unwrap();
        segsz.insert(st.clone(), (bytes / segs.len() as u64) as usize);
        info.push((st.clone(), rows as f64 / 14402.0, bytes as f64 / rows as f64));
    }
    let w: f64 = info.iter().map(|i| i.1 * i.2).sum();
    let k = tick_target as f64 / w;
    let _ = std::fs::remove_file(&out);
    let mut wr = Writer::create(std::path::Path::new(&out), Box::new(Enc(segsz))).unwrap();
    let meta = SourceMeta { labels: BTreeMap::from([("host".into(), "ip-172-31-0-1".into())]), metadata: md, clock_anchor_wall_ns: 0 };
    let stagger_key = dendro::seal::source_stagger_key(&meta.labels);
    let mut sw = wr.add_source(meta).unwrap();
    let n = info.len();
    let mut emitted = vec![0f64; n]; let mut since = vec![0u64; n];
    let mut half = (0u64, 0i64);
    let mut lb = 0u64; let mut acc: BTreeMap<&str,(u64,u64,u64)> = BTreeMap::new();
    macro_rules! note { ($k:expr, $t:expr) => {{ if $t > ticks/2 { let l = wr.space_stats().unwrap().log_bytes; let d = l.saturating_sub(lb); lb = l; let e = acc.entry($k).or_insert((0,0,0)); e.0 += 1; e.1 += d; if d > 600_000 { e.2 += 1; } } }} }
    for t in 1..=ticks {
        let mut rows = vec![];
        for (i, inf) in info.iter().enumerate() {
            emitted[i] += inf.1;
            if emitted[i] >= 1.0 { emitted[i] -= 1.0; since[i] += 1;
                rows.push(WalRow { stream: inf.0.clone(), ts: t * SEC, wall_offset: 0, row: vec![(t % 251) as u8; ((inf.2 * k) as usize).max(1)] }); }
        }
        if t == ticks/2 + 1 { lb = wr.space_stats().unwrap().log_bytes; }
        sw.wal(rows).unwrap(); note!("tick", t);
        let due: Vec<String> = (0..n).filter(|&i| { let first = if std::env::var_os("REPLAY_POLICY_STAGGER").is_some() {
            1 + (300.0 - 300.0 / 128.0 * dendro::seal::stagger_bucket(&info[i].0, &stagger_key) as f64).ceil() as i64
        } else { 1 + (i as i64 * 300) / n as i64 }; t >= first && (t - first) % 300 == 0 && since[i] > 0 }).map(|i| info[i].0.clone()).collect();
        if !due.is_empty() { sw.seal(due.clone()).unwrap(); for s in &due { let i = info.iter().position(|x| &x.0 == s).unwrap(); since[i] = 0; } note!("seal", t); }
        if t > window {
            if std::env::var_os("REPLAY_TWO_PASSES").is_some() {
                sw.evict_streams_before((t - window) * SEC, Box::new(|s: &str| !s.ends_with("/occupants"))).unwrap();
                sw.evict_streams_before((t - window - 300).max(0) * SEC, Box::new(|s: &str| s.ends_with("/occupants"))).unwrap();
            } else {
                sw.evict_before((t - window) * SEC).unwrap();
            }
            note!("evict", t);
        }
        if t == ticks / 2 { sw.sync().unwrap(); half = (wr.space_stats().unwrap().log_bytes, t); eprintln!("MEASURE_BEGIN {}", half.0); }
    }
    sw.sync().unwrap();
    let s = wr.space_stats().unwrap();
    eprintln!("MEASURE_END {}", s.log_bytes);
    let rate = (s.log_bytes.saturating_sub(half.0)) as f64 / (ticks - half.1) as f64;
    println!("Writer: ticks {ticks} window {window}: log growth second half {:.0} B/s = {:.0} MB/h", rate, rate * 3600.0 / 1e6);
    for (k,(n,b,big)) in &acc { println!("  {k}: calls {n} bytes {b} mean {:.0} calls adding >600k: {big}", *b as f64 / *n as f64); }
    println!("stats: apparent {} log {} alloc {:?} live {} wal {} punched {}", s.apparent_bytes, s.log_bytes, s.allocated_bytes, s.live_bytes, s.wal_record_bytes, s.punched_bytes);
}
