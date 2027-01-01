//! Directed crash cases of the cleaning pass (FORMAT-v6-regions §R7.4, its
//! last paragraphs) on the simulated filesystem: each write or sync of a
//! cleaning fails in turn, the pass ends, and then either the writer goes
//! on to the next pass, or it is killed and the power fails inside the next
//! writer open. `verify` runs after the kill and after the power loss,
//! before any later open, and every reader reads the same contents; a
//! writer opened after that runs a pass to its end.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::fs::{CrashMode, FullVolume, SimCall, SimFs, Who};
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::v6::ops::Op;
use crate::archive::v6::writer::regions::PassEnd;
use crate::archive::{
    Archive, ArchiveMut, CallerRow, Depth, Layout, Problem, SegmentMeta, SourceMeta, WalRow,
};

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

/// What a reader reads: the live rows of `w`, the segments of `s` with
/// their caller indexes, the caller rows of `c` and the document `d`.
type Snap = (
    Vec<(i64, Vec<u8>)>,
    Vec<(u64, Vec<u8>, Option<Vec<u8>>)>,
    Vec<(i64, Vec<u8>)>,
    Option<String>,
);

fn snap(path: &Path) -> Snap {
    let db = Archive::open(path).unwrap();
    let rows = db
        .live_wal(1, "w")
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.row))
        .collect();
    let segments = db
        .read_segment_indexes(1, "s")
        .unwrap()
        .into_iter()
        .map(|(q, i)| (q, db.read_segment_bytes(1, "s", q).unwrap().unwrap(), i))
        .collect();
    let caller = db
        .read_caller_rows(1, "c", i64::MIN, i64::MAX)
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.blob))
        .collect();
    let doc = db.document("k", "d").unwrap().map(|d| d.body);
    (rows, segments, caller, doc)
}

fn problems(path: &Path) -> Vec<Problem> {
    Archive::open(path)
        .unwrap()
        .verify(Depth::Full)
        .unwrap()
        .problems
}

/// A writer on the simulated filesystem whose region at position 0 is a
/// victim once the rows of `x` are retired: a few live items of each kind
/// among 2.5 MiB of rows of `x`, the writer having left the region.
struct Sim {
    fs: Arc<SimFs>,
    path: PathBuf,
    faults: Faults,
    w: Option<ArchiveMut>,
    src: u32,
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
        assert_eq!(id, 1);
        let row = |s: &str, ts: i64, n: usize| WalRow {
            stream: s.into(),
            ts,
            wall_offset: 0,
            row: vec![(ts % 251) as u8; n],
        };
        for ts in 1..=5 {
            w.insert_wal_rows(id, &[row("w", ts, 300)]).unwrap();
        }
        for q in 1..=2u64 {
            let m = SegmentMeta {
                rows: 1,
                first_ts: q as i64 * 10,
                last_ts: q as i64 * 10 + 5,
            };
            w.insert_segment_with_index(
                id,
                "s",
                q,
                &m,
                format!("segment {q}").as_bytes(),
                Some(format!("index {q}").as_bytes()),
            )
            .unwrap();
        }
        let rows: Vec<CallerRow> = (100..110)
            .map(|ts| CallerRow {
                ts,
                blob: vec![ts as u8; 50],
            })
            .collect();
        w.insert_caller_rows(id, "c", &rows).unwrap();
        w.put_document("k", "d", "s", "\"body\"").unwrap();
        for ts in 1..=40 {
            w.insert_wal_rows(id, &[row("x", ts, 64 << 10)]).unwrap();
        }
        w.with_log_writer(|lw| lw.force_region_change());
        w.settle_for_test().unwrap();
        w.insert_wal_rows(id, &[row("w", 6, 300)]).unwrap();
        let src = w.with_log_writer(|lw| *lw.catalog().sources.keys().next().unwrap());
        Sim {
            fs,
            path,
            faults,
            w: Some(w),
            src,
        }
    }

    fn lw<T>(&self, f: impl FnOnce(&mut crate::archive::v6::writer::LogWriter) -> T) -> T {
        self.w.as_ref().expect("a writer").with_log_writer(f)
    }

    /// The commit whose pass cleans the victim.
    fn retire(&self) -> crate::error::Result<()> {
        let x = self.lw(|w| w.catalog().sources[&self.src].stream_id("x").unwrap());
        let op: Op<Vec<u8>> = Op::RetireRows {
            source_id: self.src,
            stream_id: x,
            through_ts: i64::MAX,
        };
        self.lw(|w| w.commit(&[op]))
    }

    fn fail_in(&self, k: u64) {
        self.faults.set(Some(Fault::Fail {
            at: self.faults.count() + k,
        }));
    }

    /// Every counted call fails from the next one: the process is as good
    /// as killed.
    fn kill(&mut self) {
        self.faults.set(Some(Fault::FailFrom {
            at: self.faults.count() + 1,
        }));
        drop(self.w.take());
        self.faults.set(None);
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

    /// Commits that run passes until one ends without a failure.
    fn next_pass(&mut self, what: &str) {
        for ts in 100..104 {
            let r = WalRow {
                stream: "y".into(),
                ts,
                wall_offset: 0,
                row: vec![1; 10],
            };
            self.w.as_mut().unwrap().insert_wal_rows(1, &[r]).unwrap();
        }
        let (end, _, bound) = self.lw(|w| w.last_pass()).unwrap();
        assert_ne!(end, PassEnd::Failed, "{what}");
        assert!(bound.is_some_and(|b| b.is_ok()), "{what}");
    }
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
        s.fs.clear_hooks();
    }
    drop(o);
    ran
}

/// The `k`s at which a cleaning of the victim stops on a failure, and the
/// step each stops at.
fn failing_ks() -> Vec<(u64, &'static str)> {
    let mut out = Vec::new();
    for k in 1..40 {
        let s = Sim::new();
        s.fail_in(k);
        let r = s.retire();
        s.faults.set(None);
        if r.is_err() {
            continue;
        }
        if let Some((PassEnd::Failed, _, _)) = s.lw(|w| w.last_pass()) {
            let (step, _, _) = s.lw(|w| w.last_clean_failure()).unwrap();
            out.push((k, step));
        }
    }
    out
}

/// §R7.4's last paragraphs, followed through: each failure of a cleaning
/// ends the pass; `verify` reports nothing and readers read the same; the
/// next pass, after later commits, ends without a failure, and the checks
/// hold.
#[test]
fn a_failed_cleaning_then_the_next_pass() {
    let ks = failing_ks();
    let steps: std::collections::BTreeSet<_> = ks.iter().map(|k| k.1).collect();
    for step in ["rows", "blobs", "caller rows", "documents"] {
        assert!(steps.contains(step), "no failure at step {step}: {ks:?}");
    }
    let want = snap(&Sim::new().path);
    for &(k, step) in &ks {
        let what = format!("k {k} at {step}");
        let mut s = Sim::new();
        s.fail_in(k);
        s.retire().unwrap();
        s.faults.set(None);
        assert_eq!(problems(&s.path), vec![], "{what}");
        assert_eq!(snap(&s.path).1, want.1, "{what}");
        s.next_pass(&what);
        s.live_checks();
        assert_eq!(problems(&s.path), vec![], "{what}, after the next pass");
        let now = snap(&s.path);
        assert_eq!(
            (&now.1, &now.2, &now.3),
            (&want.1, &want.2, &want.3),
            "{what}"
        );
        assert_eq!(&now.0[..want.0.len()], &want.0[..], "{what}");
    }
}

/// §R7.4's last paragraphs with a kill and a power loss: each failure of a
/// cleaning ends the pass, the writer is killed, and the power fails
/// before each sync of the next writer open, keeping nothing unsynced,
/// everything, or a random part. `verify` runs after the kill and after the
/// power loss, before any later open; readers read the same; a writer
/// opened afterwards runs a pass to its end.
#[test]
fn a_failed_cleaning_then_a_kill_then_a_power_loss_inside_the_next_open() {
    let ks = failing_ks();
    let want = snap(&Sim::new().path);
    let mut losses = 0;
    for &(k, step) in &ks {
        for n in 1..6 {
            for mode in 0..3 {
                let what = format!("k {k} at {step}, n {n}, mode {mode}");
                let mut s = Sim::new();
                s.fail_in(k);
                s.retire().unwrap();
                s.faults.set(None);
                s.kill();
                assert_eq!(problems(&s.path), vec![], "{what}, after the kill");
                assert_eq!(snap(&s.path).1, want.1, "{what}, after the kill");
                if !open_with_power_loss(&s, n, mode) {
                    continue;
                }
                losses += 1;
                assert_eq!(problems(&s.path), vec![], "{what}, after the power loss");
                let now = snap(&s.path);
                assert_eq!(
                    (&now.0, &now.1, &now.2, &now.3),
                    (&want.0, &want.1, &want.2, &want.3),
                    "{what}, after the power loss"
                );
                s.reopen();
                s.live_checks();
                s.next_pass(&what);
                s.live_checks();
                assert_eq!(problems(&s.path), vec![], "{what}, after the next pass");
                drop(s.w.take());
                assert_eq!(problems(&s.path), vec![], "{what}, after the close");
            }
        }
    }
    assert!(losses > 0);
}
