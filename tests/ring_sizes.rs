//! Byte counts for the ring-mode design (docs/FORMAT-v6-ring.md): the size
//! of each kind of record a rezolus-shaped rolling buffer writes, the size of
//! its `Index`, and the part of that `Index` a ring slot would restate.
//!
//! The inputs are hindsight's measured sizes, not its bytes:
//!
//! - one source with 708,161 bytes of metadata, and 112 streams: the counts
//!   of the 4-hour rezolus recording Gate 2 made for its I4 input, read with
//!   the probe in docs/journal/2026-12-11-ring-mode-design/probe;
//! - one tick a second of 112 rows of 920 bytes, about 107 KB a tick
//!   commit: Gate 2's I3 run of `rezolus hindsight` held 101,537 to 110,245
//!   bytes per live tick record (mean per run, `wal_record_bytes` over the
//!   live record count);
//! - each stream sealed every 300 ticks, staggered, into a 34,750-byte
//!   segment, with one clock observation per seal: 46.7 MB an hour, I3's
//!   rate (about 1,532 segments an hour of 30,461 bytes on average; this
//!   test seals 1,344 an hour, so each is larger);
//! - `evict_before(newest - 900 s)` after every tick, hindsight's default
//!   15-minute lookback.
//!
//! `ArchiveMut` writes no `Index` after a retention pass, so the log growth
//! printed here is less than a `Writer`'s: the `Writer` writes one after
//! each pass that leaves a whole block punchable (`reclaim_if_fragmented`,
//! src/writer.rs).
//!
//! Run, printing the tables:
//!
//! ```text
//! cargo test --release --test ring_sizes -- --nocapture
//! ```
//!
//! The test asserts only that the walk of the file accounts for every byte
//! of the log it reads, so that the printed counts cover the whole file.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, SegmentMeta, SourceMeta, WalRow};

const STREAMS: usize = 112;
const ROW_BYTES: usize = 920;
const SEGMENT_BYTES: usize = 34_750;
const METADATA_BYTES: usize = 708_161;
const SEAL_EVERY: i64 = 300;
const WINDOW: i64 = 900;
const SEC: i64 = 1_000_000_000;

/// Stream names of rezolus's length: an acquisition group and a metric,
/// 20 to 34 bytes.
fn stream_name(i: usize) -> String {
    format!("group_{i:03}_{}", "metric_name_xyz".repeat(1 + i % 2))
}

fn source_meta(metadata_bytes: usize) -> SourceMeta {
    let mut metadata = BTreeMap::new();
    for (k, v) in [
        ("producer_name", "rezolus"),
        ("producer_component", "agent"),
        ("version", "5.24.0"),
        ("sampling_interval_ms", "1000"),
    ] {
        metadata.insert(k.to_string(), v.to_string());
    }
    let fixed: usize = metadata.iter().map(|(k, v)| k.len() + v.len()).sum();
    let rest = metadata_bytes.saturating_sub(fixed + "descriptions".len());
    metadata.insert("descriptions".to_string(), "d".repeat(rest));
    SourceMeta {
        labels: BTreeMap::from([("host".to_string(), "ip-172-31-0-1".to_string())]),
        metadata,
        clock_anchor_wall_ns: 0,
    }
}

/// One record found by the walk.
struct Rec {
    offset: u64,
    kind: u8,
    len: u64,
    /// The first operation's code, for a `Commit`; 0 for a commit with no
    /// operations (a sync marker).
    first_op: u8,
    meta: Vec<u8>,
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn pad8(n: u64) -> u64 {
    (n + 7) & !7
}

/// Frame the record at `at` by FORMAT-v6.md §2.2: `sync`, the lengths, the
/// tail's `record_len` and `end_sync`. No CRC is checked; the file was
/// written by this test and closed.
fn frame(b: &[u8], at: usize) -> Option<Rec> {
    if at + 56 > b.len() || u32_at(b, at) != 0x52444e44 {
        return None;
    }
    let meta_len = u32_at(b, at + 24) as u64;
    let body_len = u64_at(b, at + 32);
    let len = pad8(40 + meta_len + 4) + pad8(body_len) + 16;
    let end = at as u64 + len;
    if end > b.len() as u64 {
        return None;
    }
    let tail = (end - 16) as usize;
    if u64_at(b, tail) != len || u32_at(b, tail + 12) != 0x444e4452 {
        return None;
    }
    let meta = b[at + 40..at + 40 + meta_len as usize].to_vec();
    let kind = b[at + 4];
    let first_op = if kind == 2 && meta_len >= 5 && u32_at(&meta, 0) > 0 {
        meta[4]
    } else {
        0
    };
    Some(Rec {
        offset: at as u64,
        kind,
        len,
        first_op,
        meta,
    })
}

/// Every record in the file, stepping 8 bytes at a time over bytes that do
/// not frame (punched ranges read as zeros). Returns the records and the
/// bytes not inside any record after the magic.
fn walk(path: &Path) -> (Vec<Rec>, u64) {
    let b = std::fs::read(path).unwrap();
    let mut out = Vec::new();
    let mut at = 8usize;
    let mut unframed = 0u64;
    while at < b.len() {
        match frame(&b, at) {
            Some(r) => {
                at += r.len as usize;
                out.push(r);
            }
            None => {
                at += 8;
                unframed += 8;
            }
        }
    }
    (out, unframed)
}

/// The sections of an `Index` meta (FORMAT-v6.md §4.1): code and bytes,
/// each counting its 6-byte section head.
fn sections(meta: &[u8]) -> Vec<(u16, u64)> {
    let n = u32_at(meta, 0) as usize;
    let mut at = 4;
    let mut out = Vec::new();
    for _ in 0..n {
        let code = u16::from_le_bytes(meta[at..at + 2].try_into().unwrap());
        let len = u32_at(meta, at + 2) as usize;
        out.push((code, 6 + len as u64));
        at += 6 + len;
    }
    out
}

const SECTION_NAMES: [&str; 10] = [
    "?",
    "Archive",
    "Sources",
    "Streams",
    "Segments",
    "LiveRecords",
    "CallerRuns",
    "ClockOffsets",
    "Bounds",
    "Documents",
];

/// The sections a ring slot restates at its start: everything but the
/// segments, the live records and the caller runs, which name records.
const RESTATED: [u16; 6] = [1, 2, 3, 7, 8, 9];

fn print_index(label: &str, r: &Rec) {
    println!(
        "{label}: Index record {} bytes, meta {}",
        r.len,
        r.meta.len()
    );
    let mut restated = 0;
    for (code, bytes) in sections(&r.meta) {
        println!(
            "  section {:>2} {:<12} {:>9} bytes",
            code, SECTION_NAMES[code as usize], bytes
        );
        if RESTATED.contains(&code) {
            restated += bytes;
        }
    }
    // A record holding only the restated sections: head 40, meta (section
    // count 4 + sections), meta_crc 4 padded to 8, tail 16.
    let record = pad8(40 + 4 + restated + 4) + 16;
    println!("  restated sections {restated} bytes; as a record of its own {record} bytes");
}

/// The catalog alone: one source and `STREAMS` streams with one live row each,
/// closed so that the last records are `Index` and `Closed`.
fn catalog_only(dir: &Path, metadata_bytes: usize) {
    let path = dir.join(format!("catalog-{metadata_bytes}.dendro"));
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&source_meta(metadata_bytes)).unwrap();
    let rows: Vec<WalRow> = (0..STREAMS)
        .map(|i| WalRow {
            stream: stream_name(i),
            ts: SEC,
            wall_offset: 0,
            row: vec![1; 8],
        })
        .collect();
    db.insert_wal_rows(id, &rows).unwrap();
    drop(db);
    let (recs, _) = walk(&path);
    let index = recs.iter().rev().find(|r| r.kind == 3).unwrap();
    print_index(
        &format!("catalog only, {metadata_bytes}-byte metadata, {STREAMS} streams"),
        index,
    );
}

#[test]
fn ring_sizes() {
    let dir = tempfile::tempdir().unwrap();
    catalog_only(dir.path(), METADATA_BYTES);

    let ticks: i64 = std::env::var("RING_SIZES_TICKS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_500);
    let path = dir.path().join("buffer.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&source_meta(METADATA_BYTES)).unwrap();
    let names: Vec<String> = (0..STREAMS).map(stream_name).collect();
    let mut last_sealed = vec![0i64; STREAMS];
    let mut seq = vec![0u64; STREAMS];
    let segment = vec![7u8; SEGMENT_BYTES];
    let mut stats_at = Vec::new();
    for t in 1..=ticks {
        let rows: Vec<WalRow> = names
            .iter()
            .map(|s| WalRow {
                stream: s.clone(),
                ts: t * SEC,
                wall_offset: 0,
                row: vec![t as u8; ROW_BYTES],
            })
            .collect();
        db.insert_wal_rows(id, &rows).unwrap();
        // Stream i first seals at tick i * 300 / 49, then every 300 ticks.
        let due: Vec<usize> = (0..STREAMS)
            .filter(|&i| {
                let first = 1 + (i as i64 * SEAL_EVERY) / STREAMS as i64;
                t >= first && (t - first) % SEAL_EVERY == 0
            })
            .collect();
        if !due.is_empty() {
            db.transaction(|tx| {
                for &i in &due {
                    let meta = SegmentMeta {
                        rows: (t - last_sealed[i]) as u64,
                        first_ts: (last_sealed[i] + 1) * SEC,
                        last_ts: t * SEC,
                    };
                    seq[i] += 1;
                    tx.insert_segment(id, &names[i], seq[i], &meta, &segment)?;
                }
                tx.insert_clock_offset(id, t * SEC, 0)
            })
            .unwrap();
            for &i in &due {
                last_sealed[i] = t;
            }
        }
        if t > WINDOW {
            db.evict_before(id, (t - WINDOW) * SEC).unwrap();
        }
        if t % 300 == 0 {
            stats_at.push((t, db.space_stats().unwrap().log_bytes));
        }
    }
    let log_bytes = db.space_stats().unwrap().log_bytes;
    drop(db);

    let (recs, unframed) = walk(&path);
    let file_len = std::fs::metadata(&path).unwrap().len();
    let framed: u64 = recs.iter().map(|r| r.len).sum();
    // The header record and everything after it is either a record or a
    // punched range, so the two add up to the file less its magic.
    assert_eq!(framed + unframed, file_len - 8);
    assert!(file_len >= log_bytes);

    println!();
    println!("rolling buffer: {ticks} ticks, {STREAMS} streams of {ROW_BYTES}-byte rows, {SEGMENT_BYTES}-byte segments");
    println!("log bytes at each 300 ticks: {stats_at:?}");
    println!("file {file_len} bytes, of which in records still framed {framed}, punched or unframed {unframed}");

    // By class. Commits are classed by their first operation (§3.2): 3
    // WalRows (a tick), 5 Segment (a seal), 7 DropSegments (an eviction), 0 a
    // sync marker.
    let class = |r: &Rec| -> String {
        match (r.kind, r.first_op) {
            (1, _) => "Header".into(),
            (2, 0) => "Commit: sync marker".into(),
            (2, 3) => "Commit: tick (WalRows)".into(),
            (2, 5) => "Commit: seal (Segment)".into(),
            (2, 7) => "Commit: eviction (DropSegments)".into(),
            (2, op) => format!("Commit: first op {op}"),
            (3, _) => "Index".into(),
            (4, _) => "Closed".into(),
            (k, _) => format!("kind {k}"),
        }
    };
    let mut by: BTreeMap<String, (u64, u64, u64, u64)> = BTreeMap::new();
    for r in &recs {
        let e = by.entry(class(r)).or_insert((0, 0, u64::MAX, 0));
        e.0 += 1;
        e.1 += r.len;
        e.2 = e.2.min(r.len);
        e.3 = e.3.max(r.len);
    }
    println!("records still framed in the file (punched ones are not counted):");
    println!(
        "  {:<34} {:>7} {:>12} {:>10} {:>10} {:>10}",
        "class", "count", "bytes", "mean", "min", "max"
    );
    for (k, (n, sum, min, max)) in &by {
        println!(
            "  {k:<34} {n:>7} {sum:>12} {:>10} {min:>10} {max:>10}",
            sum / n
        );
    }
    let seal_meta: Vec<usize> = recs
        .iter()
        .filter(|r| r.kind == 2 && r.first_op == 5)
        .map(|r| r.meta.len())
        .collect();
    if let Some(m) = seal_meta.iter().max() {
        println!("  seal commit meta: at most {m} bytes");
    }
    let index = recs.iter().rev().find(|r| r.kind == 3).unwrap();
    let archive = Archive::open(&path).unwrap();
    let segments: usize = names
        .iter()
        .map(|s| archive.read_segment_meta(id, s).unwrap().len())
        .sum();
    let live_records = sections(&index.meta)
        .iter()
        .find(|(code, _)| *code == 5)
        .map_or(0, |(_, bytes)| (bytes - 6 - 4) / 8);
    println!(
        "newest Index at offset {}: {segments} segments, {live_records} live records",
        index.offset
    );
    print_index("rolling buffer at close", index);
}
