//! The v6 I/O simulation driven by fuzz bytes: the first byte picks the
//! crash mode (its value mod 3), whether a crash keeps writes in call
//! order (bit 2) and the punch-heavy workload (bit 3); every later
//! byte is a choice of the scheduler, the workload, the faults and the
//! crash images (`dendro::sim::run_bytes`). A violated invariant panics
//! with the violations.

#![no_main]

use dendro::sim::{run_bytes, Config, CrashMode, Mix, Rates};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&head, rest)) = data.split_first() else {
        return;
    };
    let mode = match head % 3 {
        0 => CrashMode::Adversarial,
        1 => CrashMode::Ext4Ordered,
        _ => CrashMode::Xfs,
    };
    let mut cfg = Config::random(mode);
    cfg.in_order = head & 0x04 != 0;
    if head & 0x08 != 0 {
        cfg.mix = Mix::Punch;
    }
    cfg.writer_ops = 24;
    cfg.reader_ops = 30;
    cfg.max_segment = 1 << 20;
    // Rates a two-byte draw can reach; past the input every draw is false.
    cfg.rates = Rates {
        switch: 0.3,
        crash: 0.01,
        kill: 0.01,
        eio: 0.01,
        read_eio: 0.001,
        short: 0.01,
        split: 0.1,
        max_crashes: 2,
        max_preemptions: None,
    };
    if let Err(f) = run_bytes(&cfg, rest) {
        panic!("{f}");
    }
});
