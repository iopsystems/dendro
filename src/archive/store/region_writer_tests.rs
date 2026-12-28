//! The writer of region files (FORMAT-v6-regions §R6, §R7.1): directed
//! tests through `ArchiveMut` with the regions layout option. Each test
//! that checks a rule names it, and the handoff of the step that added it
//! lists the mutation it was seen to fail under.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::archive::v6::region::{self, Role, Slot, Vector, HEADER_BLOCK};
use crate::archive::v6::writer::Mutation;
use crate::archive::{Depth, Layout, SegmentMeta, SourceMeta, WalRow};

const S: u64 = 4 << 20;
const STREAM: &str = "w";
const SEGS: &str = "s";

fn layout() -> Layout {
    Layout::Regions { region_bytes: S }
}

fn tmp(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(name);
    (dir, p)
}

fn meta(n: &str) -> SourceMeta {
    SourceMeta {
        labels: [("n".to_string(), n.to_string())].into_iter().collect(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64, n: usize) -> WalRow {
    WalRow {
        stream: STREAM.into(),
        ts,
        wall_offset: 0,
        row: vec![(ts % 251) as u8; n],
    }
}

fn rows_of(db: &Archive, id: i64) -> Vec<i64> {
    db.live_wal(id, STREAM)
        .unwrap()
        .into_iter()
        .map(|r| r.ts)
        .collect()
}

fn with_writer<T>(db: &ArchiveMut, f: impl FnOnce(&mut LogWriter) -> T) -> T {
    let mut state = db.db.state.borrow_mut();
    let State::Writer(w) = &mut *state else {
        unreachable!("an ArchiveMut holds a writer")
    };
    f(w)
}

fn vector(path: &Path) -> Vector {
    let bytes = std::fs::read(path).unwrap();
    let (_, header, _) = log::read_header(&bytes[..], "t").unwrap();
    Vector::read(
        &bytes[..],
        header.region_bytes.unwrap(),
        &header.file_uuid,
    )
    .unwrap()
    .unwrap()
}

/// Every check a test makes of a file it leaves: it opens, its rows are
/// `want`, and `verify(Full)` finds nothing.
fn check(path: &Path, id: i64, want: &[i64]) {
    let db = Archive::open(path).unwrap();
    assert_eq!(rows_of(&db, id), want);
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
}

#[test]
fn a_region_file_is_created_filled_reopened_and_closed() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    // Rows of 64 KiB: about 60 a region, so 300 change region five times.
    for ts in 1..=300 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
    }
    let (p, seq) = with_writer(&db, |w| w.head_region());
    assert!(seq >= 5, "region changes: head seq {seq} at position {p}");
    // The writer reads its own rows through its regions.
    assert_eq!(rows_of(&db.db, id).len(), 300);
    let want: Vec<i64> = (1..=300).collect();
    // A reader while the writer runs.
    check(&path, id, &want);
    drop(db);
    check(&path, id, &want);
    let len = std::fs::metadata(&path).unwrap().len();
    assert_eq!((len - region::FIRST_REGION) % S, 0, "whole regions");
    // A writer open after a clean close continues after `Closed`.
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    assert_eq!(with_writer(&db, |w| w.head_region()).1, seq);
    db.insert_wal_rows(id, &[row(301, 100)]).unwrap();
    drop(db);
    let want: Vec<i64> = (1..=301).collect();
    check(&path, id, &want);
}

#[test]
fn a_linear_writer_refuses_a_region_file_and_the_other_way_round() {
    let (_d, path) = tmp("a.dendro");
    drop(ArchiveMut::create_with_layout(&path, layout()).unwrap());
    assert!(matches!(
        ArchiveMut::open(&path),
        Err(Error::UnsupportedFeature { .. })
    ));
    let (_d2, lin) = tmp("b.dendro");
    drop(ArchiveMut::create(&lin).unwrap());
    assert!(matches!(
        ArchiveMut::open_with_layout(&lin, layout()),
        Err(Error::UnsupportedFeature { .. })
    ));
}

#[test]
fn segments_and_eviction_keep_the_live_counters_equal_to_a_rebuild() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    for seq in 0..40u64 {
        let ts0 = seq as i64 * 1000;
        for k in 0..5 {
            db.insert_wal_rows(id, &[row(ts0 + k, 20 << 10)]).unwrap();
        }
        let bytes = vec![seq as u8; 200 << 10];
        let m = SegmentMeta {
            rows: 10,
            first_ts: ts0,
            last_ts: ts0 + 999,
        };
        db.insert_segment(id, SEGS, seq, &m, &bytes).unwrap();
        if seq % 7 == 6 {
            db.evict_before(id, (seq as i64 - 3) * 1000).unwrap();
        }
        with_writer(&db, |w| {
            assert_eq!(*w.region_live(), w.region_live_rebuilt(), "after segment {seq}");
        });
    }
    drop(db);
    let db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    with_writer(&db, |w| assert_eq!(*w.region_live(), w.region_live_rebuilt()));
}
