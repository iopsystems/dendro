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
            .map(|i| (format!("key{i:02}"), format!("value {i} {}", "x".repeat(40))))
            .collect(),
        clock_anchor_wall_ns: 0,
    }
}

impl Rec {
    fn new() -> Rec {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.dendro");
        let faults = Faults::none();
        let mut db = ArchiveMut::create_with_layout_faults(&path, layout(), faults.clone()).unwrap();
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
            ArchiveMut::open_with_layout_faults(&self.path, layout(), self.faults.clone())
                .unwrap(),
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
            "source {id} {} {:?} {:?} {:?} {} {:?}\n",
            s.uuid, s.origin, s.labels, s.metadata, s.complete, s.heartbeat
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
/// takes up, and every later open after a clean close; `verify` finds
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
    let new: BTreeMap<String, String> = (0..30)
        .map(|i| (format!("new{i:02}"), "y".repeat(50)))
        .collect();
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
    assert!(r.held().iter().all(|h| h.1 != body), "the part is named again");
    let segs = &r.catalog().sources[&r.src].streams[&r.stream].segments;
    for q in seqs.iter().step_by(2) {
        assert!(segs.contains_key(q), "live segment {q} kept");
    }
    reopens_as_written(&mut r);
}
