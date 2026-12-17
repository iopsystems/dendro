//! "Is this archive sound?" — a question an artifact that travels has to be
//! able to answer without reading all of it and seeing whether anything
//! throws.

// The archive, which the wire-only build (`--no-default-features`) leaves out.
#![cfg(feature = "archive")]

use std::collections::BTreeMap;

use dendro::archive::{Archive, ArchiveMut, Depth, Problem, SegmentMeta, SourceMeta, WalRow};
use dendro::Error;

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

/// Damage inside a blob is found at either depth: both check every blob a
/// read can return against its CRC (FORMAT-v6.md §12.5).
#[test]
fn damage_inside_the_file_is_found_at_either_depth() {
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

    // Scribble over the middle of the log, well past page 1. A closed file
    // keeps zeros after its log (FORMAT-v6.md §4.4); the log ends with the
    // last record's nonzero `end_sync`.
    let mut bytes = std::fs::read(&path).unwrap();
    let log_end = bytes.iter().rposition(|&b| b != 0).unwrap() + 1;
    let middle = log_end / 2;
    for b in &mut bytes[middle..middle + 4096] {
        *b ^= 0xff;
    }
    std::fs::write(&path, &bytes).unwrap();

    let db = Archive::open(&path).unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        let report = db.verify(depth).unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|p| matches!(p, Problem::Corrupt(m) if m.contains("does not match its CRC"))),
            "{depth:?} must notice a scribbled blob: {:?}",
            report.problems
        );
    }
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

/// `verify` on a reader while a writer appends describes the reader's view
/// and reports no problem, outside `read_snapshot` and inside it, where the
/// writer commits between the snapshot's refresh and the check. A view the
/// writer has punched under is `Evicted`.
#[test]
fn verify_under_an_appending_writer_reports_nothing() {
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicI64::new(0));
    let writer = {
        let (stop, commits) = (Arc::clone(&stop), Arc::clone(&commits));
        std::thread::spawn(move || {
            let mut ts: i64 = 0;
            while !stop.load(Ordering::Relaxed) {
                db.insert_wal_rows(id, &[row(ts)]).unwrap();
                ts += 1;
                commits.store(ts, Ordering::Relaxed);
            }
        })
    };
    let reader = Archive::open(&path).unwrap();
    let start = std::time::Instant::now();
    let mut problems = Vec::new();
    let mut calls = 0;
    let mut snapshot_saw_a_commit = 0;
    let mut evicted = 0;
    while calls < 400 && start.elapsed() < std::time::Duration::from_secs(20) {
        for depth in [Depth::Quick, Depth::Full] {
            // A view the writer punched under is `Evicted` (FORMAT-v6.md
            // §12.3), never a problem.
            match reader.verify(depth) {
                Ok(report) => problems.extend(report.problems),
                Err(Error::Evicted { .. }) => evicted += 1,
                Err(e) => panic!("{e}"),
            }
            let snap = reader.read_snapshot(|r| {
                let before = commits.load(Ordering::Relaxed);
                // Let the writer commit after the snapshot's refresh.
                while commits.load(Ordering::Relaxed) == before
                    && start.elapsed() < std::time::Duration::from_secs(20)
                {
                    std::thread::yield_now();
                }
                Ok((before, r.verify(depth)?))
            });
            let (before, report) = match snap {
                Ok(v) => v,
                Err(Error::Evicted { .. }) => {
                    evicted += 1;
                    calls += 2;
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            if commits.load(Ordering::Relaxed) > before {
                snapshot_saw_a_commit += 1;
            }
            problems.extend(report.problems);
            calls += 2;
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(
        snapshot_saw_a_commit > 0,
        "no commit landed inside a snapshot"
    );
    assert!(evicted < calls, "every one of {calls} calls was evicted");
    assert!(
        problems.is_empty(),
        "{} problems in {calls} calls: {:?}",
        problems.len(),
        &problems[..problems.len().min(3)]
    );
}
