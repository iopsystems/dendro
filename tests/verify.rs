//! "Is this archive sound?" — a question an artifact that travels has to be
//! able to answer without reading all of it and seeing whether anything
//! throws.

// The archive, which the wire-only build (`--no-default-features`) leaves out.
#![cfg(feature = "archive")]

use std::collections::BTreeMap;

use dendro::archive::{Archive, ArchiveMut, Depth, Problem, SegmentMeta, SourceMeta, WalRow};

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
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

/// A healthy archive reports sound, at both depths, with the counts a caller
/// would otherwise assemble by hand.
#[test]
fn a_healthy_archive_is_sound_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_segment(
        id,
        "s",
        0,
        &SegmentMeta {
            rows: 2,
            first_ts: 1,
            last_ts: 2,
        },
        b"1,2",
    )
    .unwrap();
    db.insert_wal_rows(id, &[row(3), row(4)]).unwrap();

    for depth in [Depth::Quick, Depth::Full] {
        let report = db.verify(depth).unwrap();
        assert!(report.is_sound(), "{:?}", report.problems);
        assert_eq!(
            (
                report.sources,
                report.streams,
                report.segments,
                report.wal_rows
            ),
            (1, 1, 1, 2)
        );
    }
}

/// Rows a segment covers are not live (FORMAT-v6.md §5.1): the segment's
/// commit retires them, so the archive holds no row a read cannot reach,
/// and verify counts only the live row.
#[test]
fn rows_a_segment_covers_are_retired_and_the_archive_is_sound() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    // Rows at 1 and 2, then a segment sealing through 2.
    db.insert_wal_rows(id, &[row(1), row(2), row(9)]).unwrap();
    db.insert_segment(
        id,
        "s",
        0,
        &SegmentMeta {
            rows: 2,
            first_ts: 1,
            last_ts: 2,
        },
        b"1,2",
    )
    .unwrap();

    for depth in [Depth::Quick, Depth::Full] {
        let report = db.verify(depth).unwrap();
        assert!(report.is_sound(), "{:?}", report.problems);
        assert_eq!(report.wal_rows, 1, "only the row at 9 is live");
    }
    assert_eq!(db.live_wal(id, "s").unwrap().len(), 1);
}

/// A segment whose catalog facts contradict themselves. One running
/// backwards is refused when it is inserted (FORMAT-v6.md §5.2), and
/// nothing is written; one claiming no rows is valid in the format and
/// reported by verify. Not reachable through the writer, which validates
/// the encoder; reachable by hand, and by a future bug, which is what the
/// check is for.
#[test]
fn a_self_contradicting_segment_is_refused_or_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let before = db.archive_bytes().unwrap();
    let backwards = db.insert_segment(
        id,
        "backwards",
        0,
        &SegmentMeta {
            rows: 1,
            first_ts: 100,
            last_ts: 1,
        },
        b"x",
    );
    assert!(backwards.is_err(), "{backwards:?}");
    assert_eq!(db.archive_bytes().unwrap(), before);

    db.insert_segment(
        id,
        "empty",
        0,
        &SegmentMeta {
            rows: 0,
            first_ts: 1,
            last_ts: 1,
        },
        b"x",
    )
    .unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        let report = db.verify(depth).unwrap();
        assert!(
            matches!(
                report.problems.as_slice(),
                [Problem::Segment { stream, seq: 0, detail, .. }]
                    if stream == "empty" && detail.contains("no rows")
            ),
            "{depth:?}: {:?}",
            report.problems
        );
    }
}

/// Damage inside a blob is found by `Depth::Full`, which checks every live
/// blob's CRC (FORMAT-v6.md §12.5).
#[test]
fn damage_inside_the_file_is_found_by_the_full_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    {
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        // Big enough to occupy pages well past the header and the catalog.
        for seq in 0..40u64 {
            db.insert_segment(
                id,
                "s",
                seq,
                &SegmentMeta {
                    rows: 1,
                    first_ts: seq as i64,
                    last_ts: seq as i64,
                },
                &vec![seq as u8; 8192],
            )
            .unwrap();
        }
    }

    // Scribble over the middle of the file, well past page 1.
    let mut bytes = std::fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    for b in &mut bytes[middle..middle + 4096] {
        *b ^= 0xff;
    }
    std::fs::write(&path, &bytes).unwrap();

    let db = Archive::open(&path).unwrap();
    let report = db.verify(Depth::Full).unwrap();
    assert!(
        report
            .problems
            .iter()
            .any(|p| matches!(p, Problem::Corrupt(_))),
        "the deep check must notice a scribbled page: {:?}",
        report.problems
    );
    // `Depth::Quick` checks the records' framing from the newest index on,
    // not the blobs (FORMAT-v6.md §12.5), so it is only required not to
    // fail.
    db.verify(Depth::Quick).unwrap();
}

/// Damage anywhere in the file is a finding, never an `Err`.
///
/// A check can run into the damage it is walking and fail partway; that
/// must be reported as a `Problem::Corrupt`, not escape as an `Err`. Which
/// record a scribble hits depends on the file's layout, so rather than one
/// scribble this sweeps a damaged page across the file.
#[test]
fn damage_on_any_page_is_reported_not_returned_as_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean.dendro");
    {
        let mut db = ArchiveMut::create(&clean).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        for seq in 0..40u64 {
            db.insert_segment(
                id,
                "s",
                seq,
                &SegmentMeta {
                    rows: 1,
                    first_ts: seq as i64,
                    last_ts: seq as i64,
                },
                &vec![seq as u8; 8192],
            )
            .unwrap();
        }
    }
    let bytes = std::fs::read(&clean).unwrap();
    let pages = bytes.len() / 4096;

    let damaged = dir.path().join("damaged.dendro");
    // Every page but the first, whose header an open refuses outright.
    for page in 1..pages {
        let mut copy = bytes.clone();
        for b in &mut copy[page * 4096..(page + 1) * 4096] {
            *b ^= 0xff;
        }
        std::fs::write(&damaged, &copy).unwrap();
        let Ok(db) = Archive::open(&damaged) else {
            continue;
        };
        for depth in [Depth::Quick, Depth::Full] {
            if let Err(e) = db.verify(depth) {
                panic!("damage on page {page} of {pages} made verify({depth:?}) fail: {e}");
            }
        }
    }
}
