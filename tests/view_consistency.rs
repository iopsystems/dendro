#![cfg(feature = "test-support")]
//! What a reader's view shows while a writer appends, fails and rewrites
//! (FORMAT-v6.md §12.1 to §12.3).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use dendro::archive::{Archive, ArchiveMut, CallerRow, Faults, SegmentMeta, SourceMeta, WalRow};
use dendro::Error;

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

/// A row whose bytes depend on `ts`, so a rewrite with another row at the
/// same offset does not check against the first row's CRC.
fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8; 64],
    }
}

fn live(db: &Archive, id: i64) -> Vec<i64> {
    db.live_wal(id, "s")
        .unwrap()
        .into_iter()
        .map(|r| r.ts)
        .collect()
}

fn segment(ts: i64) -> SegmentMeta {
    SegmentMeta {
        rows: 1,
        first_ts: ts,
        last_ts: ts,
    }
}

/// An archive holding row 1, then a commit of row 2 whose write landed and
/// whose sync failed: the record is in the file, and the writer reported
/// the commit as failed.
fn failed_commit_on_disk(path: &std::path::Path) -> (ArchiveMut, Faults, i64) {
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row(1)]).unwrap();
    // Call 1 is the commit's write, call 2 its sync; failing every call from
    // the sync on also fails the truncate that would remove the record.
    faults.fail_from_in(2);
    let err = db.insert_wal_rows(id, &[row(2)]).unwrap_err();
    assert!(matches!(err, Error::Io { .. }), "{err:?}");
    faults.clear();
    (db, faults, id)
}

/// A reader can see a commit the writer then reports as failed, because it
/// reads the same file. When the writer rewrites that record, a reader that
/// is never reopened sees the rewrite on its next read, not the failed
/// commit.
#[test]
fn a_reader_drops_a_failed_commit_when_the_writer_rewrites_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, _faults, id) = failed_commit_on_disk(&path);
    let reader = Archive::open(&path).unwrap();
    assert_eq!(live(&reader, id), vec![1, 2]);
    db.insert_wal_rows(id, &[row(3)]).unwrap();
    assert_eq!(live(&reader, id), vec![1, 3]);
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![1, 3]);
}

/// Inside `read_snapshot`, a blob that no longer checks because the writer
/// rewrote the record holding it is `Evicted`: a fresh open of the file no
/// longer holds the row.
#[test]
fn a_rewritten_blob_inside_a_snapshot_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e.dendro");
    let (mut db, _faults, id) = failed_commit_on_disk(&path);
    let reader = Archive::open(&path).unwrap();
    let err = reader
        .read_snapshot(|r| {
            assert_eq!(r.live_wal_span(id, "s")?.rows, 2);
            db.insert_wal_rows(id, &[row(3)]).unwrap();
            r.live_wal(id, "s")
        })
        .unwrap_err();
    assert!(matches!(err, Error::Evicted { .. }), "{err:?}");
    assert!(err.is_retryable());
    assert_eq!(live(&reader, id), vec![1, 3]);
}

/// An archive with one segment whose payload has a flipped byte.
fn damaged_segment(path: &std::path::Path) -> i64 {
    let payload = vec![0xabu8; 4096];
    let id = {
        let mut db = ArchiveMut::create(path).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        db.insert_segment(id, "s", 0, &segment(1), &payload)
            .unwrap();
        id
    };
    let mut bytes = std::fs::read(path).unwrap();
    let at = bytes
        .windows(64)
        .position(|w| w.iter().all(|b| *b == 0xab))
        .unwrap();
    bytes[at + 100] ^= 0xff;
    std::fs::write(path, &bytes).unwrap();
    id
}

fn assert_corrupt(what: &str, r: dendro::Result<impl std::fmt::Debug>) {
    let e = r.unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{what}: {e:?}");
    assert!(!e.is_retryable(), "{what}: {e:?}");
}

/// A blob damaged on disk is `Corrupt` whether it is read inside
/// `read_snapshot` or outside it, and `snapshot_into` of the file is
/// `Corrupt` too: a fresh open still holds the blob and it still fails.
#[test]
fn a_damaged_blob_is_corrupt_inside_a_snapshot_and_in_snapshot_into() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.dendro");
    let id = damaged_segment(&path);
    let db = Archive::open(&path).unwrap();
    assert_corrupt("outside", db.read_segment_bytes(id, "s", 0));
    assert_corrupt(
        "inside",
        db.read_snapshot(|r| r.read_segment_bytes(id, "s", 0)),
    );
    assert_corrupt("read_segments", db.read_segments(id, "s"));
    assert_corrupt(
        "snapshot_into",
        db.snapshot_into(&dir.path().join("copy.dendro")),
    );
    assert!(!dir.path().join("copy.dendro").exists());
}

/// Each public read answers from one view. A writer sealing segments, which
/// retires the live rows each covers, never makes `live_wal` on another
/// handle return `Evicted`.
#[test]
fn live_wal_under_a_sealing_writer_is_never_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &(0..200).map(row).collect::<Vec<_>>())
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let seals = Arc::new(AtomicI64::new(0));
    let writer = {
        let (stop, seals) = (Arc::clone(&stop), Arc::clone(&seals));
        std::thread::spawn(move || {
            let mut k: i64 = 1;
            while !stop.load(Ordering::Relaxed) {
                let lo = k * 1000;
                db.insert_segment(
                    id,
                    "s",
                    (k - 1) as u64,
                    &SegmentMeta {
                        rows: 1,
                        first_ts: lo - 1000,
                        last_ts: lo - 1,
                    },
                    b"x",
                )
                .unwrap();
                db.insert_wal_rows(id, &(lo..lo + 200).map(row).collect::<Vec<_>>())
                    .unwrap();
                seals.store(k, Ordering::Relaxed);
                k += 1;
            }
        })
    };
    let reader = Archive::open(&path).unwrap();
    let mut evicted = 0;
    let start = std::time::Instant::now();
    let mut calls = 0;
    while seals.load(Ordering::Relaxed) < 40 && start.elapsed() < std::time::Duration::from_secs(20)
    {
        match reader.live_wal(id, "s") {
            Ok(rows) => assert!(rows.len() <= 400, "{} live rows", rows.len()),
            Err(Error::Evicted { .. }) => evicted += 1,
            Err(e) => panic!("{e}"),
        }
        calls += 1;
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    let sealed = seals.load(Ordering::Relaxed);
    assert!(sealed >= 10, "the writer sealed only {sealed} segments");
    assert_eq!(evicted, 0, "{evicted} of {calls} calls were Evicted");
}

/// Deleting a stream's newest segment lowers its floor to the newest
/// remaining segment's `last_ts`, so a row above that is live
/// (FORMAT-v6.md §5.1).
#[test]
fn deleting_the_newest_segment_lowers_the_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    for (seq, ts) in [(0u64, 10i64), (1, 20)] {
        db.insert_segment(id, "s", seq, &segment(ts), b"x").unwrap();
    }
    db.transaction(|tx| tx.delete_segment(id, "s", 1)).unwrap();
    db.insert_wal_rows(id, &[row(15)]).unwrap();
    assert_eq!(live(&db, id), vec![15]);
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![15]);
}

/// With no live row, the newest row is the newest segment's end, 20. In
/// the commit that deletes that segment, a row at 15 is still refused, and
/// the commit changes nothing; in a later commit it is accepted and live.
#[test]
fn a_row_below_a_segment_deleted_in_the_same_commit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dn.dendro");
    let (mut db, id) = two_segments(&path);
    let err = db
        .transaction(|tx| {
            tx.delete_segment(id, "s", 1)?;
            tx.insert_wal_rows(id, &[row(15)])
        })
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::OutOfOrder {
                ts: 15,
                newest: 20,
                ..
            }
        ),
        "{err:?}"
    );
    for reader in [&*db, &Archive::open(&path).unwrap()] {
        assert!(live(reader, id).is_empty());
        assert_eq!(reader.read_segments(id, "s").unwrap().len(), 2);
    }
    db.transaction(|tx| tx.delete_segment(id, "s", 1)).unwrap();
    db.insert_wal_rows(id, &[row(15)]).unwrap();
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![15]);
}

fn caller(ts: i64, byte: u8) -> CallerRow {
    CallerRow {
        ts,
        blob: vec![byte; 4096],
    }
}

/// A caller row damaged on disk is `Corrupt`, and not retryable, whether
/// `read_caller_rows` runs inside `read_snapshot` or outside it: a fresh
/// open still holds the row at the same range and it still fails.
#[test]
fn a_damaged_caller_row_is_corrupt_inside_and_outside_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cr.dendro");
    let id = {
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        db.insert_caller_rows(id, "c", &[caller(1, 0xcd)]).unwrap();
        id
    };
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(64)
        .position(|w| w.iter().all(|b| *b == 0xcd))
        .unwrap();
    bytes[at + 100] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();
    let db = Archive::open(&path).unwrap();
    assert_corrupt("outside", db.read_caller_rows(id, "c", 0, 10));
    assert_corrupt(
        "inside",
        db.read_snapshot(|r| r.read_caller_rows(id, "c", 0, 10)),
    );
}

/// An archive holding caller row 1, then a commit of rows 2 and 3 whose
/// write landed and whose sync and truncate failed and whose punch was refused:
/// the record is in the file and the writer reported the commit as failed.
fn failed_caller_commit_on_disk(path: &std::path::Path) -> (ArchiveMut, i64) {
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_caller_rows(id, "c", &[caller(1, 0x11)]).unwrap();
    // Keep the failed record intact: the cleanup's punch is not a
    // counted call, so fail_from_in alone does not prevent it.
    faults.refuse_punches(true);
    faults.fail_from_in(2);
    db.insert_caller_rows(id, "c", &[caller(2, 0x22), caller(3, 0x23)])
        .unwrap_err();
    faults.clear();
    faults.refuse_punches(false);
    (db, id)
}

/// Inside `read_snapshot`, caller rows whose record the writer rewrote
/// after a failed commit are `Evicted`, and retryable, not the rewritten
/// record's rows.
#[test]
fn a_rewritten_caller_row_inside_a_snapshot_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cw.dendro");
    let (mut db, id) = failed_caller_commit_on_disk(&path);
    let reader = Archive::open(&path).unwrap();
    let err = reader
        .read_snapshot(|r| {
            assert_eq!(r.read_caller_rows(id, "c", 0, 10)?.len(), 3);
            // The rewrite puts other rows where rows 2 and 3 were.
            db.insert_caller_rows(id, "c", &[caller(4, 0x34), caller(5, 0x35)])
                .unwrap();
            r.read_caller_rows(id, "c", 0, 10)
        })
        .unwrap_err();
    assert!(matches!(err, Error::Evicted { .. }), "{err:?}");
    assert!(err.is_retryable());
    let rows = reader.read_caller_rows(id, "c", 0, 10).unwrap();
    assert_eq!(rows.iter().map(|r| r.ts).collect::<Vec<_>>(), vec![1, 4, 5]);
}

/// A caller row listed from the view and then rewritten before its blob is
/// read fails its CRC; a fresh open no longer holds it, so the read is
/// `Evicted`. `last_caller_row_at_or_before` reads row 3, calls the
/// predicate (which lets the writer rewrite the record), then reads row 2.
#[test]
fn a_caller_row_rewritten_between_listing_and_reading_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cl.dendro");
    let (db, id) = failed_caller_commit_on_disk(&path);
    let reader = Archive::open(&path).unwrap();
    let db = std::cell::RefCell::new(db);
    let err = reader
        .last_caller_row_at_or_before(id, "c", 10, |blob| {
            if blob[0] == 0x23 {
                db.borrow_mut()
                    .insert_caller_rows(id, "c", &[caller(4, 0x34), caller(5, 0x35)])
                    .unwrap();
            }
            false
        })
        .unwrap_err();
    assert!(matches!(err, Error::Evicted { .. }), "{err:?}");
    assert!(err.is_retryable());
}

/// Segments 0 (last ts 10) and 1 (last ts 20) on stream `s`.
fn two_segments(path: &std::path::Path) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create(path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    for (seq, ts) in [(0u64, 10i64), (1, 20)] {
        db.insert_segment(id, "s", seq, &segment(ts), b"x").unwrap();
    }
    (db, id)
}

/// One transaction may delete a stream's newest segment and insert rows on
/// that stream, in either order; the live row at 30 is carried. The rows
/// inserted are checked against the newest row the stream held before the
/// commit, 30, so a row at 15 is refused although the delete lowers the
/// floor below it (`deleting_the_newest_segment_lowers_the_floor` shows the
/// lowered floor), and the commit that carried it changes nothing.
#[test]
fn a_transaction_deletes_the_newest_segment_then_inserts_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t1.dendro");
    let (mut db, id) = two_segments(&path);
    db.insert_wal_rows(id, &[row(30)]).unwrap();
    db.transaction(|tx| {
        tx.delete_segment(id, "s", 1)?;
        tx.insert_wal_rows(id, &[row(35), row(31)])
    })
    .unwrap();
    assert_eq!(live(&db, id), vec![30, 31, 35]);
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![30, 31, 35]);
    assert_eq!(db.read_segments(id, "s").unwrap().len(), 1);

    let err = db
        .transaction(|tx| {
            tx.delete_segment(id, "s", 0)?;
            tx.insert_wal_rows(id, &[row(15)])
        })
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::OutOfOrder {
                ts: 15,
                newest: 35,
                ..
            }
        ),
        "{err:?}"
    );
    for reader in [&*db, &Archive::open(&path).unwrap()] {
        assert_eq!(live(reader, id), vec![30, 31, 35]);
        assert_eq!(reader.read_segments(id, "s").unwrap().len(), 1);
    }
}

/// Inserting first: row 35 stays live across the delete, and a row the
/// reset carries keeps its bytes.
#[test]
fn a_transaction_inserts_rows_then_deletes_the_newest_segment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t2.dendro");
    let (mut db, id) = two_segments(&path);
    db.insert_wal_rows(id, &[row(30)]).unwrap();
    db.transaction(|tx| {
        tx.insert_wal_rows(id, &[row(35)])?;
        tx.delete_segment(id, "s", 1)?;
        tx.insert_wal_rows(id, &[row(31)])
    })
    .unwrap();
    for reader in [&*db, &Archive::open(&path).unwrap()] {
        assert_eq!(live(reader, id), vec![30, 31, 35]);
        assert_eq!(reader.read_segments(id, "s").unwrap().len(), 1);
        let rows = reader.live_wal(id, "s").unwrap();
        assert!(rows.iter().all(|r| r.row == row(r.ts).row), "{rows:?}");
    }
    db.insert_wal_rows(id, &[row(36)]).unwrap();
    assert_eq!(live(&db, id), vec![30, 31, 35, 36]);
}

/// A source id no v6 archive can hold is refused by a read with an error
/// naming the range, where a version 5 archive answered with nothing.
#[test]
fn a_read_of_a_source_id_outside_u32_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    ArchiveMut::create(&path).unwrap();
    let db = Archive::open(&path).unwrap();
    for id in [-1, i64::from(u32::MAX) + 1] {
        match db.live_wal(id, "s") {
            Err(Error::Message(m)) => assert!(m.contains("0 to 4294967295"), "{m}"),
            other => panic!("{id}: {other:?}"),
        }
    }
    assert!(db.live_wal(0, "s").unwrap().is_empty());
}
