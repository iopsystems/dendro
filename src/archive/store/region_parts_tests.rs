//! The region writer's `Index` parts (FORMAT-v6-regions §R3.1, §R7.1,
//! §R7.2, and the §R12 rows that name parts): directed tests through the
//! writer with T and the most entry bytes in one part set small, so that
//! a few segments move. Each test that checks a rule names it; the
//! mutations each was seen to fail under are in the regions journal's
//! section on the writer's parts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::archive::v6::catalog::Catalog;
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::v6::ops::{Op, SegmentOp};
use crate::archive::v6::region::parts::Edits;
use crate::archive::v6::region::{self, Role, Slot, Vector};
use crate::archive::v6::writer::regions::set_part_limits;
use crate::archive::{Depth, Layout, SourceMeta};

const S: u64 = 4 << 20;

fn layout() -> Layout {
    Layout::Regions { region_bytes: S }
}

/// T and the most entry bytes in one part for writers this thread makes,
/// until dropped.
struct Limits;

impl Drop for Limits {
    fn drop(&mut self) {
        set_part_limits(None);
    }
}

fn limits(t: u64, max: u64) -> Limits {
    set_part_limits(Some((t, max)));
    Limits
}

/// T too large for any part.
const NO_PARTS: (u64, u64) = (u64::MAX / 2, 1 << 20);
/// T and part size for a few segments per part.
const SMALL: (u64, u64) = (6 << 10, 1 << 10);

/// A region file with one source, its metadata, and one stream of
/// segments, written through its `LogWriter`.
struct Rec {
    _d: tempfile::TempDir,
    path: PathBuf,
    db: Option<ArchiveMut>,
    faults: Faults,
    src: u32,
    stream: u32,
}

fn source_meta() -> SourceMeta {
    SourceMeta {
        labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
        metadata: (0..40)
            .map(|i| {
                (
                    format!("key{i:02}"),
                    format!("value {i} {}", "x".repeat(40)),
                )
            })
            .collect(),
        clock_anchor_wall_ns: 0,
    }
}

impl Rec {
    fn new() -> Rec {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.dendro");
        let faults = Faults::none();
        let mut db =
            ArchiveMut::create_with_layout_faults(&path, layout(), faults.clone()).unwrap();
        let id = db.insert_source(&source_meta()).unwrap();
        let m = crate::archive::SegmentMeta {
            rows: 1,
            first_ts: 0,
            last_ts: 5,
        };
        db.insert_segment(id, "s", 0, &m, b"segment 0").unwrap();
        let mut r = Rec {
            _d: dir,
            path,
            db: Some(db),
            faults,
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

    fn w<T>(&self, f: impl FnOnce(&mut LogWriter) -> T) -> T {
        let db = self.db.as_ref().expect("a writer");
        let mut state = db.db.state.borrow_mut();
        let State::Writer(w) = &mut *state else {
            unreachable!("an ArchiveMut holds a writer")
        };
        f(w)
    }

    fn commit(&self, ops: Vec<Op<Vec<u8>>>) -> crate::error::Result<()> {
        self.w(|w| w.commit(&ops))
    }

    fn seg_op(&self, seq: u64) -> Op<Vec<u8>> {
        Op::Segment(SegmentOp {
            source_id: self.src,
            stream_id: self.stream,
            seq,
            rows: 1,
            first_ts: seq as i64 * 10,
            last_ts: seq as i64 * 10 + 5,
            dropped_leading: 0,
            data: format!("segment {seq}").into_bytes(),
            index: None,
        })
    }

    /// Segments `from..to`, `per` to a commit.
    fn segments(&self, from: u64, to: u64, per: u64) {
        let mut seq = from;
        while seq < to {
            let ops = (seq..to.min(seq + per)).map(|q| self.seg_op(q)).collect();
            self.commit(ops).unwrap();
            seq += per;
        }
    }

    fn drop_segments(&self, seqs: &[u64]) {
        let segments = seqs.iter().map(|&q| (self.stream, q)).collect();
        self.commit(vec![Op::DropSegments {
            source_id: self.src,
            segments,
        }])
        .unwrap();
    }

    fn index(&self) {
        self.w(|w| w.write_index()).unwrap();
    }

    /// The parts the next `Index` names: (metadata?, body address).
    fn held(&self) -> Vec<(bool, u64)> {
        self.w(|w| w.parts_held())
            .into_iter()
            .map(|(_, m, a)| (m, a))
            .collect()
    }

    fn close(&mut self) {
        drop(self.db.take());
    }

    fn reopen(&mut self) {
        self.close();
        self.faults = Faults::none();
        self.db = Some(
            ArchiveMut::open_with_layout_faults(&self.path, layout(), self.faults.clone()).unwrap(),
        );
    }

    /// The writer's live counters equal a rebuild from its catalog and the
    /// `Index` records of the base's log (§R7.1).
    fn live_checks(&self) {
        self.w(|w| assert_eq!(*w.region_live(), w.region_live_rebuilt()));
    }

    /// Fail the `k`th counted call from now (1 is the next).
    fn fail_in(&self, k: u64) {
        self.faults.set(Some(Fault::Fail {
            at: self.faults.count() + k,
        }));
    }
}

/// The catalog a reader opens, without what differs between two files of
/// the same operations: where each item lies, and the file's identity.
fn norm(c: &Catalog) -> String {
    let mut out = String::new();
    for (id, s) in &c.sources {
        out += &format!(
            "source {id} {:?} {:?} {:?} {} {:?}\n",
            s.origin, s.labels, s.metadata, s.complete, s.heartbeat
        );
        for (sid, st) in &s.streams {
            out += &format!("  stream {sid} {}\n", st.name);
            for (q, g) in &st.segments {
                out += &format!(
                    "    seg {q} {} {} {} {} data {}:{:#x} index {:?}\n",
                    g.rows,
                    g.first_ts,
                    g.last_ts,
                    g.dropped_leading,
                    g.data.len,
                    g.data.crc,
                    g.index.map(|r| (r.len, r.crc))
                );
            }
            for (ts, r) in &st.live {
                out += &format!("    row {ts} {}:{:#x}\n", r.row.len, r.row.crc);
            }
        }
    }
    out
}

/// The catalog a reader opens from `path`.
fn opened(path: &Path) -> crate::error::Result<Catalog> {
    let f = std::fs::File::open(path).unwrap();
    crate::archive::v6::log::open(&f, "t").map(|o| o.catalog)
}

/// `verify(Full)` of `path` finds nothing.
fn verified(path: &Path) {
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

/// The role of the header at position `p`, `None` when it does not check.
fn role_at(path: &Path, p: u32) -> Option<Role> {
    vector(path)
        .slots
        .get(p as usize)
        .and_then(Slot::header)
        .map(|h| h.role)
}

/// §R3.1 "Moving entries" and §R2.6: with T small, an `Index` moves the
/// oldest segments into parts, each a `Blobs` record of its own in a cold
/// region; the file reopens with the same catalog, and `verify` finds
/// nothing.
#[test]
fn an_index_over_t_moves_segments_into_parts() {
    let _l = limits(SMALL.0, SMALL.1);
    let mut r = Rec::new();
    r.segments(1, 200, 20);
    r.index();
    let held = r.held();
    assert!(held.iter().any(|h| !h.0), "segments moved: {held:?}");
    let len = r.w(|w| w.last_index_len_for_test());
    assert!(len <= SMALL.0, "the Index is {len} bytes, T {}", SMALL.0);
    let cold: Vec<_> = r
        .w(|w| w.regions_in_use_for_test())
        .into_iter()
        .filter(|u| u.2 == Role::Cold)
        .collect();
    assert_eq!(cold.len(), 1, "{cold:?}");
    r.live_checks();
    let want = norm(&r.w(|w| w.catalog().clone()));
    assert_eq!(norm(&opened(&r.path).unwrap()), want);
    verified(&r.path);
    r.reopen();
    assert_eq!(norm(&r.w(|w| w.catalog().clone())), want);
    r.live_checks();
    assert_eq!(r.held(), held, "a writer open names the same parts");
    r.close();
    assert_eq!(norm(&opened(&r.path).unwrap()), want);
    verified(&r.path);
}

/// T so small that every segment and the metadata move.
const TINY: (u64, u64) = (1 << 10, 1 << 10);

impl Rec {
    /// "A kill": the file as the page cache holds it, copied while the
    /// writer still runs.
    fn killed_copy(&self) -> PathBuf {
        let to = self.path.with_file_name("copy.dendro");
        std::fs::copy(&self.path, &to).unwrap();
        to
    }

    /// Each `Segments` part the next `Index` names: its body's address and
    /// its entries' `seq`s.
    fn parts_of(&self) -> Vec<(u64, Vec<u64>)> {
        self.w(|w| w.part_entries_for_test())
    }

    /// The address of the part that holds segment `seq`.
    fn part_with(&self, seq: u64) -> u64 {
        self.parts_of()
            .into_iter()
            .find(|p| p.1.contains(&seq))
            .unwrap_or_else(|| panic!("no part holds segment {seq}"))
            .0
    }

    /// The metadata part's body address, if one is named.
    fn metadata_part(&self) -> Option<u64> {
        self.held().into_iter().find(|h| h.0).map(|h| h.1)
    }

    fn catalog(&self) -> Catalog {
        self.w(|w| w.catalog().clone())
    }
}

/// A writer whose parts hold segments `0..200`, in parts of a few each.
fn with_parts() -> (Limits, Rec) {
    let l = limits(SMALL.0, SMALL.1);
    let r = Rec::new();
    r.segments(1, 200, 20);
    r.index();
    assert!(r.parts_of().len() >= 5, "{:?}", r.parts_of());
    (l, r)
}

/// The catalog the writer holds is the one a reader opens, a writer open
/// builds, and every later open after a clean close; `verify` finds
/// nothing.
fn reopens_as_written(r: &mut Rec) {
    let want = norm(&r.catalog());
    assert_eq!(norm(&opened(&r.path).unwrap()), want, "a reader's open");
    r.reopen();
    assert_eq!(norm(&r.catalog()), want, "a writer open");
    r.live_checks();
    r.close();
    assert_eq!(norm(&opened(&r.path).unwrap()), want, "after a close");
    verified(&r.path);
}

/// The `dead` bit of the entry of segment `seq` in the newest `Index`'s
/// `Parts` entry for the part at `body`.
fn dead_bit(r: &Rec, body: u64, seq: u64) -> bool {
    let at = r
        .parts_of()
        .into_iter()
        .find(|p| p.0 == body)
        .and_then(|p| p.1.iter().position(|&q| q == seq))
        .expect("the part holds the segment");
    let parts = r.w(|w| w.newest_parts_for_test());
    let p = parts.iter().find(|p| p.body.offset == body).unwrap();
    match &p.edits {
        Edits::Segments { dead, .. } => dead.get(at / 8).is_some_and(|b| b & (1 << (at % 8)) != 0),
        Edits::Metadata { .. } => unreachable!(),
    }
}

/// §R3.1 "Frozen entries", row 1: a segment of a part dropped is stated
/// by its `dead` bit in the next `Index`; no open brings it back.
#[test]
fn a_dropped_segment_of_a_part_has_its_dead_bit_set() {
    let (_l, mut r) = with_parts();
    let body = r.part_with(5);
    r.drop_segments(&[5]);
    r.index();
    assert_eq!(r.part_with(6), body, "the part is named again");
    assert!(dead_bit(&r, body, 5));
    assert!(!dead_bit(&r, body, 6));
    assert!(!r.catalog().sources[&r.src].streams[&r.stream]
        .segments
        .contains_key(&5));
    reopens_as_written(&mut r);
}

/// Row 2: a segment of a part replaced in place (`SegmentIndex`) has its
/// `dead` bit set, and its current value is inline.
#[test]
fn a_replaced_segment_of_a_part_is_dead_there_and_inline() {
    let (_l, mut r) = with_parts();
    let body = r.part_with(5);
    r.commit(vec![Op::SegmentIndex {
        source_id: r.src,
        stream_id: r.stream,
        seq: 5,
        index: Some(b"a caller index".to_vec()),
    }])
    .unwrap();
    r.index();
    assert!(dead_bit(&r, body, 5));
    let seg = r.catalog().sources[&r.src].streams[&r.stream].segments[&5].clone();
    assert!(seg.index.is_some());
    reopens_as_written(&mut r);
}

/// Row 3: a segment added, a compaction's merged segment included, goes
/// inline as any new entry; the compaction's inputs are dead in their
/// part.
#[test]
fn a_compactions_merged_segment_goes_inline_and_its_inputs_die() {
    let (_l, mut r) = with_parts();
    let body = r.part_with(5);
    let before = r.held();
    let mut merged = r.seg_op(1000);
    if let Op::Segment(s) = &mut merged {
        s.rows = 3;
    }
    r.commit(vec![
        Op::DropSegments {
            source_id: r.src,
            segments: vec![(r.stream, 4), (r.stream, 5), (r.stream, 6)],
        },
        merged,
    ])
    .unwrap();
    r.index();
    assert_eq!(r.held(), before, "no part is written or dropped");
    for q in [4, 5, 6] {
        assert!(dead_bit(&r, body, q), "input {q}");
    }
    assert!(r.parts_of().iter().all(|p| !p.1.contains(&1000)));
    assert!(r.catalog().sources[&r.src].streams[&r.stream]
        .segments
        .contains_key(&1000));
    reopens_as_written(&mut r);
}

/// Row 4: `PatchMetadata` of a source whose metadata is in a part: a set
/// key inline, a removed key in `removed`.
#[test]
fn patched_metadata_of_a_part_is_an_overlay_and_removed_keys() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    r.segments(1, 20, 20);
    r.index();
    let body = r.metadata_part().expect("the metadata moved");
    r.commit(vec![Op::PatchMetadata {
        source_id: r.src,
        set: [("key00".to_string(), "new".to_string())].into(),
        remove: vec!["key01".to_string()],
    }])
    .unwrap();
    r.index();
    assert_eq!(r.metadata_part(), Some(body), "the part is named again");
    let parts = r.w(|w| w.newest_parts_for_test());
    let p = parts.iter().find(|p| p.body.offset == body).unwrap();
    assert_eq!(
        p.edits,
        Edits::Metadata {
            removed: vec!["key01".to_string()]
        }
    );
    let m = &r.catalog().sources[&r.src].metadata;
    assert_eq!(m["key00"], "new");
    assert!(!m.contains_key("key01"));
    reopens_as_written(&mut r);
}

/// Row 5: after `SetIdentity` the source's metadata part is no longer
/// named, in the writer that applied it and in a writer open that finds
/// it in the log after the newest `Index`.
#[test]
fn set_identity_stops_naming_the_metadata_part() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    r.segments(1, 20, 20);
    r.index();
    let body = r.metadata_part().expect("the metadata moved");
    // The same map: the rewrite rule alone would keep the part, so only
    // the `SetIdentity` row stops naming it.
    let new: BTreeMap<String, String> = source_meta().metadata;
    r.commit(vec![Op::SetIdentity {
        source_id: r.src,
        labels: [("n".to_string(), "b".to_string())].into(),
        metadata: new.clone(),
    }])
    .unwrap();
    // A writer open of the file as it is now: the `SetIdentity` is in the
    // log after the newest `Index`.
    let copy = r.killed_copy();
    {
        let db = ArchiveMut::open_with_layout(&copy, layout()).unwrap();
        let state = db.db.state.borrow();
        let State::Writer(w) = &*state else {
            unreachable!()
        };
        let held: Vec<u64> = w.parts_held().into_iter().map(|h| h.2).collect();
        assert!(!held.contains(&body), "the open names the old part");
        assert_eq!(w.catalog().sources[&r.src].metadata, new);
    }
    assert_eq!(opened(&copy).unwrap().sources[&r.src].metadata, new);
    verified(&copy);
    r.index();
    assert_ne!(r.metadata_part(), Some(body), "the old part is named");
    assert_eq!(r.catalog().sources[&r.src].metadata, new);
    reopens_as_written(&mut r);
}

/// Row 6: labels, origin, `complete` and the heartbeat fields are never
/// in a part: changing them leaves every part named as it was.
#[test]
fn labels_origin_complete_and_beats_leave_the_parts_alone() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    r.segments(1, 20, 20);
    r.index();
    assert!(r.metadata_part().is_some());
    let before = r.held();
    let src = r.src;
    r.commit(vec![
        Op::SetLabels {
            source_id: src,
            labels: [("n".to_string(), "c".to_string())].into(),
        },
        Op::SetOrigin {
            source_id: src,
            origin: "elsewhere".into(),
        },
        Op::SetHeartbeatInterval {
            source_id: src,
            interval_ns: 1_000_000,
        },
        Op::Beat {
            beats: vec![(src, 7)],
        },
        Op::SetComplete {
            source_id: src,
            complete: true,
        },
    ])
    .unwrap();
    r.index();
    assert_eq!(r.held(), before);
    reopens_as_written(&mut r);
}

/// §R3.1's rewrite rule, with a dead prefix: a part dying from its old
/// end (retention) is named until it dies whole, and then not again.
#[test]
fn a_part_dying_from_its_old_end_is_named_until_it_dies_whole() {
    let (_l, mut r) = with_parts();
    let (body, seqs) = r.parts_of()[0].clone();
    assert!(seqs.len() >= 6, "{seqs:?}");
    let (old, rest) = seqs.split_at(seqs.len() - 2);
    r.drop_segments(old);
    r.index();
    assert!(
        r.held().iter().any(|h| h.1 == body),
        "a part whose dead entries are its dead prefix is named again"
    );
    r.drop_segments(rest);
    r.index();
    assert!(
        r.held().iter().all(|h| h.1 != body),
        "a part whose every entry is dead is not named again"
    );
    reopens_as_written(&mut r);
}

/// The rewrite rule without a dead prefix: a part whose dead entries,
/// none of them before its first live one, are half of its entries is not
/// named again, and its live entries are stated again, inline or in a new
/// part.
#[test]
fn a_part_half_dead_inside_is_rewritten() {
    let (_l, mut r) = with_parts();
    let (body, seqs) = r.parts_of()[0].clone();
    let n = seqs.len();
    // Every other entry from the second: none is before the first live one.
    let dead: Vec<u64> = seqs.iter().skip(1).step_by(2).copied().collect();
    assert!(2 * dead.len() >= n, "{dead:?} of {n}");
    r.drop_segments(&dead);
    r.index();
    assert!(
        r.held().iter().all(|h| h.1 != body),
        "the part is named again"
    );
    let segs = &r.catalog().sources[&r.src].streams[&r.stream].segments;
    for q in seqs.iter().step_by(2) {
        assert!(segs.contains_key(q), "live segment {q} kept");
    }
    reopens_as_written(&mut r);
}

/// The positions of the cold regions the writer has in use.
fn cold_regions(r: &Rec) -> Vec<u32> {
    r.w(|w| w.regions_in_use_for_test())
        .into_iter()
        .filter(|u| u.2 == Role::Cold)
        .map(|u| u.0)
        .collect()
}

/// The part `ref`s (body log addresses) the `Index` records of the log a
/// reader opens at `path` name.
fn named_at_open(path: &Path) -> Vec<u64> {
    let f = std::fs::File::open(path).unwrap();
    let o = crate::archive::v6::log::open(&f, "t").unwrap();
    o.regions.unwrap().parts.refs().map(|r| r.offset).collect()
}

/// Open `path` for writing, check the regions in use with `check`, and
/// close; then a reader's catalog is `want` and `verify` finds nothing.
fn writer_open(path: &Path, want: &str, check: impl FnOnce(&LogWriter)) {
    let db = ArchiveMut::open_with_layout(path, layout()).unwrap();
    {
        let state = db.db.state.borrow();
        let State::Writer(w) = &*state else {
            unreachable!()
        };
        assert_eq!(norm(w.catalog()), want, "the writer open's catalog");
        assert_eq!(*w.region_live(), w.region_live_rebuilt());
        check(w);
    }
    drop(db);
    assert_eq!(norm(&opened(path).unwrap()), want, "after the writer open");
    verified(path);
}

/// An in-region `Index` whose new parts were written and synced, and whose
/// own write or sync then failed: the copy a kill leaves, and the parts
/// the `Index` was to name, the new cold region they went to, and the cold
/// region of the parts named before. `named` picks a failure after which
/// the `Index`'s bytes persisted (a failed sync), or not (a failed write).
fn index_fails_after_parts(named: bool) -> (Limits, Rec, PathBuf, Vec<u64>, u32, u32) {
    for k in 1..40 {
        let (l, r) = with_parts();
        let old_cold = cold_regions(&r)[0];
        r.segments(200, 300, 20);
        r.w(|w| w.close_cold_for_test());
        let before = r.held();
        r.fail_in(k);
        let res = r.w(|w| w.write_index());
        r.faults.set(None);
        let new: Vec<u64> = r
            .held()
            .into_iter()
            .filter(|h| !before.contains(h))
            .map(|h| h.1)
            .collect();
        if res.is_ok() || new.is_empty() || r.w(|w| w.pending_for_test()) != "leave" {
            continue;
        }
        let copy = r.killed_copy();
        let at_open = named_at_open(&copy);
        if new.iter().all(|a| at_open.contains(a)) != named {
            continue;
        }
        let new_cold = *cold_regions(&r)
            .iter()
            .find(|&&p| p != old_cold)
            .expect("a second cold region");
        return (l, r, copy, new, old_cold, new_cold);
    }
    panic!("no failure left the state asked for");
}

/// §R12, "parts written and synced, the `Index` that names them not yet
/// durable": a writer open frees a cold region that holds nothing named,
/// and keeps one that holds named parts.
#[test]
fn parts_synced_before_an_index_that_never_lands() {
    let (_l, r, copy, _new, old_cold, new_cold) = index_fails_after_parts(false);
    let want = norm(&r.catalog());
    writer_open(&copy, &want, |_| {});
    assert_eq!(
        role_at(&copy, old_cold),
        Some(Role::Cold),
        "named parts kept"
    );
    assert_eq!(
        role_at(&copy, new_cold),
        Some(Role::Tombstone),
        "unnamed parts freed"
    );
}

/// §R12, "an `Index` naming parts fails its write or sync, its bytes
/// persist, the writer is killed before it leaves the region": the open
/// reads the `Index` and its parts, and a writer open keeps their region.
#[test]
fn an_index_naming_parts_that_failed_and_persisted_keeps_them() {
    let (_l, r, copy, new, _old_cold, new_cold) = index_fails_after_parts(true);
    let want = norm(&r.catalog());
    writer_open(&copy, &want, |w| {
        let held: Vec<u64> = w.parts_held().into_iter().map(|h| h.2).collect();
        assert!(new.iter().all(|a| held.contains(a)), "{held:?}");
    });
    assert_eq!(role_at(&copy, new_cold), Some(Role::Cold));
}

/// A region change whose header synced and whose `Index`, naming new
/// parts, failed: the copy a kill leaves, the new parts' cold region, and
/// whether the `Index` persisted (`landed`) as `want_landed` asks.
fn change_index_fails(want_landed: bool) -> (Limits, Rec, PathBuf, u32) {
    for k in 1..40 {
        let (l, r) = with_parts();
        let old_cold = cold_regions(&r)[0];
        r.segments(200, 300, 20);
        r.w(|w| {
            w.close_cold_for_test();
            w.force_region_change();
        });
        r.fail_in(k);
        let res = r.commit(vec![r.seg_op(300)]);
        r.faults.set(None);
        if res.is_ok() || r.w(|w| w.pending_for_test()) != "index" {
            continue;
        }
        let Some(&new_cold) = cold_regions(&r).iter().find(|&&p| p != old_cold) else {
            continue;
        };
        let copy = r.killed_copy();
        let f = std::fs::File::open(&copy).unwrap();
        let o = crate::archive::v6::log::open(&f, "t").unwrap();
        let landed = o.regions.unwrap().in_progress.is_none();
        if landed == want_landed {
            return (l, r, copy, new_cold);
        }
    }
    panic!("no failure left the state asked for");
}

/// §R12, "region change: parts and header synced, the new `Index` not":
/// the base is read with its own parts; a writer open completes the change
/// at another position with new parts of its own, and frees the failed
/// attempt's cold region. The live writer writes the same `Index` again.
#[test]
fn a_change_whose_index_did_not_land_leaves_its_parts_dead() {
    let (_l, mut r, copy, new_cold) = change_index_fails(false);
    let want = norm(&r.catalog());
    writer_open(&copy, &want, |_| {});
    assert_eq!(role_at(&copy, new_cold), Some(Role::Tombstone));
    let held = r.held();
    r.segments(300, 302, 1);
    assert_eq!(r.w(|w| w.pending_for_test()), "none");
    assert!(held.iter().all(|h| r.held().contains(h)));
    reopens_as_written(&mut r);
}

/// §R12, "region change: the `Index`, naming new parts, fails its sync,
/// after the header's sync returned; the writer is killed before the
/// retry": the `Index`'s bytes persisted, so the change completed, and a
/// writer open keeps the parts it names.
#[test]
fn a_change_whose_failed_index_landed_keeps_its_parts() {
    let (_l, mut r, copy, new_cold) = change_index_fails(true);
    let want = norm(&r.catalog());
    writer_open(&copy, &want, |_| {});
    assert_eq!(role_at(&copy, new_cold), Some(Role::Cold));
    r.segments(300, 302, 1);
    reopens_as_written(&mut r);
}

/// §R12, "a part rewritten by cleaning or by §R3.1's rule, the new `Index`
/// durable, the old part's region not yet punched", and §R7.2's `Index`
/// hold: the old parts' cold region is kept, by the writer and by a writer
/// open, while an earlier `Index` in the base's log names it, and freed by
/// the region change after which none does.
#[test]
fn a_rewritten_parts_region_is_kept_until_the_next_region_change() {
    // The test names the old cold region's position, which a cleaning
    // would reuse once it is freed.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let (_l, mut r) = with_parts();
    let old_cold = cold_regions(&r)[0];
    r.w(|w| w.close_cold_for_test());
    // Keep the first entry of each part: every part is half dead or more
    // outside its dead prefix, and is rewritten.
    let dead: Vec<u64> = r
        .parts_of()
        .into_iter()
        .flat_map(|(_, seqs)| seqs.into_iter().skip(1))
        .collect();
    r.drop_segments(&dead);
    r.index();
    let held: Vec<u64> = r.held().into_iter().map(|h| h.1).collect();
    assert!(
        held.iter()
            .all(|&a| region::seq_of(a) != region::seq_of(r.parts_of_seq(old_cold))),
        "{held:?}"
    );
    assert_eq!(role_at(&r.path, old_cold), Some(Role::Cold));
    verified(&r.path);
    // A writer open after a clean close goes on in the same region, whose
    // log still has the `Index` that names the old parts.
    r.reopen();
    assert_eq!(role_at(&r.path, old_cold), Some(Role::Cold));
    verified(&r.path);
    // The region change ends the hold.
    r.w(|w| w.force_region_change());
    r.segments(300, 301, 1);
    assert_eq!(role_at(&r.path, old_cold), Some(Role::Tombstone));
    reopens_as_written(&mut r);
}

impl Rec {
    /// A log address in the region at position `p`, for its `seq`.
    fn parts_of_seq(&self, p: u32) -> u64 {
        let seq = self
            .w(|w| w.regions_in_use_for_test())
            .into_iter()
            .find(|u| u.0 == p)
            .expect("in use")
            .1;
        region::addr(seq, 0)
    }
}

/// §R12, "a segment of a part dropped or moved after the newest `Index`":
/// the open merges the part's entry, then applies the log; the next
/// `Index`, a writer open's, sets its `dead` bit.
#[test]
fn a_segment_of_a_part_dropped_after_the_newest_index() {
    let (_l, r) = with_parts();
    let body = r.part_with(5);
    r.drop_segments(&[5]);
    let copy = r.killed_copy();
    let want = norm(&r.catalog());
    assert_eq!(norm(&opened(&copy).unwrap()), want);
    writer_open(&copy, &want, |w| {
        let parts = w.newest_parts_for_test();
        let p = parts.iter().find(|p| p.body.offset == body).unwrap();
        let Edits::Segments { dead, .. } = &p.edits else {
            unreachable!()
        };
        assert!(dead.iter().any(|&b| b != 0), "a dead bit set");
    });
    // And once more, from the `Index` that states the bit.
    writer_open(&copy, &want, |_| {});
}

/// §R7.2's `Index` hold without parts: a writer open keeps a region that
/// only an earlier `Index` in the base's log names, through an inline
/// reference, though the catalog names nothing in it.
#[test]
fn a_writer_open_keeps_a_region_only_an_earlier_index_names() {
    let _l = limits(NO_PARTS.0, NO_PARTS.1);
    let mut r = Rec::new();
    r.segments(1, 4, 1);
    let (p0, _) = r.w(|w| w.head_region());
    r.w(|w| w.force_region_change());
    // The change's `Index` names the segments in the first region.
    r.segments(4, 5, 1);
    assert_ne!(r.w(|w| w.head_region()).0, p0);
    r.drop_segments(&[0, 1, 2, 3]);
    let seq0 = r.parts_of_seq(p0);
    assert!(
        !crate::archive::v6::writer::regions::catalog_names_seq_for_test(
            &r.catalog(),
            region::seq_of(seq0)
        ),
        "the catalog names nothing in the first region"
    );
    // A clean close writes an `Index` that does not name it; the writer
    // open goes on in the same region, whose log has the change's `Index`.
    r.reopen();
    assert_eq!(role_at(&r.path, p0), Some(Role::Head));
    assert_eq!(norm(&opened(&r.path).unwrap()), norm(&r.catalog()));
    verified(&r.path);
    r.close();
}

/// A prepare that fills a cold region and goes on in another: the closed
/// one holds parts synced and not yet named, and is kept until the `Index`
/// that names them is written (§R7.2).
#[test]
fn a_closed_cold_region_with_unnamed_parts_is_kept() {
    let _l = limits(SMALL.0, SMALL.1);
    crate::archive::v6::writer::regions::set_cold_cap(Some(3 << 10));
    struct Cap;
    impl Drop for Cap {
        fn drop(&mut self) {
            crate::archive::v6::writer::regions::set_cold_cap(None);
        }
    }
    let _c = Cap;
    let mut r = Rec::new();
    r.segments(1, 200, 20);
    r.index();
    assert!(cold_regions(&r).len() >= 3, "{:?}", cold_regions(&r));
    r.live_checks();
    reopens_as_written(&mut r);
}

/// §R6.2 with parts: a commit that does not fit an empty region less the
/// newest `Index` is still taken when the next change's `Index`, with the
/// metadata moved into a part, leaves room for it.
#[test]
fn a_commit_that_fits_beside_the_next_index_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let mut meta = source_meta();
    meta.metadata.insert("pad".into(), "x".repeat(1_900_000));
    let id = {
        let _l = limits(NO_PARTS.0, NO_PARTS.1);
        let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
        let id = db.insert_source(&meta).unwrap();
        drop(db);
        id
    };
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    let last = {
        let state = db.db.state.borrow();
        let State::Writer(w) = &*state else {
            unreachable!()
        };
        w.last_index_len_for_test()
    };
    assert!(last > 1_900_000, "{last}");
    // Beside the newest `Index` it does not fit; beside the next it does.
    let n = (S - 4096 - last + (100 << 10)) as usize;
    let row = crate::archive::WalRow {
        stream: "w".into(),
        ts: 1,
        wall_offset: 0,
        row: vec![7; n],
    };
    db.insert_wal_rows(id, &[row]).unwrap();
    drop(db);
    let a = Archive::open(&path).unwrap();
    assert_eq!(a.live_wal(id, "w").unwrap().len(), 1);
    verified(&path);
}

/// The acceptance case: a recording whose `Index` would not fit a region
/// without parts (about 66,000 segments, 4.5 MB inline) stays writable
/// with §R3.1's T, reopens for writing, and `verify(Full)` finds nothing.
/// No `Index` is over T.
#[test]
fn a_recording_whose_index_outgrows_a_region_stays_writable() {
    let mut r = Rec::new();
    let (t, _) = r.w(|w| w.part_limits_used());
    assert_eq!(t, S / 4);
    let mut seq = 1;
    for round in 0..22 {
        let ops = (seq..seq + 3000).map(|q| r.seg_op(q)).collect();
        r.commit(ops).unwrap();
        seq += 3000;
        let len = r.w(|w| w.last_index_len_for_test());
        assert!(len <= t, "round {round}: an Index of {len} bytes, T {t}");
        if round == 10 {
            r.reopen();
        }
    }
    r.index();
    assert!(r.w(|w| w.last_index_len_for_test()) <= t);
    let n = r.catalog().sources[&r.src].streams[&r.stream]
        .segments
        .len();
    assert_eq!(n, 66_001);
    r.live_checks();
    reopens_as_written(&mut r);
    r.reopen();
    r.segments(seq, seq + 10, 10);
    reopens_as_written(&mut r);
}

/// One run of the operations
/// `the_catalog_after_each_reopen_is_that_of_a_file_without_parts`
/// compares, under T and part size `t`: the catalog a reader opens after
/// each reopen, and how many parts the writer named along the way.
fn reopened_catalogs(t: (u64, u64)) -> (Vec<String>, usize) {
    let _l = limits(t.0, t.1);
    let mut r = Rec::new();
    let mut out = Vec::new();
    let mut parts = 0;
    let mut reopen = |r: &mut Rec, out: &mut Vec<String>| {
        parts += r.held().len();
        r.reopen();
        r.live_checks();
        out.push(norm(&opened(&r.path).unwrap()));
        verified(&r.path);
    };
    r.segments(1, 200, 10);
    r.index();
    reopen(&mut r, &mut out);
    r.drop_segments(&[3, 4, 5]);
    r.commit(vec![Op::PatchMetadata {
        source_id: r.src,
        set: [("key00".to_string(), "new".to_string())].into(),
        remove: vec!["key01".to_string()],
    }])
    .unwrap();
    r.segments(200, 230, 10);
    r.index();
    reopen(&mut r, &mut out);
    // Most of the oldest parts die: the rewrite rule's cases.
    r.drop_segments(&(20..120).collect::<Vec<_>>());
    r.segments(230, 260, 10);
    reopen(&mut r, &mut out);
    r.commit(vec![Op::SetIdentity {
        source_id: r.src,
        labels: [("n".to_string(), "b".to_string())].into(),
        metadata: [("k".to_string(), "v".to_string())].into(),
    }])
    .unwrap();
    r.segments(260, 300, 10);
    r.index();
    reopen(&mut r, &mut out);
    r.close();
    (out, parts)
}

/// Acceptance: the same operations under a T that moves segments and
/// metadata into parts and under one too large for any part leave a
/// reader the same catalog after every reopen.
#[test]
fn the_catalog_after_each_reopen_is_that_of_a_file_without_parts() {
    let (with, named) = reopened_catalogs(TINY);
    let (without, none) = reopened_catalogs(NO_PARTS);
    assert!(named > 0, "the small T moves entries into parts");
    assert_eq!(none, 0);
    assert_eq!(with.len(), without.len());
    for (i, (a, b)) in with.iter().zip(&without).enumerate() {
        assert_eq!(a, b, "after reopen {i}");
    }
}

/// The parts cost a reader's open of `path` charges, as a share of its
/// limit (§R3.1, "Reading").
fn reader_parts_share(path: &Path) -> f64 {
    use crate::archive::v6::log::{search_budget, PARTS_CHARGED};
    PARTS_CHARGED.with(|c| c.set(0));
    opened(path).unwrap();
    let len = std::fs::metadata(path).unwrap().len();
    PARTS_CHARGED.with(std::cell::Cell::get) as f64 / search_budget(len) as f64
}

/// The Index records written, one segment in and one out before each,
/// until the head region changes (at most 300), with a writer open after
/// `reopen_at` of them; then the file opens for reading and writing, and
/// `verify` finds nothing. Returns how many were written before the change,
/// and the largest share of its limit a reader's open charged for parts
/// after each from the 61st on.
fn indexes_over_large_parts(reopen_at: Option<usize>) -> (usize, f64) {
    let mut r = Rec::new();
    let mut seq = 1u64;
    while seq < 60_001 {
        r.commit((seq..seq + 3000).map(|q| r.seg_op(q)).collect())
            .unwrap();
        seq += 3000;
    }
    r.index();
    // Drop every segment still inline, so the `Index` is small and many
    // fit the head region.
    let in_parts: std::collections::BTreeSet<u64> =
        r.parts_of().into_iter().flat_map(|p| p.1).collect();
    assert!(in_parts.len() > 40_000, "{}", in_parts.len());
    let inline: Vec<u64> = (0..seq).filter(|q| !in_parts.contains(q)).collect();
    r.drop_segments(&inline);
    r.w(|w| w.force_region_change());
    r.commit(vec![r.seg_op(seq)]).unwrap();
    seq += 1;
    let head = r.w(|w| w.head_region());
    let mut changed = None;
    let mut most = 0.0f64;
    for n in 0..300 {
        if Some(n) == reopen_at {
            // A clean close, whose `Index` counts too, then a writer open
            // that continues in the same region.
            r.reopen();
            assert_eq!(r.w(|w| w.head_region()), head);
        }
        // One segment in, the one before out: the inline catalog stays one
        // segment, and each `Index` differs from the one before, so a
        // reader checks the parts of each.
        let drop = Op::DropSegments {
            source_id: r.src,
            segments: vec![(r.stream, seq - 1)],
        };
        r.commit(vec![r.seg_op(seq), drop]).unwrap();
        seq += 1;
        r.index();
        if r.w(|w| w.head_region()) != head {
            changed = Some(n);
            break;
        }
        if n >= 60 {
            // The cost only grows until the change; the share is measured
            // over the last ones, where it is highest.
            most = most.max(reader_parts_share(&r.path));
        }
    }
    // Without the writer's rule, the reader refuses the file by here.
    opened(&r.path).unwrap();
    let n = changed.expect("the parts cost changes region");
    let copy = r.killed_copy();
    drop(ArchiveMut::open_with_layout(&copy, layout()).unwrap());
    verified(&copy);
    (n, most)
}

/// §R3.1 "The writer", the parts cost: a small inline `Index` over large
/// parts, written again and again in one head region, would take the
/// parts cost of the base's log past what a reader accepts (eight times
/// the file's length plus 1 MiB), and the file would no longer open. The
/// writer changes region before an `Index` would take that cost past half
/// the reader's limit, so the file opens for reading and writing: no open
/// after an in-region `Index` charges more than half the limit, and the
/// last one charges more than a third (the rule changes region near half,
/// not at once).
#[test]
fn indexes_over_large_parts_change_region_before_the_readers_parts_limit() {
    let (n, most) = indexes_over_large_parts(None);
    assert!(
        most <= 0.5 && most > 0.33,
        "after {n} Index records, an open charged {most:.3} of its limit"
    );
}

/// A writer open reads the parts cost from the base's log: the change
/// comes after as many `Index` records as without the open, not as many
/// again after it.
#[test]
fn a_writer_open_reads_the_parts_cost_from_the_base_log() {
    let (alone, _) = indexes_over_large_parts(None);
    let (n, _) = indexes_over_large_parts(Some(alone / 2));
    assert!(
        n <= alone,
        "{n} Index records with an open, {alone} without"
    );
}

/// §R6.3 "The cap" and §R6.4 with cold regions: a cold region is opened
/// the same way as a head region, so a failed cold header's position
/// counts once when it becomes held, and a cold region closed after a
/// failed part write or sync counts as a region left after a failure.
/// Whichever call of a region change's attempt fails, again and again,
/// the writer stops at the limit instead of using a region per attempt.
#[test]
fn cold_region_failures_count_toward_the_cap() {
    for k in 1..12u64 {
        let (_l, r) = with_parts();
        r.segments(200, 300, 20);
        r.w(|w| {
            w.close_cold_for_test();
            w.force_region_change();
        });
        let before = r.w(|w| w.regions_in_use_for_test().len() + w.held_positions().len());
        let mut errs = vec![];
        for _ in 0..12 {
            r.fail_in(k);
            let e = r.commit(vec![r.seg_op(300)]);
            r.faults.set(None);
            let ok = e.is_ok();
            errs.push(e.map_or_else(|e| e.to_string(), |()| "ok".to_string()));
            if ok {
                break;
            }
        }
        let after = r.w(|w| w.regions_in_use_for_test().len() + w.held_positions().len());
        let last = errs.last().unwrap();
        // Two regions in use: the limit is 2, and the third region left or
        // position held stops the writer.
        assert!(
            last == "ok" || last.contains("the writer stopped"),
            "call {k}: {errs:?}"
        );
        assert!(
            after <= before + 3,
            "call {k}: {before} regions, then {after}"
        );
    }
}

/// Run `f` on `db`'s writer.
fn on_writer<T>(db: &ArchiveMut, f: impl FnOnce(&mut LogWriter) -> T) -> T {
    let mut state = db.db.state.borrow_mut();
    let State::Writer(w) = &mut *state else {
        unreachable!("an ArchiveMut holds a writer")
    };
    f(w)
}

/// 2,000 sources, each with about 2 KB of labels, which never move, and
/// a metadata map of one short key, smaller than a `Parts` entry.
fn many_sources(db: &mut ArchiveMut) -> crate::error::Result<()> {
    for i in 0..2000 {
        let m = SourceMeta {
            labels: [("n".to_string(), format!("{i:06}{}", "x".repeat(1980)))].into(),
            metadata: [("k".to_string(), "v".to_string())].into(),
            clock_anchor_wall_ns: 0,
        };
        db.insert_source(&m)?;
    }
    Ok(())
}

/// §R3.1 "The writer": a part is taken only when it shortens the `Index`.
/// A metadata map smaller than its `Parts` entry stays inline, so a file
/// of 2,000 sources whose labels fill most of a region takes every source
/// and every row it takes with T too large for any part: moving the maps
/// would have made the `Index` larger and refused them.
#[test]
fn a_map_smaller_than_its_parts_entry_stays_inline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
    many_sources(&mut db).unwrap();
    on_writer(&db, |w| w.write_index()).unwrap();
    assert!(on_writer(&db, |w| w.parts_held()).is_empty());
    let id = db.read_sources().unwrap()[0].id;
    for i in 0..4 {
        let row = crate::archive::WalRow {
            stream: "w".into(),
            ts: i + 1,
            wall_offset: 0,
            row: vec![7; 5000],
        };
        db.insert_wal_rows(id, &[row]).unwrap();
    }
    drop(db);
    verified(&path);
}

/// The same for a file written with T too large for any part, then
/// opened for writing with §R3.1's T.
#[test]
fn a_file_without_parts_takes_rows_after_an_open_with_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    {
        let _l = limits(NO_PARTS.0, NO_PARTS.1);
        let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
        many_sources(&mut db).unwrap();
    }
    let mut db = ArchiveMut::open_with_layout(&path, layout()).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    for i in 0..4 {
        let row = crate::archive::WalRow {
            stream: "w".into(),
            ts: i + 1,
            wall_offset: 0,
            row: vec![7; 5000],
        };
        db.insert_wal_rows(id, &[row]).unwrap();
    }
    drop(db);
    verified(&path);
}

/// With parts of one segment entry each, the smallest `Segments` part, no
/// `Index` is longer than the same catalog's with no part at all. A
/// segment's inline entry is longer than a `Parts` entry, so such a part
/// shortens the `Index` whether or not the writer measures it; this test
/// does not fail when the writer takes parts that do not.
#[test]
fn a_one_entry_part_is_taken_only_when_it_shortens_the_index() {
    let lens = |t: (u64, u64)| {
        let _l = limits(t.0, t.1);
        let mut r = Rec::new();
        r.segments(1, 60, 20);
        r.index();
        let len = r.w(|w| w.last_index_len_for_test());
        let parts = r.parts_of().len();
        reopens_as_written(&mut r);
        (len, parts)
    };
    let (with, parts) = lens((1 << 10, 1));
    let (without, none) = lens(NO_PARTS);
    assert_eq!(none, 0);
    assert!(
        with <= without,
        "{with} bytes with {parts} parts, {without} without"
    );
}

/// §R3.1's rewrite rule for a metadata part: `removed` keys alone, under
/// half the part, keep it named; with the inline map over it, the two
/// together over half the part's body, it is not named again, and the
/// source's metadata moves into a new part.
#[test]
fn a_metadata_part_patched_over_half_is_written_again() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    r.segments(1, 20, 20);
    r.index();
    let body = r.metadata_part().expect("the metadata moved");
    r.commit(vec![Op::PatchMetadata {
        source_id: r.src,
        set: Default::default(),
        remove: (0..39).map(|i| format!("key{i:02}")).collect(),
    }])
    .unwrap();
    r.index();
    assert_eq!(r.metadata_part(), Some(body), "39 keys removed: named");
    r.commit(vec![Op::PatchMetadata {
        source_id: r.src,
        set: (0..30)
            .map(|i| (format!("key{i:02}"), "y".repeat(48)))
            .collect(),
        remove: vec![],
    }])
    .unwrap();
    r.index();
    let now = r.metadata_part();
    assert!(now.is_some(), "the metadata moved again");
    assert_ne!(now, Some(body), "the inline map over half: written again");
    reopens_as_written(&mut r);
}

/// §R3.1 "Moving entries": the oldest `last_ts` first, one source at a
/// time. A second source's segments are newer than every segment of the
/// first, so every part of the first source comes before any of the
/// second's.
#[test]
fn segments_move_oldest_source_first() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    let id =
        r.db.as_mut()
            .unwrap()
            .insert_source(&SourceMeta {
                labels: [("n".to_string(), "b".to_string())].into(),
                metadata: Default::default(),
                clock_anchor_wall_ns: 0,
            })
            .unwrap();
    let m = |ts: i64| crate::archive::SegmentMeta {
        rows: 1,
        first_ts: ts,
        last_ts: ts + 5,
    };
    // The second source's segments are written first, with later times.
    for q in 0..40u64 {
        r.db.as_mut()
            .unwrap()
            .insert_segment(id, "s", q, &m(100_000 + q as i64 * 10), b"newer")
            .unwrap();
    }
    r.segments(1, 40, 20);
    r.index();
    let order: Vec<i64> = r
        .w(|w| w.parts_held())
        .into_iter()
        .filter(|p| !p.1)
        .map(|p| i64::from(p.0))
        .collect();
    let src = i64::from(r.src);
    assert!(order.contains(&id) && order.contains(&src), "{order:?}");
    let first_other = order.iter().position(|&s| s == id).unwrap();
    assert!(
        order[..first_other].iter().all(|&s| s == src)
            && order[first_other..].iter().all(|&s| s == id),
        "the older source's parts first: {order:?}"
    );
    reopens_as_written(&mut r);
}

/// §R3.1 "Moving entries": after the segments, sources' metadata, largest
/// first.
#[test]
fn metadata_moves_largest_first() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    let mut meta = source_meta();
    meta.labels = [("n".to_string(), "b".to_string())].into();
    meta.metadata.insert("pad".to_string(), "z".repeat(4000));
    let id = r.db.as_mut().unwrap().insert_source(&meta).unwrap();
    r.segments(1, 20, 20);
    r.index();
    let order: Vec<i64> = r
        .w(|w| w.parts_held())
        .into_iter()
        .filter(|p| p.1)
        .map(|p| i64::from(p.0))
        .collect();
    assert_eq!(order, vec![id, i64::from(r.src)], "the larger map first");
    reopens_as_written(&mut r);
}

/// §R7.2's `Index` hold at a writer open (§R6.4): the regions of the
/// entries live in a part that an earlier `Index` of the base's log names
/// are kept, though the catalog names nothing in them. Here the old head
/// region holds the segments' data, the change's `Index` names the parts
/// with every entry live, and the segments are dropped after it.
#[test]
fn a_writer_open_keeps_the_regions_of_a_parts_live_entries() {
    let _l = limits(TINY.0, TINY.1);
    let mut r = Rec::new();
    r.segments(1, 200, 20);
    r.index();
    let (p0, _) = r.w(|w| w.head_region());
    r.w(|w| w.force_region_change());
    r.segments(200, 201, 1);
    assert_ne!(r.w(|w| w.head_region()).0, p0);
    r.drop_segments(&(0..200).collect::<Vec<_>>());
    r.reopen();
    opened(&r.path).unwrap();
    assert_eq!(
        role_at(&r.path, p0),
        Some(Role::Head),
        "the old head is kept"
    );
    r.close();
    verified(&r.path);
}

/// §R2.1 and §R3.1: a part's whole `Blobs` record, not only its body,
/// must fit half a region. A metadata map whose record is exactly half a
/// region moves into a part; one a byte longer, whose body still fits
/// half a region, stays inline.
#[test]
fn a_part_whose_record_is_over_half_a_region_is_not_written() {
    let largest = (0..S / 2)
        .rev()
        .find(|&b| {
            crate::archive::v6::record::Layout::of(20, b)
                .unwrap()
                .record_len
                <= S / 2
        })
        .unwrap();
    for (body, moves) in [(largest, true), (largest + 1, false)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.dendro");
        let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
        // A map of one key: a count, then the key and the value, each
        // with its length.
        let value = "v".repeat((body - 4 - 5 - 4) as usize);
        db.insert_source(&SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into(),
            metadata: [("k".to_string(), value)].into(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
        on_writer(&db, |w| w.write_index()).unwrap();
        let held = on_writer(&db, |w| w.parts_held());
        assert_eq!(held.iter().any(|p| p.1), moves, "a body of {body} bytes");
        drop(db);
        verified(&path);
    }
}

/// Flip one byte of `path` at `at`.
fn flip(path: &Path, at: u64) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at as usize] ^= 0xff;
    std::fs::write(path, bytes).unwrap();
}

/// §R9 and §R3: a cold region the newest `Index` lists ends where its
/// `Regions` section says, and every record before that end must check.
/// Damage to the frame of the region's first part, which an open never
/// reads (it checks a part by its body's CRC), is reported at
/// `Depth::Full`.
#[test]
fn damage_before_a_listed_cold_regions_end_is_reported() {
    let (_l, mut r) = with_parts();
    let cold = cold_regions(&r)[0];
    r.close();
    verified(&r.path);
    flip(
        &r.path,
        region::region_start(cold, S) + region::HEADER_BLOCK,
    );
    let db = Archive::open(&r.path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(
        rep.problems
            .iter()
            .any(|p| matches!(p, Problem::Corrupt(m) if m.contains("stop checking"))),
        "{:?}",
        rep.problems
    );
}

/// §R3 and §R9, a cold region's `end` outside the region: an `Index`
/// whose `Regions` section gives a cold region the end 0 is reported by
/// `verify`, though every record in the region checks.
#[test]
fn a_cold_regions_end_outside_it_is_reported() {
    let (_l, mut r) = with_parts();
    let (_, seq, _) = r
        .w(|w| w.regions_in_use_for_test())
        .into_iter()
        .find(|u| u.2 == Role::Cold)
        .unwrap();
    verified(&r.path);
    r.w(|w| w.set_region_end_for_test(seq, 0));
    r.index();
    r.close();
    let db = Archive::open(&r.path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(
        rep.problems.iter().any(|p| matches!(
            p,
            Problem::Corrupt(m) if m.contains(&format!("cold region seq {seq} the end 0, outside the region"))
        )),
        "{:?}",
        rep.problems
    );
}

/// §R9, a cold region no `Index` lists: the first record that does not
/// check is its end, and is not a problem. An `Index` whose parts were
/// written to a new cold region failed and did not persist; the first
/// part there is then damaged, and `verify` reports nothing.
#[test]
fn damage_in_a_cold_region_no_index_lists_is_not_a_problem() {
    let (_l, _r, copy, _new, _old_cold, new_cold) = index_fails_after_parts(false);
    verified(&copy);
    flip(
        &copy,
        region::region_start(new_cold, S) + region::HEADER_BLOCK + 40,
    );
    verified(&copy);
}

/// §R6.3, "The cap", for an `Index` on request: each failed cold header
/// holds its position and counts toward the cap, and once the writer has
/// stopped, `write_index` returns the stopped error and writes nothing,
/// as a commit does, instead of holding one more position per call. A
/// close of the stopped writer still writes its `Index` and `Closed`, as
/// before the check, and the file then opens with the writer's catalog.
#[test]
fn index_requests_past_the_cap_hold_no_more_positions() {
    let (_l, mut r) = with_parts();
    r.segments(200, 300, 20);
    r.w(|w| w.close_cold_for_test());
    let mut errs = vec![];
    for _ in 0..12 {
        // The new cold region's header write.
        r.fail_in(1);
        errs.push(r.w(|w| w.write_index()).unwrap_err().to_string());
        r.faults.set(None);
    }
    let held = r.w(|w| w.held_positions().len());
    assert!(held <= 3, "{held} positions held: {errs:?}");
    assert!(errs[11].contains("the writer stopped"), "{errs:?}");
    let e = r.commit(vec![r.seg_op(900)]).unwrap_err().to_string();
    assert!(e.contains("the writer stopped"), "{e}");
    let want = norm(&r.catalog());
    r.w(|w| w.close_in_place()).unwrap();
    r.close();
    assert_eq!(norm(&opened(&r.path).unwrap()), want);
    verified(&r.path);
}

/// §R7.7's `regions_abandoned` counts a cold region closed after a failed
/// part write (§R7.4), as it counts a head region left after a failure:
/// the write of the first new part into the open cold region fails, and
/// the count goes up by one, with no change owed.
#[test]
fn a_cold_region_closed_after_a_failed_part_counts_as_abandoned() {
    let (_l, r) = with_parts();
    r.segments(200, 300, 20);
    let before = r.w(|w| w.region_stats().unwrap().regions_abandoned);
    let open = cold_regions(&r);
    // The first call is the part's write into the open cold region.
    r.fail_in(1);
    assert!(r.w(|w| w.write_index()).is_err());
    r.faults.set(None);
    assert_eq!(cold_regions(&r), open, "no cold region opened");
    assert_eq!(r.w(|w| w.pending_for_test()), "none");
    let after = r.w(|w| w.region_stats().unwrap().regions_abandoned);
    assert_eq!(after, before + 1);
}

/// §R3.1 and §R2.1: an `Index` that, with everything that can move in
/// parts, would not fit an empty region beside a marker is refused before
/// any part is written, and the change it is for stays owed. A source's
/// labels, which never move, are made larger than a region in the
/// writer's catalog directly: the commit checks (§R6.2) keep operations
/// from reaching such a catalog, and this refusal is the check behind
/// them. New segments are inline, so the `Index` would write parts.
#[test]
fn an_index_too_large_with_its_parts_is_refused_before_any_part_is_written() {
    let (_l, r) = with_parts();
    r.segments(200, 300, 20);
    r.w(|w| {
        let src = w.catalog_mut_for_test().sources.get_mut(&r.src).unwrap();
        src.labels.insert("big".into(), "x".repeat(S as usize));
    });
    let parts = r.held();
    let regions = r.w(|w| w.regions_in_use_for_test());
    let file = std::fs::metadata(&r.path).unwrap().len();
    let calls = r.faults.count();
    let e = r.w(|w| w.write_index()).unwrap_err().to_string();
    assert!(e.contains("does not fit an empty region"), "{e}");
    assert_eq!(r.faults.count(), calls, "nothing written");
    assert_eq!(r.held(), parts);
    assert_eq!(r.w(|w| w.regions_in_use_for_test()), regions);
    assert_eq!(std::fs::metadata(&r.path).unwrap().len(), file);
    assert_eq!(r.w(|w| w.pending_for_test()), "leave");
}
