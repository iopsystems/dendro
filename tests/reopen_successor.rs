#![cfg(feature = "write")]
//! `Archive::is_successor_of` (FORMAT-v6.md §12.1): a consumer that reopens
//! an archive at its path accepts a file a rebase wrote after the one it
//! holds, and refuses a plain copy, another lineage and the file itself.
//!
//! The `rebased_from` and `file_uuid` checks are covered by the unit test
//! `a_successor_is_a_later_rebase_of_the_same_lineage`, because no file
//! dendro writes has the same lineage, generation >= 1 and no
//! `rebased_from`.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

/// A new archive at `path` with one row, still open for writing.
fn create(path: &Path) -> ArchiveMut {
    let mut db = ArchiveMut::create(path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(
        id,
        &[WalRow {
            stream: "s".to_string(),
            ts: 1,
            wall_offset: 0,
            row: vec![1; 8],
        }],
    )
    .unwrap();
    db
}

#[test]
fn a_rebased_file_is_a_successor_of_the_file_before() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = create(&path);
    let held = Archive::open(&path).unwrap();
    assert_eq!((held.generation(), held.rebased_from()), (0, None));
    db.rebase().unwrap();
    let now = Archive::open(&path).unwrap();
    assert!(now.is_successor_of(&held));
    assert_eq!(now.generation(), 1);
    assert_eq!(now.rebased_from(), Some(held.file_uuid()));
    // The relation has a direction.
    assert!(!held.is_successor_of(&now));
}

#[test]
fn a_file_is_not_a_successor_of_itself() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = create(&path);
    db.rebase().unwrap();
    let a = Archive::open(&path).unwrap();
    let b = Archive::open(&path).unwrap();
    assert_eq!(a.file_uuid(), b.file_uuid());
    assert!(!a.is_successor_of(&a));
    assert!(!a.is_successor_of(&b));
}

#[test]
fn a_plain_copy_renamed_over_the_path_is_not_a_successor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let side = dir.path().join("copy.dendro");
    let mut db = create(&path);
    std::fs::copy(&path, &side).unwrap();
    db.rebase().unwrap();
    let held = Archive::open(&path).unwrap();
    std::fs::rename(&side, &path).unwrap();
    let copy = Archive::open(&path).unwrap();
    assert_eq!(copy.lineage_uuid(), held.lineage_uuid());
    // What a consumer comparing only lineage and file_uuid would accept.
    assert_ne!(copy.file_uuid(), held.file_uuid());
    assert!(!copy.is_successor_of(&held));
}

/// The copy is rebased after it was copied, but to a generation that is not
/// larger than the held file's.
#[test]
fn a_rebased_plain_copy_at_a_lower_generation_is_not_a_successor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let side = dir.path().join("copy.dendro");
    let mut db = create(&path);
    std::fs::copy(&path, &side).unwrap();
    db.rebase().unwrap();
    db.rebase().unwrap();
    let held = Archive::open(&path).unwrap();
    assert_eq!(held.generation(), 2);
    ArchiveMut::open(&side).unwrap().rebase().unwrap();
    let copy = Archive::open(&side).unwrap();
    assert_eq!(copy.generation(), 1);
    assert!(copy.rebased_from().is_some());
    assert_ne!(copy.file_uuid(), held.file_uuid());
    assert!(!copy.is_successor_of(&held));
}

/// The documented limit: a restored copy is taken once enough rebases raise
/// its generation past the held one.
#[test]
fn a_restored_copy_rebased_past_the_held_generation_is_a_successor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let side = dir.path().join("copy.dendro");
    let mut db = create(&path);
    std::fs::copy(&path, &side).unwrap();
    db.rebase().unwrap();
    let held = Archive::open(&path).unwrap();
    let mut c = ArchiveMut::open(&side).unwrap();
    c.rebase().unwrap();
    assert!(!Archive::open(&side).unwrap().is_successor_of(&held));
    c.rebase().unwrap();
    assert!(Archive::open(&side).unwrap().is_successor_of(&held));
}

#[test]
fn a_file_of_another_lineage_is_not_a_successor() {
    let dir = tempfile::tempdir().unwrap();
    let (pa, pb) = (dir.path().join("a.dendro"), dir.path().join("b.dendro"));
    let mut a = create(&pa);
    let mut b = create(&pb);
    let held = Archive::open(&pa).unwrap();
    // Rebase the other file past the held one's generation.
    b.rebase().unwrap();
    b.rebase().unwrap();
    a.rebase().unwrap();
    let other = Archive::open(&pb).unwrap();
    assert_ne!(other.lineage_uuid(), held.lineage_uuid());
    assert!(other.generation() > held.generation());
    assert!(other.rebased_from().is_some());
    assert!(!other.is_successor_of(&held));
}

#[test]
fn a_chain_of_two_rebases_is_a_successor_of_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = create(&path);
    let held = Archive::open(&path).unwrap();
    db.rebase().unwrap();
    let mid = Archive::open(&path).unwrap();
    db.rebase().unwrap();
    let now = Archive::open(&path).unwrap();
    assert_eq!(now.generation(), 2);
    assert!(now.is_successor_of(&held));
    assert!(now.is_successor_of(&mid));
    // `rebased_from` names the file before the last rebase, not the original.
    assert_eq!(now.rebased_from(), Some(mid.file_uuid()));
}

#[test]
fn a_held_handle_that_has_refreshed_reads_the_reopened_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = create(&path);
    let held = Archive::open(&path).unwrap();
    let before = held.file_uuid();
    db.rebase().unwrap();
    // A read refreshes `held` onto the file at the path.
    held.read_sources().unwrap();
    let now = Archive::open(&path).unwrap();
    assert_ne!(held.file_uuid(), before);
    assert_eq!(held.file_uuid(), now.file_uuid());
    // Same file: false, and a consumer keeps either handle.
    assert!(!now.is_successor_of(&held));
}
