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

/// A FIFO under the `-lock` name, which nobody writes to, neither blocks
/// the writer's open nor is removed, and the other sidecars stay with it.
/// Opening it without `O_NONBLOCK` turns this red: the open never returns.
#[test]
fn a_fifo_under_the_lock_name_does_not_block_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    drop(ArchiveMut::create(&path).unwrap());
    plant(&path);
    let lock = beside(&path, "-lock");
    std::fs::remove_file(&lock).unwrap();
    let c = std::ffi::CString::new(lock.to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o444) }, 0);
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.clone();
    std::thread::spawn(move || tx.send(ArchiveMut::open(&p).map(drop)).unwrap());
    let r = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the writer's open blocked on the FIFO");
    r.unwrap();
    assert_eq!(present(&path), SIDECARS);
}
