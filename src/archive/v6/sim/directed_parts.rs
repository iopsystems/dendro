//! Directed cases of the region writer's `Index` parts on the simulated
//! filesystem (FORMAT-v6-regions §R3.1, §R7.2, and each §R12 row that
//! names parts), each ended by a power loss that keeps only what was
//! synced, or everything: the states a real filesystem in a test cannot
//! leave. Two of them are cases the TLA+ model of the layout does not
//! cover: a writer open that completes a change at another position while
//! the parts' region is in place, and an open of a file whose part was
//! just rewritten.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::fs::{CrashMode, FullVolume, SimFs, Who};
use crate::archive::v6::catalog::Catalog;
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::v6::ops::{Op, SegmentOp};
use crate::archive::v6::region::Role;
use crate::archive::v6::writer::regions::set_part_limits;
use crate::archive::{Archive, ArchiveMut, Depth, Layout, SegmentMeta, SourceMeta};

mod open_rules;
mod random_clean;

const LAYOUT: Layout = Layout::Regions {
    region_bytes: 4 << 20,
};

/// T and part size for a few segments per part, until dropped.
struct Limits;

impl Drop for Limits {
    fn drop(&mut self) {
        set_part_limits(None);
    }
}

fn limits() -> Limits {
    set_part_limits(Some((6 << 10, 1 << 10)));
    Limits
}

/// A writer on the simulated filesystem with one source and a stream of
/// segments `0..200` moved into parts by an in-region `Index`.
struct Sim {
    _l: Limits,
    fs: Arc<SimFs>,
    path: PathBuf,
    faults: Faults,
    w: Option<ArchiveMut>,
    src: u32,
    stream: u32,
}

impl Sim {
    fn new() -> Sim {
        let l = limits();
        let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
        let path = fs.path("a.dendro");
        let faults = Faults::none();
        let mut w = ArchiveMut::create_with_layout_faults(&path, LAYOUT, faults.clone()).unwrap();
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = w.insert_source(&meta).unwrap();
        let m = SegmentMeta {
            rows: 1,
            first_ts: 0,
            last_ts: 5,
        };
        w.insert_segment(id, "s", 0, &m, b"segment 0").unwrap();
        let (src, stream) = w.with_log_writer(|lw| {
            let (&src, s) = lw.catalog().sources.iter().next().unwrap();
            (src, s.stream_id("s").unwrap())
        });
        let s = Sim {
            _l: l,
            fs,
            path,
            faults,
            w: Some(w),
            src,
            stream,
        };
        s.segments(1, 200);
        s.index().unwrap();
        assert!(s.parts().len() >= 5);
        s
    }

    fn lw<T>(&self, f: impl FnOnce(&mut crate::archive::v6::writer::LogWriter) -> T) -> T {
        self.w.as_ref().expect("a writer").with_log_writer(f)
    }

    fn segments(&self, from: u64, to: u64) {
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
                        data: format!("segment {seq}").into_bytes(),
                        index: None,
                    })
                })
                .collect();
            self.lw(|w| w.commit(&ops)).unwrap();
        }
    }

    fn drop_segments(&self, seqs: &[u64]) {
        let segments = seqs.iter().map(|&q| (self.stream, q)).collect();
        let op: Op<Vec<u8>> = Op::DropSegments {
            source_id: self.src,
            segments,
        };
        self.lw(|w| w.commit(&[op])).unwrap();
    }

    fn index(&self) -> crate::error::Result<()> {
        self.lw(|w| w.write_index())
    }

    /// Each `Segments` part the next `Index` names: its address and its
    /// entries' `seq`s.
    fn parts(&self) -> Vec<(u64, Vec<u64>)> {
        self.lw(|w| w.part_entries_for_test())
    }

    fn catalog(&self) -> Catalog {
        self.lw(|w| w.catalog().clone())
    }

    /// Every counted call fails from the next one: the process is as good
    /// as killed. Its handle is dropped, and its close fails.
    fn kill(&mut self) {
        self.faults.set(Some(Fault::FailFrom {
            at: self.faults.count() + 1,
        }));
        drop(self.w.take());
        self.faults.set(None);
    }

    /// A power loss that keeps what was synced (`all` false) or every
    /// write (`all` true); the writer's handle is dead.
    fn power_loss(&mut self, all: bool) {
        if all {
            self.fs.crash(&mut |n| n - 1);
        } else {
            self.fs.crash(&mut |_| 0);
        }
        drop(self.w.take());
    }

    fn reopen(&mut self) {
        self.faults = Faults::none();
        self.w = Some(
            ArchiveMut::open_with_layout_faults(&self.path, LAYOUT, self.faults.clone()).unwrap(),
        );
    }

    /// The writer's live counters equal a rebuild (§R7.1).
    fn live_checks(&self) {
        self.lw(|w| assert_eq!(*w.region_live(), w.region_live_rebuilt()));
    }
}

/// The segments of the one stream a reader opens at `path`, by `seq`:
/// each with its `rows`, timestamps and data's length and CRC.
fn segments_of(c: &Catalog) -> Vec<(u64, u64, i64, i64, u32, u32)> {
    c.sources
        .values()
        .flat_map(|s| s.streams.values())
        .flat_map(|st| st.segments.iter())
        .map(|(&q, g)| (q, g.rows, g.first_ts, g.last_ts, g.data.len, g.data.crc))
        .collect()
}

/// What a reader opens at `path`: it opens, `verify(Full)` finds nothing,
/// and its segments are `want`'s.
fn reads_as(path: &Path, want: &Catalog) {
    let db = Archive::open(path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
    drop(db);
    let f = crate::archive::v6::sys::open(path, crate::archive::v6::sys::OpenHow::Read).unwrap();
    let o = crate::archive::v6::log::open(&f, "t").unwrap();
    assert_eq!(segments_of(&o.catalog), segments_of(want));
}

/// The positions of the cold regions the writer has in use.
fn cold(s: &Sim) -> Vec<u32> {
    s.lw(|w| w.regions_in_use_for_test())
        .into_iter()
        .filter(|u| u.2 == Role::Cold)
        .map(|u| u.0)
        .collect()
}

impl Sim {
    /// A segment commit of `seq`, which changes region when one is owed.
    fn segment(&self, seq: u64) -> crate::error::Result<()> {
        let op: Op<Vec<u8>> = Op::Segment(SegmentOp {
            source_id: self.src,
            stream_id: self.stream,
            seq,
            rows: 1,
            first_ts: seq as i64 * 10,
            last_ts: seq as i64 * 10 + 5,
            dropped_leading: 0,
            data: format!("segment {seq}").into_bytes(),
            index: None,
        });
        self.lw(|w| w.commit(&[op]))
    }

    /// Fail the `k`th counted call from now (1 is the next) at the `sys`
    /// layer: the file keeps what a failed sync was to make durable.
    fn fail_in(&self, k: u64) {
        self.faults.set(Some(Fault::Fail {
            at: self.faults.count() + k,
        }));
    }
}

/// §R12, "parts written and synced, the `Index` that names them not yet
/// durable": the close's `Index`, after its new parts' cold region header
/// and the parts are synced, fails its sync as a writeback error does,
/// and the power fails. The base's `Index` and its own parts are read as
/// before; the next writer open frees the cold region that holds only the
/// unnamed parts, and keeps the one that holds named parts.
#[test]
fn parts_synced_whose_index_never_landed_then_a_power_loss() {
    let mut s = Sim::new();
    s.segments(200, 300);
    let want = s.catalog();
    let named = cold(&s);
    s.lw(|w| w.close_cold_for_test());
    // The new cold region's header, the parts, then the `Index`.
    s.fs.fail_nth_sync(Who::Writer, 3);
    assert!(s.index().is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    assert_eq!(s.lw(|w| w.pending_for_test()), "leave");
    let failed = *cold(&s).iter().find(|p| !named.contains(p)).unwrap();
    s.power_loss(false);
    reads_as(&s.path, &want);
    s.reopen();
    s.live_checks();
    let now = cold(&s);
    assert!(named.iter().all(|p| now.contains(p)), "{now:?}");
    assert!(!now.contains(&failed), "the unnamed parts' region freed");
    drop(s.w.take());
    reads_as(&s.path, &want);
}

/// A case the model does not cover: a region change whose parts and
/// header synced and whose `Index`'s sync failed, dropping it; the writer
/// is killed. The writer open completes the change at another position
/// while the base's parts' region is in place, with an `Index` built from
/// the base's catalog and new parts of its own, and frees the failed
/// attempt's cold region; then the power fails, keeping only what was
/// synced (§R12, "region change: parts and header synced, the new `Index`
/// not"; §R6.4 step 1).
#[test]
fn a_writer_open_completes_a_change_beside_the_parts_region_then_a_power_loss() {
    let mut s = Sim::new();
    s.segments(200, 300);
    let want = s.catalog();
    let named = cold(&s);
    s.lw(|w| {
        w.close_cold_for_test();
        w.force_region_change();
    });
    // The cold region's header, the parts, the change's header, its
    // `Index`.
    s.fs.fail_nth_sync(Who::Writer, 4);
    assert!(s.segment(300).is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    assert_eq!(s.lw(|w| w.pending_for_test()), "index");
    let failed = *cold(&s).iter().find(|p| !named.contains(p)).unwrap();
    // The `Index` was written but not synced: a power loss keeps the
    // change's header alone, a change in progress.
    s.power_loss(false);
    s.reopen();
    s.live_checks();
    assert_eq!(s.lw(|w| w.pending_for_test()), "none");
    let now = cold(&s);
    assert!(named.iter().all(|p| now.contains(p)), "{now:?}");
    assert!(!now.contains(&failed), "the failed attempt's parts freed");
    s.power_loss(false);
    reads_as(&s.path, &want);
    s.reopen();
    s.live_checks();
    drop(s.w.take());
    reads_as(&s.path, &want);
}

/// §R12, "region change: the `Index`, naming new parts, fails its sync,
/// after the header's sync returned; the writer is killed before the
/// retry", where the `Index`'s bytes persisted: the change completed, and
/// a writer open keeps the parts it names, across a power loss.
#[test]
fn a_change_whose_failed_index_persisted_then_a_kill_and_a_power_loss() {
    for k in 1..20 {
        let mut s = Sim::new();
        s.segments(200, 300);
        let named = cold(&s);
        s.lw(|w| {
            w.close_cold_for_test();
            w.force_region_change();
        });
        s.fail_in(k);
        let failed = s.segment(300).is_err();
        if !failed || s.lw(|w| w.pending_for_test()) != "index" {
            continue;
        }
        let Some(&new) = cold(&s).iter().find(|p| !named.contains(p)) else {
            continue;
        };
        let want = s.catalog();
        s.kill();
        s.reopen();
        if !cold(&s).contains(&new) {
            // The `Index`'s write failed, not its sync: a change in
            // progress, the case above.
            continue;
        }
        s.live_checks();
        s.power_loss(false);
        reads_as(&s.path, &want);
        s.reopen();
        assert!(cold(&s).contains(&new));
        drop(s.w.take());
        reads_as(&s.path, &want);
        return;
    }
    panic!("no failure left the change's Index in the file");
}

/// §R12, "an `Index` naming parts fails its write or sync, its bytes
/// persist, the writer is killed before it leaves the region": the open
/// reads the `Index` and its parts, a writer open writes the base's tail
/// again and keeps their region, and a power loss after that open keeps
/// them.
#[test]
fn an_index_naming_parts_failed_persisted_then_a_kill_and_a_power_loss() {
    for k in 1..20 {
        let mut s = Sim::new();
        s.segments(200, 300);
        let named = cold(&s);
        s.lw(|w| w.close_cold_for_test());
        s.fail_in(k);
        let failed = s.index().is_err();
        if !failed || s.lw(|w| w.pending_for_test()) != "leave" {
            continue;
        }
        let Some(&new) = cold(&s).iter().find(|p| !named.contains(p)) else {
            continue;
        };
        let new_parts: Vec<u64> = s.parts().into_iter().map(|p| p.0).collect();
        let want = s.catalog();
        s.kill();
        s.reopen();
        let held: Vec<u64> = s.parts().into_iter().map(|p| p.0).collect();
        if held != new_parts {
            // The `Index`'s write failed: the parts are named by nothing.
            continue;
        }
        s.live_checks();
        assert!(cold(&s).contains(&new));
        s.power_loss(false);
        reads_as(&s.path, &want);
        s.reopen();
        assert!(cold(&s).contains(&new));
        drop(s.w.take());
        reads_as(&s.path, &want);
        return;
    }
    panic!("no failure left the Index in the file");
}

/// A case the model does not cover: an open of a file whose parts were
/// just rewritten (§R3.1's rule), the new `Index` synced and the old
/// parts' region not yet freed, after a power loss (§R12, "a part
/// rewritten by cleaning or by §R3.1's rule"). A reader opens it from the
/// new `Index`; a writer open after a clean close keeps the old region
/// while an earlier `Index` in the base's log names it; the writer open
/// after the power loss changes region, which frees it, and a power loss
/// after that leaves a file that opens.
#[test]
fn an_open_of_a_file_whose_parts_were_just_rewritten() {
    let mut s = Sim::new();
    let old = cold(&s);
    s.lw(|w| w.close_cold_for_test());
    let dead: Vec<u64> = s
        .parts()
        .into_iter()
        .flat_map(|(_, seqs)| seqs.into_iter().skip(1))
        .collect();
    s.drop_segments(&dead);
    s.index().unwrap();
    let want = s.catalog();
    drop(s.w.take());
    reads_as(&s.path, &want);
    s.reopen();
    s.live_checks();
    assert!(old.iter().all(|p| cold(&s).contains(p)), "kept while named");
    s.segment(300).unwrap();
    let want = s.catalog();
    s.power_loss(false);
    reads_as(&s.path, &want);
    s.reopen();
    s.live_checks();
    assert!(
        old.iter().all(|p| !cold(&s).contains(p)),
        "freed by the change"
    );
    let want = s.catalog();
    s.power_loss(false);
    reads_as(&s.path, &want);
    s.reopen();
    s.live_checks();
    drop(s.w.take());
    reads_as(&s.path, &want);
}

/// §R12, "a segment of a part dropped or moved after the newest `Index`",
/// with a power loss after the drop's sync: the open merges the part's
/// entry, then applies the log; the writer open's `Index` sets its `dead`
/// bit, so no later open brings it back.
#[test]
fn a_segment_of_a_part_dropped_after_the_newest_index_then_a_power_loss() {
    let mut s = Sim::new();
    s.drop_segments(&[5]);
    let want = s.catalog();
    s.power_loss(false);
    reads_as(&s.path, &want);
    s.reopen();
    s.live_checks();
    drop(s.w.take());
    reads_as(&s.path, &want);
    s.reopen();
    drop(s.w.take());
    reads_as(&s.path, &want);
}

impl Sim {
    /// A segment commit of `seq` with `len` bytes of data.
    fn put(&self, seq: u64, len: usize) {
        let op: Op<Vec<u8>> = Op::Segment(SegmentOp {
            source_id: self.src,
            stream_id: self.stream,
            seq,
            rows: 1,
            first_ts: seq as i64 * 10,
            last_ts: seq as i64 * 10 + 5,
            dropped_leading: 0,
            data: vec![7; len],
            index: None,
        });
        self.lw(|w| w.commit(&[op])).unwrap();
    }

    /// Commits from segment `seq` on until the head region's log ends 16
    /// bytes before a 4 KiB page, so that the marker owed after the last
    /// one straddles two pages. Returns the next free `seq`.
    fn end_before_a_page(&self, mut seq: u64) -> u64 {
        let m = |s: &Sim| (s.lw(|w| w.end_file_for_test()) - 64) % 4096;
        while m(self) != 4080 {
            let e0 = self.lw(|w| w.end_file_for_test());
            self.put(seq, 8);
            seq += 1;
            let overhead = self.lw(|w| w.end_file_for_test()) - e0 - 8;
            let need = (4080 + 8192 - m(self) - overhead) % 4096;
            self.put(seq, need as usize);
            seq += 1;
            assert!(seq < 500);
        }
        seq
    }
}

/// §R6.4 with parts: a sync of the file that fails while the head region
/// holds an owed marker, unsynced, may have dropped the marker's pages,
/// though the sync was for a cold region's header or for parts. The
/// writer leaves the head region, so no record follows a hole there; a
/// power loss then leaves a file that `verify` finds nothing in.
#[test]
fn a_failed_parts_sync_leaves_the_head_region_with_its_owed_marker() {
    // The new cold region's header's sync, then the parts' sync.
    for n in 1..3 {
        let mut s = Sim::new();
        s.segments(200, 300);
        s.put(400, 2000);
        s.end_before_a_page(401);
        s.lw(|w| w.close_cold_for_test());
        let head = s.lw(|w| w.head_region());
        s.fs.fail_nth_sync(Who::Writer, n);
        assert!(s.index().is_err(), "sync {n}");
        let pending = s.lw(|w| w.pending_for_test());
        s.segment(3000).unwrap();
        let now = s.lw(|w| w.head_region());
        let want = s.catalog();
        s.power_loss(false);
        reads_as(&s.path, &want);
        assert_eq!(pending, "leave", "sync {n}");
        assert_ne!(now, head, "sync {n}");
    }
}

/// §R7.4, a part written for an `Index` that fails: the open cold region
/// is closed, and the other parts written for the same attempt are given
/// up with the failed one. The next `Index` writes the parts it needs
/// again, into a new cold region; a power loss after it leaves a file
/// that opens with the writer's catalog. Each sync of the first attempt
/// fails in turn: the new cold region's header, the parts, the `Index`.
#[test]
fn a_failed_part_gives_up_its_attempt_and_closes_the_cold_region() {
    for close in [true, false] {
        for n in 1..5 {
            let mut s = Sim::new();
            s.segments(200, 300);
            if close {
                s.lw(|w| w.close_cold_for_test());
            }
            s.fs.fail_nth_sync(Who::Writer, n);
            let _ = s.index();
            if s.fs.hooks_pending() > 0 {
                // The attempt made fewer than `n` syncs.
                break;
            }
            s.index().unwrap();
            s.segment(300).unwrap();
            s.live_checks();
            let want = s.catalog();
            s.power_loss(false);
            reads_as(&s.path, &want);
        }
    }
}

/// §R3.1 "Writing parts": parts are synced before the `Index` that names
/// them is written. The power fails just before each of the writer's
/// syncs for an `Index` in turn (the new cold region's header, the parts,
/// the `Index`), landing a random part of what was not synced: whichever
/// sectors land, the file opens with the writer's catalog. Were the parts
/// written with the `Index` and synced with it, a landing that keeps the
/// `Index` and drops a part leaves an `Index` naming a part that does not
/// check.
#[test]
fn parts_are_durable_before_the_index_that_names_them() {
    let x = Arc::new(std::sync::Mutex::new(0x9e37_79b9_7f4a_7c15u64));
    for n in 1..4u64 {
        for _ in 0..6 {
            let mut s = Sim::new();
            s.segments(200, 300);
            s.lw(|w| w.close_cold_for_test());
            let want = s.catalog();
            let fs = s.fs.clone();
            let x = x.clone();
            let mut seen = 0;
            s.fs.before_call(
                move |who, call| {
                    if who == Who::Writer && call == super::fs::SimCall::Sync {
                        seen += 1;
                    }
                    seen == n
                },
                move || {
                    fs.crash(&mut |k| {
                        let mut x = x.lock().unwrap();
                        *x = x
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1_442_695_040_888_963_407);
                        ((*x >> 33) % k as u64) as usize
                    });
                },
            );
            let _ = s.index();
            assert_eq!(s.fs.hooks_pending(), 0, "sync {n}");
            drop(s.w.take());
            // The reader's open and `verify`, before any writer open frees
            // what nothing names.
            assert_eq!(problems(&s.path), vec![], "sync {n}");
            let f = crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read)
                .unwrap();
            let o = crate::archive::v6::log::open(&f, "t").unwrap();
            assert_eq!(segments_of(&o.catalog), segments_of(&want), "sync {n}");
            drop(f);
            s.reopen();
            drop(s.w.take());
            reads_as(&s.path, &want);
        }
    }
}

/// §R6.4, a writer open's frees deferred by a failed full sync: an unclean
/// end leaves a cold region that only an earlier base's `Index` named, a
/// writer open's region change frees it, and one of the open's syncs
/// fails, so the full sync before the remaining frees may be the one that
/// failed and the frees wait for the next completed change. The position
/// freed by the change, then reused by later commits, must not be freed
/// again: a tombstone over a region in use leaves references no header
/// resolves, and readers and writer opens fail.
#[test]
fn a_deferred_free_skips_a_position_freed_and_reused_since() {
    let mut fired = 0;
    for n in 1..12 {
        let mut s = Sim::new();
        let moved: Vec<u64> = s.parts().into_iter().flat_map(|p| p.1).collect();
        s.drop_segments(&moved);
        for q in 900..904 {
            s.put(q, 1 << 20);
        }
        s.power_loss(false);
        s.faults = Faults::none();
        s.fs.fail_nth_sync(Who::Writer, n);
        let Ok(o) = ArchiveMut::open_with_layout_faults(&s.path, LAYOUT, s.faults.clone()) else {
            continue;
        };
        s.w = Some(o);
        if s.fs.hooks_pending() > 0 {
            // The open made fewer than `n` syncs.
            break;
        }
        fired += 1;
        for q in 1000..1300 {
            s.put(q, 8);
        }
        let _ = s.index();
        for q in 1300..1308 {
            s.put(q, 700 << 10);
        }
        let want = s.catalog();
        s.power_loss(true);
        reads_as(&s.path, &want);
        let w = ArchiveMut::open_with_layout(&s.path, LAYOUT);
        assert!(w.is_ok(), "sync {n}: {:?}", w.err().map(|e| e.to_string()));
    }
    assert_eq!(fired, 5);
}

/// A xorshift generator for the random cases below.
struct Rng(u64);

impl Rng {
    fn n(&mut self, k: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % k
    }
}

/// A catalog's segments, as [`segments_of`] gives them.
type Segs = Vec<(u64, u64, i64, i64, u32, u32)>;

/// The `verify(Full)` problems of the file at `path`.
fn problems(path: &Path) -> Vec<crate::archive::Problem> {
    Archive::open(path)
        .unwrap()
        .verify(Depth::Full)
        .unwrap()
        .problems
}

/// §R9, a cold region's end: an `Index` writes new parts into the open
/// cold region, after parts the newest `Index` names, and the power fails
/// just before their sync, landing a random part of what was not synced.
/// The torn parts lie past the end the newest `Index`'s `Regions` section
/// gives the region, so `verify` reports nothing, before a writer open,
/// after one (which keeps the region, since it holds named parts), and
/// after later work and region changes. The landings run are those, of
/// the generator's first 49, that tear a part: a walk of the region to
/// the first record that does not check, as `verify` did, reports one.
#[test]
fn a_torn_part_after_named_parts_is_not_a_problem() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for i in 1..=49 {
        let mut x = rng.n(u64::MAX) | 1;
        if ![12, 28, 37, 49].contains(&i) {
            continue;
        }
        let mut s = Sim::new();
        s.segments(200, 300);
        let fs = Arc::clone(&s.fs);
        s.fs.before_call(
            |who, call| who == Who::Writer && call == super::fs::SimCall::Sync,
            move || {
                fs.crash(&mut |k| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    ((x >> 7) % k as u64) as usize
                })
            },
        );
        let _ = s.index();
        assert_eq!(s.fs.hooks_pending(), 0);
        drop(s.w.take());
        let p0 = problems(&s.path);
        s.reopen();
        drop(s.w.take());
        let p1 = problems(&s.path);
        s.reopen();
        for q in 1000..1012 {
            s.put(q, 700 << 10);
        }
        s.index().unwrap();
        drop(s.w.take());
        s.reopen();
        drop(s.w.take());
        let p2 = problems(&s.path);
        assert!(
            p0.is_empty() && p1.is_empty() && p2.is_empty(),
            "{p0:?} {p1:?} {p2:?}"
        );
    }
}

/// §R3's `end` of a cold region after a failed part: an `Index` writes new
/// parts into the open cold region, after parts the newest `Index` names,
/// and their sync fails. The parts are given up, and the next `Index`
/// gives the region the end it had before them, so that a power loss
/// that drops the failed parts leaves no record before that end that does
/// not check, and `verify` reports nothing.
#[test]
fn a_failed_part_does_not_move_its_cold_regions_end() {
    let mut s = Sim::new();
    s.segments(200, 300);
    let cold_before = cold(&s);
    s.fs.fail_nth_sync(Who::Writer, 1);
    assert!(s.index().is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    s.index().unwrap();
    assert!(cold(&s).contains(&cold_before[0]), "the region is kept");
    s.segment(3000).unwrap();
    let want = s.catalog();
    s.power_loss(false);
    reads_as(&s.path, &want);
}

/// Cold regions of at most `cap` bytes for writers this thread makes, until
/// dropped.
struct ColdCap;

impl Drop for ColdCap {
    fn drop(&mut self) {
        crate::archive::v6::writer::regions::set_cold_cap(None);
    }
}

fn cold_cap(cap: u64) -> ColdCap {
    crate::archive::v6::writer::regions::set_cold_cap(Some(cap));
    ColdCap
}

/// A writer with segments `0..300` whose last `Index` attempt opened a
/// cold region, failed to write its first part there, and then failed
/// the full sync before freeing that region (§R7.3). Sync markers are off
/// until it returns, so no record lies unsynced after the last commit and
/// the writer stays in the head region (§R6.4). The region is closed,
/// holds nothing, and is freed at the next free of closed cold regions.
/// Cold regions are capped at 3 KiB, so that an `Index`'s parts fill one.
fn with_an_unkept_cold_region() -> (ColdCap, Sim, u32) {
    let cap = cold_cap(3 << 10);
    let s = Sim::new();
    s.lw(|w| w.set_sync_markers_for_test(false));
    s.segments(200, 300);
    s.lw(|w| w.close_cold_for_test());
    let before = cold(&s);
    // The new cold region's header write, its sync, then its first part.
    s.fail_in(3);
    // The header's sync, then the full sync before the free.
    s.fs.fail_nth_sync(Who::Writer, 2);
    assert!(s.index().is_err());
    s.faults.set(None);
    assert_eq!(s.fs.hooks_pending(), 0);
    assert_eq!(s.lw(|w| w.pending_for_test()), "none");
    let new: Vec<u32> = cold(&s)
        .into_iter()
        .filter(|p| !before.contains(p))
        .collect();
    assert_eq!(new.len(), 1, "the closed region kept");
    s.lw(|w| w.set_sync_markers_for_test(true));
    (cap, s, new[0])
}

/// §R6.4 with parts, the full sync before a free (§R7.3): an `Index`'s
/// parts fill a cold region, the writer frees the closed cold region
/// nothing keeps, and the full sync before its tombstone fails while an
/// owed marker, unsynced, lies in the head region. The writer frees
/// nothing and leaves the head region, and the `Index` goes after the
/// change's header, not after the marker the failed sync may have
/// dropped: a power loss then leaves a file that `verify` finds nothing
/// in. Each sync of the `Index` fails in turn; the one that returns
/// success after a region change is the full sync's (with no failure the
/// writer stays in the head region, a failure of a sync before the free
/// returns an error, and the full sync is the last before the `Index`'s).
#[test]
fn a_failed_full_sync_before_a_free_leaves_the_head_region_before_the_index() {
    // With the cleaner on, the pass after the first commit cleans the
    // cold region of parts before the unkept one, frees the unkept one
    // and reuses its position for the rewritten parts.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let setup = |s: &Sim| {
        for q in 301..340 {
            s.put(q, 8);
        }
        s.end_before_a_page(430);
    };
    {
        let (_cap, s, unkept) = with_an_unkept_cold_region();
        setup(&s);
        let head = s.lw(|w| w.head_region());
        s.index().unwrap();
        assert!(!cold(&s).contains(&unkept), "freed");
        assert_eq!(s.lw(|w| w.head_region()), head, "no change");
    }
    let mut reached = 0;
    for n in 1..8 {
        let (_cap, mut s, unkept) = with_an_unkept_cold_region();
        setup(&s);
        let head = s.lw(|w| w.head_region());
        s.fs.fail_nth_sync(Who::Writer, n);
        let r = s.index();
        if s.fs.hooks_pending() > 0 {
            break;
        }
        if r.is_ok() && s.lw(|w| w.head_region()) != head {
            // The full sync failed: the writer left the head region before
            // the `Index`, and the change freed the closed region.
            reached += 1;
            assert_eq!(s.lw(|w| w.pending_for_test()), "none", "sync {n}");
            assert!(!cold(&s).contains(&unkept), "sync {n}");
        }
        // The cap may stop the writer: the setup's failure and this one
        // count toward it.
        let _ = s.segment(700);
        let want = s.catalog();
        s.power_loss(false);
        reads_as(&s.path, &want);
    }
    assert_eq!(reached, 1);
}

/// §R6.4's condition for leaving after a failed sync of the file: the head
/// region holds bytes past its last record whose sync returned. With sync
/// markers off, nothing lies unsynced after the last commit, so a failed
/// sync of an `Index`'s parts gives the parts up and leaves nothing to
/// lose in the head region: the writer stays there, and the next `Index`
/// goes in the same region. A power loss then leaves a file that `verify`
/// finds nothing in.
#[test]
fn a_failed_parts_sync_with_nothing_unsynced_stays_in_the_head_region() {
    let mut s = Sim::new();
    s.lw(|w| w.set_sync_markers_for_test(false));
    s.segments(200, 300);
    let head = s.lw(|w| w.head_region());
    assert_eq!(
        s.lw(|w| w.end_file_for_test()),
        s.lw(|w| w.synced_end_for_test())
    );
    // The parts' sync: the open cold region takes them.
    s.fs.fail_nth_sync(Who::Writer, 1);
    assert!(s.index().is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    assert_eq!(s.lw(|w| w.pending_for_test()), "none");
    s.index().unwrap();
    assert_eq!(s.lw(|w| w.head_region()), head);
    let want = s.catalog();
    s.power_loss(false);
    reads_as(&s.path, &want);
}

/// A file an unclean end left with a cold region that no `Index` lists:
/// an `Index` attempt opened it, synced its header and its parts, and its
/// own sync failed before the power went. Its segments, as a reader
/// reads them.
fn with_an_unlisted_cold_region() -> (Sim, Segs) {
    let mut s = Sim::new();
    s.segments(200, 300);
    s.lw(|w| w.close_cold_for_test());
    // The new cold region's header, its parts, then the `Index`.
    s.fs.fail_nth_sync(Who::Writer, 3);
    assert!(s.index().is_err());
    s.power_loss(false);
    assert_eq!(problems(&s.path), vec![], "before the open");
    let f = crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read).unwrap();
    let want = segments_of(&crate::archive::v6::log::open(&f, "t").unwrap().catalog);
    (s, want)
}

/// §R3, a cold region's `end`, at a writer open that finds a cold region
/// no `Index` lists ([`with_an_unlisted_cold_region`]): the `Index` of
/// the open's region change lists it with its header block's end until
/// the region is freed. The power fails just before each sync of the open
/// in turn, keeping nothing unsynced, all of it, or a random part, and
/// `verify` runs before any later writer open. Were the region listed with
/// the end 0, outside it, `verify` would report the `Index` of the change
/// whenever the tombstone that frees the region did not last.
#[test]
fn a_power_loss_during_the_open_that_frees_an_unlisted_cold_region() {
    let mut ran = 0;
    for n in 1..14u64 {
        for mode in 0..6u64 {
            let (s, want) = with_an_unlisted_cold_region();
            let fs = s.fs.clone();
            let mut seen = 0;
            s.fs.before_call(
                move |who, call| {
                    if who == Who::Writer && call == super::fs::SimCall::Sync {
                        seen += 1;
                    }
                    seen == n
                },
                move || {
                    let mut r = Rng(mode * 77 + 5);
                    fs.crash(&mut |k| match mode {
                        0 => 0,
                        1 => k - 1,
                        _ => r.n(k as u64) as usize,
                    })
                },
            );
            let o = ArchiveMut::open_with_layout(&s.path, LAYOUT);
            if s.fs.hooks_pending() > 0 {
                continue;
            }
            drop(o);
            ran += 1;
            assert_eq!(problems(&s.path), vec![], "sync {n}, mode {mode}");
            let f = crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read)
                .unwrap();
            let got = crate::archive::v6::log::open(&f, "t").unwrap().catalog;
            assert_eq!(segments_of(&got), want, "sync {n}, mode {mode}");
        }
    }
    assert!(ran > 0);
}

/// The same open ([`with_an_unlisted_cold_region`]) with one or two of
/// its syncs failing: `verify` reports nothing after the open, after a
/// commit and after the close, run before any later writer open.
#[test]
fn failed_syncs_at_the_open_that_frees_an_unlisted_cold_region() {
    let mut ran = 0;
    for a in 1..10u64 {
        for b in 0..4u64 {
            let (mut s, _) = with_an_unlisted_cold_region();
            s.faults = Faults::none();
            s.fs.fail_nth_sync(Who::Writer, a);
            if b > 0 {
                s.fs.fail_nth_sync(Who::Writer, a + b);
            }
            let Ok(w) = ArchiveMut::open_with_layout_faults(&s.path, LAYOUT, s.faults.clone())
            else {
                continue;
            };
            s.w = Some(w);
            if s.fs.hooks_pending() > 0 {
                continue;
            }
            ran += 1;
            assert_eq!(problems(&s.path), vec![], "fail {a}+{b}: after the open");
            let _ = s.segment(5000);
            assert_eq!(problems(&s.path), vec![], "fail {a}+{b}: after a commit");
            drop(s.w.take());
            assert_eq!(problems(&s.path), vec![], "fail {a}+{b}: after the close");
        }
    }
    assert!(ran > 0);
}

/// §R2.2's `prev_abandoned` after a failed full sync in a region change:
/// a commit that does not fit the head region makes a change, whose
/// `prepare_parts` frees the closed cold region nothing keeps
/// ([`with_an_unkept_cold_region`]); each sync of the commit fails in
/// turn. When the full sync before the free fails with records unsynced
/// in the head region, `prepare_parts` returns success and the writer
/// leaves the region after a failed sync: the new head region's header
/// says so, as the count of regions abandoned does.
#[test]
fn prev_abandoned_after_a_failed_full_sync_in_a_change() {
    // With the cleaner on, a pass cleans a cold region of parts after the
    // commit: its syncs come before the one this test fails, and it frees
    // the unkept region in place of the change.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    use crate::archive::v6::region::Vector;
    let mut reached = 0;
    for n in 1..9 {
        let (_cap, s, _) = with_an_unkept_cold_region();
        for q in 301..340 {
            s.put(q, 8);
        }
        let mut q = 5000;
        while s.lw(|w| w.end_file_for_test()) % (4 << 20) < (3 << 20) {
            s.put(q, 500 << 10);
            q += 1;
        }
        let head = s.lw(|w| w.head_region());
        let abandoned = || s.lw(|w| w.region_stats().unwrap().regions_abandoned);
        let a0 = abandoned();
        s.fs.fail_nth_sync(Who::Writer, n);
        let op = Op::Segment(SegmentOp {
            source_id: s.src,
            stream_id: s.stream,
            seq: q,
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
            dropped_leading: 0,
            data: vec![7; 1300 << 10],
            index: None,
        });
        let _ = s.lw(|w| w.commit(&[op]));
        if s.fs.hooks_pending() > 0 {
            break;
        }
        let a1 = abandoned();
        let f =
            crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read).unwrap();
        let uuid = s.lw(|w| w.header().file_uuid);
        let v = Vector::read(&f, 4 << 20, &uuid).unwrap().unwrap();
        let h = *v.newest_head().unwrap();
        if h.seq != head.1 && a1 > a0 {
            reached += 1;
            assert!(h.prev.unwrap().abandoned, "sync {n}: {:?}", h.prev);
        }
    }
    assert!(reached > 0);
}

/// Makes the power fail just before the writer's `n`th sync from now,
/// keeping nothing unsynced (`mode` 0), all of it (1), or a random part
/// that `seed` picks (any other `mode`).
fn power_loss_before_sync(fs: &Arc<SimFs>, n: u64, mode: u64, seed: u64) {
    let f = Arc::clone(fs);
    let mut seen = 0;
    fs.before_call(
        move |who, call| {
            if who == Who::Writer && call == super::fs::SimCall::Sync {
                seen += 1;
            }
            seen == n
        },
        move || {
            let mut r = Rng(seed);
            f.crash(&mut |k| match mode {
                0 => 0,
                1 => k - 1,
                _ => r.n(k as u64) as usize,
            })
        },
    );
}

/// The segments a reader opens at `path`.
fn segments_at(path: &Path) -> Segs {
    let f = crate::archive::v6::sys::open(path, crate::archive::v6::sys::OpenHow::Read).unwrap();
    segments_of(&crate::archive::v6::log::open(&f, "t").unwrap().catalog)
}

/// §R3, the `end` a writer open gives a region the newest `Index` does
/// not list: an `Index` attempt opens a cold region and syncs its header,
/// and its `f`th sync fails (1 the header's, 2 the parts', 3 the
/// `Index`'s); the process is killed, so the parts written after a failed
/// sync still read from the page cache. A writer open follows, during
/// which the power fails just before its `n`th sync, keeping nothing
/// unsynced, all of it, or a random part. The `Index` of the open's region
/// change lists the region until its tombstone is durable; were its `end`
/// taken from the records that read at the open, past what the disk
/// holds, `verify` would report the region's records as stopping before
/// that end. `verify` and the segments are checked before any later open.
#[test]
fn a_kill_after_a_failed_index_sync_then_a_power_loss_in_the_open() {
    let mut ran = 0;
    for f in 1..4u64 {
        for n in 1..12u64 {
            for mode in 0..6u64 {
                let mut s = Sim::new();
                s.segments(200, 300);
                s.lw(|w| w.close_cold_for_test());
                s.fs.fail_nth_sync(Who::Writer, f);
                assert!(s.index().is_err());
                s.kill();
                let want = segments_at(&s.path);
                assert_eq!(problems(&s.path), vec![], "sync {f}: before the open");
                power_loss_before_sync(&s.fs, n, mode, mode * 77 + 5);
                let o = ArchiveMut::open_with_layout(&s.path, LAYOUT);
                if s.fs.hooks_pending() > 0 {
                    continue;
                }
                drop(o);
                ran += 1;
                let ctx = format!("failed sync {f}, power loss at sync {n}, mode {mode}");
                assert_eq!(problems(&s.path), vec![], "{ctx}");
                assert_eq!(segments_at(&s.path), want, "{ctx}");
            }
        }
    }
    assert!(ran >= 100, "{ran}");
}

/// §R3, as above, with no failed sync in the attempt: the process is
/// killed at the `k`th file call of an `Index` attempt, which may leave
/// parts written and not synced. The next writer open's first sync fails,
/// and the open with it, so nothing it read is made durable; the open
/// after that loses power just before its `n`th sync, keeping only what
/// was synced. `verify` and the segments are checked before any later
/// open.
#[test]
fn a_kill_in_an_index_then_a_failed_open_then_a_power_loss_in_the_next() {
    let (mut refused, mut ran) = (0, 0);
    for k in 1..9u64 {
        for n in 1..9u64 {
            let mut s = Sim::new();
            s.segments(200, 300);
            s.lw(|w| w.close_cold_for_test());
            s.faults.set(Some(Fault::FailFrom {
                at: s.faults.count() + k,
            }));
            if s.index().is_ok() {
                continue;
            }
            s.kill();
            let want = segments_at(&s.path);
            s.fs.fail_nth_sync(Who::Writer, 1);
            if ArchiveMut::open_with_layout(&s.path, LAYOUT).is_ok() {
                continue;
            }
            refused += 1;
            power_loss_before_sync(&s.fs, n, 0, 0);
            let o = ArchiveMut::open_with_layout(&s.path, LAYOUT);
            if s.fs.hooks_pending() > 0 {
                continue;
            }
            drop(o);
            ran += 1;
            let ctx = format!("killed at call {k}, power loss at sync {n}");
            assert_eq!(problems(&s.path), vec![], "{ctx}");
            assert_eq!(segments_at(&s.path), want, "{ctx}");
        }
    }
    assert!(refused > 0 && ran >= 40, "refused {refused}, ran {ran}");
}

/// §R2.2's `prev_abandoned` through the `Leave` arm of a region change,
/// in a file of many regions and no test hook owing the change: a commit
/// that does not fit the head region makes a change, one of whose calls
/// fails before the new header (`k`th call from the commit), so the change
/// is owed with nothing yet abandoned. The retry's `n`th sync fails after
/// the head region has records unsynced, so the writer leaves it after a
/// failed sync; the commit after that makes the change. Its header says
/// the region was left after a failed sync.
#[test]
fn the_leave_arm_after_a_failed_sync_in_the_retry() {
    use crate::archive::v6::region::Vector;
    let mut reached = 0;
    for k in 1..4 {
        for n in 1..3 {
            let s = Sim::new();
            for x in 6000..6045 {
                s.put(x, 1300 << 10);
            }
            s.segments(200, 300);
            s.lw(|w| w.close_cold_for_test());
            let mut q = 5000;
            while s.lw(|w| w.end_file_for_test()) % (4 << 20) < (3 << 20) {
                s.put(q, 500 << 10);
                q += 1;
            }
            assert!(s.lw(|w| w.regions_in_use_for_test()).len() >= 12);
            let big = |q: u64| {
                let op = Op::Segment(SegmentOp {
                    source_id: s.src,
                    stream_id: s.stream,
                    seq: q,
                    rows: 1,
                    first_ts: q as i64 * 10,
                    last_ts: q as i64 * 10 + 5,
                    dropped_leading: 0,
                    data: vec![7; 1300 << 10],
                    index: None,
                });
                s.lw(|w| w.commit(&[op]))
            };
            s.fail_in(k);
            let first = big(q);
            s.faults.set(None);
            if first.is_ok() || s.lw(|w| w.pending_for_test()) != "leave" {
                continue;
            }
            s.fs.fail_nth_sync(Who::Writer, n);
            let _ = big(q);
            let left = s.lw(|w| w.pending_for_test()) == "leave";
            let made = big(q + 1).is_ok();
            assert_eq!(problems(&s.path), vec![], "call {k}, sync {n}");
            if !(left && made) {
                continue;
            }
            reached += 1;
            let f = crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read)
                .unwrap();
            let uuid = s.lw(|w| w.header().file_uuid);
            let v = Vector::read(&f, 4 << 20, &uuid).unwrap().unwrap();
            let h = *v.newest_head().unwrap();
            assert!(
                h.prev.unwrap().abandoned,
                "call {k}, sync {n}: {:?}",
                h.prev
            );
        }
    }
    assert!(reached > 0);
}

/// `before`'s segments after `ops`, as a commit of them that landed would
/// leave them.
fn applied(before: &Segs, ops: &[Op<Vec<u8>>]) -> Segs {
    let mut m: std::collections::BTreeMap<u64, _> = before.iter().map(|x| (x.0, *x)).collect();
    for op in ops {
        match op {
            Op::Segment(g) => {
                let crc = crc32c::crc32c(&g.data);
                let len = g.data.len() as u32;
                m.insert(g.seq, (g.seq, g.rows, g.first_ts, g.last_ts, len, crc));
            }
            Op::DropSegments { segments, .. } => {
                for x in segments {
                    m.remove(&x.1);
                }
            }
            _ => {}
        }
    }
    m.into_values().collect()
}

/// One seed of [`random_work_with_verify_after_every_end`]: `steps` random
/// operations. An error says what went wrong and the steps before it.
fn random_work(seed: u64, steps: u64) -> Result<[u64; 3], String> {
    // The `MoveBlobs`, `CarryCallerRows` and `CarryDocument` commits that
    // returned.
    let mut cleaning = [0u64; 3];
    let mut caller_ts = 0i64;
    let mut docs = 0u64;
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let caps = [Some(3 << 10), Some(8 << 10), Some(40 << 10), None];
    let _cap = ColdCap;
    crate::archive::v6::writer::regions::set_cold_cap(caps[rng.n(4) as usize]);
    let mut s = Sim::new();
    let mut q = 1000u64;
    // The segments a reader may find: what the last commit that returned
    // left, and each failed commit's after it.
    let mut alts: Vec<Segs> = vec![segments_of(&s.catalog())];
    let mut log: Vec<String> = vec![];
    let fail = |step: u64, what: String, log: &[String]| {
        format!("step {step}: {what}\n   {}", log.join("\n   "))
    };
    let seg = |s: &Sim, q: u64, len: usize| {
        Op::Segment(SegmentOp {
            source_id: s.src,
            stream_id: s.stream,
            seq: q,
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
            dropped_leading: 0,
            data: vec![7; len],
            index: None,
        })
    };
    let verify = |p: &Path, step: u64, when: &str, log: &[String]| -> Result<(), String> {
        let found: Vec<_> = problems(p)
            .into_iter()
            .filter(|p| !matches!(p, crate::archive::Problem::LostSyncMarker { .. }))
            .collect();
        if found.is_empty() {
            Ok(())
        } else {
            Err(fail(step, format!("{when}: {found:?}"), log))
        }
    };
    for step in 0..steps {
        if rng.n(6) == 0 && s.fs.hooks_pending() == 0 {
            let n = 1 + rng.n(8);
            s.fs.fail_nth_sync(Who::Writer, n);
            log.push(format!("fail sync {n}"));
        } else if rng.n(12) == 0 {
            let n = 1 + rng.n(10);
            s.fail_in(n);
            log.push(format!("fail call {n}"));
        } else if rng.n(10) == 0 && s.fs.hooks_pending() == 0 {
            let (n, mode, x) = (1 + rng.n(6), rng.n(4), rng.n(u64::MAX) | 1);
            power_loss_before_sync(&s.fs, n, mode, x);
            log.push(format!("power loss at sync {n}, mode {mode}"));
        }
        let crashes = s.fs.stats().crashes;
        let mut end = false;
        let mut ops: Vec<Op<Vec<u8>>> = vec![];
        match rng.n(100) {
            0..=34 => {
                let k = 1 + rng.n(30);
                ops = (q..q + k).map(|x| seg(&s, x, 8)).collect();
                q += k;
            }
            35..=54 => {
                ops = vec![seg(&s, q, 1 + rng.n(3 << 19) as usize)];
                q += 1;
            }
            55..=69 => {
                let c = segments_of(&s.catalog());
                let k = 1 + rng.n(c.len() as u64 / 3 + 1) as usize;
                let m = 1 + rng.n(3);
                let mut d: Vec<(u32, u64)> = c
                    .iter()
                    .filter(|x| x.0 % m == 0)
                    .take(k)
                    .map(|x| (s.stream, x.0))
                    .collect();
                if d.len() + 5 > c.len() {
                    d.truncate(c.len() / 2);
                }
                if !d.is_empty() {
                    ops = vec![Op::DropSegments {
                        source_id: s.src,
                        segments: d,
                    }];
                }
            }
            70..=76 => {
                let r = s.index().map_err(|e| e.to_string());
                log.push(format!("index {r:?}"));
            }
            77..=79 => {
                // Up to three segments' data to cold regions: segments
                // too large for the cap are refused with nothing written.
                let c = segments_of(&s.catalog());
                if !c.is_empty() {
                    let moves: Vec<(u32, u32, u64, u8)> = (0..1 + rng.n(3))
                        .map(|_| {
                            let seq = c[rng.n(c.len() as u64) as usize].0;
                            (s.src, s.stream, seq, crate::archive::v6::ops::MOVE_DATA)
                        })
                        .collect();
                    let r = s.lw(|w| w.move_blobs(&moves));
                    cleaning[0] += u64::from(r.is_ok());
                    log.push(format!("move {moves:?}: {r:?}"));
                }
            }
            80..=81 => {
                let rows: Vec<(i64, Vec<u8>)> = (0..1 + rng.n(4))
                    .map(|k| (caller_ts + k as i64, vec![k as u8; 5]))
                    .collect();
                caller_ts += rows.len() as i64;
                ops = vec![Op::CallerRows {
                    source_id: s.src,
                    name: "c".into(),
                    rows,
                }];
            }
            82..=83 => {
                let through = rng.n(caller_ts as u64 + 1) as i64;
                let r = s.lw(|w| w.carry_caller_rows(s.src, "c", through));
                cleaning[1] += u64::from(r.is_ok());
                log.push(format!("carry caller rows through {through}: {r:?}"));
            }
            84..=85 => {
                docs += 1;
                ops = vec![Op::PutDocument(crate::archive::v6::ops::PutDocument {
                    uuid: format!("doc {docs}"),
                    kind: "k".into(),
                    name: format!("d{}", docs % 3),
                    content: Some(("s".into(), format!("\"body {docs}\"").into_bytes())),
                    created_wall_ns: docs as i64,
                    supersedes: None,
                })];
            }
            86..=87 => {
                let uuids: Vec<String> = s
                    .catalog()
                    .documents
                    .iter()
                    .map(|d| d.uuid.clone())
                    .collect();
                if !uuids.is_empty() {
                    let u = uuids[rng.n(uuids.len() as u64) as usize].clone();
                    let r = s.lw(|w| w.carry_document(&u));
                    cleaning[2] += u64::from(r.is_ok());
                    log.push(format!("carry document {u}: {r:?}"));
                }
            }
            _ => end = true,
        }
        if !ops.is_empty() {
            let before = segments_of(&s.catalog());
            match s.lw(|w| w.commit(&ops)) {
                Ok(()) => {
                    alts = vec![segments_of(&s.catalog())];
                    log.push(format!("{} ops", ops.len()));
                }
                Err(e) => {
                    alts.push(applied(&before, &ops));
                    log.push(format!("{} ops: {e}", ops.len()));
                }
            }
        }
        // A power loss armed earlier, in a writer open that made fewer
        // syncs, can fire here too: it is an end all the same.
        let crashed = s.fs.stats().crashes > crashes;
        if crashed {
            drop(s.w.take());
            log.push("the power failed".into());
            end = true;
        }
        if !end {
            if s.lw(|w| w.pending_for_test()) == "none" {
                verify(&s.path, step, "with the writer open", &log)?;
            }
            continue;
        }
        if !crashed {
            let how = rng.n(4);
            match how {
                0 => drop(s.w.take()),
                1 => s.kill(),
                2 => s.power_loss(false),
                _ => {
                    let mut r = Rng(rng.n(u64::MAX) | 1);
                    s.fs.crash(&mut |k| r.n(k as u64) as usize);
                    drop(s.w.take());
                }
            }
            log.push(format!("end {how}"));
        }
        let mut opened = false;
        for _ in 0..8 {
            // A reader and `verify` before any writer open.
            match std::panic::catch_unwind(|| segments_at(&s.path)) {
                Err(_) => return Err(fail(step, "a reader fails".into(), &log)),
                Ok(g) if !alts.contains(&g) => {
                    return Err(fail(step, "a reader's segments differ".into(), &log))
                }
                _ => {}
            }
            verify(&s.path, step, "after an end", &log)?;
            if rng.n(4) == 0 && s.fs.hooks_pending() == 0 {
                let (n, mode, x) = (1 + rng.n(7), rng.n(4), rng.n(u64::MAX) | 1);
                power_loss_before_sync(&s.fs, n, mode, x);
            }
            let crashes = s.fs.stats().crashes;
            s.faults = Faults::none();
            let o = ArchiveMut::open_with_layout_faults(&s.path, LAYOUT, s.faults.clone());
            if s.fs.stats().crashes > crashes {
                log.push("the power failed in a writer open".into());
                continue;
            }
            match o {
                Ok(w) => {
                    s.w = Some(w);
                    opened = true;
                    break;
                }
                Err(e) => log.push(format!("open: {e}")),
            }
        }
        if !opened {
            return Err(fail(step, "no writer open in 8".into(), &log));
        }
        let now = segments_of(&s.catalog());
        if !alts.contains(&now) {
            return Err(fail(step, "the writer's segments differ".into(), &log));
        }
        alts = vec![now];
        s.live_checks();
    }
    Ok(cleaning)
}

/// Random commits, drops, `Index`es, moves of segments' data, caller rows
/// and their carries, documents and their carries, closes, kills and power
/// losses, with
/// failed calls and syncs and power losses inside an operation or a
/// writer open, on cold regions of random caps. After every end, before
/// any writer open, a reader must find the segments of the last commit
/// that returned or of a failed one after it, and `verify(Full)` must
/// report nothing but lost sync markers; with the writer open and no
/// change owed, so must `verify`. Run seeds `FROM..TO` (default 1..40)
/// of `STEPS` operations (default 120) each:
///
/// `FROM=260 TO=310 cargo test --release --all-features --lib
/// random_work_with_verify_after_every_end -- --ignored --nocapture`
#[test]
#[ignore = "slow: run by hand"]
fn random_work_with_verify_after_every_end() {
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (from, to, steps) = (env("FROM", 1), env("TO", 40), env("STEPS", 120));
    let mut bad = vec![];
    let (mut seeds, mut commits) = ([0u64; 3], [0u64; 3]);
    for seed in from..to {
        let r = std::panic::catch_unwind(|| random_work(seed, steps));
        let e = match r {
            Ok(Ok(c)) => {
                for k in 0..3 {
                    seeds[k] += u64::from(c[k] > 0);
                    commits[k] += c[k];
                }
                continue;
            }
            Ok(Err(e)) => e,
            Err(p) => format!(
                "panic: {}",
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            ),
        };
        let lines: Vec<&str> = e.lines().collect();
        let tail = &lines[lines.len().saturating_sub(12).max(1)..];
        println!("seed {seed}: {}\n{}", lines[0], tail.join("\n"));
        bad.push(seed);
    }
    println!(
        "seeds with a MoveBlobs, CarryCallerRows, CarryDocument that returned: {seeds:?}, \
         commits {commits:?}"
    );
    println!("{} bad of {from}..{to}: {bad:?}", bad.len());
    assert!(bad.is_empty(), "{bad:?}");
}
