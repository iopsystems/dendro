// Drives the writer and its test-only constructor, so it needs both features.
#![cfg(all(feature = "write", feature = "test-support"))]

//! A seal's segments, which retire the live rows they cover (FORMAT-v6.md
//! §5.1), land in one commit: every stream of the batch or none.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, Faults, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

/// One segment holding every row it is handed.
struct Whole;

/// [`Whole`], except that it drops stream `a`'s last row when handed more
/// than one, as an encoder holding an incomplete trailing record does.
struct DropsLastOfA;

impl SegmentEncoder for DropsLastOfA {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        match rows {
            [first, .., _] if first.stream == "a" => Whole.encode(ctx, &rows[..rows.len() - 1]),
            _ => Whole.encode(ctx, rows),
        }
    }
}

impl SegmentEncoder for Whole {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Segment {
            bytes: vec![0; rows.len()],
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn source() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 0,
        row: vec![1],
    }
}

fn wal_ts(db: &Archive, id: i64, stream: &str) -> Vec<i64> {
    db.read_wal(id, stream)
        .unwrap()
        .into_iter()
        .map(|r| r.ts)
        .collect()
}

/// Writes rows 1..=3 of streams `a` and `b` and row 1 of `c`, synced.
fn three_streams(path: &Path) -> (Writer, dendro::writer::SourceWriter, i64) {
    three_streams_with(path, Box::new(Whole))
}

fn three_streams_with(
    path: &Path,
    encoder: Box<dyn SegmentEncoder + Send>,
) -> (Writer, dendro::writer::SourceWriter, i64) {
    three_streams_faulted(path, encoder, &Faults::new())
}

fn three_streams_faulted(
    path: &Path,
    encoder: Box<dyn SegmentEncoder + Send>,
    faults: &Faults,
) -> (Writer, dendro::writer::SourceWriter, i64) {
    let mut archive = Writer::create_with_faults(path, encoder, faults).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();
    for ts in 1..=3 {
        archive
            .wal_tick(vec![(id, vec![row("a", ts), row("b", ts)])])
            .unwrap();
    }
    archive.wal_tick(vec![(id, vec![row("c", 1)])]).unwrap();
    w.sync().unwrap();
    (archive, w, id)
}

/// A committed seal leaves no WAL row its segments cover, and a stream
/// outside the batch keeps its rows.
#[test]
fn a_committed_seal_leaves_no_covered_wal_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut archive, mut w, id) = three_streams(&path);
    w.seal(vec!["a".to_string(), "b".to_string()]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();

    let db = Archive::open(&path).unwrap();
    for stream in ["a", "b"] {
        assert_eq!(db.read_segments(id, stream).unwrap().len(), 1, "{stream}");
        assert_eq!(wal_ts(&db, id, stream), Vec::<i64>::new(), "{stream}");
    }
    assert_eq!(wal_ts(&db, id, "c"), vec![1]);
}

/// The delete stops at the segment's `last_ts`, not the input's: a trailing
/// row the encoder dropped stays in the WAL and stays live.
#[test]
fn a_seal_keeps_the_trailing_row_its_encoder_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut archive, mut w, id) = three_streams_with(&path, Box::new(DropsLastOfA));
    w.seal(vec!["a".to_string(), "b".to_string()]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, id, "a"), vec![3]);
    assert_eq!(
        db.live_wal(id, "a")
            .unwrap()
            .into_iter()
            .map(|r| r.ts)
            .collect::<Vec<_>>(),
        vec![3]
    );
    assert_eq!(wal_ts(&db, id, "b"), Vec::<i64>::new());
}

/// Seal `a` and `b` with every write failing from the `k`th call of the
/// seal on, then check the seal landed for both streams or for neither:
/// a stream without its segment keeps rows 1 to 3 live. Returns the calls
/// the seal made and whether both streams sealed.
fn seal_failing_from(k: Option<u64>) -> (u64, bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let faults = Faults::new();
    let (mut archive, mut w, id) = three_streams_faulted(&path, Box::new(Whole), &faults);
    let before = faults.calls();
    if let Some(k) = k {
        faults.fail_from_in(k);
    }
    // A failed write is retryable, so the seal is deferred rather than
    // reported; `sync` returns once the writer has handled it.
    w.seal(vec!["a".to_string(), "b".to_string()]).unwrap();
    w.sync().unwrap();
    let calls = faults.calls() - before;
    faults.clear();
    drop(w);
    let _ = archive.join();

    let db = Archive::open(&path).unwrap();
    let sealed: Vec<bool> = ["a", "b"]
        .iter()
        .map(|stream| {
            let segments = db.read_segments(id, stream).unwrap().len();
            let live = wal_ts(&db, id, stream);
            match (segments, live.as_slice()) {
                (1, []) => true,
                (0, [1, 2, 3]) => false,
                other => panic!("k {k:?}, `{stream}`: {other:?}"),
            }
        })
        .collect();
    assert!(
        sealed[0] == sealed[1],
        "k {k:?}: one stream sealed without the other: {sealed:?}"
    );
    assert_eq!(wal_ts(&db, id, "c"), vec![1]);
    (calls, sealed[0])
}

/// When the seal's commit fails, no segment lands and the rows stay live;
/// a failure starting at any call of the seal leaves both streams sealed
/// or neither.
#[test]
fn a_seal_whose_commit_fails_commits_no_segment() {
    let (calls, sealed) = seal_failing_from(None);
    assert!(
        sealed && calls >= 2,
        "a clean seal commits: {calls} call(s)"
    );
    let (_, sealed) = seal_failing_from(Some(1));
    assert!(!sealed, "a seal whose writes all fail lands nothing");
    for k in 2..=calls {
        seal_failing_from(Some(k));
    }
}
