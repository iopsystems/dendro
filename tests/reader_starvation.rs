//! FORMAT-v6.md §14.3, "In the same process": an `Archive::open`
//! conversion waits for this process's openers that will close their
//! descriptor, and openers that arrive while it waits keep theirs, so a
//! steady stream of `sniff`s cannot hold the conversion off. Alone in its
//! test binary because it times opens and clears the process-wide
//! conversion cache.
#![cfg(all(feature = "test-support", feature = "read-v5", unix))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dendro::archive::{clear_conversion_cache, sniff, Archive, Sniff};

const FIXTURE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

/// 20 `Archive::open` conversions of a v5 file, each with the conversion
/// cache cleared, while 16 threads `sniff` the file in a loop, each finish
/// within 500 ms. Measured on macOS (debug build): the worst of 20 opens
/// was 4-29 ms over 26 runs, and 9-20 ms over 10 runs beside 16 CPU-bound
/// processes, so the bound is 17 times the worst seen. Letting a reader
/// start only when no sniff is in flight, without making new sniffs keep
/// their descriptor while it waits, turns this red: the first open over
/// the bound took 1.2-55 s in 8 runs.
#[test]
fn sniffing_threads_do_not_starve_a_reader_conversion() {
    const BOUND: Duration = Duration::from_millis(500);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let sniffers: Vec<_> = (0..16)
        .map(|_| {
            let (stop, path) = (stop.clone(), path.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
                }
            })
        })
        .collect();

    let mut worst = Duration::ZERO;
    for _ in 0..20 {
        clear_conversion_cache();
        let start = Instant::now();
        drop(Archive::open(&path).unwrap());
        worst = worst.max(start.elapsed());
        if worst > BOUND {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    for s in sniffers {
        s.join().unwrap();
    }
    eprintln!("worst open: {worst:?}");
    assert!(worst <= BOUND, "an open took {worst:?} beside 16 sniffers");
}
