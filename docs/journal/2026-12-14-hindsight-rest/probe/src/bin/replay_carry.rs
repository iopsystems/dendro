//! Replay a hindsight buffer's shape through the background `Writer` on a
//! real file, and report where its live bytes are.
//!
//! The shape comes from a real rezolus recording: the stream names, the
//! source metadata, each stream's rows per second and bytes per row, and
//! each stream's mean segment size. Rows are scaled so a tick commit is about
//! `tick_target` bytes. Each tick is one second of row time.
//!
//! By default the replay follows rezolus hindsight's storage adapter: first
//! seals from the seal policy's stagger bucket (about 150 to 300 seconds),
//! then one seal every 300 ticks per stream, and two retention passes per
//! tick (ordinary streams at the cutoff, `/occupants` streams 300 seconds
//! later). `REPLAY_UNIFORM=1` spreads first seals uniformly over 300 ticks
//! instead; `REPLAY_ONE_PASS=1` uses a single `evict_before`.
//!
//! Every `sample` ticks in the second half it writes to stderr one
//! `SAMPLE` line (the writer's `space_stats`) and one `HOLD` line (which
//! streams hold the oldest unsealed row, from the replay's own seal
//! schedule). With the library built with `measure.patch` and
//! `DENDRO_MEASURE_INDEX=1`, the library adds a `MEASURE_SPACE` line before
//! each `SAMPLE` and a `MEASURE_RECORD kind bytes carrying` line per record
//! appended, with its file offset. With `REPLAY_DUMP=1` as well, the
//! library writes one `MEASURE_REC` line per live record just before each
//! `SAMPLE`: its offset, length and kind, its pin counts, and what the
//! catalog has in it (segments, live rows, carry and reset offsets, caller
//! runs) with the oldest and newest content timestamps in seconds.
//!
//! Usage: replay_carry <recording> <ticks> <tick_target> <window> <out> [sample=60]
use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;
use std::collections::BTreeMap;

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
    let dump = std::env::var_os("REPLAY_DUMP").is_some();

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
        if t == ticks / 2 {
            sw.sync().unwrap();
            let s = wr.space_stats().unwrap();
            eprintln!("MEASURE_BEGIN {t} {}", s.log_bytes);
        }
        if t > ticks / 2 && t % sample == 0 {
            sw.sync().unwrap();
            // With `measure.patch`, the library dumps each live record in
            // this call only (it prints its stats at every `Space::stats`
            // call, this one included).
            if dump {
                std::env::set_var("DENDRO_MEASURE_DUMP", "1");
            }
            let s = wr.space_stats().unwrap();
            std::env::remove_var("DENDRO_MEASURE_DUMP");
            eprintln!(
                "SAMPLE {t} allocated {} apparent {} log {} live {} wal_record {} oldest_wal_record_ts {} rebases {}",
                s.allocated_bytes.unwrap_or(0),
                s.apparent_bytes,
                s.log_bytes,
                s.live_bytes,
                s.wal_record_bytes,
                s.oldest_wal_record_ts.map_or(-1, |v| v / SEC),
                s.rebases,
            );
            // Which streams hold the oldest unsealed row, by the replay's
            // own schedule: none of them is past the retention cutoff, so
            // each unsealed row is live until its stream's next seal.
            if let Some(oldest) = unsealed_from.iter().flatten().min().copied() {
                let near: Vec<usize> = (0..n)
                    .filter(|&i| unsealed_from[i].is_some_and(|f| f <= oldest + 5))
                    .collect();
                let held: u64 = near.iter().map(|&i| unsealed_bytes[i]).sum();
                let all: u64 = unsealed_bytes.iter().sum();
                let unsealed = unsealed_from.iter().filter(|f| f.is_some()).count();
                let next_seal = near
                    .iter()
                    .map(|&i| {
                        let f = info[i].first_seal;
                        if t < f {
                            f - t
                        } else {
                            SEAL_EVERY - (t - f) % SEAL_EVERY
                        }
                    })
                    .max()
                    .unwrap_or(0);
                eprintln!(
                    "HOLD {t} oldest_unsealed_tick {oldest} age {} streams_within_5 {} their_unsealed_bytes {held} all_unsealed_bytes {all} streams_unsealed {unsealed} of {n} next_seal_within {next_seal}",
                    t - oldest,
                    near.len(),
                );
            }
        }
    }
    sw.sync().unwrap();
    let s = wr.space_stats().unwrap();
    eprintln!("MEASURE_END {ticks} {}", s.log_bytes);
    println!(
        "end: allocated {} apparent {} log {} live {} wal_record {} rebases {} skipped {} punched {}",
        s.allocated_bytes.unwrap_or(0),
        s.apparent_bytes,
        s.log_bytes,
        s.live_bytes,
        s.wal_record_bytes,
        s.rebases,
        s.rebases_skipped,
        s.punched_bytes,
    );
}
