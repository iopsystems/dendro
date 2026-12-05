//! FORMAT-v6.md §14.3, "In the same process": while an `Archive::open`
//! conversion reads a v4 or v5 file, this process's other opens of the
//! file keep their descriptors open, so that closing them releases no
//! lock, and they keep at most one read-only and one read-write descriptor
//! however many opens there are. Alone in its test binary because it
//! counts the process's open descriptors.
#![cfg(all(feature = "test-support", feature = "read-v5", unix))]

use std::path::Path;
use std::sync::{Arc, Barrier};

use dendro::archive::test_hooks::{self, Point};
use dendro::archive::{sniff, Archive, ArchiveMut, Sniff};

const FIXTURE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

fn open_fds() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

/// 1000 `sniff`s and 2 refused `ArchiveMut::open`s of a file while a
/// conversion of it is paused after its first segment leave at most two
/// more descriptors open, and the conversion's end closes them; afterwards
/// 1000 conversion-cache hits on another file leave none. Keeping every
/// descriptor until no open of the file is counted turns this red: the
/// sniffs alone leave 1000 descriptors open.
#[test]
fn opens_during_a_reader_conversion_keep_at_most_two_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    // A cached copy of a second file, for cache hits.
    let cached = dir.path().join("b.dendro");
    std::fs::write(&cached, FIXTURE).unwrap();
    drop(Archive::open(&cached).unwrap());
    let start = open_fds();

    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p1, r1) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterFirstSegment, &path, move |_: &Path| {
        p1.wait();
        r1.wait();
    });
    let reader_path = path.clone();
    let reader = std::thread::spawn(move || drop(Archive::open(&reader_path).unwrap()));
    paused.wait();

    let before = open_fds();
    for _ in 0..1000 {
        assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
    }
    // Each waits 5 s for the reader, then is refused.
    for _ in 0..2 {
        assert!(ArchiveMut::open(&path).is_err());
    }
    let during = open_fds();
    assert!(
        during <= before + 2,
        "{before} descriptors before, {during} during the conversion"
    );
    resume.wait();
    reader.join().unwrap();
    test_hooks::clear(&path);
    // The cache keeps one descriptor on the finished copy of `path`.
    let after = open_fds();
    assert!(after <= start + 1, "{start} at the start, {after} after");

    for _ in 0..1000 {
        drop(Archive::open(&cached).unwrap());
    }
    assert!(open_fds() <= after, "cache hits left descriptors open");
}
