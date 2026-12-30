// Reads the commit counter `test-support` keeps.
#![cfg(all(feature = "write", feature = "test-support"))]

//! A call on a `Transaction` that returns `Err` stages nothing: the closure
//! may ignore the error and go on, and what the transaction writes is what
//! the calls that succeeded stage, as if the refused call had not been
//! made. Each case is a call that is refused after it has checked or staged
//! part of its work, on both layouts: calls on the transaction, the copy
//! functions of `rewrite` that take one, and calls that find a damaged
//! record part way through.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{
    Archive, ArchiveMut, CallerRow, Layout, SegmentMeta, SourceMeta, Transaction, WalRow,
};
use dendro::rewrite::{
    copy_documents_into, copy_sources_into, copy_sources_into_as_copies, CopySpec,
};
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};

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

/// What a reader sees of the archive at `path`: every current document,
/// every source, and per stream its segments, its rows, its live rows and
/// its bound. A read of rows that fails, as one of a damaged row does, is
/// kept as its error.
fn snapshot(path: &Path) -> String {
    let db = Archive::open(path).unwrap();
    let mut out = String::new();
    for kind in db.document_kinds().unwrap() {
        out += &format!("{kind}: {:?}\n", db.documents(&kind).unwrap());
    }
    for src in db.read_sources().unwrap() {
        out += &format!("{src:?}\n");
        for s in db.all_streams(src.id).unwrap() {
            let ts = |rows: Vec<WalRow>| rows.iter().map(|r| r.ts).collect::<Vec<_>>();
            out += &format!(
                "  {s}: segments {:?} wal {:?} live {:?} bound {:?}\n",
                db.read_segments(src.id, &s).unwrap(),
                db.read_wal(src.id, &s).map(ts),
                db.live_wal(src.id, &s).map(ts),
                db.stream_bound(src.id, &s).unwrap(),
            );
        }
    }
    out
}

fn meta(name: &str) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

type Setup = fn(&mut ArchiveMut, i64);
type Call = fn(&Transaction<'_>, i64) -> dendro::Result<()>;

/// An archive at `path` with one source, `UUID`, and what `setup` adds.
fn archive(path: &Path, layout: Layout, setup: Setup) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create_with_layout(path, layout).unwrap();
    let id = db.insert_source_with_uuid(&meta("a"), Some(UUID)).unwrap();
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

/// On both layouts: `refused` on the archive `make` builds at a path,
/// in a closure that ignores its error, is refused, writes no `Commit`
/// and leaves the archive as it was.
fn check_alone(
    what: &str,
    make: impl Fn(&Path, Layout) -> (ArchiveMut, i64),
    refused: impl Fn(&Transaction<'_>, i64) -> dendro::Result<()>,
) {
    for (layout_name, layout) in layouts() {
        let name = format!("{what} ({layout_name})");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dest.dendro");
        let (db, id) = make(&path, layout);
        drop(db);
        let before = snapshot(&path);
        let mut db = ArchiveMut::open_with_layout(&path, layout).unwrap();
        let commits = db.commits();
        db.transaction(|tx| {
            let r = refused(tx, id);
            assert!(r.is_err(), "{name}: the call is refused: {r:?}");
            Ok(())
        })
        .unwrap();
        assert_eq!(db.commits(), commits, "{name}: no Commit is written");
        drop(db);
        assert_eq!(snapshot(&path), before, "{name}: the archive is unchanged");
    }
}

/// An empty archive at `path`.
fn empty(path: &Path, layout: Layout) -> (ArchiveMut, i64) {
    (ArchiveMut::create_with_layout(path, layout).unwrap(), 0)
}

/// An encoder that refuses every tail.
struct Refuses;

impl SegmentEncoder for Refuses {
    fn encode(&self, _: &EncodeContext<'_>, _: &[WalRow]) -> EncodeResult {
        Err("the encoder refuses".into())
    }
}

/// An encoder that leaves every tail for a later seal.
struct Leaves;

impl SegmentEncoder for Leaves {
    fn encode(&self, _: &EncodeContext<'_>, _: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

/// A complete source with a segment and a live row, at `path`.
fn source_with_a_live_row(path: &Path, layout: Layout) -> Archive {
    let mut db = ArchiveMut::create_with_layout(path, layout).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    db.insert_segment(id, "s", 0, &seg(1, 3), b"x").unwrap();
    db.insert_wal_rows(id, &[row("s", 5)]).unwrap();
    db.mark_complete(id).unwrap();
    drop(db);
    Archive::open(path).unwrap()
}

/// A copy whose encoder refuses the source's live tail copies nothing: not
/// the source marked complete with its segment and without the live row.
#[test]
fn a_copy_whose_encoder_refuses_the_tail_stages_nothing() {
    for copies in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let src = source_with_a_live_row(&dir.path().join("src.dendro"), Layout::Linear);
        check_alone(
            &format!("copy_sources (as copies: {copies}) with a refusing encoder"),
            empty,
            |tx, _| {
                let spec = CopySpec::everything();
                let copy = if copies {
                    copy_sources_into_as_copies
                } else {
                    copy_sources_into
                };
                copy(&src, tx, &spec, &Refuses).map(drop)
            },
        );
    }
}

/// A copy refused for a source the destination holds copies nothing: not
/// the source before it.
#[test]
fn a_copy_refused_for_a_held_source_stages_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.dendro");
    let mut src = ArchiveMut::create_with_layout(&src_path, Layout::Linear).unwrap();
    src.insert_source_with_uuid(&meta("new"), Some("00000000-0000-4000-8000-000000000002"))
        .unwrap();
    src.insert_source_with_uuid(&meta("a"), Some(UUID)).unwrap();
    drop(src);
    let src = Archive::open(&src_path).unwrap();
    check_alone(
        "copy_sources_into of a held source",
        |path, layout| archive(path, layout, |_, _| {}),
        |tx, _| {
            let r = copy_sources_into(&src, tx, &CopySpec::everything(), &Leaves);
            assert!(
                matches!(r, Err(dendro::Error::DuplicateSource { .. })),
                "{r:?}"
            );
            r.map(drop)
        },
    );
}

/// Flip the low bit of the first byte of each occurrence of `needle` in the
/// file at `path`.
fn damage(path: &Path, needle: &[u8]) {
    let mut bytes = std::fs::read(path).unwrap();
    let hits: Vec<usize> = (0..=bytes.len() - needle.len())
        .filter(|&i| &bytes[i..i + needle.len()] == needle)
        .collect();
    assert!(!hits.is_empty(), "{needle:?} is in the file");
    for i in hits {
        bytes[i] ^= 1;
    }
    std::fs::write(path, bytes).unwrap();
}

/// A `delete_segment` that finds a live row of the stream damaged on disk
/// is refused after it has staged the bound and the drop of the segment,
/// and stages neither: the segment is kept.
#[test]
fn a_delete_segment_refused_on_a_damaged_live_row_stages_nothing() {
    check_alone(
        "delete_segment with a damaged live row",
        |path, layout| {
            let (mut db, id) = archive(path, layout, |db, id| {
                db.insert_segment(id, "s", 0, &seg(1, 3), b"x").unwrap();
                let live = WalRow {
                    row: b"LIVE ROW PAYLOAD".to_vec(),
                    ..row("s", 5)
                };
                db.insert_wal_rows(id, &[live]).unwrap();
            });
            // A later commit, so the damaged one is not the file's last.
            db.insert_caller_rows(
                id,
                "c",
                &[CallerRow {
                    ts: 1,
                    blob: vec![0],
                }],
            )
            .unwrap();
            drop(db);
            damage(path, b"LIVE ROW PAYLOAD");
            (ArchiveMut::open_with_layout(path, layout).unwrap(), id)
        },
        |tx, id| tx.delete_segment(id, "s", 0),
    );
}

/// A copy of documents that finds the body of a later revision damaged
/// copies none: not the revisions before it.
#[test]
fn a_document_copy_refused_on_a_damaged_body_stages_nothing() {
    for (layout_name, layout) in layouts() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.dendro");
        let mut src = ArchiveMut::create_with_layout(&src_path, layout).unwrap();
        src.put_document("k", "one", "s/1", "1").unwrap();
        src.put_document("k", "two", "s/1", "\"SECOND BODY\"")
            .unwrap();
        drop(src);
        damage(&src_path, b"SECOND BODY");
        let src = Archive::open(&src_path).unwrap();
        check_alone(
            &format!("copy_documents_into from a damaged {layout_name} file"),
            empty,
            |tx, _| copy_documents_into(&src, tx).map(drop),
        );
    }
}
