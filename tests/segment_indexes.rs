// Drives the writer and compaction.
#![cfg(all(feature = "write", feature = "test-support"))]

//! A segment's caller index (FORMAT-v6.md §3.2): an optional blob of the
//! segment's own `Segment` operation, replaced by `ReplaceIndex`. Every
//! path that writes, copies or deletes a segment keeps the two together.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use dendro::archive::{Archive, ArchiveMut, Depth, Faults, SegmentMeta, SourceMeta, WalRow};
use dendro::rewrite::{compact, copy_sources_into, CompactSpec, CopySpec};
use dendro::segment::{encode_batch, EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

/// Real parquet (compaction opens it), and an index naming the rows'
/// first and last timestamps, so each segment's index is its own.
struct Indexed;

impl SegmentEncoder for Indexed {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Ok(None);
        };
        let ts: Vec<i64> = rows.iter().map(|r| r.ts).collect();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "timestamp",
            DataType::Int64,
            false,
        )]));
        let array: ArrayRef = Arc::new(Int64Array::from(ts));
        let batch = RecordBatch::try_new(schema.clone(), vec![array]).map_err(|e| e.to_string())?;
        Ok(Some(Segment {
            bytes: encode_batch(schema, &batch)?,
            rows: rows.len() as u64,
            first_ts: first.ts,
            last_ts: last.ts,
            index: Some(format!("{}-{}", first.ts, last.ts).into_bytes()),
        }))
    }
}

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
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

/// Streams `a` and `b`, each with segments of two rows over ts 1..=8.
fn archive(path: &Path) -> i64 {
    let (archive, mut w) = Writer::single(path, Box::new(Indexed), meta()).unwrap();
    let id = w.source_id();
    for ts in 1..=8 {
        w.wal(vec![row("a", ts), row("b", ts)]).unwrap();
        if ts % 2 == 0 {
            w.seal(vec!["a".to_string(), "b".to_string()]).unwrap();
        }
    }
    archive.finalize_single(w, (8, 0)).unwrap();
    id
}

/// The archive checks sound at full depth: every index blob it names is
/// inside the log and matches its CRC.
fn in_step(path: &Path) {
    let report = Archive::open(path).unwrap().verify(Depth::Full).unwrap();
    assert!(report.is_sound(), "{:?}", report.problems);
}

/// How many of stream `stream`'s segments carry an index.
fn indexed(path: &Path, id: i64, stream: &str) -> usize {
    Archive::open(path)
        .unwrap()
        .read_segment_indexes(id, stream)
        .unwrap()
        .iter()
        .filter(|(_, i)| i.is_some())
        .count()
}

#[test]
fn an_index_is_read_back_with_its_segment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("i.dendro");
    let id = archive(&path);

    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_segment_meta(id, "a").unwrap().len(), 4);
    assert_eq!(db.read_segment_meta(id, "b").unwrap().len(), 4);
    let indexes = db.read_segment_indexes(id, "a").unwrap();
    let want: Vec<(u64, Option<Vec<u8>>)> = (0..4)
        .map(|k| (k, Some(format!("{}-{}", 2 * k + 1, 2 * k + 2).into_bytes())))
        .collect();
    assert_eq!(indexes, want);
    // The segment reads carry the same index.
    let segs = db.read_segments(id, "a").unwrap();
    assert_eq!(
        segs.iter()
            .map(|s| (s.seq, s.caller_index.clone()))
            .collect::<Vec<_>>(),
        want
    );
    let some = db.segments_overlapping(id, "a", 3, 4).unwrap();
    assert_eq!(some.len(), 1);
    assert_eq!(some[0].caller_index, want[1].1);
    in_step(&path);
}

#[test]
fn a_segment_without_an_index_reads_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("n.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let m = |ts| SegmentMeta {
        rows: 1,
        first_ts: ts,
        last_ts: ts,
    };
    db.insert_segment(id, "a", 0, &m(1), b"x").unwrap();
    db.insert_segment_with_index(id, "a", 1, &m(2), b"x", Some(b"i"))
        .unwrap();
    drop(db);
    assert_eq!(
        Archive::open(&path)
            .unwrap()
            .read_segment_indexes(id, "a")
            .unwrap(),
        vec![(0, None), (1, Some(b"i".to_vec()))]
    );
    in_step(&path);
}

#[test]
fn every_path_that_deletes_a_segment_deletes_its_index() {
    let dir = tempfile::tempdir().unwrap();

    // Whole-source retention.
    let path = dir.path().join("evict.dendro");
    let id = archive(&path);
    let mut db = ArchiveMut::open(&path).unwrap();
    db.evict_before(id, 5).unwrap();
    drop(db);
    let held = Archive::open(&path).unwrap();
    assert_eq!(held.read_segment_meta(id, "a").unwrap().len(), 2);
    assert_eq!(held.read_segment_meta(id, "b").unwrap().len(), 2);
    assert_eq!(indexed(&path, id, "a") + indexed(&path, id, "b"), 4);
    in_step(&path);

    // Per-stream retention.
    let path = dir.path().join("streams.dendro");
    let id = archive(&path);
    let mut db = ArchiveMut::open(&path).unwrap();
    db.evict_streams_before(id, 7, &|s| s == "a").unwrap();
    drop(db);
    assert_eq!(indexed(&path, id, "a"), 1);
    assert_eq!(indexed(&path, id, "b"), 4);
    in_step(&path);

    // Compaction: the merged segment has no index (an index over one input
    // cannot describe two), and the replaced segments' indexes go with them.
    let path = dir.path().join("compact.dendro");
    let id = archive(&path);
    let mut db = ArchiveMut::open(&path).unwrap();
    let done = compact(&mut db, &CompactSpec::to_rows(100)).unwrap();
    assert_eq!((done.before, done.after), (8, 2));
    drop(db);
    assert_eq!(indexed(&path, id, "a") + indexed(&path, id, "b"), 0);
    in_step(&path);
}

#[test]
fn a_copy_carries_indexes_and_a_projection_drops_them() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.dendro");
    let id = archive(&src_path);
    let src = Archive::open(&src_path).unwrap();
    let want = src.read_segment_indexes(id, "a").unwrap();

    let dst_path = dir.path().join("dst.dendro");
    let mut dst = ArchiveMut::create(&dst_path).unwrap();
    dst.transaction(|tx| copy_sources_into(&src, tx, &CopySpec::everything(), &Indexed))
        .unwrap();
    let copied = dst.read_sources().unwrap()[0].id;
    assert_eq!(dst.read_segment_indexes(copied, "a").unwrap(), want);
    drop(dst);
    assert_eq!(
        indexed(&dst_path, copied, "a") + indexed(&dst_path, copied, "b"),
        8
    );
    in_step(&dst_path);
}

/// A segment and its index are one operation, so a failure at any call the
/// insert makes leaves both or neither: on its own commit, and inside a
/// caller's transaction.
#[test]
fn an_index_and_its_segment_land_together_or_not_at_all() {
    let m = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 1,
    };
    // The calls a clean insert makes, so the sweep covers each of them.
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&clean, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let before = faults.calls();
    db.insert_segment_with_index(id, "a", 0, &m, b"x", Some(b"i"))
        .unwrap();
    let calls = faults.calls() - before;
    assert!(calls >= 2, "a commit is a write and a sync: {calls}");
    drop(db);

    for in_transaction in [false, true] {
        for k in 1..=calls {
            let path = dir
                .path()
                .join(format!("atomic-{in_transaction}-{k}.dendro"));
            let faults = Faults::new();
            let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
            let id = db.insert_source(&meta()).unwrap();
            faults.fail_in(k);
            let result = if in_transaction {
                db.transaction(|tx| tx.insert_segment_with_index(id, "a", 0, &m, b"x", Some(b"i")))
            } else {
                db.insert_segment_with_index(id, "a", 0, &m, b"x", Some(b"i"))
            };
            assert!(faults.fired(), "call {k}");
            drop(db);
            let reopened = Archive::open(&path).unwrap();
            let held = reopened.read_segment_indexes(id, "a").unwrap();
            match (&result, held.as_slice()) {
                (Err(_), []) => {}
                (_, [(0, Some(i))]) if i == b"i" => {}
                (r, held) => panic!("call {k}, transaction {in_transaction}: {r:?} left {held:?}"),
            }
            drop(reopened);
            in_step(&path);
        }
    }
}

#[test]
fn replacing_an_index_rewrites_only_that_segments_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replace.dendro");
    let id = archive(&path);
    let before = Archive::open(&path).unwrap();
    let indexes = before.read_segment_indexes(id, "a").unwrap();
    let bytes: Vec<Vec<u8>> = before
        .read_segments(id, "a")
        .unwrap()
        .into_iter()
        .map(|s| s.bytes)
        .collect();
    let metas = before.read_segment_meta(id, "a").unwrap();
    drop(before);
    let (seq, _) = indexes[1].clone();

    let mut db = ArchiveMut::open(&path).unwrap();
    assert!(db
        .replace_segment_index(id, "a", seq, Some(b"new"))
        .unwrap());
    drop(db);
    let after = Archive::open(&path).unwrap();
    let mut want = indexes.clone();
    want[1].1 = Some(b"new".to_vec());
    assert_eq!(after.read_segment_indexes(id, "a").unwrap(), want);
    let after_bytes: Vec<Vec<u8>> = after
        .read_segments(id, "a")
        .unwrap()
        .into_iter()
        .map(|s| s.bytes)
        .collect();
    assert_eq!(after_bytes, bytes, "the segments' bytes are unchanged");
    assert_eq!(
        after.read_segment_meta(id, "a").unwrap(),
        metas,
        "the segments' catalog rows are unchanged"
    );
    assert_eq!(
        after.read_segment_indexes(id, "b").unwrap().len(),
        indexes.len(),
        "the other stream is untouched"
    );
    drop(after);
    in_step(&path);

    // `None` removes the row.
    let mut db = ArchiveMut::open(&path).unwrap();
    assert!(db.replace_segment_index(id, "a", seq, None).unwrap());
    drop(db);
    want[1].1 = None;
    assert_eq!(
        Archive::open(&path)
            .unwrap()
            .read_segment_indexes(id, "a")
            .unwrap(),
        want
    );
    in_step(&path);
}

#[test]
fn replacing_the_index_of_a_segment_that_is_not_there_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.dendro");
    let id = archive(&path);
    let faults = Faults::new();
    let mut db = ArchiveMut::open_with_faults(&path, &faults).unwrap();
    let before = faults.calls();
    assert!(!db.replace_segment_index(id, "a", 999, Some(b"x")).unwrap());
    assert!(!db.replace_segment_index(id, "nope", 0, Some(b"x")).unwrap());
    assert_eq!(faults.calls(), before, "a replace wrote");
    drop(db);
    in_step(&path);
}

#[test]
fn indexes_replaced_in_one_transaction_land_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tx.dendro");
    let id = archive(&path);
    let seqs: Vec<u64> = Archive::open(&path)
        .unwrap()
        .read_segment_indexes(id, "a")
        .unwrap()
        .into_iter()
        .map(|(seq, _)| seq)
        .collect();
    let mut db = ArchiveMut::open(&path).unwrap();
    db.transaction(|tx| {
        for seq in &seqs {
            assert!(tx.replace_segment_index(id, "a", *seq, Some(b"all"))?);
        }
        Ok(())
    })
    .unwrap();
    // A transaction that fails part way leaves the indexes as they were.
    let failed: dendro::Result<()> = db.transaction(|tx| {
        tx.replace_segment_index(id, "a", seqs[0], Some(b"half"))?;
        Err(dendro::Error::Message("stop".to_string()))
    });
    assert!(failed.is_err());
    drop(db);
    let indexes = Archive::open(&path)
        .unwrap()
        .read_segment_indexes(id, "a")
        .unwrap();
    assert!(
        indexes
            .iter()
            .all(|(_, i)| i.as_deref() == Some(&b"all"[..])),
        "{indexes:?}"
    );
    in_step(&path);
}
