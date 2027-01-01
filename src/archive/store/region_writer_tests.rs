//! The writer of region files (FORMAT-v6-regions §R6, §R7.1): directed
//! tests through `ArchiveMut` with the regions layout option. Each test
//! that checks a rule names it; the table of mutations each was seen to
//! fail under is in the step 4 section of
//! `docs/journal/2026-12-17-regions-in-one-file.md`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::v6::region::{self, Role, Slot, Vector, HEADER_BLOCK};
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
    // Kept for the tests' own frees, as a writer open would find them.
    with_writer(&db, |w| w.set_free_heads_for_test(false));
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

/// No `Index` parts for writers this thread makes, until dropped: T too
/// large for any part, as the writer was before it wrote parts.
struct NoParts;

impl Drop for NoParts {
    fn drop(&mut self) {
        crate::archive::v6::writer::regions::set_part_limits(None);
    }
}

fn no_parts() -> NoParts {
    crate::archive::v6::writer::regions::set_part_limits(Some((u64::MAX / 2, 1 << 20)));
    NoParts
}

fn big_meta(n: &str, bytes: usize) -> SourceMeta {
    let mut m = meta(n);
    m.metadata.insert("pad".into(), "x".repeat(bytes));
    m
}

/// §R6.2: a commit that fits an empty region less the last `Index`, but
/// not the region a change opens with a larger `Index`, is refused after
/// that change and is not written, and a retry does not change region
/// again. With no parts, so that the metadata stays inline.
#[test]
fn a_commit_that_does_not_fit_after_the_change_index_is_refused() {
    let _n = no_parts();
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    db.insert_source(&big_meta("b", 1 << 20)).unwrap();
    let big = row(1, 3584 << 10);
    let e = db
        .insert_wal_rows(id, std::slice::from_ref(&big))
        .unwrap_err();
    assert!(e.to_string().contains("does not fit"), "{e}");
    let head = with_writer(&db, |w| w.head_region());
    let len = std::fs::metadata(&path).unwrap().len();
    // The retry is refused at once, in the same region.
    let e = db.insert_wal_rows(id, &[big]).unwrap_err();
    assert!(e.to_string().contains("does not fit"), "{e}");
    assert_eq!(with_writer(&db, |w| w.head_region()), head);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    let (p, _) = head;
    let end = with_writer(&db, |w| w.end_file_for_test());
    assert!(end <= region::FIRST_REGION + u64::from(p + 1) * S);
    check(&path, id, &[]);
    for ts in 2..=40 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
    }
    let want: Vec<i64> = (2..=40).collect();
    check(&path, id, &want);
    drop(db);
    check(&path, id, &want);
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    db.insert_wal_rows(id, &[row(41, 1024)]).unwrap();
    drop(db);
    let want: Vec<i64> = (2..=41).collect();
    check(&path, id, &want);
}

/// §R6.2 after a writer open that continues after `Closed`: the open
/// measures the newest `Index`, so a commit that fits an empty region but
/// not an empty region less that `Index` is refused before anything is
/// written, as it is in the writer that created the file. With no parts,
/// so that the metadata stays inline.
#[test]
fn after_a_writer_open_a_commit_that_does_not_fit_with_the_index_writes_nothing() {
    let _n = no_parts();
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    db.insert_source(&big_meta("b", 1 << 20)).unwrap();
    drop(db);
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    let len = std::fs::metadata(&path).unwrap().len();
    let v = vector(&path);
    let head = with_writer(&db, |w| w.head_region());
    // Fits `S - HEADER_BLOCK`, not `S - HEADER_BLOCK - 1 MiB`.
    let e = db.insert_wal_rows(id, &[row(1, 3584 << 10)]).unwrap_err();
    assert!(e.to_string().contains("does not fit"), "{e}");
    assert!(!e.to_string().contains("Index of 0 bytes"), "{e}");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    assert_eq!(vector(&path), v);
    assert_eq!(with_writer(&db, |w| w.head_region()), head);
    db.insert_wal_rows(id, &[row(2, 1024)]).unwrap();
    drop(db);
    check(&path, id, &[2]);
}

/// §R6.3 with no `Index` parts (T too large for any), standing for an
/// `Index` whose sections that do not move (§R3.1) outgrow a region: once
/// the catalog's `Index` does not fit an empty region, a region change is
/// refused before its header is written, on every attempt, and the file
/// stays readable. Every operation adds less to the `Index` than its
/// record adds to the log, so the catalog is grown to within a small
/// commit of a region, and region changes, each adding an entry to the
/// `Regions` section, take it past.
#[test]
fn an_index_that_does_not_fit_an_empty_region_consumes_no_region() {
    let _n = no_parts();
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    // Every left region is kept, so that each change adds an entry to the
    // `Regions` section.
    with_writer(&db, |w| w.set_free_heads_for_test(false));
    let id = db.insert_source(&meta("a")).unwrap();
    let mut size = 900usize << 10;
    let mut n = 0;
    loop {
        n += 1;
        assert!(n < 2000, "the catalog never filled a region");
        match db.insert_source(&big_meta(&format!("s{n}"), size)) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("does not fit") && size > 1 => size /= 2,
            Err(e) if e.to_string().contains("does not fit") => break,
            Err(e) => panic!("{e}"),
        }
    }
    let mut changes = 0;
    let index_err = loop {
        changes += 1;
        assert!(changes < 200, "the Index never outgrew a region");
        with_writer(&db, |w| w.force_region_change());
        match db.settle_for_test() {
            Ok(()) => {}
            Err(e) if e.to_string().contains("Index of") => break e,
            Err(e) => panic!("{e}"),
        }
    };
    assert!(
        index_err.to_string().contains("does not fit"),
        "{index_err}"
    );
    let head = with_writer(&db, |w| w.head_region());
    let len = std::fs::metadata(&path).unwrap().len();
    let end = with_writer(&db, |w| w.end_file_for_test());
    assert!(end <= region::FIRST_REGION + u64::from(head.0 + 1) * S);
    for k in 0..3 {
        let e = db.insert_source(&meta(&format!("t{k}"))).unwrap_err();
        assert!(e.to_string().contains("does not fit"), "{e}");
        assert_eq!(with_writer(&db, |w| w.head_region()), head);
        assert!(with_writer(&db, |w| w.held_positions()).is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    }
    let sources = Archive::open(&path).unwrap().read_sources().unwrap().len();
    check(&path, id, &[]);
    // Close cannot write its `Index`; the file stays as it was.
    drop(db);
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_sources().unwrap().len(), sources);
    drop(db);
    check(&path, id, &[]);
    // A writer open returns a writer whose commits are refused the same way.
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    let e = db.insert_source(&meta("u")).unwrap_err();
    assert!(e.to_string().contains("does not fit"), "{e}");
    drop(db);
    check(&path, id, &[]);
}

/// §R7.1: counters kept by commit equal a rebuild with a commit holding
/// rows of two streams, and after a writer open retires one of them.
#[test]
fn a_record_pinned_twice_keeps_both_pins_after_a_reopen() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    let two = |ts| {
        let mut b = row(ts, 1024);
        b.stream = "v".into();
        [row(ts, 1024), b]
    };
    db.insert_wal_rows(id, &two(1)).unwrap();
    with_writer(&db, |w| {
        assert_eq!(*w.region_live(), w.region_live_rebuilt())
    });
    drop(db);
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    with_writer(&db, |w| {
        assert_eq!(*w.region_live(), w.region_live_rebuilt())
    });
    let before = db.space_stats().unwrap().regions.unwrap().live_bytes;
    db.discard_live_rows(id, &|s: &str| s == STREAM).unwrap();
    with_writer(&db, |w| {
        assert_eq!(*w.region_live(), w.region_live_rebuilt())
    });
    let after = db.space_stats().unwrap().regions.unwrap().live_bytes;
    assert_eq!(after, before, "the record still holds a row of stream v");
}

/// A rebase writes the linear layout; a region writer refuses it.
#[test]
fn a_region_writer_refuses_a_rebase() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    db.insert_wal_rows(id, &[row(1, 1024)]).unwrap();
    assert!(matches!(db.rebase(), Err(Error::UnsupportedFeature { .. })));
    drop(db);
    drop(ArchiveMut::open_with_layout(&path, layout()).unwrap());
    check(&path, id, &[1]);
}

/// §R7.7: `log_bytes` on a region file is the file offset where the head
/// region's log ends, and `block_size` is the filesystem's.
#[test]
fn space_stats_of_a_region_file_report_file_quantities() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    for ts in 1..=100 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
    }
    let st = db.space_stats().unwrap();
    let end = with_writer(&db, |w| w.end_file_for_test());
    assert_eq!(st.log_bytes, end);
    assert!(st.log_bytes <= st.apparent_bytes);
    assert!(st.block_size > 0);
}

/// §R6.4: close after a failed sync changes region before it writes
/// `Closed`; nothing more is written in the left region.
#[test]
fn close_with_a_change_owed_writes_nothing_in_the_left_region() {
    let (_d, path) = tmp("a.dendro");
    let faults = Faults::none();
    let mut db = ArchiveMut::create_with_layout_faults(&path, layout(), faults.clone()).unwrap();
    // The left region holds nothing live; kept, so that its bytes can be
    // compared after the close.
    with_writer(&db, |w| w.set_free_heads_for_test(false));
    let (p0, _) = with_writer(&db, |w| w.head_region());
    let failed_at = with_writer(&db, |w| w.end_file_for_test());
    // The first commit's write, then its sync.
    fail_in(&faults, 2);
    assert!(db.insert_source(&meta("a")).is_err());
    let before = std::fs::read(&path).unwrap();
    drop(db);
    let after = std::fs::read(&path).unwrap();
    let region_end = (region::FIRST_REGION + S) as usize;
    let at = failed_at as usize;
    assert_eq!(
        after[at..region_end],
        before[at..region_end],
        "close wrote in region {p0}"
    );
    let db = Archive::open(&path).unwrap();
    assert!(db.read_sources().unwrap().is_empty());
}

/// §R3: the `Regions` section's `end` of a head region that is not the
/// newest is its successor's `prev_end`, at a change and after an open.
#[test]
fn the_regions_section_records_where_each_left_region_ends() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    for ts in 1..=200 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
    }
    let ends = |path: &Path| {
        let v = vector(path);
        let prev_end: BTreeMap<u64, u64> = v
            .headers()
            .filter_map(|h| h.prev)
            .filter(|p| p.seq != 0)
            .map(|p| (p.seq, p.end))
            .collect();
        (v.newest_head().unwrap().seq, prev_end)
    };
    let check_section = |db: &ArchiveMut| {
        let (head, prev_end) = ends(&path);
        let section = with_writer(db, |w| w.newest_regions_section_for_test());
        assert!(section.regions.len() > 1);
        for e in &section.regions {
            if e.seq == head {
                assert_eq!(e.end, 0);
            } else if let Some(&pe) = prev_end.get(&e.seq) {
                assert_eq!(e.end, pe, "region seq {}", e.seq);
            }
        }
    };
    check_section(&db);
    drop(db);
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    // Changes made after the open.
    for ts in 201..=400 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
    }
    check_section(&db);
}

/// §R7.5 at a region size where "the rest of the region" binds: the zeros
/// ahead never pass the head region's end.
#[test]
fn zeros_ahead_stop_at_the_end_of_a_small_head_region() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    for ts in 1..=200 {
        db.insert_wal_rows(id, &[row(ts, 64 << 10)]).unwrap();
        let (p, _) = with_writer(&db, |w| w.head_region());
        let head_end = region::FIRST_REGION + u64::from(p + 1) * S;
        let (z, end) = with_writer(&db, |w| (w.zeros_to(), w.end_file_for_test()));
        assert!(z >= end, "zeros reach the log's end");
        assert!(
            z <= head_end,
            "zeros at {z} past the head region's end {head_end}"
        );
        // No region is freed here, so the head is the highest position.
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(len, head_end, "the file grew past the head region");
    }
}

/// §R7.5 at a region change: zeros that fail to be written are not taken
/// as written, and the first commit that needs them writes them.
#[test]
fn zeros_that_fail_at_a_change_are_written_by_the_next_commit() {
    let (_d, path) = tmp("a.dendro");
    let (mut db, faults, id) = faulty(&path, 3);
    with_writer(&db, |w| w.force_region_change());
    faults.set_fail_allocate(true);
    db.settle_for_test().unwrap();
    let (z, end) = with_writer(&db, |w| (w.zeros_to(), w.end_file_for_test()));
    assert_eq!(z, end, "no zeros were written after the change's Index");
    faults.set_fail_allocate(false);
    db.insert_wal_rows(id, &[row(4, 1024)]).unwrap();
    let (z, end) = with_writer(&db, |w| (w.zeros_to(), w.end_file_for_test()));
    assert!(z > end, "the commit wrote the zeros ahead");
    drop(db);
    check(&path, id, &[1, 2, 3, 4]);
}

/// The refusals of a layout say what to do, not that a newer dendro reads
/// the file.
#[test]
fn layout_refusals_name_the_layout_to_open_with() {
    let (_d, path) = tmp("a.dendro");
    drop(ArchiveMut::create_with_layout(&path, layout()).unwrap());
    let e = ArchiveMut::open(&path).unwrap_err().to_string();
    assert!(e.contains("Layout::Regions") && !e.contains("newer"), "{e}");
    let (_d2, lin) = tmp("b.dendro");
    drop(ArchiveMut::create(&lin).unwrap());
    let e = ArchiveMut::open_with_layout(&lin, layout())
        .unwrap_err()
        .to_string();
    assert!(e.contains("Layout::Linear") && !e.contains("newer"), "{e}");
    let path_text = path.display().to_string();
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    let e = db
        .insert_wal_rows(id, &[row(1, 5 << 20)])
        .unwrap_err()
        .to_string();
    assert!(e.contains("does not fit"), "{e}");
    assert!(e.matches(&path_text).count() <= 1, "{e}");
}

/// §R2.4 and §R6.4 step 3: a lost marker followed by an empty commit. A
/// reader steps over the marker; a writer open does too, and changes
/// region from the commit before it.
#[test]
fn a_writer_open_steps_over_a_lost_marker_before_an_empty_commit() {
    let (_d, path) = tmp("a.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    let id = db.insert_source(&meta("a")).unwrap();
    db.insert_wal_rows(id, &[row(1, 1024)]).unwrap();
    let commit_end = with_writer(&db, |w| w.synced_end_for_test());
    let marker_end = with_writer(&db, |w| w.end_file_for_test());
    assert_eq!(marker_end, commit_end + log::MARKER_LEN);
    // An empty commit after the marker. No `ArchiveMut` call writes one
    // (an empty commit is a settle there); the log layer takes it.
    with_writer(&db, |w| w.commit::<&[u8]>(&[])).unwrap();
    assert!(with_writer(&db, |w| w.end_file_for_test()) > marker_end);
    let copy = path.with_extension("killed");
    killed_copy(&path, &copy);
    drop(db);
    // The marker did not reach the disk.
    let mut bytes = std::fs::read(&copy).unwrap();
    bytes[commit_end as usize..marker_end as usize].fill(0);
    std::fs::write(&copy, &bytes).unwrap();
    // `verify` reports the lost marker; a reader reads past it.
    assert_eq!(rows_of(&Archive::open(&copy).unwrap(), id), [1]);
    let (p0, seq0) = {
        let v = vector(&copy);
        let h = v.newest_head().copied().unwrap();
        (h.position, h.seq)
    };
    let mut w = ArchiveMut::open_with_layout(&copy, layout()).unwrap();
    let (p1, seq1) = with_writer(&w, |w| w.head_region());
    assert!(seq1 > seq0 && p1 != p0);
    let prev = header_at(&copy, p1).unwrap().prev.unwrap();
    assert_eq!((prev.seq, prev.end), (seq0, commit_end));
    w.insert_wal_rows(id, &[row(2, 1024)]).unwrap();
    drop(w);
    check(&copy, id, &[1, 2]);
}

/// §R6.4 step 2 writes again the bytes the open checked. When the tail
/// reads differently by then (a page evicted after a failed writeback
/// reads as the disk holds it), the open fails and writes nothing; a
/// later open reads the log the disk holds.
#[test]
fn a_writer_open_does_not_write_back_a_tail_that_changed_since_it_was_checked() {
    use crate::archive::v6::writer::regions::BEFORE_REWRITE;
    let (_d, path) = tmp("a.dendro");
    let (db, _faults, id) = faulty(&path, 4);
    let commit_end = with_writer(&db, |w| w.synced_end_for_test());
    let log_end = with_writer(&db, |w| w.end_file_for_test()) as usize;
    let copy = path.with_extension("killed");
    killed_copy(&path, &copy);
    drop(db);
    // The last commit's last page and the marker after it, as zeros.
    let at = commit_end as usize - 100;
    BEFORE_REWRITE.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |p: &Path| {
            let mut bytes = std::fs::read(p).unwrap();
            bytes[at..log_end].fill(0);
            std::fs::write(p, &bytes).unwrap();
        }))
    });
    let opened = ArchiveMut::open_with_layout(&copy, layout());
    BEFORE_REWRITE.with(|h| *h.borrow_mut() = None);
    let e = opened.expect_err("the open fails");
    assert!(e.to_string().contains("reads differently"), "{e}");
    let after = std::fs::read(&copy).unwrap();
    assert!(
        after[at..log_end].iter().all(|&b| b == 0),
        "nothing written back"
    );
    // The last commit is torn on disk: a reader and a writer take the log
    // to the commit before it.
    assert_eq!(rows_of(&Archive::open(&copy).unwrap(), id), [1, 2, 3]);
    let mut w = ArchiveMut::open_with_layout(&copy, layout()).unwrap();
    w.insert_wal_rows(id, &[row(5, 1024)]).unwrap();
    drop(w);
    check(&copy, id, &[1, 2, 3, 5]);
}
