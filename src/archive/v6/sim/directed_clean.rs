//! Directed crash cases of the operations a cleaning writes
//! (FORMAT-v6-regions §R7.4 step 3 and its paragraphs on a cleaning that
//! stops, §R7.2's holds, and the §R12 rows on cleaning), on the simulated
//! filesystem: a failed `Blobs` write or sync, a failed `MoveBlobs`
//! commit, a kill between them, and a power loss inside the next writer
//! open, each with `verify` run before any later open. A `MoveBlobs`
//! changes no bytes a read returns, so every case checks that a reader
//! reads the same segments, whichever of the catalogs before and after the
//! move the file holds.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::fs::{CrashMode, FullVolume, SimCall, SimFs, Who};
use crate::archive::v6::catalog::Catalog;
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::v6::ops::{Op, SegmentOp, MOVE_DATA, MOVE_INDEX};
use crate::archive::v6::region::{seq_of, Role};
use crate::archive::{Archive, ArchiveMut, Depth, Layout, Problem, SegmentMeta, SourceMeta};

const LAYOUT: Layout = Layout::Regions {
    region_bytes: 4 << 20,
};

struct Rng(u64);

impl Rng {
    fn n(&mut self, k: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % k
    }
}

/// A writer on the simulated filesystem with one source and one stream of
/// segments `0..40`, each with a caller index, and an `Index` after them.
struct Sim {
    fs: Arc<SimFs>,
    path: PathBuf,
    faults: Faults,
    w: Option<ArchiveMut>,
    src: u32,
    stream: u32,
}

fn data(seq: u64) -> Vec<u8> {
    format!("segment {seq} {}", "d".repeat(seq as usize % 40)).into_bytes()
}

fn index(seq: u64) -> Vec<u8> {
    format!("caller index {seq}").into_bytes()
}

impl Sim {
    fn new() -> Sim {
        let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
        let path = fs.path("c.dendro");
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
        w.insert_segment_with_index(id, "s", 0, &m, &data(0), Some(&index(0)))
            .unwrap();
        let (src, stream) = w.with_log_writer(|lw| {
            let (&src, s) = lw.catalog().sources.iter().next().unwrap();
            (src, s.stream_id("s").unwrap())
        });
        let s = Sim {
            fs,
            path,
            faults,
            w: Some(w),
            src,
            stream,
        };
        let ops: Vec<Op<Vec<u8>>> = (1..40)
            .map(|seq| {
                Op::Segment(SegmentOp {
                    source_id: src,
                    stream_id: stream,
                    seq,
                    rows: 1,
                    first_ts: seq as i64 * 10,
                    last_ts: seq as i64 * 10 + 5,
                    dropped_leading: 0,
                    data: data(seq),
                    index: Some(index(seq)),
                })
            })
            .collect();
        s.lw(|w| w.commit(&ops)).unwrap();
        s.lw(|w| w.write_index()).unwrap();
        s
    }

    fn lw<T>(&self, f: impl FnOnce(&mut crate::archive::v6::writer::LogWriter) -> T) -> T {
        self.w.as_ref().expect("a writer").with_log_writer(f)
    }

    fn move_blobs(&self, seqs: &[u64]) -> crate::error::Result<()> {
        let list: Vec<_> = seqs
            .iter()
            .flat_map(|&q| {
                [
                    (self.src, self.stream, q, MOVE_DATA),
                    (self.src, self.stream, q, MOVE_INDEX),
                ]
            })
            .collect();
        self.lw(|w| w.move_blobs(&list))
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

    /// Fail the `k`th counted call from now (1 is the next) at the `sys`
    /// layer.
    fn fail_in(&self, k: u64) {
        self.faults.set(Some(Fault::Fail {
            at: self.faults.count() + k,
        }));
    }

    fn reopen(&mut self) {
        self.faults = Faults::none();
        self.w = Some(
            ArchiveMut::open_with_layout_faults(&self.path, LAYOUT, self.faults.clone()).unwrap(),
        );
    }

    fn live_checks(&self) {
        self.lw(|w| assert_eq!(*w.region_live(), w.region_live_rebuilt()));
    }

    /// The `seq`s of the cold regions the writer has in use.
    fn colds(&self) -> Vec<u64> {
        self.lw(|w| w.regions_in_use_for_test())
            .into_iter()
            .filter(|u| u.2 == Role::Cold)
            .map(|u| u.1)
            .collect()
    }
}

/// A segment's seq, rows, first and last ts, data length and CRC, and
/// caller index length and CRC.
type Seg = (u64, u64, i64, i64, u32, u32, Option<(u32, u32)>);

/// A catalog's segments with their blobs' lengths and CRCs: equal before
/// and after a move.
fn segments_of(c: &Catalog) -> Vec<Seg> {
    c.sources
        .values()
        .flat_map(|s| s.streams.values())
        .flat_map(|st| st.segments.iter())
        .map(|(&q, g)| {
            (
                q,
                g.rows,
                g.first_ts,
                g.last_ts,
                g.data.len,
                g.data.crc,
                g.index.map(|i| (i.len, i.crc)),
            )
        })
        .collect()
}

fn problems(path: &Path) -> Vec<Problem> {
    Archive::open(path)
        .unwrap()
        .verify(Depth::Full)
        .unwrap()
        .problems
}

/// A reader of `path` verifies with nothing reported, opens a catalog
/// with `before`'s segments, and reads every segment's bytes. Returns
/// whether the catalog is `before` itself, not the one a move made.
fn reads_same(path: &Path, before: &Catalog, what: &str) -> bool {
    assert_eq!(problems(path), vec![], "{what}");
    let f = crate::archive::v6::sys::open(path, crate::archive::v6::sys::OpenHow::Read).unwrap();
    let c = crate::archive::v6::log::open(&f, "t").unwrap().catalog;
    drop(f);
    assert_eq!(segments_of(&c), segments_of(before), "{what}");
    let db = Archive::open(path).unwrap();
    for q in 0..40u64 {
        assert_eq!(
            db.read_segment_bytes(1, "s", q).unwrap(),
            Some(data(q)),
            "{what}: segment {q}"
        );
        assert_eq!(
            db.read_segment_indexes(1, "s").unwrap()[q as usize].1,
            Some(index(q)),
            "{what}: caller index {q}"
        );
    }
    c == *before
}

/// A power loss inside the next writer open, just before its `n`th sync,
/// keeping nothing unsynced (`mode` 0), everything (1), or a random part.
/// Returns whether the hook ran.
fn open_with_power_loss(s: &Sim, n: u64, mode: u64) -> bool {
    let fs = s.fs.clone();
    let mut seen = 0;
    s.fs.before_call(
        move |who, call| {
            if who == Who::Writer && call == SimCall::Sync {
                seen += 1;
            }
            seen == n
        },
        move || {
            let mut r = Rng(mode * 7919 + n * 31 + 1);
            fs.crash(&mut |k| match mode {
                0 => 0,
                1 => k - 1,
                _ => r.n(k as u64) as usize,
            })
        },
    );
    let o = ArchiveMut::open_with_layout(&s.path, LAYOUT);
    let ran = s.fs.hooks_pending() == 0;
    if !ran {
        // The open made fewer syncs: take the hook back.
        s.fs.clear_hooks();
    }
    drop(o);
    ran
}

/// What a case ended with, for the counts the tests assert on.
#[derive(Default, Debug)]
struct Seen {
    cases: usize,
    before: usize,
    after: usize,
    losses_in_open: usize,
}

/// One case: a `MoveBlobs` of segments 3 and 4 whose `k`th counted call
/// fails, then the writer is killed, then a power loss inside the next
/// writer open at its `n`th sync in `mode`. `verify` runs after the kill
/// and the power loss, before any later writer open, and after a writer
/// open, a commit and a close.
fn fail_kill_lose(k: u64, n: u64, mode: u64, open_first: bool, seen: &mut Seen) {
    let mut s = Sim::new();
    if open_first {
        // A cold region already open, so the first call is a `Blobs`
        // write rather than a cold header's.
        s.move_blobs(&[1]).unwrap();
    }
    let before = s.catalog();
    s.fail_in(k);
    let failed = s.move_blobs(&[3, 4]).is_err();
    s.faults.set(None);
    let after_or_before = s.catalog();
    if !failed {
        return;
    }
    assert_eq!(after_or_before, before, "a failed move leaves the catalog");
    let what = format!("k {k} n {n} mode {mode} open_first {open_first}");
    s.kill();
    // After the kill, before any writer open.
    reads_same(&s.path, &before, &format!("{what}, after the kill"));
    if !open_with_power_loss(&s, n, mode) {
        return;
    }
    seen.losses_in_open += 1;
    if reads_same(&s.path, &before, &format!("{what}, after the power loss")) {
        seen.before += 1;
    } else {
        seen.after += 1;
    }
    seen.cases += 1;
    s.reopen();
    s.live_checks();
    assert_eq!(problems(&s.path), vec![], "{what}, after a writer open");
    // A commit, a move into a fresh cold region, a close.
    s.move_blobs(&[5]).unwrap();
    s.live_checks();
    assert_eq!(problems(&s.path), vec![], "{what}, after a move");
    drop(s.w.take());
    reads_same(&s.path, &before, &format!("{what}, after the close"));
}

/// §R7.4's paragraphs on a cleaning that stops, as a failed sync, then a
/// kill, then a power loss inside the next writer open: each counted
/// call of a `MoveBlobs` fails in turn (a cold header's write or sync, a
/// `Blobs` write or sync, the commit's write or sync), the writer is
/// killed, and the power fails before each sync of the next writer open,
/// keeping nothing unsynced, everything, or a random part. `verify` runs
/// before any later open, and every reader reads the same segments.
#[test]
fn a_failed_move_then_a_kill_then_a_power_loss_inside_the_next_open() {
    let mut seen = Seen::default();
    for open_first in [false, true] {
        for k in 1..8 {
            for n in 1..8 {
                for mode in 0..4 {
                    fail_kill_lose(k, n, mode, open_first, &mut seen);
                }
            }
        }
    }
    assert!(seen.before > 0 && seen.after > 0, "{seen:?}");
}

/// §R12, "cleaning: `Blobs` written and synced, `MoveBlobs` not durable":
/// the writer is killed after the `Blobs` sync returns and before the
/// commit is written. The cold region holds nothing a catalog names; a
/// reader reads the segments from the victim, `verify` reports nothing
/// before a writer open, and the writer open frees the cold region.
#[test]
fn a_kill_between_the_blobs_sync_and_the_move_commit() {
    // A dry run finds the first counted call after the `Blobs` sync (the
    // second sync: the cold header's, then the records').
    let k = {
        let d = Sim::new();
        let c0 = d.faults.count() as usize;
        d.move_blobs(&[3, 4]).unwrap();
        let calls = d.faults.calls();
        let syncs: Vec<usize> = calls[c0..]
            .iter()
            .enumerate()
            .filter(|c| *c.1 == crate::archive::v6::fault::FaultPoint::Sync)
            .map(|c| c.0)
            .collect();
        syncs[1] as u64 + 2
    };
    let mut s = Sim::new();
    let before = s.catalog();
    s.faults.set(Some(Fault::FailFrom {
        at: s.faults.count() + k,
    }));
    assert!(s.move_blobs(&[3, 4]).is_err());
    let colds = s.colds();
    assert_eq!(colds.len(), 1, "the cold region written: {colds:?}");
    drop(s.w.take());
    s.faults.set(None);
    for mode in 0..2u64 {
        if mode == 1 {
            s.fs.crash(&mut |_| 0);
        }
        assert!(reads_same(&s.path, &before, &format!("mode {mode}")));
    }
    s.reopen();
    s.live_checks();
    assert!(s.colds().is_empty(), "the unnamed cold region freed");
    assert_eq!(s.catalog(), before);
    drop(s.w.take());
    assert!(reads_same(&s.path, &before, "after the writer open"));
}

/// §R7.2: a `MoveBlobs` commit whose sync fails holds its cold region
/// until the region change that excludes it completes, even after the
/// cold region is closed and a later move opens another. The writer goes
/// on: the next commit changes region, the change's `prev_end` excludes
/// the failed record, and only then is the cold region, named by nothing,
/// freed.
#[test]
fn a_failed_move_commit_holds_its_cold_region_until_the_change_completes() {
    let mut s = Sim::new();
    let before = s.catalog();
    // The cold header's sync, the `Blobs` sync, then the commit's sync.
    s.fs.fail_nth_sync(Who::Writer, 3);
    assert!(s.move_blobs(&[3, 4]).is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    assert_eq!(s.catalog(), before);
    let held = s.colds();
    assert_eq!(held.len(), 1);
    assert_eq!(s.lw(|w| w.pending_for_test()), "leave");
    // A kill now, before the writer leaves the region, keeps the cold
    // region for a writer open to adopt or free; `verify` before it. The
    // failed commit is in the page cache, so a reader may apply it.
    reads_same(&s.path, &before, "before the change");
    // The next move opens a new cold region: the failed commit's is
    // closed, and still in use while the change is owed, even when a
    // move fails at the new cold region's header sync and frees what
    // nothing keeps.
    assert!(
        s.colds().contains(&held[0]),
        "held while the change is owed"
    );
    s.fs.fail_nth_sync(Who::Writer, 1);
    assert!(s.move_blobs(&[5]).is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    assert!(s.colds().contains(&held[0]), "held after a failed move");
    assert_eq!(s.lw(|w| w.pending_for_test()), "leave");
    s.move_blobs(&[5]).unwrap();
    let now = s.colds();
    assert!(
        !now.contains(&held[0]),
        "freed once the change completed: {now:?}"
    );
    assert!(
        seq_of(
            s.catalog().sources[&s.src].streams[&s.stream].segments[&5]
                .data
                .offset
        ) != held[0]
    );
    s.live_checks();
    drop(s.w.take());
    assert_eq!(problems(&s.path), vec![]);
}

/// A move whose commit fails closes its cold region: the next move, with
/// no failure between, writes to another one (§R7.4).
#[test]
fn a_failed_move_commit_closes_its_cold_region() {
    let s = Sim::new();
    // The cold header's sync, the `Blobs` sync, then the commit's sync.
    s.fs.fail_nth_sync(Who::Writer, 3);
    assert!(s.move_blobs(&[3]).is_err());
    assert_eq!(s.fs.hooks_pending(), 0);
    let held = s.colds();
    assert_eq!(held.len(), 1);
    s.move_blobs(&[4]).unwrap();
    let to = seq_of(
        s.catalog().sources[&s.src].streams[&s.stream].segments[&4]
            .data
            .offset,
    );
    assert_ne!(to, held[0], "the failed commit's cold region is closed");
    s.live_checks();
    assert_eq!(problems(&s.path), vec![]);
}

/// The trap of §R3's `end` for a cold region no `Index` lists: a
/// `MoveBlobs` after the newest `Index` names blobs in a cold region that
/// `Index` does not list, and the writer is killed. The writer open's
/// region change lists the region with the end of the last record the
/// catalog names there, not its header block's end, and the power fails
/// before each of that open's syncs in turn; `verify(Full)` reports
/// nothing before any later open.
#[test]
fn a_move_into_an_unlisted_cold_region_then_a_power_loss_inside_the_open() {
    let mut ran = 0;
    for n in 1..10u64 {
        for mode in 0..4u64 {
            let mut s = Sim::new();
            s.move_blobs(&[3, 4]).unwrap();
            let after = s.catalog();
            let cold = seq_of(
                after.sources[&s.src].streams[&s.stream].segments[&4]
                    .index
                    .unwrap()
                    .offset,
            );
            let listed = s.lw(|w| w.newest_regions_section_for_test());
            assert!(listed.regions.iter().all(|e| e.seq != cold), "unlisted");
            s.kill();
            if !open_with_power_loss(&s, n, mode) {
                continue;
            }
            ran += 1;
            let what = format!("n {n} mode {mode}");
            assert!(
                reads_same(&s.path, &after, &what),
                "{what}: the move was synced before the kill"
            );
            assert_eq!(problems(&s.path), vec![], "{what}");
            s.reopen();
            assert_eq!(s.catalog(), after, "{what}");
            s.live_checks();
            // The section the open's change wrote, or this open's.
            let section = s.lw(|w| w.newest_regions_section_for_test());
            let e = section
                .regions
                .iter()
                .find(|e| e.seq == cold)
                .unwrap_or_else(|| panic!("{what}: the cold region is listed"));
            let last = s.lw(|w| w.last_named_end_for_test(cold)).unwrap();
            assert_eq!(
                e.end, last,
                "{what}: the end of the last record named there"
            );
            assert_eq!(problems(&s.path), vec![], "{what}");
            drop(s.w.take());
            assert_eq!(problems(&s.path), vec![], "{what}");
        }
    }
    assert!(ran > 0);
}
