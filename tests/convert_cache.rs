//! FORMAT-v6.md §15 conversion case (m), the conversion cache, on v5
//! files dendro 0.8.3 wrote (see `tests/convert.rs` for how to build and
//! point at `tools/old-format-helper`).
//!
//! The cache is one per process and holds four copies. Any other test in
//! the same binary that converts a file, or calls
//! `clear_conversion_cache`, can evict the copy this test expects its
//! second open to reuse, so it has a binary of its own.
#![cfg(all(feature = "test-support", feature = "read-v5", unix))]

use std::path::PathBuf;
use std::time::Duration;

use dendro::archive::test_hooks;
use dendro::archive::Archive;

#[path = "support/old_format.rs"]
mod old_format;
use old_format::*;

/// §15 (m): the conversion cache.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn the_conversion_cache_converts_an_unchanged_file_once() {
    let dir = tempfile::tempdir().unwrap();
    for (name, finish) in [("finished.dendro", true), ("unfinished.dendro", false)] {
        let path = v5(dir.path(), name, 5, finish);
        let a = Archive::open(&path).unwrap();
        let b = Archive::open(&path).unwrap();
        assert_eq!(test_hooks::conversions(&path), 1, "{name}");
        assert_eq!(rows(&a), rows(&b));
    }

    // Live: a 0.8.3 writer holds the file, with no source beating, and its
    // 10 s checkpoint has run.
    let path = v5(dir.path(), "live.dendro", 5, false);
    let mut held = Held::start(&["resume", p(&path), "--source", "1"]);
    held.tick(1);
    std::thread::sleep(Duration::from_secs(11));
    assert!(sidecar(&path, "-wal").exists());
    let a = Archive::open(&path).unwrap();
    let b = Archive::open(&path).unwrap();
    assert_eq!(test_hooks::conversions(&path), 1);
    assert_eq!(rows(&a), rows(&b));
    // One more tick, into the `-wal` only.
    let ack = held.tick(1).remove(0);
    let ts = ack.split(' ').nth(3).unwrap().to_string();
    let c = Archive::open(&path).unwrap();
    assert_eq!(test_hooks::conversions(&path), 2);
    assert!(
        rows(&c).iter().any(|r| r.split(' ').nth(3) == Some(&ts)),
        "{ack}"
    );
    held.quit();

    // Five distinct files evict the first.
    let files: Vec<PathBuf> = (0..5)
        .map(|i| v5(dir.path(), &format!("e{i}.dendro"), 2, true))
        .collect();
    for f in &files {
        drop(Archive::open(f).unwrap());
    }
    drop(Archive::open(&files[0]).unwrap());
    assert_eq!(test_hooks::conversions(&files[0]), 2);
    drop(Archive::open(&files[4]).unwrap());
    assert_eq!(test_hooks::conversions(&files[4]), 1);
}
