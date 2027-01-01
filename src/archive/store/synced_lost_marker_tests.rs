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
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    seg(&mut db, id, 2);
    let before = db.with_log_writer(|w| w.head_region());
    db.with_log_writer(|w| w.force_region_change());
    let last = seg(&mut db, id, 3);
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
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = create(&path);
    seg(&mut db, id, 0);
    let first = seg(&mut db, id, 1);
    seg(&mut db, id, 2);
    db.with_log_writer(|w| w.force_region_change());
    let last = seg(&mut db, id, 3);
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
