//! `Archive::path_refused` (FORMAT-v6.md §12.1): after a refresh, whether
//! the path a reader was opened from names a file the reader did not
//! follow. A rebase's file is followed; a plain copy, another archive, a
//! v4 or v5 file and a removed path are not. Reads go on returning the
//! held file's rows.
//!
//! Mutations seen red: `follow_rebase` setting `false` where it refuses
//! the path's file fails every `true` assertion after a rename or removal;
//! `refresh` leaving the value as it was when the path names its file
//! fails the `false` once the path is restored, and the same in a
//! publisher's call fails the publisher test; `follow_rebase` setting
//! `true` after it moves fails `a_reader_follows_a_rebase`; the open of a
//! converted path not setting `true` fails the converted handle's first
//! assertion, and `refresh` clearing it on a handle with no path fails its
//! second; `path_refused` checking the path itself fails the pinned test.
//! No test reaches `follow_rebase`'s call of `names_superseded`, which
//! needs a rename between the reader's open of the path and its check;
//! the unit test in src/archive/store/mod.rs covers the function.
#![cfg(all(feature = "write", unix))]

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};
use dendro::replicate::ArchivePublisher;

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8; 16],
    }
}

fn rows(r: &Archive, id: i64) -> Vec<i64> {
    r.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect()
}

/// An archive at `path` with rows 1 and 2, and its source id.
fn archive(path: &Path) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create(path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row(1), row(2)]).unwrap();
    (db, id)
}

#[test]
fn a_reader_follows_a_rebase() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = archive(&path);
    let reader = Archive::open(&path).unwrap();
    assert!(!reader.path_refused());
    let held = reader.file_uuid();
    db.rebase().unwrap();
    db.insert_wal_rows(id, &[row(3)]).unwrap();
    reader.refresh().unwrap();
    assert!(!reader.path_refused());
    assert_ne!(reader.file_uuid(), held, "moved to the rebase's file");
    assert_eq!(rows(&reader, id), vec![1, 2, 3]);
}

/// A plain copy renamed over the path is refused. Once the path names the
/// held file again, the next refresh returns it to `false`.
#[test]
fn a_plain_copy_renamed_over_the_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let copy = dir.path().join("copy.dendro");
    let kept = dir.path().join("kept.dendro");
    let (mut db, id) = archive(&path);
    std::fs::copy(&path, &copy).unwrap();
    db.insert_wal_rows(id, &[row(3)]).unwrap();
    drop(db);
    let reader = Archive::open(&path).unwrap();
    let held = reader.file_uuid();
    std::fs::hard_link(&path, &kept).unwrap();
    std::fs::rename(&copy, &path).unwrap();
    reader.refresh().unwrap();
    assert!(reader.path_refused());
    assert_eq!(reader.file_uuid(), held);
    assert_eq!(rows(&reader, id), vec![1, 2, 3], "the held file's rows");
    assert!(reader.path_refused(), "a read keeps it");
    std::fs::rename(&kept, &path).unwrap();
    reader.refresh().unwrap();
    assert!(!reader.path_refused(), "the path names the held file again");
}

/// A publisher's calls refresh through the synced view, and set the value
/// as `refresh` does.
#[test]
fn a_publisher_call_sets_it_as_a_refresh_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let copy = dir.path().join("copy.dendro");
    let kept = dir.path().join("kept.dendro");
    let (db, _) = archive(&path);
    std::fs::copy(&path, &copy).unwrap();
    drop(db);
    let reader = Archive::open(&path).unwrap();
    let (mut publisher, _) = ArchivePublisher::tailing(&reader).unwrap();
    std::fs::hard_link(&path, &kept).unwrap();
    std::fs::rename(&copy, &path).unwrap();
    publisher.next(&reader).unwrap();
    assert!(reader.path_refused());
    std::fs::rename(&kept, &path).unwrap();
    publisher.next(&reader).unwrap();
    assert!(!reader.path_refused(), "the path names the held file again");
}

#[test]
fn another_archive_renamed_over_the_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let other = dir.path().join("b.dendro");
    let (db, id) = archive(&path);
    drop(db);
    let (mut b, bid) = archive(&other);
    b.insert_wal_rows(bid, &[row(9)]).unwrap();
    drop(b);
    let reader = Archive::open(&path).unwrap();
    std::fs::rename(&other, &path).unwrap();
    reader.refresh().unwrap();
    assert!(reader.path_refused());
    assert_eq!(rows(&reader, id), vec![1, 2]);
}

/// A removed path is reported, and the held file, still open, is read.
#[test]
fn a_removed_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (mut db, id) = archive(&path);
    let reader = Archive::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    db.insert_wal_rows(id, &[row(3)]).unwrap();
    reader.refresh().unwrap();
    assert!(reader.path_refused());
    assert_eq!(rows(&reader, id), vec![1, 2, 3]);
}

/// No refresh runs inside `read_snapshot`, so it keeps the value the
/// refresh at its start found.
#[test]
fn a_pinned_reader_keeps_the_value_from_before_the_pin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (db, id) = archive(&path);
    drop(db);
    let reader = Archive::open(&path).unwrap();
    reader
        .read_snapshot(|r| {
            std::fs::remove_file(&path).unwrap();
            r.refresh()?;
            assert!(!r.path_refused());
            assert_eq!(rows(r, id), vec![1, 2]);
            Ok(())
        })
        .unwrap();
    reader.refresh().unwrap();
    assert!(reader.path_refused());
}

#[test]
fn an_image_in_memory_has_no_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (db, id) = archive(&path);
    drop(db);
    let reader = Archive::open_bytes(std::fs::read(&path).unwrap()).unwrap();
    reader.refresh().unwrap();
    assert!(!reader.path_refused());
    assert_eq!(rows(&reader, id), vec![1, 2]);
}

#[cfg(feature = "read-v5")]
mod v5 {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

    /// A v5 file renamed over a v6 reader's path is refused.
    #[test]
    fn a_v5_file_renamed_over_the_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dendro");
        let v5 = dir.path().join("v5.dendro");
        let (db, id) = archive(&path);
        drop(db);
        let reader = Archive::open(&path).unwrap();
        std::fs::write(&v5, FIXTURE).unwrap();
        std::fs::rename(&v5, &path).unwrap();
        reader.refresh().unwrap();
        assert!(reader.path_refused());
        assert_eq!(rows(&reader, id), vec![1, 2]);
    }

    /// A handle on a converted copy follows nothing at the path, so it
    /// reports the path refused from its open, before and after a writer
    /// converts the file in place and rebases it. An image converted in
    /// memory has no path.
    #[test]
    fn a_converted_handle_reports_the_path_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dendro");
        std::fs::write(&path, FIXTURE).unwrap();
        let reader = Archive::open(&path).unwrap();
        assert!(reader.converted_from().is_some());
        assert!(reader.path_refused());
        let held = reader.file_uuid();
        let mut db = ArchiveMut::open(&path).unwrap();
        db.rebase().unwrap();
        drop(db);
        reader.refresh().unwrap();
        assert!(reader.path_refused());
        assert_eq!(reader.file_uuid(), held, "a converted handle never moves");

        let image = Archive::open_bytes(FIXTURE.to_vec()).unwrap();
        assert!(image.converted_from().is_some());
        assert!(!image.path_refused());
    }
}
