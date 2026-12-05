//! FORMAT-v6.md §8.1: a writer's open of a v6 file removes a `-wal`,
//! `-shm`, `-journal` or `-lock` beside it, which an in-place conversion
//! killed after its rename, or an older build's opener of the replaced
//! file, can leave (§14.3). It does so once it can lock `-lock`, or at once
//! when there is none; a reader's open removes nothing, and nothing is
//! removed beside a file that is not a v6 archive.
#![cfg(all(feature = "archive", unix))]

use std::path::{Path, PathBuf};

use dendro::archive::{Archive, ArchiveMut};

const SIDECARS: [&str; 4] = ["-wal", "-shm", "-journal", "-lock"];

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(suffix);
    p.into()
}

fn plant(path: &Path) {
    for s in SIDECARS {
        std::fs::write(beside(path, s), b"left by a v5 opener").unwrap();
    }
}

fn present(path: &Path) -> Vec<&'static str> {
    SIDECARS
        .into_iter()
        .filter(|s| beside(path, s).exists())
        .collect()
}

/// Removing the call in the writer's open turns the first assertion red.
#[test]
fn a_writing_open_removes_stale_sidecars_and_a_reading_open_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    drop(ArchiveMut::create(&path).unwrap());

    plant(&path);
    drop(Archive::open(&path).unwrap());
    assert_eq!(present(&path), SIDECARS, "a reader removed a sidecar");
    drop(ArchiveMut::open(&path).unwrap());
    assert_eq!(present(&path), Vec::<&str>::new());

    // Through a symlink: beside the resolved path, where SQLite puts them.
    let link = dir.path().join("link.dendro");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    plant(&path);
    drop(ArchiveMut::open(&link).unwrap());
    assert_eq!(present(&path), Vec::<&str>::new());
}

/// With no `-lock`, the other three go at once.
#[test]
fn without_a_lock_file_the_other_sidecars_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    drop(ArchiveMut::create(&path).unwrap());
    plant(&path);
    std::fs::remove_file(beside(&path, "-lock")).unwrap();
    drop(ArchiveMut::open(&path).unwrap());
    assert_eq!(present(&path), Vec::<&str>::new());
}

/// A `-lock` another descriptor holds is an older writer's: everything is
/// left, and the open still succeeds. Skipping the lock turns this red.
#[test]
fn a_held_lock_file_leaves_every_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    drop(ArchiveMut::create(&path).unwrap());
    plant(&path);
    let held = std::fs::File::open(beside(&path, "-lock")).unwrap();
    held.try_lock().unwrap();
    drop(ArchiveMut::open(&path).unwrap());
    assert_eq!(present(&path), SIDECARS);
    drop(held);
    drop(ArchiveMut::open(&path).unwrap());
    assert_eq!(present(&path), Vec::<&str>::new());
}

/// Beside a file that is not a v6 archive, `-wal` may be live: the refused
/// open removes nothing. Removing before the log is read turns this red.
#[test]
fn nothing_is_removed_beside_a_file_that_is_not_an_archive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.db");
    std::fs::write(&path, vec![7u8; 4096]).unwrap();
    plant(&path);
    assert!(ArchiveMut::open(&path).is_err());
    assert_eq!(present(&path), SIDECARS);
}
