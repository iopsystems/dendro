// Reads the commit counter `test-support` keeps.
#![cfg(all(feature = "write", feature = "test-support"))]

//! A call on a `Transaction` that returns `Err` stages nothing: the closure
//! may ignore the error and go on, and what the transaction writes is what
//! the calls that succeeded stage, as if the refused call had not been
//! made. Each case is a call that is refused after it has checked or staged
//! part of its work, on both layouts.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, Layout, SegmentMeta, SourceMeta, Transaction, WalRow};

const UUID: &str = "00000000-0000-4000-8000-000000000001";

fn layouts() -> [(&'static str, Layout); 2] {
    [
        ("linear", Layout::Linear),
        (
            "regions",
            Layout::Regions {
                region_bytes: 4 << 20,
            },
        ),
    ]
}

fn row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8],
    }
}

fn seg(first_ts: i64, last_ts: i64) -> SegmentMeta {
    SegmentMeta {
        rows: 1,
        first_ts,
        last_ts,
    }
}

/// What a reader sees of the archive at `path`: every source, and per
/// stream its segments, its rows, its live rows and its bound.
fn snapshot(path: &Path) -> String {
    let db = Archive::open(path).unwrap();
    let mut out = String::new();
    for src in db.read_sources().unwrap() {
        out += &format!("{src:?}\n");
        for s in db.all_streams(src.id).unwrap() {
            let ts = |rows: Vec<WalRow>| rows.iter().map(|r| r.ts).collect::<Vec<_>>();
            out += &format!(
                "  {s}: segments {:?} wal {:?} live {:?} bound {:?}\n",
                db.read_segments(src.id, &s).unwrap(),
                ts(db.read_wal(src.id, &s).unwrap()),
                ts(db.live_wal(src.id, &s).unwrap()),
                db.stream_bound(src.id, &s).unwrap(),
            );
        }
    }
    out
}

type Setup = fn(&mut ArchiveMut, i64);
type Call = fn(&Transaction<'_>, i64) -> dendro::Result<()>;

/// An archive at `path` with one source, `UUID`, and what `setup` adds.
fn archive(path: &Path, layout: Layout, setup: Setup) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create_with_layout(path, layout).unwrap();
    let meta = SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    };
    let id = db.insert_source_with_uuid(&meta, Some(UUID)).unwrap();
    setup(&mut db, id);
    (db, id)
}

/// On both layouts: `refused` alone, in a closure that ignores its error,
/// writes no `Commit` and leaves the archive as it was; `refused` and then
/// `valid` in one closure leaves the archive as `valid` alone does.
fn check(what: &str, setup: Setup, refused: Call, valid: Call) {
    for (layout_name, layout) in layouts() {
        let name = format!("{what} ({layout_name})");
        let dir = tempfile::tempdir().unwrap();

        let alone = dir.path().join("alone.dendro");
        let (mut db, id) = archive(&alone, layout, setup);
        drop(db);
        let before = snapshot(&alone);
        db = ArchiveMut::open_with_layout(&alone, layout).unwrap();
        let commits = db.commits();
        db.transaction(|tx| {
            let r = refused(tx, id);
            assert!(r.is_err(), "{name}: the call is refused: {r:?}");
            Ok(())
        })
        .unwrap();
        assert_eq!(db.commits(), commits, "{name}: no Commit is written");
        drop(db);
        assert_eq!(snapshot(&alone), before, "{name}: the archive is unchanged");

        let both = dir.path().join("both.dendro");
        let (mut db, id) = archive(&both, layout, setup);
        db.transaction(|tx| {
            let r = refused(tx, id);
            assert!(r.is_err(), "{name}: the call is refused: {r:?}");
            valid(tx, id).unwrap_or_else(|e| panic!("{name}: the later call fails: {e}"));
            Ok(())
        })
        .unwrap();
        drop(db);

        let twin = dir.path().join("twin.dendro");
        let (mut db, id) = archive(&twin, layout, setup);
        db.transaction(|tx| valid(tx, id)).unwrap();
        drop(db);
        assert_eq!(
            snapshot(&both),
            snapshot(&twin),
            "{name}: the archive is as the later call alone leaves it"
        );
    }
}

/// A segment on a new stream that ends before it starts is refused, and
/// the stream it would have defined is not defined.
#[test]
fn a_refused_segment_on_a_new_stream_does_not_define_the_stream() {
    check(
        "insert_segment on a new stream",
        |_, _| {},
        |tx, id| tx.insert_segment(id, "s", 0, &seg(9, 1), b"x"),
        |tx, id| tx.insert_segment(id, "t", 0, &seg(1, 3), b"x"),
    );
}

/// Two rows at one ts of a new stream are refused, and the stream is not
/// defined.
#[test]
fn refused_rows_on_a_new_stream_do_not_define_the_stream() {
    check(
        "insert_wal_rows on a new stream",
        |_, _| {},
        |tx, id| tx.insert_wal_rows(id, &[row("s", 5), row("s", 5)]),
        |tx, id| tx.insert_wal_rows(id, &[row("t", 5)]),
    );
}

/// A negative heartbeat is refused, and the interval given with it is not
/// set.
#[test]
fn a_refused_heartbeat_does_not_set_its_interval() {
    check(
        "set_heartbeat with a negative heartbeat",
        |_, _| {},
        |tx, id| tx.set_heartbeat(id, Some(-1), Some(7)),
        |tx, id| tx.set_heartbeat(id, Some(3), Some(9)),
    );
}

/// Two rows at one ts of an existing stream are refused, and neither is
/// live: a later row at that ts is taken.
#[test]
fn refused_rows_on_an_existing_stream_leave_no_live_row() {
    check(
        "insert_wal_rows of two rows at one ts",
        |db, id| db.insert_wal_rows(id, &[row("s", 1)]).unwrap(),
        |tx, id| tx.insert_wal_rows(id, &[row("s", 5), row("s", 5)]),
        |tx, id| tx.insert_wal_rows(id, &[row("s", 5)]),
    );
}

/// After refused rows on a stream, a `delete_segment` of its newest
/// segment finds the stream's live rows as they were, carries them and
/// lowers the floor.
#[test]
fn refused_rows_leave_a_later_delete_segment_working() {
    check(
        "insert_wal_rows then delete_segment",
        |db, id| {
            db.insert_segment(id, "s", 0, &seg(1, 3), b"x").unwrap();
            db.insert_wal_rows(id, &[row("s", 5)]).unwrap();
        },
        |tx, id| tx.insert_wal_rows(id, &[row("s", 9), row("s", 9)]),
        |tx, id| tx.delete_segment(id, "s", 0),
    );
}
