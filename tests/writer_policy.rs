// Drives the writer and its test-only hooks, so it needs both features.
#![cfg(all(feature = "write", feature = "test-support"))]

//! The writer's recovery policy: what is retried, what is counted, and what
//! still stops the archive.
//!
//! Each of these failed on the writer as it was before the policy existed —
//! a single `?` per message — which is why they are here rather than argued.

use std::collections::BTreeMap;
use std::time::Duration;

use dendro::archive::{Archive, Faults, SegmentMeta, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;
use dendro::Error;

/// Reports the timestamps it was handed.
struct Tags;

impl SegmentEncoder for Tags {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        let ts: Vec<String> = rows.iter().map(|r| r.ts.to_string()).collect();
        Ok(Some(Segment {
            bytes: ts.join(",").into_bytes(),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn source(name: &str) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![1],
    }
}

fn wal_ts(db: &Archive, id: i64) -> Vec<i64> {
    db.read_wal(id, "s")
        .unwrap()
        .into_iter()
        .map(|r| r.ts)
        .collect()
}

/// A tick naming a source the archive does not hold is refused whole: the
/// error names the source, and the known source's rows in the same tick are
/// not written. The file is unchanged, and the writer keeps going.
#[test]
fn a_tick_naming_an_unknown_source_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unknown.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut a = archive.add_source(source("a")).unwrap();
    let ia = a.source_id();
    archive.wal_tick(vec![(ia, vec![row(1_000)])]).unwrap();
    a.sync().unwrap();

    let (calls, len) = (faults.calls(), std::fs::metadata(&path).unwrap().len());
    let err = archive
        .wal_tick(vec![(ia, vec![row(2_000)]), (ia + 41, vec![row(2_000)])])
        .unwrap_err();
    assert!(
        err.to_string().contains(&format!("source {}", ia + 41)),
        "{err}"
    );
    a.sync().unwrap();
    assert_eq!(faults.calls(), calls, "the refused tick reached the file");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);

    archive.wal_tick(vec![(ia, vec![row(3_000)])]).unwrap();
    a.sync().unwrap();
    drop(a);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, ia), vec![1_000, 3_000]);
}

/// A source id the format cannot hold (above `u32::MAX`, FORMAT-v6.md §3)
/// is refused, by the writer and by the archive, rather than wrapped onto
/// another source.
#[test]
fn a_source_id_above_u32_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(source("a")).unwrap();
    let wide = a.source_id() + (1i64 << 32);
    assert!(archive.wal_tick(vec![(wide, vec![row(1_000)])]).is_err());
    a.sync().unwrap();
    drop(a);
    archive.join().unwrap();

    let mut db = dendro::archive::ArchiveMut::open(&path).unwrap();
    assert!(db.insert_wal_rows(wide, &[row(1_000)]).is_err());
    assert!(db.read_wal(wide, "s").is_err());
    assert!(db.read_segments(wide, "s").is_err());
}

/// A tick whose commit fails after the retries is counted in
/// `dropped_ticks`, and only a tick that commits ends a run of them: a clock
/// offset that commits between failed ticks does not, so 30 failed ticks in
/// a row stop the writer however many other commits land between them.
#[test]
fn dropped_ticks_are_counted_and_only_a_tick_resets_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dropped.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    w.wal(vec![row(1)]).unwrap();
    w.sync().unwrap();

    let mut stopped = None;
    for i in 0..30i64 {
        faults.fail_from_next();
        let sent = w.wal(vec![row(1_000 + i)]);
        archive.commits_for_test();
        faults.clear();
        let offset = w.clock_offset(1_000 + i, 0);
        archive.commits_for_test();
        if let Err(e) = sent.and(offset) {
            stopped = Some((i, e));
            break;
        }
    }
    let err = match stopped {
        Some((_, e)) => e,
        None => w.sync().unwrap_err(),
    };
    assert!(err.to_string().contains("30 consecutive"), "{err}");
    assert_eq!(w.dropped_ticks(), 30);
    drop(w);
    let _ = archive.join();
    let db = Archive::open(&path).unwrap();
    assert_eq!(
        wal_ts(&db, id),
        vec![1],
        "only the tick before the failures"
    );
}

/// A tick dropped after the retries makes the next `sync` of its source an
/// error, so a tick acknowledged by `sync` is in the file (storage audit
/// finding 5; Gate 1 rows F5 and L6). The writer goes on: the `sync` after
/// a tick that commits is `Ok` again. Red when `sync` reports only the
/// barrier, as v5 did.
#[test]
fn a_sync_after_a_dropped_tick_is_an_error_and_the_writer_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dropped.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    w.wal(vec![row(1)]).unwrap();
    w.sync().unwrap();

    faults.fail_from_next();
    w.wal(vec![row(2)]).unwrap();
    archive.commits_for_test();
    faults.clear();
    let err = w.sync().unwrap_err();
    assert!(
        matches!(err, Error::DroppedTicks { source_id, count: 1 } if source_id == id),
        "{err}"
    );
    assert!(!err.is_retryable());
    assert_eq!(w.dropped_ticks(), 1);

    w.wal(vec![row(3)]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, id), vec![1, 3]);
}

/// A panic in the caller's stream filter is caught on the writer thread:
/// the call returns an error that names the panic, nothing is written, and
/// the writer keeps accepting ticks.
#[test]
fn a_panicking_stream_filter_is_an_error_naming_the_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filter.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    w.wal(vec![row(1_000)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    w.wal(vec![row(2_000)]).unwrap();
    w.sync().unwrap();

    let err = w
        .evict_streams_before(5_000, Box::new(|_: &str| panic!("the filter gave up")))
        .unwrap_err();
    assert!(err.to_string().contains("the filter gave up"), "{err}");
    let err = w
        .discard_live_rows(Box::new(|_: &str| panic!("the discard gave up")))
        .unwrap_err();
    assert!(err.to_string().contains("the discard gave up"), "{err}");

    w.wal(vec![row(3_000)]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_segments(id, "s").unwrap().len(), 1);
    assert_eq!(wal_ts(&db, id), vec![2_000, 3_000]);
}

/// A seal batch naming a stream twice seals it once, and the writer keeps
/// going. Sealing it twice would write two segments at one `seq`, which the
/// format refuses.
#[test]
fn a_stream_named_twice_in_a_seal_is_sealed_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twice.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    w.wal(vec![row(1_000)]).unwrap();
    w.wal(vec![row(2_000)]).unwrap();
    w.seal(vec!["s".to_string(), "s".to_string()]).unwrap();
    w.wal(vec![row(3_000)]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    let segs = db.read_segments(id, "s").unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].bytes, b"1000,2000");
    assert_eq!(wal_ts(&db, id), vec![3_000]);
}

/// An encoder that fails every seal of one stream: that stream's
/// deferred-seal count rises with each attempt, the other stream seals,
/// and a seal that commits clears the count.
#[test]
fn a_stream_whose_encoder_keeps_failing_counts_its_deferred_seals() {
    struct RefusesBad;
    impl SegmentEncoder for RefusesBad {
        fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
            if ctx.stream == "bad" {
                return Err("cannot encode bad".into());
            }
            Tags.encode(ctx, rows)
        }
    }
    let at = |stream: &str, ts: i64| WalRow {
        stream: stream.to_string(),
        ..row(ts)
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deferred.dendro");
    let mut archive = Writer::create(&path, Box::new(RefusesBad)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    for n in 1..=3i64 {
        w.wal(vec![at("good", n * 1_000), at("bad", n * 1_000)])
            .unwrap();
        w.seal(vec!["good".to_string(), "bad".to_string()]).unwrap();
        w.sync().unwrap();
        assert_eq!(
            w.deferred_seals(),
            BTreeMap::from([("bad".to_string(), n as u64)])
        );
    }
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_segments(id, "good").unwrap().len(), 3);
    assert_eq!(db.read_segments(id, "bad").unwrap().len(), 0);
    assert_eq!(db.read_wal(id, "bad").unwrap().len(), 3);
}

/// A seal deferred by failing writes counts too, and the seal that later
/// commits clears it.
#[test]
fn a_seal_deferred_by_failing_writes_is_counted_until_it_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writes.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    w.wal(vec![row(1_000)]).unwrap();
    w.sync().unwrap();
    faults.fail_from_next();
    w.seal(vec!["s".to_string()]).unwrap();
    archive.commits_for_test();
    faults.clear();
    assert_eq!(w.deferred_seals(), BTreeMap::from([("s".to_string(), 1)]));
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    assert_eq!(w.deferred_seals(), BTreeMap::new());
    drop(w);
    archive.join().unwrap();
}

/// A row at or below a segment the writer adopted (a replication catch-up)
/// is dropped: the adopted segment raises the stream's bound.
#[test]
fn a_row_below_an_adopted_segment_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("adopt.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let meta = SegmentMeta {
        rows: 2,
        first_ts: 3_000,
        last_ts: 4_000,
    };
    assert!(w.adopt_segment("s", &meta, b"3000,4000", None).unwrap());
    w.wal(vec![row(3_500)]).unwrap();
    w.wal(vec![row(5_000)]).unwrap();
    w.sync().unwrap();
    assert_eq!(
        w.dropped_out_of_order(),
        1,
        "3500 is below the adopted segment"
    );
    let id = w.source_id();
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, id), vec![5_000]);
    drop(db);
    drop(w);
    archive.join().unwrap();
}

/// The bound is seeded from the file, so a reopened writer handed a raw
/// source id through `wal_tick`, without a resume and so without a floor,
/// still drops a row below one the previous session left.
#[test]
fn a_reopened_writer_seeds_the_bound_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seed.dendro");
    let id;
    {
        let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
        let mut a = archive.add_source(source("a")).unwrap();
        id = a.source_id();
        a.wal(vec![row(1_000)]).unwrap();
        a.sync().unwrap();
        drop(a);
        archive.join().unwrap();
    }
    let mut archive = Writer::open(&path, Box::new(Tags)).unwrap();
    archive.wal_tick(vec![(id, vec![row(500)])]).unwrap();
    let mut b = archive.add_source(source("b")).unwrap();
    b.sync().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, id), vec![1_000]);
    drop(db);
    drop(b);
    archive.join().unwrap();
}

/// One source named twice in a tick: a second row at one timestamp across
/// the two entries is dropped and counted like any other repeat, and the
/// tick's other rows land.
#[test]
fn a_repeat_across_two_entries_of_one_tick_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twice.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(source("a")).unwrap();
    let b = archive.add_source(source("b")).unwrap();
    let (ia, ib) = (a.source_id(), b.source_id());
    archive
        .wal_tick(vec![
            (ia, vec![row(1_000)]),
            (ia, vec![row(1_000), row(1_500)]),
            (ib, vec![row(1_000)]),
        ])
        .unwrap();
    a.sync().unwrap();
    assert_eq!(a.dropped_out_of_order(), 1);
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, ia), vec![1_000, 1_500]);
    assert_eq!(wal_ts(&db, ib), vec![1_000]);
    drop(db);
    drop(b);
    drop(a);
    archive.join().unwrap();
}

/// Fail every write from now on, and stop failing them `ms` later.
fn fail_for(faults: &Faults, ms: u64) -> std::thread::JoinHandle<()> {
    faults.fail_from_next();
    let faults = faults.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        faults.clear();
    })
}

/// A failed write is a condition that can clear, so the writer retries it
/// rather than dying on it, for a tick and for a seal. The writes fail for
/// 30 ms, inside the retry schedule of 10, 50 and 250 ms. A seal retried
/// this way reuses its sequence number: the stream ends with `seq 0`, not a
/// hole per attempt.
#[test]
fn a_failed_write_is_retried_rather_than_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    w.sync().unwrap();

    let clearer = fail_for(&faults, 30);
    w.wal(vec![row(1_000)]).unwrap();
    // Blocks until the tick is committed, which is after a retry got past
    // the failing writes. A writer that died would make this an `Err`.
    w.sync().unwrap();
    clearer.join().unwrap();
    assert!(faults.fired(), "the tick met a failed write");

    let clearer = fail_for(&faults, 30);
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    clearer.join().unwrap();
    assert!(faults.fired(), "the seal met a failed write");

    let db = Archive::open(&path).unwrap();
    let seqs: Vec<u64> = db
        .read_segment_meta(id, "s")
        .unwrap()
        .into_iter()
        .map(|(seq, _)| seq)
        .collect();
    assert_eq!(seqs, vec![0], "one segment, numbered from zero, no hole");
    assert!(db.live_wal(id, "s").unwrap().is_empty());
    drop(w);
    archive.join().unwrap();
}

/// A discard of live rows that meets failing writes is retried, and gets
/// through once they succeed again.
#[test]
fn a_discard_is_retried_through_a_failed_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("discard-retry.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    let id = w.source_id();
    w.wal(vec![row(1_000)]).unwrap();
    w.sync().unwrap();

    let clearer = fail_for(&faults, 30);
    assert_eq!(
        w.discard_live_rows(Box::new(|s: &str| s == "s")).unwrap(),
        1
    );
    clearer.join().unwrap();
    assert!(faults.fired(), "the discard met a failed write");

    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, id), Vec::<i64>::new());
    drop(w);
    archive.join().unwrap();
}

/// Operations with nothing to write write nothing: a seal of a stream with
/// no live rows, and a discard whose filter matches no stream, make no
/// call to the filesystem.
#[test]
fn operations_with_nothing_to_write_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nothing.dendro");
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Tags), &faults).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    w.wal(vec![row(1_000)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();

    let before = faults.calls();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    assert_eq!(faults.calls(), before, "an empty seal wrote");
    assert_eq!(w.discard_live_rows(Box::new(|_: &str| false)).unwrap(), 0);
    assert_eq!(faults.calls(), before, "an empty discard wrote");
    drop(w);
    archive.join().unwrap();
}

/// An encoder that panics on the writer thread used to leave every handle
/// reporting `WriterGone`, as if the archive had been joined. It is the
/// encoder's failure and is reported as one, with the panic's message.
#[test]
fn an_encoder_panic_is_the_encoders_error_not_writer_gone() {
    struct Panics;
    impl SegmentEncoder for Panics {
        fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
            if rows.is_empty() {
                return Ok(None);
            }
            panic!("this encoder cannot count to {}", rows.len());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("panic.dendro");
    let mut archive = Writer::create(&path, Box::new(Panics)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();
    w.wal(vec![row(1_000)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    let err = w.sync().unwrap_err();
    match err.root() {
        Error::Encoder { stream, source } => {
            assert_eq!(stream, "s");
            assert!(source.to_string().contains("cannot count to 1"), "{source}");
        }
        other => panic!("expected the encoder's error, got {other:?}"),
    }
    drop(w);
    // The row it could not seal is still there for a reader with a working
    // encoder: nothing was lost, only the seal.
    let _ = archive.join();
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, 1), vec![1_000]);
}

/// A source's identity can come from somewhere else, which is what a copy and
/// a replication subscriber both need: the row here IS that source, rather
/// than another one with the same labels.
#[test]
fn a_source_can_carry_an_identity_minted_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("uuid.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();

    let borrowed = "3f2b1c4d-0000-4000-8000-00000000abcd";
    let mut carried = archive
        .add_source_with_uuid(source("carried"), Some(borrowed))
        .unwrap();
    // `None` mints a fresh one, exactly as `add_source` does: two copies of a
    // source that predates the column are not CLAIMED to be the same, only
    // not known to differ.
    let mut minted = archive
        .add_source_with_uuid(source("minted"), None)
        .unwrap();

    carried.wal(vec![row(1_000)]).unwrap();
    minted.wal(vec![row(1_000)]).unwrap();
    carried.sync().unwrap();
    minted.sync().unwrap();
    drop(carried);
    drop(minted);
    archive.join().unwrap();

    let db = Archive::open(&path).unwrap();
    let sources = db.read_sources().unwrap();
    assert_eq!(sources[0].uuid.as_deref(), Some(borrowed));
    let fresh = sources[1].uuid.as_deref().expect("a fresh uuid was minted");
    assert_ne!(fresh, borrowed);
    assert_eq!(fresh.len(), 36, "canonical 8-4-4-4-12: {fresh}");
}

/// `adopt_segment` is the seal path's other entrance: bytes somebody else
/// encoded, inserted at the stream's next `seq`. A reader cannot tell them
/// from sealed ones, which is the point.
#[test]
fn an_adopted_segment_reads_like_a_sealed_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("adopt.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();

    // One sealed the ordinary way, then one adopted after it.
    w.wal(vec![row(1_000), row(2_000)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();

    let adopted = w
        .adopt_segment(
            "s",
            &SegmentMeta {
                rows: 2,
                first_ts: 3_000,
                last_ts: 4_000,
            },
            b"3000,4000",
            Some(b"an index"),
        )
        .unwrap();
    assert!(adopted, "it was inserted");

    drop(w);
    archive.join().unwrap();

    let db = Archive::open(&path).unwrap();
    let segments = db.read_segments(1, "s").unwrap();
    assert_eq!(segments.len(), 2);
    // `seq` continues the stream's own numbering rather than restarting.
    assert_eq!(segments[1].seq, 1);
    assert_eq!(segments[1].bytes, b"3000,4000");
    assert_eq!(segments[1].caller_index.as_deref(), Some(&b"an index"[..]));
    assert_eq!(segments[1].meta.rows, 2);
}

/// A reconnect re-sends segments the subscriber already holds. Refusing those
/// would make an ordinary reconnect an error, so a segment wholly at or below
/// the watermark is a skip that says so.
#[test]
fn a_segment_already_held_is_skipped_not_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resend.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();

    let meta = SegmentMeta {
        rows: 2,
        first_ts: 1_000,
        last_ts: 2_000,
    };
    assert!(w.adopt_segment("s", &meta, b"1000,2000", None).unwrap());
    assert!(
        !w.adopt_segment("s", &meta, b"1000,2000", None).unwrap(),
        "the second offer of the same span is already held"
    );

    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_segments(1, "s").unwrap().len(), 1, "inserted once");
}

/// A segment straddling the watermark has rows that could never be read, and
/// splitting it would mean decoding it. Refused rather than guessed at.
#[test]
fn a_segment_straddling_the_watermark_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("straddle.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();

    w.wal(vec![row(1_000), row(2_000)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();

    let err = w
        .adopt_segment(
            "s",
            &SegmentMeta {
                rows: 3,
                first_ts: 1_500,
                last_ts: 3_000,
            },
            b"1500,2500,3000",
            None,
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("straddles"), "{err}");

    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_segments(1, "s").unwrap().len(), 1, "nothing landed");
}

/// A seal earns the right to prune by having encoded exactly the rows it
/// covers. An adopted segment proves nothing about the subscriber's own
/// unsealed rows, so reaching them is refused rather than shadowing them.
#[test]
fn a_segment_reaching_an_unsealed_row_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unsealed.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();

    // Live, never sealed.
    w.wal(vec![row(1_000)]).unwrap();
    w.sync().unwrap();

    let err = w
        .adopt_segment(
            "s",
            &SegmentMeta {
                rows: 1,
                first_ts: 500,
                last_ts: 1_500,
            },
            b"500,1500",
            None,
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("unsealed row"), "{err}");

    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert!(db.read_segments(1, "s").unwrap().is_empty());
    assert_eq!(wal_ts(&db, 1), vec![1_000], "the live row is untouched");
}

/// The catalog facts have to describe a segment that could exist. Neither of
/// these is a segment, and inserting either would set a watermark that lies.
#[test]
fn a_segment_that_cannot_exist_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("impossible.dendro");
    let mut archive = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source("a")).unwrap();

    for meta in [
        SegmentMeta {
            rows: 0,
            first_ts: 1_000,
            last_ts: 2_000,
        },
        SegmentMeta {
            rows: 1,
            first_ts: 2_000,
            last_ts: 1_000,
        },
    ] {
        let err = w.adopt_segment("s", &meta, b"x", None).unwrap_err();
        assert!(
            err.to_string().contains("not a segment that can exist"),
            "{err}"
        );
    }

    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert!(db.read_segments(1, "s").unwrap().is_empty());
}

/// The automatic reclaim waits for 1 MiB of punchable whole blocks. Two
/// retention passes retire separate segments; the second reaches exactly
/// 1 MiB and writes one Index. Counting the appended records also checks that the first pass
/// did not just write an Index without returning blocks.
#[test]
fn retention_waits_for_a_mib_before_writing_an_index() {
    use std::io::{Read, Seek, SeekFrom};

    fn indexes(path: &std::path::Path, start: u64, end: u64) -> usize {
        let mut f = std::fs::File::open(path).unwrap();
        let mut at = start;
        let mut count = 0;
        while at < end {
            f.seek(SeekFrom::Start(at)).unwrap();
            let mut head = [0; 40];
            f.read_exact(&mut head).unwrap();
            assert_eq!(&head[..4], b"DNDR");
            count += usize::from(head[4] == 3);
            let meta = u32::from_le_bytes(head[24..28].try_into().unwrap()) as u64;
            let body = u64::from_le_bytes(head[32..40].try_into().unwrap());
            at += ((40 + meta + 4).div_ceil(8) * 8 + body).div_ceil(8) * 8 + 16;
        }
        assert_eq!(at, end);
        count
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retention.dendro");
    let mut writer = Writer::create(&path, Box::new(Tags)).unwrap();
    let mut source = writer.add_source(source("a")).unwrap();
    let block = writer.space_stats().unwrap().block_size as usize;
    for (ts, len) in [(1, (1 << 19) + 4 * block), (2, (1 << 19) - 3 * block)] {
        source
            .adopt_segment(
                "s",
                &SegmentMeta {
                    rows: 1,
                    first_ts: ts,
                    last_ts: ts,
                },
                &vec![7; len],
                None,
            )
            .unwrap();
    }
    source.sync().unwrap();
    let before = writer.space_stats().unwrap();
    assert_eq!(source.evict_before(2).unwrap().segments, 1);
    let small = writer.space_stats().unwrap();
    assert_eq!(indexes(&path, before.log_bytes, small.log_bytes), 0);
    assert!(
        small.punchable_bytes > 0 && small.punchable_bytes < 1 << 20,
        "{small:?}"
    );
    assert_eq!(small.punched_bytes, before.punched_bytes);

    assert_eq!(source.evict_before(3).unwrap().segments, 1);
    let large = writer.space_stats().unwrap();
    assert_eq!(indexes(&path, small.log_bytes, large.log_bytes), 1);
    assert_eq!(
        large.punched_bytes - small.punched_bytes,
        1 << 20,
        "{large:?}"
    );
    drop(source);
    writer.join().unwrap();
}
