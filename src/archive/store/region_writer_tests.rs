//! The writer of region files (FORMAT-v6-regions §R6, §R7.1): directed
//! tests through `ArchiveMut` with the regions layout option. Each test
//! that checks a rule names it, and the handoff of the step that added it
//! lists the mutation it was seen to fail under.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::archive::v6::fault::{Fault, Faults};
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
    Vector::read(&bytes[..], header.region_bytes.unwrap(), &header.file_uuid)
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
            assert_eq!(
                *w.region_live(),
                w.region_live_rebuilt(),
                "after segment {seq}"
            );
        });
    }
    drop(db);
    let db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    with_writer(&db, |w| {
        assert_eq!(*w.region_live(), w.region_live_rebuilt())
    });
}

/// A writer on a new region file whose calls pass through the returned
/// faults, with one source and `n` rows of 1 KiB.
fn faulty(path: &Path, n: i64) -> (ArchiveMut, Faults, i64) {
    let faults = Faults::none();
    let mut db = ArchiveMut::create_with_layout_faults(path, layout(), faults.clone()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    for ts in 1..=n {
        db.insert_wal_rows(id, &[row(ts, 1024)]).unwrap();
    }
    (db, faults, id)
}

/// Fail the `k`th counted call from now (1 is the next).
fn fail_in(faults: &Faults, k: u64) {
    faults.set(Some(Fault::Fail {
        at: faults.count() + k,
    }));
}

fn header_at(path: &Path, p: u32) -> Option<region::RegionHeader> {
    vector(path)
        .slots
        .get(p as usize)
        .and_then(Slot::header)
        .copied()
}

/// "A kill": the file as the page cache holds it, copied to `to` while
/// the writer still runs.
fn killed_copy(path: &Path, to: &Path) {
    std::fs::copy(path, to).unwrap();
}

/// §R6.4 and the §R12 rows "a sync fails, the writer changes region" and
/// "a sync fails, then a power loss before the next header is synced": the
/// writer leaves the region after a failed commit sync, writes nothing
/// more in it, and the next head names the last acknowledged commit's end
/// with `prev_abandoned`.
#[test]
fn a_failed_commit_sync_leaves_the_region() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, faults, id) = faulty(&path, 5);
    let (p0, seq0) = with_writer(&db, |w| w.head_region());
    let failed_at = with_writer(&db, |w| w.end_file_for_test());
    // The commit's write, then its sync.
    fail_in(&faults, 2);
    assert!(db.insert_wal_rows(id, &[row(6, 1024)]).is_err());
    let before = std::fs::read(&path).unwrap();
    // A power loss now: the failed commit is not acknowledged, and the log
    // that a reader takes ends where the bytes stop checking.
    db.insert_wal_rows(id, &[row(7, 1024)]).unwrap();
    let (p1, seq1) = with_writer(&db, |w| w.head_region());
    assert!(seq1 > seq0 && p1 != p0, "the writer left region {p0}");
    let h = header_at(&path, p1).unwrap();
    let prev = h.prev.unwrap();
    assert_eq!(prev.seq, seq0);
    assert!(prev.abandoned);
    assert!(
        prev.end <= failed_at,
        "prev_end {} is before the failed commit at {failed_at}",
        prev.end
    );
    // Nothing was written again in the left region: the failed commit's
    // bytes are as it wrote them.
    let after = std::fs::read(&path).unwrap();
    let at = failed_at as usize;
    assert_eq!(after[at..at + 1024], before[at..at + 1024]);
    drop(db);
    check(&path, id, &[1, 2, 3, 4, 5, 7]);
}

/// §R6.3: a failed header write's retry goes to another position, holds
/// the first, and frees it with a tombstone once the change completes.
#[test]
fn a_failed_header_write_retries_at_another_position_and_frees_the_first() {
    for k in [1u64, 2] {
        let (_d, path) = tmp("a.dendro");
        let (mut db, faults, id) = faulty(&path, 3);
        with_writer(&db, |w| w.force_region_change());
        // The header's write (1) or its sync (2).
        fail_in(&faults, k);
        assert!(db.insert_wal_rows(id, &[row(4, 1024)]).is_err());
        let held = with_writer(&db, |w| w.held_positions());
        assert_eq!(held.len(), 1, "k {k}");
        let first = held[0];
        if k == 2 {
            // The header whose sync failed may be on disk: it stays until
            // the change completes.
            assert!(header_at(&path, first).is_some_and(|h| h.role == Role::Head));
        }
        db.insert_wal_rows(id, &[row(5, 1024)]).unwrap();
        let (p, seq) = with_writer(&db, |w| w.head_region());
        assert_ne!(p, first, "k {k}: the retry wrote over the held position");
        assert!(with_writer(&db, |w| w.held_positions()).is_empty());
        let t = header_at(&path, first).expect("a tombstone");
        assert_eq!(t.role, Role::Tombstone);
        assert!(
            t.seq > seq,
            "the tombstone's seq is above the completed head's"
        );
        drop(db);
        check(&path, id, &[1, 2, 3, 5]);
    }
}

/// §R6.3: after the header's sync returned, a failed `Index` is retried
/// at the same position from memory, with no new header.
#[test]
fn a_failed_change_index_is_written_again_at_the_same_position() {
    for k in [3u64, 4] {
        let (_d, path) = tmp("a.dendro");
        let (mut db, faults, id) = faulty(&path, 3);
        with_writer(&db, |w| w.force_region_change());
        // Header write, header sync, then the Index's write (3) or sync (4).
        fail_in(&faults, k);
        assert!(db.insert_wal_rows(id, &[row(4, 1024)]).is_err());
        let v = vector(&path);
        let attempt = v.newest_head().copied().unwrap();
        assert!(with_writer(&db, |w| w.held_positions()).is_empty());
        db.insert_wal_rows(id, &[row(5, 1024)]).unwrap();
        let (p, seq) = with_writer(&db, |w| w.head_region());
        assert_eq!((p, seq), (attempt.position, attempt.seq), "k {k}");
        assert_eq!(header_at(&path, p).unwrap().nonce, attempt.nonce);
        drop(db);
        check(&path, id, &[1, 2, 3, 5]);
    }
}

/// §R6.3, "The cap": each held position counts, and the writer stops
/// once more than max(2, a quarter of the regions in use) are counted.
#[test]
fn repeated_header_failures_stop_the_writer_at_the_cap() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, faults, id) = faulty(&path, 3);
    with_writer(&db, |w| w.force_region_change());
    for ts in 4..=6 {
        fail_in(&faults, 1);
        assert!(db.insert_wal_rows(id, &[row(ts, 1024)]).is_err());
    }
    faults.set(None);
    let e = db.insert_wal_rows(id, &[row(7, 1024)]).unwrap_err();
    assert!(e.to_string().contains("the cap"), "{e}");
    assert_eq!(with_writer(&db, |w| w.held_positions()).len(), 3);
    drop(db);
    // The next writer open completes nothing (no change is in progress:
    // no header synced) and frees nothing it does not hold.
    check(&path, id, &[1, 2, 3]);
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    db.insert_wal_rows(id, &[row(8, 1024)]).unwrap();
    drop(db);
    check(&path, id, &[1, 2, 3, 8]);
}

/// §R6.4 step 3 and the §R12 row "a region change after a commit, its
/// marker written or not": a writer open after an unclean end changes
/// region with `prev_end` at the end of the last commit, the marker after
/// it outside the log, and `prev_abandoned` set.
#[test]
fn a_writer_open_after_a_kill_changes_region_from_the_last_commit() {
    let (_d, path) = tmp("a.dendro");
    let (db, _faults, id) = faulty(&path, 4);
    let (p0, seq0) = with_writer(&db, |w| w.head_region());
    let commit_end = with_writer(&db, |w| w.synced_end_for_test());
    let log_end = with_writer(&db, |w| w.end_file_for_test());
    assert_eq!(
        log_end,
        commit_end + log::MARKER_LEN,
        "a marker follows the commit"
    );
    let copy = path.with_extension("killed");
    killed_copy(&path, &copy);
    drop(db);
    let mut w = ArchiveMut::open_with_layout(&copy, layout()).unwrap();
    let (p1, seq1) = with_writer(&w, |w| w.head_region());
    assert!(seq1 > seq0 && p1 != p0);
    let prev = header_at(&copy, p1).unwrap().prev.unwrap();
    assert_eq!(
        (prev.seq, prev.end, prev.abandoned),
        (seq0, commit_end, true)
    );
    w.insert_wal_rows(id, &[row(5, 1024)]).unwrap();
    drop(w);
    check(&copy, id, &[1, 2, 3, 4, 5]);
}

/// §R6.4 step 1 and the §R12 row "region change: header synced, `Index`
/// not": a writer open completes the change at another position, holds
/// the in-progress position, and frees it once the change completes.
#[test]
fn a_writer_open_completes_a_change_in_progress_elsewhere() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, faults, id) = faulty(&path, 3);
    with_writer(&db, |w| w.force_region_change());
    // The `Index`'s write fails: its header is synced, nothing follows.
    fail_in(&faults, 3);
    assert!(db.insert_wal_rows(id, &[row(4, 1024)]).is_err());
    let in_progress = vector(&path).newest_head().copied().unwrap();
    let copy = path.with_extension("killed");
    killed_copy(&path, &copy);
    drop(db);
    // A reader takes the base to `prev_end`.
    check(&copy, id, &[1, 2, 3]);
    let mut w = ArchiveMut::open_with_layout(&copy, layout()).unwrap();
    let (p, seq) = with_writer(&w, |w| w.head_region());
    assert_ne!(
        p, in_progress.position,
        "completed over the in-progress header"
    );
    assert!(seq > in_progress.seq);
    assert_eq!(
        header_at(&copy, p).unwrap().prev.unwrap(),
        in_progress.prev.unwrap(),
        "the in-progress header's prev_*"
    );
    let t = header_at(&copy, in_progress.position).unwrap();
    assert_eq!(t.role, Role::Tombstone, "the in-progress position is freed");
    w.insert_wal_rows(id, &[row(5, 1024)]).unwrap();
    drop(w);
    check(&copy, id, &[1, 2, 3, 5]);
}

/// The §R12 row "region change: the `Index` fails its sync, after the
/// header's sync returned": when its bytes persist and check, the change
/// completed, and a writer open takes the new region as the base.
#[test]
fn a_change_index_whose_sync_failed_and_whose_bytes_persist_is_the_base() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, faults, id) = faulty(&path, 3);
    with_writer(&db, |w| w.force_region_change());
    fail_in(&faults, 4);
    assert!(db.insert_wal_rows(id, &[row(4, 1024)]).is_err());
    let attempt = vector(&path).newest_head().copied().unwrap();
    let copy = path.with_extension("killed");
    killed_copy(&path, &copy);
    drop(db);
    check(&copy, id, &[1, 2, 3]);
    let w = ArchiveMut::open_with_layout(&copy, layout()).unwrap();
    let (p, seq) = with_writer(&w, |w| w.head_region());
    // The unclean end makes a change of its own, from the attempt's region.
    assert!(seq > attempt.seq);
    assert_eq!(header_at(&copy, p).unwrap().prev.unwrap().seq, attempt.seq);
    drop(w);
    check(&copy, id, &[1, 2, 3]);
}

/// §R7.5: the zeros ahead of the log are written inside the head region,
/// [`ZEROS_AHEAD`] at a time, and never past it.
#[test]
fn zeros_ahead_stay_inside_the_head_region() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(
        &path,
        Layout::Regions {
            region_bytes: 32 << 20,
        },
    )
    .unwrap();
    // A new file holds region 0 whole, and a reader opens it.
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        region::FIRST_REGION + (32 << 20)
    );
    assert!(Archive::open(&path)
        .unwrap()
        .read_sources()
        .unwrap()
        .is_empty());
    let id = db.insert_source(&meta("a")).unwrap();
    let start = region::FIRST_REGION + HEADER_BLOCK;
    let z0 = with_writer(&db, |w| w.zeros_to());
    assert!(z0 <= start + (8 << 20) + 4096);
    for ts in 1..=100 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
        let (z, end) = with_writer(&db, |w| (w.zeros_to(), w.end_file_for_test()));
        assert!(z >= end, "zeros reach the log's end");
        assert!(z <= region::FIRST_REGION + (32 << 20), "inside the region");
    }
    let len = std::fs::metadata(&path).unwrap().len();
    assert_eq!(
        len,
        region::FIRST_REGION + (32 << 20),
        "no growth past the region"
    );
}

/// A writer whose regions 0 to `n - 1` hold nothing live: one source, then
/// `n - 1` region changes, the head at position `n - 1`.
fn empty_regions(path: &Path, n: u32) -> (ArchiveMut, Faults, i64) {
    let faults = Faults::none();
    let mut db = ArchiveMut::create_with_layout_faults(path, layout(), faults.clone()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    for _ in 1..n {
        with_writer(&db, |w| w.force_region_change());
        db.settle_for_test().unwrap();
    }
    assert_eq!(with_writer(&db, |w| w.head_region()).0, n - 1);
    (db, faults, id)
}

/// §R6.3 step 1: a first header takes the free region with the lowest
/// position, not the growth position.
#[test]
fn a_first_header_takes_the_lowest_free_region() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, _faults, id) = empty_regions(&path, 3);
    with_writer(&db, |w| w.free_for_test(&[0, 1]));
    with_writer(&db, |w| w.force_region_change());
    db.insert_wal_rows(id, &[row(1, 1024)]).unwrap();
    assert_eq!(with_writer(&db, |w| w.head_region()).0, 0);
    let len = std::fs::metadata(&path).unwrap().len();
    assert_eq!(len, region::FIRST_REGION + 3 * S, "no growth");
    drop(db);
    check(&path, id, &[1]);
}

/// §R6.3, a header retry: the lowest free position whose header block is
/// a tombstone or does not check. A free region whose old header checks
/// may be a held header a later sync made durable, and is skipped.
#[test]
fn a_header_retry_skips_a_free_region_whose_header_checks() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, faults, id) = empty_regions(&path, 4);
    // Position 0 free with a tombstone; 1 free with its old head header.
    with_writer(&db, |w| w.free_for_test(&[0]));
    with_writer(&db, |w| w.mark_free_unpunched_for_test(1));
    assert!(header_at(&path, 1).is_some_and(|h| h.role == Role::Head));
    with_writer(&db, |w| w.force_region_change());
    // The first header goes to 0, the lowest free; its write fails.
    fail_in(&faults, 1);
    assert!(db.insert_wal_rows(id, &[row(1, 1024)]).is_err());
    assert_eq!(with_writer(&db, |w| w.held_positions()), vec![0]);
    db.insert_wal_rows(id, &[row(2, 1024)]).unwrap();
    let p = with_writer(&db, |w| w.head_region()).0;
    assert_eq!(p, 4, "the retry skipped position 1, whose header checks");
    drop(db);
    check(&path, id, &[2]);
}

/// §R6.3 and §R7.6: under `ENOSPC` a first header prefers an unpunched
/// free region, which needs no allocation.
#[test]
fn under_enospc_a_first_header_prefers_an_unpunched_region() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, _faults, id) = empty_regions(&path, 3);
    with_writer(&db, |w| w.free_for_test(&[0]));
    with_writer(&db, |w| w.mark_free_unpunched_for_test(1));
    assert_eq!(
        with_writer(&db, |w| w.free_positions_known()),
        vec![(0, true), (1, false)]
    );
    with_writer(&db, |w| {
        w.set_enospc();
        w.force_region_change();
    });
    db.insert_wal_rows(id, &[row(1, 1024)]).unwrap();
    assert_eq!(with_writer(&db, |w| w.head_region()).0, 1);
    drop(db);
    check(&path, id, &[1]);
}
