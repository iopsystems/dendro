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

/// The same with the full sync before a free (§R7.3): a cold region fills
/// while an `Index`'s parts are written, the writer frees the closed cold
/// regions nothing keeps, and the full sync before their tombstones
/// fails, an owed marker unsynced in the head region. The writer frees
/// nothing and leaves the head region.
#[test]
fn a_failed_full_sync_before_a_free_leaves_the_head_region() {
    struct Cap;
    impl Drop for Cap {
        fn drop(&mut self) {
            crate::archive::v6::writer::regions::set_cold_cap(None);
        }
    }
    let mut left = 0;
    for n in 1..9 {
        crate::archive::v6::writer::regions::set_cold_cap(Some(3 << 10));
        let _cap = Cap;
        let mut s = Sim::new();
        s.segments(200, 300);
        s.lw(|w| w.force_region_change());
        s.segment(300).unwrap();
        s.drop_segments(&(0..150).collect::<Vec<_>>());
        s.index().unwrap();
        for q in 301..420 {
            s.put(q, 8);
        }
        s.end_before_a_page(430);
        s.fs.fail_nth_sync(Who::Writer, n);
        let failed = s.index().is_err();
        if s.lw(|w| w.pending_for_test()) == "leave" {
            left += 1;
        }
        assert!(failed || s.fs.hooks_pending() == 1, "sync {n}");
        let _ = s.segment(700);
        let want = s.catalog();
        s.power_loss(false);
        reads_as(&s.path, &want);
    }
    assert!(left > 0);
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
            // The reader's open, before any writer open frees what nothing
            // names: a torn part that no `Index` names, in a cold region
            // that no `Index` lists, is reported by `verify` until then.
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

/// The segments a failed commit leaves if it persisted: `before` with
/// `ops` applied.
type Segs = Vec<(u64, u64, i64, i64, u32, u32)>;

fn applied(before: &Segs, ops: &[Op<Vec<u8>>]) -> Segs {
    let mut m: std::collections::BTreeMap<u64, _> = before.iter().map(|x| (x.0, *x)).collect();
    for op in ops {
        match op {
            Op::Segment(g) => {
                let crc = crc32c::crc32c(&g.data);
                m.insert(
                    g.seq,
                    (
                        g.seq,
                        g.rows,
                        g.first_ts,
                        g.last_ts,
                        g.data.len() as u32,
                        crc,
                    ),
                );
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

/// Random commits, drops, `Index`es and ends (a drop, a kill, a power loss
/// keeping what was synced or a random part of the rest), with failed
/// writes and syncs, small cold regions so that they fill and close, and
/// a writer open after each end, one of whose syncs may fail. After each
/// end a reader opens one of the catalogs the writer acknowledged or
/// attempted, and while no change is owed `verify(Full)` finds nothing.
/// `PARTS_FAULT_SEEDS` sets the number of seeds (12 by default). Ignored
/// by default for its time: each seed runs some seconds in a debug build.
#[test]
#[ignore = "slow; run with --ignored"]
fn random_faults_and_ends_with_parts() {
    struct Cap;
    impl Drop for Cap {
        fn drop(&mut self) {
            crate::archive::v6::writer::regions::set_cold_cap(None);
        }
    }
    let seeds: u64 = std::env::var("PARTS_FAULT_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(12);
    for seed in 1..=seeds {
        crate::archive::v6::writer::regions::set_cold_cap(Some(8 << 10));
        let _cap = Cap;
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut s = Sim::new();
        let mut q = 1000u64;
        // The catalogs the file may hold: the last acknowledged one, or
        // one a failed commit after it would leave.
        let mut alts: Vec<Segs> = vec![segments_of(&s.catalog())];
        let mut log: Vec<String> = vec![];
        let seg = |s: &Sim, q: u64, len: usize| -> Op<Vec<u8>> {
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
        for step in 0..100 {
            let ctx = |log: &[String]| format!("seed {seed} step {step}:\n{}", log.join("\n"));
            if rng.n(6) == 0 && s.w.is_some() && s.fs.hooks_pending() == 0 {
                let n = 1 + rng.n(8);
                s.fs.fail_nth_sync(Who::Writer, n);
                log.push(format!("fail sync {n}"));
            } else if rng.n(12) == 0 {
                let n = 1 + rng.n(10);
                s.fail_in(n);
                log.push(format!("fail call {n}"));
            }
            let ops: Vec<Op<Vec<u8>>> = match rng.n(100) {
                0..=34 => {
                    let k = 1 + rng.n(30);
                    let ops = (q..q + k).map(|x| seg(&s, x, 8)).collect();
                    q += k;
                    ops
                }
                35..=54 => {
                    q += 1;
                    vec![seg(&s, q - 1, 1 + rng.n(3 << 19) as usize)]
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
                    if d.is_empty() {
                        continue;
                    }
                    vec![Op::DropSegments {
                        source_id: s.src,
                        segments: d,
                    }]
                }
                70..=82 => {
                    let r = s.index().map_err(|e| e.to_string());
                    log.push(format!("index {r:?}"));
                    vec![]
                }
                _ => {
                    let how = rng.n(4);
                    match how {
                        0 => drop(s.w.take()),
                        1 => s.kill(),
                        2 => s.power_loss(false),
                        _ => {
                            let mut x = rng.n(u64::MAX) | 1;
                            s.fs.crash(&mut |k| {
                                x ^= x << 13;
                                x ^= x >> 7;
                                x ^= x << 17;
                                (x % k as u64) as usize
                            });
                            drop(s.w.take());
                        }
                    }
                    log.push(format!("end {how}"));
                    let f = crate::archive::v6::sys::open(
                        &s.path,
                        crate::archive::v6::sys::OpenHow::Read,
                    )
                    .unwrap();
                    let got = crate::archive::v6::log::open(&f, "t")
                        .map(|o| segments_of(&o.catalog))
                        .unwrap_or_else(|e| panic!("{e}; {}", ctx(&log)));
                    assert!(alts.contains(&got), "{}", ctx(&log));
                    let mut opened = None;
                    for _ in 0..6 {
                        s.faults = Faults::none();
                        match ArchiveMut::open_with_layout_faults(&s.path, LAYOUT, s.faults.clone())
                        {
                            Ok(w) => {
                                opened = Some(w);
                                break;
                            }
                            Err(e) => log.push(format!("open: {e}")),
                        }
                    }
                    s.w = Some(opened.unwrap_or_else(|| panic!("no open; {}", ctx(&log))));
                    let now = segments_of(&s.catalog());
                    assert!(alts.contains(&now), "{}", ctx(&log));
                    alts = vec![now];
                    s.live_checks();
                    vec![]
                }
            };
            if !ops.is_empty() {
                let before = segments_of(&s.catalog());
                match s.lw(|w| w.commit(&ops)) {
                    Ok(()) => {
                        alts = vec![segments_of(&s.catalog())];
                        log.push(format!("{} ops ok", ops.len()));
                    }
                    Err(e) => {
                        alts.push(applied(&before, &ops));
                        log.push(format!("{} ops: {e}", ops.len()));
                    }
                }
            }
            if s.lw(|w| w.pending_for_test()) == "none" {
                let db = Archive::open(&s.path).unwrap_or_else(|e| panic!("{e}; {}", ctx(&log)));
                let p = db.verify(Depth::Full).unwrap().problems;
                assert!(p.is_empty(), "{p:?}; {}", ctx(&log));
            }
        }
    }
}
