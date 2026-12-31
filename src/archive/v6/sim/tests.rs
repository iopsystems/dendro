//! The simulation's own tests: bounded seeds in every crash mode, the
//! exhaustive small case, and determinism.

use super::fs::CrashMode;
use super::harness::{exhaustive, replay, run_fuzz, run_seed, Config, ROp, WOp};
use super::sched::Rates;
use crate::archive::Layout;

/// The bounded run's workload: smaller than the long run's, so a debug
/// build gets through it in seconds. Crash images keep each file's
/// unsynced writes in call order; an image that does not is the case
/// `a_lost_marker_before_a_whole_commit_leaves_the_acknowledged_commit`.
fn small(mode: CrashMode) -> Config {
    let mut cfg = Config::random(mode);
    cfg.writer_ops = 20;
    cfg.reader_ops = 30;
    cfg.max_segment = 256 << 10;
    cfg.in_order = true;
    cfg
}

fn seeds(cfg: &Config, seeds: std::ops::Range<u64>) {
    for seed in seeds {
        if let Err(f) = run_seed(cfg, seed) {
            panic!(
                "seed {seed} ({:?}) failed; rerun it with SIM_MODE, SIM_SEEDS_FROM={seed}, \
                 SIM_SEEDS=1 and SIM_IN_ORDER=1 (see run-seeds.sh):\n{f}",
                cfg.mode
            );
        }
    }
}

#[test]
fn bounded_seeds_adversarial() {
    seeds(&small(CrashMode::Adversarial), 0..BOUNDED);
}

#[test]
fn bounded_seeds_ext4_ordered() {
    seeds(&small(CrashMode::Ext4Ordered), 0..BOUNDED);
}

#[test]
fn bounded_seeds_xfs() {
    seeds(&small(CrashMode::Xfs), 0..BOUNDED);
}

/// [`small`] on the regions layout (FORMAT-v6-regions), at 4 MiB.
fn small_regions(mode: CrashMode) -> Config {
    let mut cfg = small(mode);
    cfg.layout = Layout::Regions {
        region_bytes: 4 << 20,
    };
    cfg
}

#[test]
fn bounded_seeds_regions_adversarial() {
    seeds(&small_regions(CrashMode::Adversarial), 0..BOUNDED);
}

#[test]
fn bounded_seeds_regions_ext4_ordered() {
    seeds(&small_regions(CrashMode::Ext4Ordered), 0..BOUNDED);
}

#[test]
fn bounded_seeds_regions_xfs() {
    seeds(&small_regions(CrashMode::Xfs), 0..BOUNDED);
}

/// Seeds per mode in `cargo test`.
const BOUNDED: u64 = 8;

/// The same seed twice takes the same path: the same scheduling points,
/// the same choices, the same file system events.
#[test]
fn a_seed_reproduces_its_run() {
    let cfg = small(CrashMode::Adversarial);
    for seed in [3, 7] {
        let a = run_seed(&cfg, seed).map_err(|f| f.to_string()).unwrap();
        let b = run_seed(&cfg, seed).map_err(|f| f.to_string()).unwrap();
        assert_eq!((a.trace, a.steps, a.crashes), (b.trace, b.steps, b.crashes));
        assert_eq!(format!("{:?}", a.fs), format!("{:?}", b.fs));
    }
}

/// The exhaustive cases' workload: a writer that adds a source and appends
/// a tick, and one reader that opens, reads synced, reads plain and
/// closes. Sizes come from the run's random source, so the search
/// branches only on what `rates` allows.
fn exhaustive_config(rates: Rates) -> Config {
    let mut cfg = Config::random(CrashMode::Adversarial);
    cfg.readers = 1;
    cfg.writer_script = Some(vec![WOp::AddSource, WOp::Tick]);
    cfg.reader_script = Some(vec![ROp::Open, ROp::ReadSynced, ROp::Read, ROp::Close]);
    cfg.writer_ops = 2;
    cfg.rates = rates;
    cfg.torn = false;
    cfg.full_volume = false;
    cfg.in_order = true;
    cfg.max_segment = 1024;
    cfg
}

fn run_exhaustive(cfg: &Config, max_runs: u64) -> u64 {
    match exhaustive(cfg, max_runs) {
        Ok((runs, finished)) => {
            assert!(finished, "the tree has more than {runs} runs");
            runs
        }
        Err((choices, f)) => panic!("choices {choices:?} (pass them to `replay`):\n{f}"),
    }
}

/// Every interleaving of the writer and the reader with one preemption.
#[test]
fn exhaustive_interleavings() {
    let cfg = exhaustive_config(Rates {
        switch: 0.5,
        max_preemptions: Some(1),
        ..Rates::none()
    });
    let runs = run_exhaustive(&cfg, 5_000);
    eprintln!("exhaustive interleavings: {runs} runs");
    // A failure replays from its choices: the first path does.
    assert!(replay(&cfg, &[]).is_ok());
}

/// A power loss at every call that changes a file, with every crash image
/// that keeps each file's writes in call order, the reader running after
/// the writer.
#[test]
fn exhaustive_power_losses() {
    let cfg = exhaustive_config(Rates {
        crash: 0.5,
        max_crashes: 1,
        ..Rates::none()
    });
    let runs = run_exhaustive(&cfg, 5_000);
    eprintln!("exhaustive power losses: {runs} runs");
}

/// A power loss at every call that changes a file, as above, with a
/// rebase after the tick (§10.6). The rebase's copy is unsynced until the
/// full sync before its rename, so a power loss before that sync must
/// leave the old archive, and one after the rename the new one with the
/// tick.
#[test]
fn exhaustive_power_losses_across_a_rebase() {
    let mut cfg = exhaustive_config(Rates {
        crash: 0.5,
        max_crashes: 1,
        ..Rates::none()
    });
    cfg.writer_script = Some(vec![WOp::AddSource, WOp::Tick, WOp::Rebase]);
    cfg.writer_ops = 3;
    cfg.readers = 0;
    let runs = run_exhaustive(&cfg, 2_000);
    eprintln!("exhaustive power losses across a rebase: {runs} runs");
}

/// The fuzz target's run on a few inputs: one per crash mode, with and
/// without the punch-heavy workload.
#[test]
fn fuzz_inputs_run() {
    for head in [0u8, 1, 2, 8] {
        let mut data = vec![head];
        let mut x = 0x2545_f491_4f6c_dd1d_u64 ^ u64::from(head);
        for _ in 0..4096 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            data.push(x as u8);
        }
        if let Err(f) = run_fuzz(&data) {
            panic!("fuzz input with head {head} failed:\n{f}");
        }
    }
}

#[test]
fn only_paths_under_the_root_directory_are_simulated() {
    use std::path::Path;
    assert!(super::fs::is_sim(Path::new("/dendro-sim/1/a.dendro")));
    assert!(!super::fs::is_sim(Path::new("/dendro-simple/a.dendro")));
    assert!(!super::fs::is_sim(Path::new("/dendro-sim")));
}

#[test]
fn smoke() {
    let cfg = small(CrashMode::Adversarial);
    let r = run_seed(&cfg, 1);
    match r {
        Ok(rep) => eprintln!("{rep:#?}"),
        Err(f) => panic!("{f}\n{:#?}", f.report),
    }
}

/// Seeds from `SIM_SEEDS_FROM` (default 0), `SIM_SEEDS` of them (default
/// 0), in the mode `SIM_MODE` (`adversarial`, `ext4`, `xfs`): the long run.
#[test]
#[ignore]
fn seeds_from_env() {
    let n: u64 = std::env::var("SIM_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let from: u64 = std::env::var("SIM_SEEDS_FROM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mode = match std::env::var("SIM_MODE").as_deref() {
        Ok("ext4") => CrashMode::Ext4Ordered,
        Ok("xfs") => CrashMode::Xfs,
        _ => CrashMode::Adversarial,
    };
    let mut cfg = if std::env::var_os("SIM_PUNCH").is_some() {
        Config::punch(mode)
    } else {
        Config::random(mode)
    };
    cfg.in_order = std::env::var_os("SIM_IN_ORDER").is_some();
    cfg.strict_stale = std::env::var_os("SIM_STRICT_STALE").is_some();
    cfg.strict = std::env::var_os("SIM_LAX").is_none();
    if let Ok(v) = std::env::var("SIM_LAYOUT") {
        cfg.layout = match v.as_str() {
            "regions" => Layout::Regions {
                region_bytes: 4 << 20,
            },
            "linear" => Layout::Linear,
            other => panic!("SIM_LAYOUT {other}: linear or regions"),
        };
    }
    let layout = match cfg.layout {
        Layout::Regions { .. } => "regions",
        _ => "linear",
    };
    let mut failed = Vec::new();
    for seed in from..from + n {
        let t = std::time::Instant::now();
        match run_seed(&cfg, seed) {
            Ok(r) if std::env::var("SIM_NOTES").is_ok() => {
                eprintln!("seed {seed} notes {:#?}", r.notes)
            }
            Ok(r) => eprintln!(
                "seed {seed} ok {:?} steps={} acked={} crashes={} fs={:?} reads={:?} \
                 region_checks={} dead_writer_opens={} create_interrupted={} parts={:?} \
                 cleaning={:?} clean={:?} layout={layout}",
                t.elapsed(),
                r.steps,
                r.commits_acked,
                r.crashes,
                r.fs,
                (
                    r.reads.current,
                    r.reads.stale,
                    r.reads.evicted,
                    r.reads.corrupt,
                    r.reads.io,
                    r.reads.after_len_return
                ),
                r.region_checks,
                r.dead_writer_opens,
                r.create_interrupted,
                r.parts,
                r.cleaning,
                r.clean
            ),
            Err(f) => {
                eprintln!("seed {seed} FAILED {mode:?} layout={layout}:\n{f}");
                failed.push(seed);
            }
        }
    }
    assert!(failed.is_empty(), "failed seeds: {failed:?}");
}

/// Commit A, synced, its sync marker, then commit B written and a power
/// loss at B's sync. Commit A's row is sized so that the marker, 64 bytes
/// at offset 992, crosses the sector boundary at 1024 and B starts at
/// 1056, inside the marker's second sector. `picks` are the crash's
/// choices in `fs::crash_image` order: per pending write (the marker's,
/// then B's) 0 lost, 1 whole, 2 torn followed by one choice per sector (0
/// lost, 1 landed). Each sector then keeps a prefix of the writes that
/// touch it (`fs::sector_masks`). Returns the live rows the file holds
/// after the crash, or the open's error.
fn marker_then_crash(picks: &[usize]) -> crate::error::Result<usize> {
    let (_fs, path, id, _) = marker_then_crash_image(picks);
    let db = crate::archive::Archive::open(&path)?;
    Ok(db.live_wal(id, "w")?.len())
}

/// The file [`marker_then_crash`] opens, on its filesystem: the path, the
/// source's id, and B's offset and length.
fn marker_then_crash_image(
    picks: &[usize],
) -> (
    std::sync::Arc<super::fs::SimFs>,
    std::path::PathBuf,
    i64,
    (u64, u64),
) {
    use crate::archive::{ArchiveMut, Faults, SourceMeta, WalRow};
    use std::collections::BTreeMap;
    let fs = super::fs::SimFs::new(CrashMode::Adversarial, super::fs::FullVolume::Linux);
    let path = fs.path("a.dendro");
    let faults = Faults::new();
    let mut w = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = w
        .insert_source(&SourceMeta {
            labels: BTreeMap::new(),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let row = |ts: i64, n: usize| WalRow {
        stream: "w".into(),
        ts,
        wall_offset: 0,
        row: vec![7; n],
    };
    // Commit A: written, synced, acknowledged; its marker written after,
    // at 992.
    w.insert_wal_rows(id, &[row(1, 308)]).unwrap();
    assert_eq!(fs.pending_writes("a.dendro"), vec![(992, 64)]);
    // Commit B: its write lands in the page cache; the power goes at its
    // sync.
    faults.crash_in(2, None);
    assert!(w.insert_wal_rows(id, &[row(2, 100)]).is_err());
    drop(w);
    let pending = fs.pending_writes("a.dendro");
    assert_eq!(pending.len(), 2, "{pending:?}");
    assert_eq!(pending[1].0, 1056);
    let b = pending[1];
    let mut picks = picks.iter().copied();
    fs.crash(&mut |_n| picks.next().unwrap_or(0));
    (fs, path, id, b)
}

/// The controls of the case below: the marker lands whole, with or without
/// B; neither lands; the marker is lost whole and B lands in every sector
/// it does not share with the marker; the marker's second sector is lost,
/// and with it B's first.
#[test]
fn a_kept_marker_opens_after_a_power_loss() {
    assert_eq!(marker_then_crash(&[1, 0]).unwrap(), 1);
    assert_eq!(marker_then_crash(&[1, 1]).unwrap(), 2);
    assert_eq!(marker_then_crash(&[0, 0]).unwrap(), 1);
    assert_eq!(marker_then_crash(&[0, 1]).unwrap(), 1);
    assert_eq!(marker_then_crash(&[2, 1, 0, 1]).unwrap(), 1);
}

/// A power loss after a commit's sync marker and the next commit were
/// written, before that commit's sync returned, that keeps the marker's
/// second sector and all of the next commit, and loses the marker's first
/// sector. The marker and the commit share no sector before the marker's
/// second, so a device that writes each sector whole from the page cache
/// can leave this: POSIX orders neither write before the sync (FORMAT-v6.md
/// §2.4 makes the marker the one record written without a sync of its
/// own). Commit A was acknowledged, so the file must open and hold it.
/// §2.4's lost-marker rule steps over the marker and keeps B, which was
/// written and not acknowledged. Without the rule the open fails with
/// `Corrupt` ("the record at offset 992, which the log or the newest
/// index's LiveRecords names, does not check"): a valid record numbered
/// past one that does not check is taken as damage, for every reader and
/// writer.
#[test]
fn a_lost_marker_before_a_whole_commit_leaves_the_acknowledged_commit() {
    assert_eq!(marker_then_crash(&[2, 0, 1, 1]).expect("the file opens"), 2);
}

/// The image of the case above, opened by a writer (FORMAT-v6.md §2.4, "A
/// lost sync marker"). The open succeeds; before its sync it writes B
/// again, read back from the file, and writes nothing where the marker was
/// (§7, "A failed sync"). A and B are read, the next commit appends after
/// B, and `verify` reports the marker: at both depths while the hole is
/// after the newest index, and only at `Full` once the close's index
/// follows it.
#[test]
fn a_writer_opens_after_a_lost_marker_and_appends() {
    use super::fs::{SimCall, Who};
    use crate::archive::{Archive, ArchiveMut, Depth, Problem, WalRow};
    use std::sync::{Arc, Mutex};
    let (fs, path, id, (b_at, b_len)) = marker_then_crash_image(&[2, 0, 1, 1]);
    let writes = Arc::new(Mutex::new(Vec::new()));
    {
        let writes = writes.clone();
        fs.before_call(
            move |who, call| {
                if let (Who::Writer, SimCall::Write { off, len }) = (who, call) {
                    writes.lock().unwrap().push((off, len));
                }
                false
            },
            || {},
        );
    }
    let mut w = ArchiveMut::open(&path).expect("the writer opens");
    let at_open = std::mem::take(&mut *writes.lock().unwrap());
    assert!(
        at_open
            .iter()
            .any(|&(off, len)| off == b_at && len >= b_len),
        "B is written again: {at_open:?}"
    );
    assert!(
        at_open
            .iter()
            .all(|&(off, len)| off >= b_at || off + len <= 992),
        "nothing is written where the marker was: {at_open:?}"
    );
    let ts =
        |db: &Archive| -> Vec<i64> { db.live_wal(id, "w").unwrap().iter().map(|r| r.ts).collect() };
    assert_eq!(ts(&Archive::open(&path).unwrap()), vec![1, 2]);
    w.insert_wal_rows(
        id,
        &[WalRow {
            stream: "w".into(),
            ts: 3,
            wall_offset: 0,
            row: vec![7; 10],
        }],
    )
    .unwrap();
    let lost = vec![Problem::LostSyncMarker { offset: 992 }];
    let db = Archive::open(&path).unwrap();
    assert_eq!(ts(&db), vec![1, 2, 3]);
    assert_eq!(db.verify(Depth::Quick).unwrap().problems, lost);
    assert_eq!(db.verify(Depth::Full).unwrap().problems, lost);
    drop(db);
    drop(w);
    let db = Archive::open(&path).unwrap();
    assert_eq!(ts(&db), vec![1, 2, 3]);
    assert!(db.verify(Depth::Quick).unwrap().problems.is_empty());
    assert_eq!(db.verify(Depth::Full).unwrap().problems, lost);
}
