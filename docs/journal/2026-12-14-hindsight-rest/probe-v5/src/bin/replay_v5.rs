//! The replay of `../probe` (`replay_carry`), written through dendro
//! 0.8.3's v5 writer, the format hindsight buffers used before v6.
//!
//! The same streams, rows, seal schedule and two retention passes. Every
//! `sample` ticks in the second half it writes one `V5SAMPLE` line to
//! stderr: the database file's and its `-wal` sidecar's allocated
//! (`st_blocks` x 512) and apparent bytes, the page count, free pages and
//! page size from a reader's `page_stats`, the segment bytes
//! (`stream_bytes` summed over streams), and the bytes of rows not yet
//! sealed by the replay's own schedule.
//!
//! Usage: replay_v5 <recording> <ticks> <tick_target> <window> <out> [sample=60]
use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;

const SEC: i64 = 1_000_000_000;
const SEAL_EVERY: i64 = 300;
const OCCUPANT_LAG: i64 = 300;

struct Enc(BTreeMap<String, usize>);

impl SegmentEncoder for Enc {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let n = *self.0.get(ctx.stream).unwrap_or(&1000);
        Ok(Some(Segment {
            bytes: vec![7u8; n],
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

struct Info {
    name: String,
    /// Rows per tick.
    rate: f64,
    /// Bytes per row in the replay.
    row: usize,
    /// The tick of the first seal.
    first_seal: i64,
}

fn arg<T: std::str::FromStr>(n: usize) -> Option<T> {
    std::env::args()
        .nth(n)
        .map(|s| s.parse().ok().expect("argument"))
}

fn main() {
    let src: String = arg(1).expect("recording");
    let ticks: i64 = arg(2).expect("ticks");
    let tick_target: f64 = arg(3).expect("tick_target");
    let window: i64 = arg(4).expect("window");
    let out: String = arg(5).expect("out");
    let sample: i64 = arg(6).unwrap_or(60);
    let uniform = std::env::var_os("REPLAY_UNIFORM").is_some();
    let one_pass = std::env::var_os("REPLAY_ONE_PASS").is_some();

    let db0 = Archive::open(std::path::Path::new(&src)).unwrap();
    let md = db0.source_metadata(1).unwrap();
    let streams = db0.all_streams(1).unwrap();
    // The recording's span in seconds, from its first and last segment.
    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
    let mut raw = vec![];
    let mut segsz = BTreeMap::new();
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
        segsz.insert(st.clone(), (bytes / segs.len() as u64) as usize);
        raw.push((st.clone(), rows as f64, bytes as f64 / rows as f64));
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
    let n = raw.len();
    let info: Vec<Info> = raw
        .into_iter()
        .enumerate()
        .map(|(i, (name, rows, bpr))| {
            let first_seal = if uniform {
                1 + (i as i64 * SEAL_EVERY) / n as i64
            } else {
                let b = dendro::seal::stagger_bucket(&name, &stagger_key) as f64;
                1 + (SEAL_EVERY as f64 - SEAL_EVERY as f64 / 128.0 * b).ceil() as i64
            };
            Info {
                rate: rows / span,
                row: ((bpr * k) as usize).max(1),
                first_seal,
                name,
            }
        })
        .collect();
    println!(
        "streams {n} span_s {span} k {k:.4} tick_bytes_est {:.0} uniform {uniform} one_pass {one_pass}",
        info.iter().map(|i| i.rate * i.row as f64).sum::<f64>()
    );

    let _ = std::fs::remove_file(&out);
    let mut wr = Writer::create(std::path::Path::new(&out), Box::new(Enc(segsz))).unwrap();
    let mut sw = wr.add_source(meta).unwrap();
    let mut emitted = vec![0f64; n];
    // The tick of each stream's oldest row not yet sealed.
    let mut unsealed_from: Vec<Option<i64>> = vec![None; n];
    let mut unsealed_bytes = vec![0u64; n];
    for t in 1..=ticks {
        let mut rows = vec![];
        for (i, inf) in info.iter().enumerate() {
            emitted[i] += inf.rate;
            if emitted[i] >= 1.0 {
                emitted[i] -= 1.0;
                unsealed_from[i].get_or_insert(t);
                unsealed_bytes[i] += inf.row as u64;
                rows.push(WalRow {
                    stream: inf.name.clone(),
                    ts: t * SEC,
                    wall_offset: 0,
                    row: vec![(t % 251) as u8; inf.row],
                });
            }
        }
        sw.wal(rows).unwrap();
        let due: Vec<usize> = (0..n)
            .filter(|&i| {
                let f = info[i].first_seal;
                t >= f && (t - f) % SEAL_EVERY == 0 && unsealed_from[i].is_some()
            })
            .collect();
        if !due.is_empty() {
            sw.seal(due.iter().map(|&i| info[i].name.clone()).collect())
                .unwrap();
            for &i in &due {
                unsealed_from[i] = None;
                unsealed_bytes[i] = 0;
            }
        }
        if t > window {
            if one_pass {
                sw.evict_before((t - window) * SEC).unwrap();
            } else {
                sw.evict_streams_before(
                    (t - window) * SEC,
                    Box::new(|s: &str| !s.ends_with("/occupants")),
                )
                .unwrap();
                sw.evict_streams_before(
                    (t - window - OCCUPANT_LAG).max(0) * SEC,
                    Box::new(|s: &str| s.ends_with("/occupants")),
                )
                .unwrap();
            }
        }
        if t > ticks / 2 && t % sample == 0 {
            sw.sync().unwrap();
            let blocks =
                |p: &str| std::fs::metadata(p).map_or((0, 0), |m| (m.blocks() * 512, m.len()));
            let (db_alloc, db_len) = blocks(&out);
            let (wal_alloc, wal_len) = blocks(&format!("{out}-wal"));
            let rd = Archive::open(std::path::Path::new(&out)).unwrap();
            let ps = rd.page_stats().unwrap();
            let mut seg = 0u64;
            for inf in &info {
                seg += rd.stream_bytes(sw.source_id(), &inf.name).unwrap_or(0);
            }
            drop(rd);
            let unsealed: u64 = unsealed_bytes.iter().sum();
            eprintln!(
                "V5SAMPLE {t} allocated {} wal_allocated {wal_alloc} apparent {db_len} wal_apparent {wal_len} pages {} free {} page_size {} segments {seg} unsealed_rows {unsealed}",
                db_alloc, ps.pages, ps.free, ps.page_size,
            );
        }
    }
    sw.sync().unwrap();
}
