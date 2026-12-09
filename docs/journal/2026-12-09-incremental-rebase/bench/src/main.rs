//! An I2-shaped recording at a higher rate, for the incremental rebase
//! (docs/journal/2026-12-09-incremental-rebase.md). One source, `STREAMS`
//! streams, one row of `ROW` pseudo-random bytes per stream per tick, each
//! stream sealed every `SEAL_TICKS` ticks (staggered), segments 1/11 of
//! their rows' bytes. I2 (Gate 2) appended about 135 KB of ticks a second
//! and grew about 41 MB of live bytes an hour; this does the same per tick,
//! at `--rate` ticks a second of wall time.
//!
//! Usage: irbench <dir> <rate> <minutes>. Needs DENDRO_SPACE_STATS=1. Prints
//! `RESULT key=value` lines.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use dendro::archive::{SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

const STREAMS: usize = 32;
const ROW: usize = 4096;
const SEAL_TICKS: i64 = 300;
const NS: i64 = 1_000_000_000;

/// A segment of every 11th byte of its rows, so segments are about 9% of
/// the tick bytes, as in I2.
struct Thin;

impl SegmentEncoder for Thin {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Ok(None);
        };
        Ok(Some(Segment {
            bytes: rows
                .iter()
                .flat_map(|r| r.row.iter().copied().step_by(11))
                .collect(),
            rows: rows.len() as u64,
            first_ts: first.ts,
            last_ts: last.ts,
            index: None,
        }))
    }
}

struct Rng(u64);

impl Rng {
    fn fill(&mut self, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        while v.len() < n {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            v.extend_from_slice(&self.0.to_le_bytes());
        }
        v.truncate(n);
        v
    }
}

fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p) as usize]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = Path::new(&args[1]);
    let rate: f64 = args[2].parse().unwrap();
    let minutes: f64 = args[3].parse().unwrap();
    assert_eq!(
        std::env::var("DENDRO_SPACE_STATS").as_deref(),
        Ok("1"),
        "set DENDRO_SPACE_STATS=1"
    );
    let path = dir.join("rec.dendro");
    let mut w = Writer::create(&path, Box::new(Thin)).unwrap();
    let mut s = w
        .add_source(SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "bench".to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let names: Vec<String> = (0..STREAMS).map(|i| format!("s{i:02}")).collect();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let period = Duration::from_secs_f64(1.0 / rate);
    let start = Instant::now();
    let end = start + Duration::from_secs_f64(minutes * 60.0);
    let mut next = start;
    let mut next_sample = start;
    let mut wal_us = Vec::new();
    let mut seal_us = Vec::new();
    let mut late_ms_max = 0u128;
    let mut t: i64 = 0;
    println!("RESULT kind=config rate={rate} minutes={minutes} streams={STREAMS} row={ROW} seal_ticks={SEAL_TICKS}");
    while Instant::now() < end {
        t += 1;
        let rows = names
            .iter()
            .map(|n| WalRow {
                stream: n.clone(),
                ts: t * NS,
                wall_offset: 0,
                row: rng.fill(ROW),
            })
            .collect();
        let a = Instant::now();
        s.wal(rows).unwrap();
        wal_us.push(a.elapsed().as_micros() as u64);
        let due: Vec<String> = names
            .iter()
            .enumerate()
            .filter(|(i, _)| (t + (*i as i64) * SEAL_TICKS / STREAMS as i64) % SEAL_TICKS == 0)
            .map(|(_, n)| n.clone())
            .collect();
        if !due.is_empty() && t > SEAL_TICKS / 2 {
            let a = Instant::now();
            s.seal(due).unwrap();
            seal_us.push(a.elapsed().as_micros() as u64);
        }
        let now = Instant::now();
        if now >= next_sample {
            let st = w.space_stats().unwrap();
            println!(
                "RESULT kind=sample s={} ticks={t} apparent={} allocated={} live={} rebase_copy={} rebases={} skipped={}",
                start.elapsed().as_secs(),
                st.apparent_bytes,
                st.allocated_bytes.unwrap_or(0),
                st.live_bytes,
                st.rebase_copy_bytes.unwrap_or(0),
                st.rebases,
                st.rebases_skipped
            );
            next_sample += Duration::from_secs(60);
        }
        next += period;
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        } else {
            late_ms_max = late_ms_max.max((now - next).as_millis());
        }
    }
    let ticks = t;
    let dropped = s.dropped_ticks();
    let before = w.space_stats().unwrap();
    let c = Instant::now();
    s.finalize((0, 0)).unwrap();
    w.join().unwrap();
    let close_ms = c.elapsed().as_millis();
    let md = std::fs::metadata(&path).unwrap();
    use std::os::unix::fs::MetadataExt;
    println!(
        "RESULT kind=close close_ms={close_ms} ticks={ticks} dropped={dropped} live_before={} apparent_before={} apparent={} allocated={}",
        before.live_bytes,
        before.apparent_bytes,
        md.len(),
        md.blocks() * 512
    );
    println!(
        "RESULT kind=latency wal_max_us={} wal_p999_us={} wal_p99_us={} seal_max_us={} late_ms_max={late_ms_max}",
        pct(&mut wal_us, 1.0),
        pct(&mut wal_us, 0.999),
        pct(&mut wal_us, 0.99),
        pct(&mut seal_us, 1.0)
    );
    // The writer's own account of each rebase call.
    let stats = std::fs::read_to_string(dir.join("rec.dendro.space-stats")).unwrap_or_default();
    let mut step_ms = Vec::new();
    let mut ran_ms = Vec::new();
    let mut skipped = 0;
    for line in stats.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let ms = v["rebase_ms"].as_u64();
        match (v["rebase"].as_str(), v["close"].as_bool()) {
            (Some(kind), Some(true)) => println!(
                "RESULT kind=close_rebase outcome={kind} rebase_ms={} steps={} live={} apparent={} allocated={} reason={}",
                ms.map_or("none".into(), |m| m.to_string()),
                v["rebase_steps"],
                v["live_bytes"],
                v["apparent_bytes"],
                v["allocated_bytes"],
                v["rebase_reason"]
            ),
            (Some("step"), _) => step_ms.push(ms.unwrap_or(0)),
            (Some("ran"), _) => {
                ran_ms.push(ms.unwrap_or(0));
                println!(
                    "RESULT kind=rebase wall_ms={} live={} copied={} final_ms={} steps={} elapsed_ms={}",
                    v["wall_ms"],
                    v["rebase_live_bytes"],
                    v["rebase_copied_bytes"],
                    v["rebase_ms"],
                    v["rebase_steps"],
                    v["rebase_elapsed_ms"]
                );
            }
            (Some("skipped"), _) => {
                skipped += 1;
                println!("RESULT kind=skipped reason={}", v["rebase_reason"]);
            }
            _ => {}
        }
    }
    println!(
        "RESULT kind=pauses steps={} step_max_ms={} step_p99_ms={} rebases={} final_max_ms={} skipped={skipped}",
        step_ms.len(),
        pct(&mut step_ms.clone(), 1.0),
        pct(&mut step_ms, 0.99),
        ran_ms.len(),
        pct(&mut ran_ms, 1.0)
    );
}
