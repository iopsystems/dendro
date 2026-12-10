//! The simulation's own tests: bounded seeds in every crash mode, the
//! exhaustive small case, and determinism.

use super::fs::CrashMode;
use super::harness::{run_seed, Config};

fn seeds(mode: CrashMode, from: u64, n: u64) {
    let cfg = Config::random(mode);
    for seed in from..from + n {
        if let Err(f) = run_seed(&cfg, seed) {
            panic!("seed {seed} ({mode:?}) failed:\n{f}");
        }
    }
}

#[test]
fn smoke() {
    let cfg = Config::random(CrashMode::Adversarial);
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
    let n: u64 = std::env::var("SIM_SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let from: u64 = std::env::var("SIM_SEEDS_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mode = match std::env::var("SIM_MODE").as_deref() {
        Ok("ext4") => CrashMode::Ext4Ordered,
        Ok("xfs") => CrashMode::Xfs,
        _ => CrashMode::Adversarial,
    };
    let mut cfg = Config::random(mode);
    cfg.in_order = std::env::var_os("SIM_IN_ORDER").is_some();
    cfg.strict_stale = std::env::var_os("SIM_STRICT_STALE").is_some();
    let mut failed = Vec::new();
    for seed in from..from + n {
        let t = std::time::Instant::now();
        match run_seed(&cfg, seed) {
            Ok(r) if std::env::var("SIM_NOTES").is_ok() => eprintln!("seed {seed} notes {:#?}", r.notes),
            Ok(r) => eprintln!(
                "seed {seed} ok {:?} steps={} acked={} crashes={} fs={:?} reads={:?}",
                t.elapsed(),
                r.steps,
                r.commits_acked,
                r.crashes,
                r.fs,
                (r.reads.current, r.reads.stale, r.reads.evicted, r.reads.corrupt, r.reads.io, r.reads.after_len_return)
            ),
            Err(f) => {
                eprintln!("seed {seed} FAILED {mode:?}:\n{f}");
                failed.push(seed);
            }
        }
    }
    assert!(failed.is_empty(), "failed seeds: {failed:?}");
}

/// Commit A, synced, its sync marker, then commit B written and a power
/// loss at B's sync. `picks` chooses the crash image: per pending write
/// (the marker's, then B's), 0 lost, 1 landed. Returns the live rows the
/// file holds after the crash, or the open's error.
fn marker_then_crash(picks: [usize; 2]) -> crate::error::Result<usize> {
    use crate::archive::{Archive, ArchiveMut, Faults, SourceMeta, WalRow};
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
    let row = |ts: i64| WalRow {
        stream: "w".into(),
        ts,
        wall_offset: 0,
        row: vec![7; 100],
    };
    // Commit A: written, synced, acknowledged; its marker written after.
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    // Commit B: its write lands in the page cache; the power goes at its
    // sync.
    faults.crash_in(2, None);
    assert!(w.insert_wal_rows(id, &[row(2)]).is_err());
    drop(w);
    let mut picks = picks.into_iter();
    fs.crash(&mut |_n| picks.next().unwrap_or(0));
    let db = Archive::open(&path)?;
    Ok(db.live_wal(id, "w")?.len())
}

/// The controls of the case below: the marker lands, with or without B.
#[test]
fn a_kept_marker_opens_after_a_power_loss() {
    assert_eq!(marker_then_crash([1, 0]).unwrap(), 1);
    assert_eq!(marker_then_crash([1, 1]).unwrap(), 2);
    assert_eq!(marker_then_crash([0, 0]).unwrap(), 1);
}

/// A power loss after a commit's sync marker and the next commit were
/// written, before that commit's sync returned, that keeps the next commit
/// and loses the marker: POSIX orders neither write before the sync
/// (FORMAT-v6.md §2.4 makes the marker the one record written without a
/// sync of its own). Commit A was acknowledged, so the file must open and
/// hold it. On main the open fails with `Corrupt` ("the record at offset
/// 784, which the log or the newest index's LiveRecords names, does not
/// check", from `log.rs` `damaged_record`): a valid record numbered past
/// one that does not check is taken as damage, for every reader and
/// writer.
#[test]
#[ignore = "fails on main: a lost sync marker before a whole commit is reported as damage"]
fn a_lost_marker_before_a_whole_commit_leaves_the_acknowledged_commit() {
    assert_eq!(marker_then_crash([0, 1]).expect("the file opens"), 1);
}
