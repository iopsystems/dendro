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
