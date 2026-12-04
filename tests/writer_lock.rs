// Two writers on one file, in one process and across two.
#![cfg(all(feature = "write", feature = "test-support"))]

//! One writing handle per archive file. A second `Writer` on a file a first
//! is still writing used to open, seed its sequence numbers from the same
//! catalog, and collide with the first on its next seal, which stopped that
//! writer for every source it held.

use std::collections::BTreeMap;

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};
use dendro::writer::Writer;
use dendro::Error;

struct Never;
impl SegmentEncoder for Never {
    fn encode(&self, _ctx: &EncodeContext<'_>, _rows: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

fn source() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn in_use<T: std::fmt::Debug>(r: Result<T, Error>) -> bool {
    matches!(r, Err(Error::InUse { .. }))
}

#[test]
fn a_second_writer_in_the_same_process_is_refused_until_the_first_is_joined() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w.dendro");
    let mut first = Writer::create(&path, Box::new(Never)).unwrap();
    let h = first.add_source(source()).unwrap();

    assert!(
        in_use(Writer::open(&path, Box::new(Never))),
        "a second Writer"
    );
    assert!(in_use(ArchiveMut::open(&path)), "an ArchiveMut");
    // A reader is not a writer and is unaffected.
    let reader = Archive::open(&path).unwrap();
    assert_eq!(reader.read_sources().unwrap().len(), 1);

    drop(h);
    first.join().unwrap();
    // The reader opened while the first writer held the lock still reads
    // after the lock is released.
    assert_eq!(reader.read_sources().unwrap().len(), 1);
    drop(reader);
    let mut second = Writer::open(&path, Box::new(Never)).unwrap();
    second.join().unwrap();
}

#[test]
fn a_created_archive_is_held_until_its_handle_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.dendro");
    let created = ArchiveMut::create(&path).unwrap();
    assert!(in_use(Writer::open(&path, Box::new(Never))));
    drop(created);
    let mut w = Writer::open(&path, Box::new(Never)).unwrap();
    w.join().unwrap();
}

/// A path through a symlink takes the same lock as the archive it points to.
#[cfg(unix)]
#[test]
fn a_symlink_to_an_archive_takes_the_archives_lock() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.dendro");
    let link = dir.path().join("link.dendro");
    let mut first = Writer::create(&real, Box::new(Never)).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(in_use(Writer::open(&link, Box::new(Never))));
    first.join().unwrap();
}

/// A create of a path a writer holds is refused, and the held archive is
/// untouched: the lock is on the archive's own descriptor (FORMAT-v6.md
/// §8.1), so no lock file is created beside it.
#[test]
fn a_create_of_a_held_archive_is_refused_and_leaves_it_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held.dendro");
    let mut holder = ArchiveMut::create(&path).unwrap();
    holder.insert_source(&source()).unwrap();
    let before = std::fs::read(&path).unwrap();

    assert!(matches!(
        ArchiveMut::create(&path),
        Err(Error::AlreadyExists(_))
    ));
    assert!(
        std::fs::read(&path).unwrap() == before,
        "the held archive changed"
    );
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("held.dendro")]);
    drop(holder);
    assert_eq!(
        Archive::open(&path).unwrap().read_sources().unwrap().len(),
        1
    );
}
