//! The operations a cleaning writes (FORMAT-v6-regions §R7.4 steps 3 and
//! 4, §R7.8) through the real region writer and readers: `MoveBlobs` of a
//! segment's data and caller index, of a segment held in an `Index` part,
//! and `CarryCallerRows` and `CarryDocument`. After each, reads give the
//! same bytes, the writer's live counters equal a rebuild, a reopen gives
//! the same catalog, and `verify(Full)` reports nothing.

use std::path::{Path, PathBuf};

use super::*;
use crate::archive::v6::catalog::Catalog;
use crate::archive::v6::fault::Faults;
use crate::archive::v6::ops::{Op, SegmentOp, MOVE_DATA, MOVE_INDEX};
use crate::archive::v6::region::{self, seq_of, Role, Slot, Vector};
use crate::archive::v6::writer::regions::set_part_limits;
use crate::archive::{CallerRow, Depth, Layout, SourceMeta};

const S: u64 = 4 << 20;

fn layout() -> Layout {
    Layout::Regions { region_bytes: S }
}

/// T and part size for a few segments per part, until dropped.
struct Limits;

impl Drop for Limits {
    fn drop(&mut self) {
        set_part_limits(None);
    }
}

fn small_parts() -> Limits {
    set_part_limits(Some((6 << 10, 1 << 10)));
    Limits
}

/// A region file with one source, one stream of segments (each with a
/// caller index), caller rows and documents, written through its
/// `LogWriter`.
pub(super) struct Rec {
    _d: tempfile::TempDir,
    pub(super) path: PathBuf,
    pub(super) db: Option<ArchiveMut>,
    pub(super) faults: Faults,
    pub(super) id: i64,
    pub(super) src: u32,
    pub(super) stream: u32,
}

pub(super) fn index_bytes(seq: u64) -> Vec<u8> {
    format!("caller index of {seq}").into_bytes()
}

pub(super) fn data_bytes(seq: u64) -> Vec<u8> {
    format!("segment {seq} {}", "d".repeat(seq as usize % 50)).into_bytes()
}

impl Rec {
    pub(super) fn new() -> Rec {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.dendro");
        let faults = Faults::none();
        let mut db =
            ArchiveMut::create_with_layout_faults(&path, layout(), faults.clone()).unwrap();
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = db.insert_source(&meta).unwrap();
        let m = crate::archive::SegmentMeta {
            rows: 1,
            first_ts: 0,
            last_ts: 5,
        };
        db.insert_segment_with_index(id, "s", 0, &m, &data_bytes(0), Some(&index_bytes(0)))
            .unwrap();
        let mut r = Rec {
            _d: dir,
            path,
            db: Some(db),
            faults,
            id,
            src: 0,
            stream: 0,
        };
        let (src, stream) = r.w(|w| {
            let (&src, s) = w.catalog().sources.iter().next().unwrap();
            (src, s.stream_id("s").unwrap())
        });
        r.src = src;
        r.stream = stream;
        r
    }

    pub(super) fn w<T>(&self, f: impl FnOnce(&mut LogWriter) -> T) -> T {
        self.db.as_ref().expect("a writer").with_log_writer(f)
    }

    pub(super) fn mutw(&mut self) -> &mut ArchiveMut {
        self.db.as_mut().expect("a writer")
    }

    /// Segments `from..to`, 20 to a commit, each with a caller index.
    pub(super) fn segments(&self, from: u64, to: u64) {
        for chunk in (from..to).collect::<Vec<_>>().chunks(20) {
            let ops: Vec<Op<Vec<u8>>> = chunk
                .iter()
                .map(|&seq| {
                    Op::Segment(SegmentOp {
                        source_id: self.src,
                        stream_id: self.stream,
                        seq,
                        rows: 1,
                        first_ts: seq as i64 * 10,
                        last_ts: seq as i64 * 10 + 5,
                        dropped_leading: 0,
                        data: data_bytes(seq),
                        index: Some(index_bytes(seq)),
                    })
                })
                .collect();
            self.w(|w| w.commit(&ops)).unwrap();
        }
    }

    pub(super) fn move_blobs(&self, blobs: &[(u64, u8)]) -> crate::error::Result<()> {
        let list: Vec<_> = blobs
            .iter()
            .map(|&(q, which)| (self.src, self.stream, q, which))
            .collect();
        self.w(|w| w.move_blobs(&list))
    }

    pub(super) fn catalog(&self) -> Catalog {
        self.w(|w| w.catalog().clone())
    }

    pub(super) fn reopen(&mut self) {
        drop(self.db.take());
        self.faults = Faults::none();
        self.db = Some(
            ArchiveMut::open_with_layout_faults(&self.path, layout(), self.faults.clone()).unwrap(),
        );
    }

    /// The writer's live counters equal a rebuild from its catalog and the
    /// records in the file (§R7.1).
    pub(super) fn live_checks(&self) {
        self.w(|w| assert_eq!(*w.region_live(), w.region_live_rebuilt()));
    }

    /// The role of the region a log address lies in, from the writer.
    pub(super) fn role_of(&self, a: u64) -> Option<Role> {
        self.w(|w| w.regions_in_use_for_test())
            .into_iter()
            .find(|u| u.1 == seq_of(a))
            .map(|u| u.2)
    }

    pub(super) fn segment(&self, seq: u64) -> crate::archive::v6::catalog::Segment {
        self.catalog().sources[&self.src].streams[&self.stream].segments[&seq].clone()
    }
}

impl Archive {
    /// `f` of the catalog of the view this handle holds, without a
    /// refresh.
    fn with_view_catalog<T>(&self, f: impl FnOnce(&Catalog) -> T) -> T {
        f(self.state.borrow().catalog())
    }
}

/// The catalog a reader opens from `path`, without the file's identity.
pub(super) fn opened(path: &Path) -> Catalog {
    let f = std::fs::File::open(path).unwrap();
    crate::archive::v6::log::open(&f, "t").unwrap().catalog
}

/// `verify(Full)` of `path` finds nothing.
pub(super) fn verified(path: &Path) {
    let db = Archive::open(path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
}

fn vector(path: &Path) -> Vector {
    let bytes = std::fs::read(path).unwrap();
    let (_, header, _) = crate::archive::v6::log::read_header(&bytes[..], "t").unwrap();
    Vector::read(&bytes[..], header.region_bytes.unwrap(), &header.file_uuid)
        .unwrap()
        .unwrap()
}

/// Every segment's data and caller index, as a reader of `db` reads them.
fn segment_bytes(db: &Archive, id: i64) -> Vec<(u64, Vec<u8>, Option<Vec<u8>>)> {
    let idx = db.read_segment_indexes(id, "s").unwrap();
    idx.into_iter()
        .map(|(q, i)| (q, db.read_segment_bytes(id, "s", q).unwrap().unwrap(), i))
        .collect()
}

/// Each segment's seq, data and caller index.
type SegmentBytes = [(u64, Vec<u8>, Option<Vec<u8>>)];

/// The checks after each operation: the writer's live counters equal a
/// rebuild; a reader of the file opens the writer's catalog, reads `want`
/// and verifies; a reopened writer has the same catalog and counters.
fn checks(r: &mut Rec, want: &SegmentBytes) {
    r.live_checks();
    let c = r.catalog();
    assert_eq!(opened(&r.path), c);
    assert_eq!(segment_bytes(&Archive::open(&r.path).unwrap(), r.id), want);
    assert_eq!(segment_bytes(&r.db.as_ref().unwrap().db, r.id), want);
    verified(&r.path);
    let copy = Archive::open_bytes(std::fs::read(&r.path).unwrap()).unwrap();
    assert_eq!(segment_bytes(&copy, r.id), want);
    let rep = copy.verify(Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "open_bytes: {:?}", rep.problems);
    drop(copy);
    r.reopen();
    assert_eq!(r.catalog(), c);
    r.live_checks();
    verified(&r.path);
    drop(r.db.take());
    assert_eq!(opened(&r.path), c);
    verified(&r.path);
    r.reopen();
}

/// §R7.8 `MoveBlobs`, `which` 0 and 1: a segment's data and its caller
/// index each move to a cold region, in one `MoveBlobs` and in two; the
/// segment's other fields stay, reads return the same bytes, and the old
/// copies stop counting.
#[test]
fn a_segments_data_and_caller_index_move_to_a_cold_region() {
    let mut r = Rec::new();
    r.segments(1, 10);
    let want = segment_bytes(&r.db.as_ref().unwrap().db, r.id);
    let before = r.segment(3);
    r.move_blobs(&[(3, MOVE_DATA), (3, MOVE_INDEX)]).unwrap();
    let after = r.segment(3);
    assert_eq!(r.role_of(after.data.offset), Some(Role::Cold));
    assert_eq!(r.role_of(after.index.unwrap().offset), Some(Role::Cold));
    assert_ne!(after.data, before.data);
    assert_eq!(
        (
            after.rows,
            after.first_ts,
            after.last_ts,
            after.dropped_leading
        ),
        (
            before.rows,
            before.first_ts,
            before.last_ts,
            before.dropped_leading
        )
    );
    assert_eq!(
        (after.data.len, after.data.crc),
        (before.data.len, before.data.crc)
    );
    checks(&mut r, &want);
    // The index alone of another segment, then its data in a later
    // commit, and a segment moved a second time.
    r.move_blobs(&[(5, MOVE_INDEX)]).unwrap();
    r.move_blobs(&[(5, MOVE_DATA), (3, MOVE_DATA)]).unwrap();
    assert_eq!(r.role_of(r.segment(5).data.offset), Some(Role::Cold));
    checks(&mut r, &want);
}

/// Blobs larger than a `Blobs` record's limit go one to a record, and
/// several records fill and close cold regions: every blob still reads.
#[test]
fn moved_blobs_fill_records_and_cold_regions() {
    crate::archive::v6::writer::regions::set_cold_cap(Some(64 << 10));
    struct Cap;
    impl Drop for Cap {
        fn drop(&mut self) {
            crate::archive::v6::writer::regions::set_cold_cap(None);
        }
    }
    let _c = Cap;
    let mut r = Rec::new();
    let big = |q: u64| vec![(q % 251) as u8; 20 << 10];
    let ops: Vec<Op<Vec<u8>>> = (1..12)
        .map(|seq| {
            Op::Segment(SegmentOp {
                source_id: r.src,
                stream_id: r.stream,
                seq,
                rows: 1,
                first_ts: seq as i64 * 10,
                last_ts: seq as i64 * 10 + 5,
                dropped_leading: 0,
                data: big(seq),
                index: None,
            })
        })
        .collect();
    r.w(|w| w.commit(&ops)).unwrap();
    let want = segment_bytes(&r.db.as_ref().unwrap().db, r.id);
    let all: Vec<(u64, u8)> = (1..12).map(|q| (q, MOVE_DATA)).collect();
    r.move_blobs(&all).unwrap();
    let colds: std::collections::BTreeSet<u64> =
        (1..12).map(|q| seq_of(r.segment(q).data.offset)).collect();
    assert!(colds.len() >= 3, "{colds:?}");
    checks(&mut r, &want);
}

/// A `MoveBlobs` whose blobs fill and close a cold region, and whose
/// commit does not fit the head region: the commit changes region first,
/// and the change's completion, which frees each cold region nothing
/// keeps, keeps the closed one, whose blobs the commit is still to name
/// (§R7.2).
#[test]
fn a_move_whose_commit_changes_region_keeps_the_cold_regions_it_names() {
    crate::archive::v6::writer::regions::set_cold_cap(Some(64 << 10));
    struct Cap;
    impl Drop for Cap {
        fn drop(&mut self) {
            crate::archive::v6::writer::regions::set_cold_cap(None);
        }
    }
    let _c = Cap;
    let segment = |r: &Rec, seq: u64, data: Vec<u8>| {
        Op::Segment(SegmentOp {
            source_id: r.src,
            stream_id: r.stream,
            seq,
            rows: 1,
            first_ts: seq as i64 * 10,
            last_ts: seq as i64 * 10 + 5,
            dropped_leading: 0,
            data,
            index: None,
        })
    };
    let mut found = 0;
    for slack in (0..16u64).map(|k| k * 128) {
        let mut r = Rec::new();
        let ops: Vec<_> = (1..8)
            .map(|q| segment(&r, q, vec![q as u8; 20 << 10]))
            .collect();
        r.w(|w| w.commit(&ops)).unwrap();
        // A filler segment leaves `slack` bytes and some in the head.
        let (head, room) = r.w(|w| w.head_room_for_test());
        let filler = segment(&r, 8, vec![7; (room - 256 - slack) as usize]);
        if r.w(|w| w.commit(&[filler])).is_err() || r.w(|w| w.head_room_for_test()).0 != head {
            continue;
        }
        let want = segment_bytes(&r.db.as_ref().unwrap().db, r.id);
        let all: Vec<(u64, u8)> = (1..8).map(|q| (q, MOVE_DATA)).collect();
        r.move_blobs(&all).unwrap();
        let colds: std::collections::BTreeSet<u64> =
            (1..8).map(|q| seq_of(r.segment(q).data.offset)).collect();
        if r.w(|w| w.head_room_for_test()).0 == head || colds.len() < 2 {
            continue;
        }
        found += 1;
        for c in &colds {
            assert_eq!(
                r.role_of(*c << 32),
                Some(Role::Cold),
                "cold region {c} kept"
            );
        }
        checks(&mut r, &want);
    }
    assert!(found > 0, "no move changed region");
}

/// §R7.8: a `MoveBlobs` whose `to` names a region freed since opens when
/// the segment it moved was dropped later in the log, and is damage when
/// the segment is still live at the log's end.
#[test]
fn a_move_into_a_region_freed_since_is_damage_only_while_its_segment_lives() {
    for drop_it in [false, true] {
        let mut r = Rec::new();
        r.segments(1, 10);
        r.move_blobs(&[(3, MOVE_DATA)]).unwrap();
        let cold = seq_of(r.segment(3).data.offset);
        if drop_it {
            r.w(|w| {
                w.commit(&[Op::<Vec<u8>>::DropSegments {
                    source_id: r.src,
                    segments: vec![(r.stream, 3)],
                }])
            })
            .unwrap();
        }
        r.w(|w| {
            let (p, _, _) = w
                .regions_in_use_for_test()
                .into_iter()
                .find(|u| u.1 == cold)
                .expect("the cold region is in use");
            w.free_for_test(&[p]);
        });
        // A kill: the writer's close would write an `Index`.
        std::mem::forget(r.db.take());
        let opened = Archive::open(&r.path);
        if drop_it {
            drop(opened.unwrap());
            verified(&r.path);
        } else {
            let e = opened.expect_err("the open refuses").to_string();
            assert!(e.contains("which no region in use holds"), "{e}");
        }
    }
}

/// §R9: `verify(Full)` checks a moved blob through the reference that
/// names it, in a cold region: a byte changed in it is reported through
/// that reference, by the open and by `open_bytes`, and a read of the
/// segment fails.
#[test]
fn verify_finds_a_damaged_moved_blob() {
    let mut r = Rec::new();
    r.segments(1, 10);
    r.move_blobs(&[(3, MOVE_DATA)]).unwrap();
    let to = r.segment(3).data;
    let (p, _, _) = r
        .w(|w| w.regions_in_use_for_test())
        .into_iter()
        .find(|u| u.1 == seq_of(to.offset))
        .expect("the cold region is in use");
    drop(r.db.take());
    verified(&r.path);
    let at = region::FIRST_REGION + u64::from(p) * S + region::within(to.offset) + 2;
    let mut bytes = std::fs::read(&r.path).unwrap();
    bytes[at as usize] ^= 0x40;
    std::fs::write(&r.path, &bytes).unwrap();
    for db in [
        Archive::open(&r.path).unwrap(),
        Archive::open_bytes(bytes.clone()).unwrap(),
    ] {
        let rep = db.verify(Depth::Full).unwrap();
        let found: Vec<String> = rep.problems.iter().map(|p| format!("{p:?}")).collect();
        assert!(
            found.iter().any(|p| p.contains("segment 3 at offset")),
            "{found:?}"
        );
        assert!(db.read_segment_bytes(1, "s", 3).is_err());
        assert_eq!(
            db.read_segment_bytes(1, "s", 4).unwrap(),
            Some(data_bytes(4))
        );
    }
}

/// §R3.1 "Frozen entries": a segment held in an `Index` part that a
/// `MoveBlobs` moves has its `dead` bit set in the next `Index`, which
/// states it inline at its new `ref`s; a reopen gives the same catalog.
#[test]
fn a_moved_segment_of_an_index_part_is_dead_there_and_inline() {
    let _l = small_parts();
    let mut r = Rec::new();
    r.segments(1, 200);
    r.w(|w| w.write_index()).unwrap();
    let parts = r.w(|w| w.part_entries_for_test());
    let (body, entries) = parts.first().cloned().expect("segments in parts");
    let q = entries[1];
    let want = segment_bytes(&r.db.as_ref().unwrap().db, r.id);
    r.move_blobs(&[(q, MOVE_DATA), (q, MOVE_INDEX)]).unwrap();
    r.w(|w| w.write_index()).unwrap();
    let newest = r.w(|w| w.newest_parts_for_test());
    let p = newest
        .iter()
        .find(|p| p.body.offset == body)
        .expect("the part is still named");
    let ordinal = entries.iter().position(|&e| e == q).unwrap();
    assert!(
        p.dead_bits()
            .get(ordinal / 8)
            .is_some_and(|b| b & (1 << (ordinal % 8)) != 0),
        "segment {q}'s entry is dead"
    );
    // Inline at the new refs: the catalog a reader opens has the moved
    // segment in a cold region.
    let c = opened(&r.path);
    let g = &c.sources[&r.src].streams[&r.stream].segments[&q];
    assert_eq!(g, &r.segment(q));
    checks(&mut r, &want);
}

/// §R7.8 `CarryCallerRows`: the live rows of a name at or below
/// `through_ts` are restated; reads return the same rows, the earlier
/// records stop counting, and the rows above `through_ts` stay where they
/// were.
#[test]
fn caller_rows_are_restated() {
    let mut r = Rec::new();
    let id = r.id;
    for k in 0..5i64 {
        let rows: Vec<CallerRow> = (0..4)
            .map(|i| CallerRow {
                ts: k * 10 + i,
                blob: format!("caller row {k} {i}").into_bytes(),
            })
            .collect();
        r.mutw().insert_caller_rows(id, "c", &rows).unwrap();
    }
    // A drop clips the oldest rows: they are not live, and not carried.
    r.w(|w| {
        w.commit(&[Op::<Vec<u8>>::DropCallerRows {
            source_id: 1,
            name: "c".into(),
            below_ts: 2,
        }])
    })
    .unwrap();
    let read = |db: &Archive| db.read_caller_rows(id, "c", i64::MIN, i64::MAX).unwrap();
    let want = read(&r.db.as_ref().unwrap().db);
    assert_eq!(want.len(), 18);
    let src = r.src;
    r.w(|w| w.carry_caller_rows(src, "c", 25)).unwrap();
    let runs = r.catalog().sources[&src].caller["c"].runs.clone();
    // Runs of records 3 and 4 hold rows above 25 (30.., 40..); the run of
    // record 2 (20..23) is wholly at or below it; the carry's run last.
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert_eq!(runs[2].count, 10);
    let mut got = read(&r.db.as_ref().unwrap().db);
    got.sort_by_key(|c| c.ts);
    assert_eq!(got, want);
    let mut from_reader = read(&Archive::open(&r.path).unwrap());
    from_reader.sort_by_key(|c| c.ts);
    assert_eq!(from_reader, want);
    let segs = segment_bytes(&Archive::open(&r.path).unwrap(), id);
    checks(&mut r, &segs);
    let mut got = read(&r.db.as_ref().unwrap().db);
    got.sort_by_key(|c| c.ts);
    assert_eq!(got, want);
    // A second carry, through every row.
    r.w(|w| w.carry_caller_rows(src, "c", i64::MAX)).unwrap();
    assert_eq!(r.catalog().sources[&src].caller["c"].runs.len(), 1);
    let segs = segment_bytes(&Archive::open(&r.path).unwrap(), id);
    checks(&mut r, &segs);
    let mut got = read(&r.db.as_ref().unwrap().db);
    got.sort_by_key(|c| c.ts);
    assert_eq!(got, want);
}

/// §R7.8 `CarryDocument`: a revision's body is restated; the revision
/// keeps its id, uuid and fields, reads return the same body, and the
/// earlier record stops counting.
#[test]
fn a_document_body_is_restated() {
    let mut r = Rec::new();
    let a = r
        .mutw()
        .put_document("k", "a", "s", "\"first body\"")
        .unwrap();
    let b = r
        .mutw()
        .put_document("k", "a", "s", "\"second body\"")
        .unwrap();
    let read = |db: &Archive| {
        (
            db.document("k", "a").unwrap(),
            db.document_history("k", "a").unwrap(),
        )
    };
    let want = read(&r.db.as_ref().unwrap().db);
    r.w(|w| w.carry_document(&a.uuid)).unwrap();
    r.w(|w| w.carry_document(&b.uuid)).unwrap();
    assert_eq!(read(&r.db.as_ref().unwrap().db), want);
    assert_eq!(read(&Archive::open(&r.path).unwrap()), want);
    let segs = segment_bytes(&Archive::open(&r.path).unwrap(), r.id);
    checks(&mut r, &segs);
    assert_eq!(read(&r.db.as_ref().unwrap().db), want);
}

/// §R8.3: a view held from before a `MoveBlobs` reads the old copy; the
/// next read, which refreshes, reads the new one, in a cold region opened
/// after the view's open (the refresh opens again for it). A view held
/// while the segment is in that cold region keeps reading it after the
/// segment moves on, until the region is freed, and then gets `Evicted`.
#[test]
fn a_view_from_before_a_move_reads_the_old_copy_until_its_region_is_freed() {
    let mut r = Rec::new();
    r.segments(1, 5);
    let id = r.id;
    let reader = Archive::open(&r.path).unwrap();
    let want = reader.read_segment_bytes(id, "s", 2).unwrap().unwrap();
    reader
        .read_snapshot(|db| {
            let held = db.with_view_catalog(|c| c.sources[&1].streams[&1].segments[&2].data);
            r.move_blobs(&[(2, MOVE_DATA)]).unwrap();
            assert_eq!(db.read_segment_bytes(id, "s", 2)?.unwrap(), want);
            assert_eq!(
                db.with_view_catalog(|c| c.sources[&1].streams[&1].segments[&2].data),
                held,
                "the held view still names the old copy"
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(
        reader.read_segment_bytes(id, "s", 2).unwrap().unwrap(),
        want
    );
    let first = r.segment(2).data;
    assert_eq!(r.role_of(first.offset), Some(Role::Cold));
    assert_eq!(
        reader.with_view_catalog(|c| c.sources[&1].streams[&1].segments[&2].data),
        first,
        "the refreshed view names the copy in the cold region"
    );
    reader
        .read_snapshot(|db| {
            // Move the segment again, into a new cold region: the held view
            // reads the first copy while its region is in use.
            r.w(|w| w.close_cold_for_test());
            r.move_blobs(&[(2, MOVE_DATA)]).unwrap();
            assert_ne!(seq_of(r.segment(2).data.offset), seq_of(first.offset));
            assert_eq!(db.read_segment_bytes(id, "s", 2)?.unwrap(), want);
            // Two region changes: the first cold region is named by
            // nothing, and the second frees it.
            r.w(|w| w.force_region_change());
            r.segments(5, 6);
            r.w(|w| w.force_region_change());
            r.segments(6, 7);
            assert!(
                !r.w(|w| w.regions_in_use_for_test())
                    .iter()
                    .any(|u| u.1 == seq_of(first.offset)),
                "the first cold region was freed"
            );
            assert!(
                matches!(
                    db.read_segment_bytes(id, "s", 2),
                    Err(Error::Evicted { .. })
                ),
                "{:?}",
                db.read_segment_bytes(id, "s", 2)
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(
        reader.read_segment_bytes(id, "s", 2).unwrap().unwrap(),
        want
    );
    let segs = segment_bytes(&reader, id);
    checks(&mut r, &segs);
}

/// A linear file's writer refuses each operation.
#[test]
fn a_linear_writer_refuses_the_region_operations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("l.dendro");
    let db = ArchiveMut::create(&path).unwrap();
    db.with_log_writer(|w| {
        assert!(w.move_blobs(&[(1, 1, 0, 0)]).is_err());
        assert!(w.carry_caller_rows(1, "c", 0).is_err());
        assert!(w.carry_document("u").is_err());
    });
}

/// A segment that does not exist, a caller index a segment lacks, and a
/// `which` of 2 are refused before anything is written.
#[test]
fn a_move_of_no_blob_writes_nothing() {
    let r = Rec::new();
    let len = std::fs::metadata(&r.path).unwrap().len();
    let before = r.catalog();
    assert!(r.move_blobs(&[(9, MOVE_DATA)]).is_err());
    assert!(r.move_blobs(&[(0, 2)]).is_err());
    assert_eq!(r.catalog(), before);
    assert_eq!(std::fs::metadata(&r.path).unwrap().len(), len);
    assert!(vector(&r.path)
        .slots
        .iter()
        .filter_map(Slot::header)
        .all(|h| h.role != Role::Cold));
    let _ = region::FIRST_REGION;
}

/// §R10: the three operations change no data a follower sees, so a
/// publisher's stream is the same, frame for frame, for two files written
/// alike, one with a `MoveBlobs`, a `CarryCallerRows` and a
/// `CarryDocument` among its commits. The
/// publisher reads the catalog, not the operations, so it has nothing to
/// send for them: its poll right after them sends what the other file's
/// does, and a publisher opened after them sends the same opening.
#[test]
fn a_followers_stream_is_the_same_with_and_without_the_operations() {
    use crate::replicate::{ArchivePublisher, Frame};
    fn stream(with_ops: bool) -> (Vec<Vec<Frame>>, Vec<Frame>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = db
            .insert_source_with_uuid(&meta, Some("1b4e28ba-2fa1-41d2-883f-0016d3cca427"))
            .unwrap();
        let reader = Archive::open(&path).unwrap();
        let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, i64::MIN).unwrap();
        let mut polls = vec![opening];
        // The publisher ships a stream's rows from the live tail, so each
        // batch's rows are polled before the batch is sealed as segments.
        let tail = |db: &mut ArchiveMut, from: u64, to: u64| {
            let rows: Vec<crate::archive::WalRow> = (from..to)
                .flat_map(|q| [q as i64 * 10, q as i64 * 10 + 5])
                .map(|ts| crate::archive::WalRow {
                    stream: "s".into(),
                    ts,
                    wall_offset: 0,
                    row: ts.to_le_bytes().to_vec(),
                })
                .collect();
            db.insert_wal_rows(id, &rows).unwrap();
        };
        let seal = |db: &mut ArchiveMut, from: u64, to: u64| {
            for q in from..to {
                let m = crate::archive::SegmentMeta {
                    rows: 2,
                    first_ts: q as i64 * 10,
                    last_ts: q as i64 * 10 + 5,
                };
                db.insert_segment_with_index(id, "s", q, &m, &data_bytes(q), Some(&index_bytes(q)))
                    .unwrap();
            }
            let rows: Vec<CallerRow> = (from..to)
                .map(|q| CallerRow {
                    ts: q as i64 * 10,
                    blob: format!("caller {q}").into_bytes(),
                })
                .collect();
            db.insert_caller_rows(id, "c", &rows).unwrap();
        };
        tail(&mut db, 0, 6);
        polls.push(publisher.next(&reader).unwrap());
        seal(&mut db, 0, 6);
        let doc = db.put_document("k", "a", "s", "\"body\"").unwrap();
        tail(&mut db, 6, 9);
        polls.push(publisher.next(&reader).unwrap());
        seal(&mut db, 6, 9);
        if with_ops {
            db.with_log_writer(|w| {
                w.move_blobs(&[
                    (1, 1, 2, MOVE_DATA),
                    (1, 1, 2, MOVE_INDEX),
                    (1, 1, 7, MOVE_DATA),
                ])
                .unwrap();
                w.carry_caller_rows(1, "c", 45).unwrap();
                w.carry_document(&doc.uuid).unwrap();
            });
        }
        tail(&mut db, 9, 12);
        polls.push(publisher.next(&reader).unwrap());
        seal(&mut db, 9, 12);
        if with_ops {
            db.with_log_writer(|w| {
                w.move_blobs(&[(1, 1, 9, MOVE_INDEX)]).unwrap();
                w.carry_caller_rows(1, "c", i64::MAX).unwrap();
            });
        }
        polls.push(publisher.next(&reader).unwrap());
        polls.push(publisher.next(&reader).unwrap());
        let late = Archive::open(&path).unwrap();
        let (_, opening) = ArchivePublisher::catching_up(&late, i64::MIN).unwrap();
        (polls, opening)
    }
    let (plain, plain_late) = stream(false);
    let (with_ops, with_ops_late) = stream(true);
    assert!(plain.iter().map(Vec::len).sum::<usize>() > 10, "{plain:?}");
    let segments = |f: &[Frame]| {
        f.iter()
            .filter(|f| matches!(f, Frame::Segment { .. }))
            .count()
    };
    assert_eq!(segments(&plain_late), 12, "{plain_late:?}");
    assert_eq!(with_ops, plain);
    assert_eq!(with_ops_late, plain_late);
}

/// A follower that resumes gets the same frames from a file whose
/// segments were moved and whose caller rows were carried since it left
/// as from one where they were not, and a synced read of a `MoveBlobs`
/// that is not yet marked as synced reads the earlier copy.
#[test]
fn a_resumed_followers_stream_is_the_same_after_the_operations() {
    use crate::replicate::{ArchivePublisher, Subscriber};
    use crate::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
    struct Enc;
    impl SegmentEncoder for Enc {
        fn encode(&self, _: &EncodeContext<'_>, rows: &[crate::archive::WalRow]) -> EncodeResult {
            let Some(last) = rows.last() else {
                return Ok(None);
            };
            Ok(Some(Segment {
                bytes: rows.iter().flat_map(|r| r.row.clone()).collect(),
                rows: rows.len() as u64,
                first_ts: rows[0].ts,
                last_ts: last.ts,
                index: None,
            }))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut request = None;
    let mut streams = Vec::new();
    for ops in [false, true] {
        let path = dir.path().join(format!("o{ops}.dendro"));
        let mut db = ArchiveMut::create_with_layout(
            &path,
            Layout::Regions {
                region_bytes: 4 << 20,
            },
        )
        .unwrap();
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = db
            .insert_source_with_uuid(&meta, Some("1b4e28ba-2fa1-41d2-883f-0016d3cca427"))
            .unwrap();
        let rows = |db: &mut ArchiveMut, q: u64| {
            let rows: Vec<_> = [q as i64 * 10, q as i64 * 10 + 5]
                .into_iter()
                .map(|ts| crate::archive::WalRow {
                    stream: "s".into(),
                    ts,
                    wall_offset: 0,
                    row: ts.to_le_bytes().to_vec(),
                })
                .collect();
            db.insert_wal_rows(id, &rows).unwrap();
            db.insert_caller_rows(
                id,
                "c",
                &[crate::archive::CallerRow {
                    ts: q as i64 * 10,
                    blob: vec![q as u8; 9],
                }],
            )
            .unwrap();
        };
        let seal = |db: &mut ArchiveMut, q: u64| {
            let m = crate::archive::SegmentMeta {
                rows: 2,
                first_ts: q as i64 * 10,
                last_ts: q as i64 * 10 + 5,
            };
            let data: Vec<u8> = [m.first_ts, m.last_ts]
                .iter()
                .flat_map(|t| t.to_le_bytes())
                .collect();
            db.insert_segment(id, "s", q, &m, &data).unwrap();
        };
        for q in 0..4 {
            rows(&mut db, q);
        }
        if request.is_none() {
            // The follower takes the plain file's first rows and leaves.
            let copy = dir.path().join("copy.dendro");
            let w = crate::writer::Writer::create(&copy, Box::new(Enc)).unwrap();
            let mut sub = Subscriber::new(w);
            let r = Archive::open(&path).unwrap();
            let (mut p, first) = ArchivePublisher::catching_up(&r, i64::MIN).unwrap();
            sub.apply_all(first).unwrap();
            sub.apply_all(p.next(&r).unwrap()).unwrap();
            sub.sync().unwrap();
            drop(sub);
            let w = crate::writer::Writer::open(&copy, Box::new(Enc)).unwrap();
            request = Some(Subscriber::resume(w).unwrap().1);
        }
        for q in 0..4 {
            seal(&mut db, q);
        }
        for q in 4..9 {
            rows(&mut db, q);
            seal(&mut db, q);
        }
        rows(&mut db, 9);
        if ops {
            let (src, st) = db.with_log_writer(|w| {
                let (&src, s) = w.catalog().sources.iter().next().unwrap();
                (src, s.stream_id("s").unwrap())
            });
            db.with_log_writer(|w| {
                for q in [1, 3, 4, 7] {
                    w.move_blobs(&[(src, st, q, 0)]).unwrap();
                }
                w.carry_caller_rows(src, "c", 60).unwrap();
                w.force_region_change();
                w.carry_caller_rows(src, "c", 80).unwrap();
            });
        }
        let r = Archive::open(&path).unwrap();
        let (mut p, mut frames) =
            ArchivePublisher::resuming(&r, request.as_ref().unwrap()).unwrap();
        frames.extend(p.next(&r).unwrap());
        rows(&mut db, 10);
        frames.extend(p.next(&r).unwrap());
        streams.push(frames);
    }
    assert!(streams[0].len() > 4, "{:?}", streams[0]);
    assert_eq!(streams[0], streams[1]);
}

/// A damaged caller row is not restated as a sound one: after a byte of
/// its body changes on disk, a read of it reports damage, and a carry of
/// it fails and leaves the file as it was.
#[test]
fn a_carry_does_not_give_a_damaged_caller_row_a_new_crc() {
    let mut r = Rec::new();
    let id = r.id;
    let row = crate::archive::CallerRow {
        ts: 7,
        blob: b"a caller row to damage".to_vec(),
    };
    r.mutw()
        .insert_caller_rows(id, "c", std::slice::from_ref(&row))
        .unwrap();
    let mut bytes = std::fs::read(&r.path).unwrap();
    let at = bytes
        .windows(row.blob.len())
        .position(|w| w == &row.blob[..])
        .expect("the row's bytes");
    bytes[at] ^= 1;
    // In place, through the inode the writer holds.
    {
        use std::io::{Seek, Write};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&r.path)
            .unwrap();
        f.seek(std::io::SeekFrom::Start(at as u64)).unwrap();
        f.write_all(&bytes[at..=at]).unwrap();
    }
    let read = |p: &std::path::Path| {
        Archive::open(p)
            .unwrap()
            .read_caller_rows(id, "c", i64::MIN, i64::MAX)
    };
    assert!(read(&r.path).is_err(), "the damage is reported before");
    let src = r.src;
    let carried = r.w(|w| w.carry_caller_rows(src, "c", i64::MAX));
    let after = read(&r.path);
    assert!(
        carried.is_err() && after.is_err(),
        "carry {carried:?}, then a read returns {after:?}"
    );
}
