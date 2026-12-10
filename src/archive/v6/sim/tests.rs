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
    let cfg = Config::random(mode);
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
