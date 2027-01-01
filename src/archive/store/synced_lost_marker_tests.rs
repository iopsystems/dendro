//! A synced read of a region file whose last commit has no marker after
//! it, and in which the marker before that commit was lost
//! (FORMAT-v6-regions §R2.4, §R8.1): the synced view leaves out the last
//! commit, and its log, cut at that commit's start, ends at the commit
//! before the lost marker.

use super::*;
use crate::archive::v6::fault::Faults;
use crate::archive::v6::region::{region_start, HEADER_BLOCK};
use crate::archive::{Depth, Layout, SourceMeta};

const S: u64 = 4 << 20;

fn create(path: &std::path::Path) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create_with_layout_faults(
        path,
        Layout::Regions { region_bytes: S },
        Faults::none(),
    )
    .unwrap();
    let meta = SourceMeta {
        labels: Default::default(),
        metadata: Default::default(),
        clock_anchor_wall_ns: 0,
    };
    let id = db.insert_source(&meta).unwrap();
    (db, id)
}

/// Commit segment `q` of stream "s".
fn insert(db: &mut ArchiveMut, id: i64, q: u64) {
    let m = crate::archive::SegmentMeta {
        rows: 1,
        first_ts: q as i64 * 10,
        last_ts: q as i64 * 10 + 5,
    };
    db.insert_segment(id, "s", q, &m, b"data").unwrap();
}

/// [`insert`] in a region file; returns the file offset where the log
/// ends after it, its marker included.
fn seg(db: &mut ArchiveMut, id: i64, q: u64) -> u64 {
    insert(db, id, q);
    db.with_log_writer(|w| w.end_file_for_test())
}

/// Zero the 64-byte marker that ends at each of `ends`.
fn lose_markers(bytes: &mut [u8], ends: &[u64]) {
    for &end in ends {
        bytes[end as usize - 64..end as usize].fill(0);
    }
}

fn only_lost_markers(r: &Archive) {
    let found = r.verify(Depth::Full).unwrap().problems;
    assert!(!found.is_empty());
    assert!(
        found
            .iter()
            .all(|p| matches!(p, crate::archive::Problem::LostSyncMarker { .. })),
        "{found:?}"
    );
}

fn cleanings(db: &ArchiveMut) -> u64 {
    db.space_stats().unwrap().regions.unwrap().cleanings
}

fn synced_has(r: &Archive, id: i64, q: u64) -> bool {
    r.read_synced(|db| Ok(db.read_segment_bytes(id, "s", q)?.is_some()))
        .unwrap()
}

#[test]
fn a_synced_read_of_an_unmarked_commit_after_a_lost_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    let last = seg(&mut db, id, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first, last]);
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &bytes).unwrap();
    let r = Archive::open(&copy).unwrap();
    assert!(r.read_segment_bytes(id, "s", 2).unwrap().is_some());
    only_lost_markers(&r);
    let r = Archive::open(&copy).unwrap();
    assert!(!synced_has(&r, id, 2), "the last commit has no marker");
    assert!(synced_has(&r, id, 1), "a record after it shows it synced");
}

/// A synced view built before the power loss, whose last record was the
/// marker now lost, opens again at its refresh and reaches the same state.
#[test]
fn a_synced_refresh_reaches_an_unmarked_commit_after_a_lost_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    let before = std::fs::read(&path).unwrap();
    let last = seg(&mut db, id, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first, last]);
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &before).unwrap();
    let r = Archive::open(&copy).unwrap();
    assert!(synced_has(&r, id, 1));
    // In place, as a power loss leaves the file a reader holds.
    std::fs::write(&copy, &bytes).unwrap();
    assert!(synced_has(&r, id, 1));
    assert!(!synced_has(&r, id, 2), "the last commit has no marker");
}

/// The publisher opens through a synced view.
#[test]
fn a_publisher_opens_on_an_unmarked_commit_after_a_lost_marker() {
    use crate::replicate::{ArchivePublisher, Frame};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    let last = seg(&mut db, id, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first, last]);
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &bytes).unwrap();
    let r = Archive::open(&copy).unwrap();
    let (_, opening) = ArchivePublisher::catching_up(&r, i64::MIN).unwrap();
    assert!(opening.iter().any(|f| matches!(f, Frame::Handshake { .. })));
}

/// A lost marker in one head region, a region change, and an unmarked last
/// commit in the next: the cut log is the new region's, which ends at the
/// cut.
#[test]
fn a_synced_read_across_a_region_change_after_a_lost_marker() {
    // A cleaning at the region change would commit after segment 3, and
    // the lost marker would then not be the last commit's.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    seg(&mut db, id, 2);
    let before = db.with_log_writer(|w| w.head_region());
    db.with_log_writer(|w| w.force_region_change());
    let last = seg(&mut db, id, 3);
    assert_eq!(cleanings(&db), 0);
    assert_ne!(db.with_log_writer(|w| w.head_region()), before);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first, last]);
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &bytes).unwrap();
    let r = Archive::open(&copy).unwrap();
    assert!(r.read_segment_bytes(id, "s", 3).unwrap().is_some());
    only_lost_markers(&r);
    let r = Archive::open(&copy).unwrap();
    assert!(!synced_has(&r, id, 3), "the last commit has no marker");
    assert!(synced_has(&r, id, 2), "its prev_end shows it synced");
}

/// A lost marker, then a commit and a region change whose new region's
/// `Index` never reached the disk: the base region is read to the
/// `prev_end` after the lost marker, exactly.
#[test]
fn a_synced_read_to_a_prev_end_after_a_lost_marker() {
    // A cleaning at the region change would commit after segment 3, and
    // the lost marker would then not be the last commit's.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    seg(&mut db, id, 2);
    db.with_log_writer(|w| w.force_region_change());
    let last = seg(&mut db, id, 3);
    assert_eq!(cleanings(&db), 0);
    let (position, _) = db.with_log_writer(|w| w.head_region());
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first]);
    let index = region_start(position, S) + HEADER_BLOCK;
    bytes[index as usize..last as usize].fill(0);
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &bytes).unwrap();
    let r = Archive::open(&copy).unwrap();
    assert!(r.read_segment_bytes(id, "s", 2).unwrap().is_some());
    assert!(r.read_segment_bytes(id, "s", 3).unwrap().is_none());
    let r = Archive::open(&copy).unwrap();
    assert!(synced_has(&r, id, 2), "its prev_end shows it synced");
}

/// The linear layout's counterpart: its cut open reads the file cut at the
/// last commit's start and takes the log wherever it ends.
#[test]
fn a_synced_read_of_a_linear_file_with_an_unmarked_commit_after_a_lost_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db =
        ArchiveMut::create_with_layout_faults(&path, Layout::Linear, Faults::none()).unwrap();
    let meta = SourceMeta {
        labels: Default::default(),
        metadata: Default::default(),
        clock_anchor_wall_ns: 0,
    };
    let id = db.insert_source(&meta).unwrap();
    let linear_seg = |db: &mut ArchiveMut, q: u64| {
        insert(db, id, q);
        db.with_log_writer(|w| w.end())
    };
    linear_seg(&mut db, 0);
    let first = linear_seg(&mut db, 1);
    let last = linear_seg(&mut db, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first, last]);
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &bytes).unwrap();
    let r = Archive::open(&copy).unwrap();
    assert!(r.read_segment_bytes(id, "s", 2).unwrap().is_some());
    only_lost_markers(&r);
    let r = Archive::open(&copy).unwrap();
    assert!(!synced_has(&r, id, 2), "the last commit has no marker");
    assert!(synced_has(&r, id, 1), "a record after it shows it synced");
}

/// A cut log that ends one marker before the cut is damage when the record
/// at the cut does not show a lost marker there: here it does not check.
#[test]
fn a_cut_log_short_of_the_cut_without_a_lost_marker_is_corrupt() {
    use crate::archive::v6::log::{self, Counts};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    let last = seg(&mut db, id, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[first, last]);
    let opened = log::open(&bytes[..], "t").unwrap();
    let record_len = u64::from_le_bytes(opened.last_tail[..8].try_into().unwrap());
    let cap = region::open::Cap {
        at: opened.end - record_len,
        region: opened.regions.as_ref().unwrap().base,
    };
    let header = log::read_header(&bytes[..], "t").unwrap().1;
    let capped = |bytes: &[u8]| {
        region::open::open_capped(
            bytes,
            "t",
            &header,
            &mut Counts::default(),
            Some(&cap),
            &Default::default(),
        )
    };
    assert_eq!(capped(&bytes).unwrap().end, cap.at - log::MARKER_LEN);
    // The left-out commit's meta, just after its head, no longer checks.
    bytes[first as usize + 40] ^= 1;
    let got = capped(&bytes);
    assert!(
        matches!(&got, Err(Error::Corrupt { detail, .. }) if detail.contains("cut at")),
        "{got:?}"
    );
}

/// Every marker lost, and one byte of the blob of the commit before the
/// left-out one damaged: the cut log ends at the first commit, two commits
/// before the cut, where the record 64 bytes on frames and is numbered two
/// more. That is not the lost marker just before the cut, and the synced
/// read reports the damage rather than dropping the damaged commit.
#[test]
fn a_damaged_commit_before_the_cut_is_not_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    let e0 = seg(&mut db, id, 0);
    let e1 = seg(&mut db, id, 1);
    let e2 = seg(&mut db, id, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    lose_markers(&mut bytes, &[e0, e1, e2]);
    let blob = bytes[e0 as usize..e1 as usize]
        .windows(4)
        .rposition(|w| w == b"data")
        .unwrap();
    bytes[e0 as usize + blob] ^= 1;
    let copy = dir.path().join("b.dendro");
    std::fs::write(&copy, &bytes).unwrap();
    let r = Archive::open(&copy).unwrap();
    let got = r.read_synced(|db| Ok(db.read_segment_bytes(id, "s", 0)?.is_some()));
    assert!(
        matches!(&got, Err(Error::Corrupt { detail, .. }) if detail.contains("cut at")),
        "{got:?}"
    );
}

/// A base region read to the `prev_end` of a region change in progress,
/// whose last commit is damaged, with the marker before that commit lost
/// or not: the log ends before the `prev_end`, which is damage. With the
/// marker lost and the commit's blob damaged, the log ends one marker
/// before the commit, as a cut log after a lost marker does; a `prev_end`
/// allows no such end.
#[test]
fn a_damaged_commit_before_a_prev_end_is_corrupt() {
    let mut wrong = vec![];
    for (lost, in_blob) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dendro");
        let (mut db, id) = create(&path);
        seg(&mut db, id, 0);
        let e1 = seg(&mut db, id, 1);
        let e2 = seg(&mut db, id, 2);
        db.with_log_writer(|w| w.force_region_change());
        let last = seg(&mut db, id, 3);
        let (position, _) = db.with_log_writer(|w| w.head_region());
        let mut bytes = std::fs::read(&path).unwrap();
        let index = region_start(position, S) + HEADER_BLOCK;
        bytes[index as usize..last as usize].fill(0);
        if lost {
            lose_markers(&mut bytes, &[e1]);
        }
        // Segment 2's commit starts at `e1`; its marker ends at `e2`.
        if in_blob {
            let blob = bytes[e1 as usize..e2 as usize]
                .windows(4)
                .rposition(|w| w == b"data")
                .unwrap();
            bytes[e1 as usize + blob] ^= 1;
        } else {
            bytes[e1 as usize + 40] ^= 1;
        }
        let copy = dir.path().join("b.dendro");
        std::fs::write(&copy, &bytes).unwrap();
        let got = Archive::open(&copy).map(|_| ());
        if !matches!(&got, Err(Error::Corrupt { detail, .. }) if detail.contains("prev_end")) {
            wrong.push(format!("lost {lost}, in blob {in_blob}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A view whose last record is a marker, held while a commit is written
/// after it and the marker is then lost: `verify` of the held view reports
/// the lost marker, at the offset a fresh open reports it, and nothing
/// else.
#[test]
fn verify_of_a_held_view_reports_its_last_marker_lost() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    let lost = vec![crate::archive::Problem::LostSyncMarker { offset: first - 64 }];
    let r = Archive::open(&path).unwrap();
    r.read_snapshot(|r| {
        seg(&mut db, id, 2);
        assert!(r.verify(Depth::Full)?.problems.is_empty());
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.write_all_at(&[0u8; 64], first - 64).unwrap();
        for depth in [Depth::Quick, Depth::Full] {
            assert_eq!(r.verify(depth)?.problems, lost, "{depth:?}");
        }
        Ok(())
    })
    .unwrap();
    let fresh = Archive::open(&path).unwrap();
    assert_eq!(fresh.verify(Depth::Full).unwrap().problems, lost);
}

/// A view whose last record is a marker, held while an `Index` is written
/// after it in the same region and the marker is then lost. The `Index`
/// frames 64 bytes after the commit before the marker, but it names
/// itself, not that commit's `Index`, so the gap is not a lost marker
/// (§2.4), and `verify` of the held view reports the log short of its end.
#[test]
fn a_record_at_the_cut_that_is_not_after_a_lost_marker_is_corrupt() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    let before = db.with_log_writer(|w| w.head_region());
    assert_eq!(db.with_log_writer(|w| w.end_file_for_test()), first);
    let r = Archive::open(&path).unwrap();
    r.read_snapshot(|r| {
        db.with_log_writer(|w| w.write_index()).unwrap();
        assert_eq!(db.with_log_writer(|w| w.head_region()), before);
        assert!(db.with_log_writer(|w| w.end_file_for_test()) > first);
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.write_all_at(&[0u8; 64], first - 64).unwrap();
        for depth in [Depth::Quick, Depth::Full] {
            let found = r.verify(depth)?.problems;
            assert!(
                found.iter().any(|p| matches!(
                    p,
                    crate::archive::Problem::Corrupt(m) if m.contains("cut at")
                )),
                "{depth:?}: {found:?}"
            );
        }
        Ok(())
    })
    .unwrap();
}
