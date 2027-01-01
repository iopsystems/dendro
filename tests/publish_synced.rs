//! `ArchivePublisher` sends only commits whose writer sync returned success
//! (FORMAT-v6.md §12.1). A reader can see a commit before its sync
//! returns, and a commit whose sync failed can stay in the file until the
//! writer's next append removes it; the publisher ships neither.

// The fault hook, which is behind `test-support`.
#![cfg(feature = "test-support")]

use std::collections::BTreeMap;

use dendro::archive::{Archive, ArchiveMut, Faults, SourceMeta, WalRow};
use dendro::replicate::{ArchivePublisher, Frame};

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
        row: vec![ts as u8; 64],
    }
}

/// The row timestamps in a batch of frames.
fn shipped(frames: &[Frame]) -> Vec<i64> {
    frames
        .iter()
        .flat_map(|f| match f {
            Frame::Rows { rows, .. } => rows.iter().map(|r| r.ts).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// An archive holding row 1, then a commit of row 2 whose write landed and
/// whose sync failed, and whose truncate failed too: the record is in the
/// file, readers see it, and the writer reported the commit as failed.
fn failed_commit_on_disk(path: &std::path::Path) -> (ArchiveMut, Faults, i64) {
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row(1)]).unwrap();
    // Call 1 is the commit's write, call 2 its sync.
    faults.fail_from_in(2);
    assert!(db.insert_wal_rows(id, &[row(2)]).is_err());
    faults.clear();
    (db, faults, id)
}

/// A commit whose sync failed is never framed, though a reader sees it; the
/// next commit, whose sync succeeds, is.
#[test]
fn a_commit_whose_sync_failed_is_never_published() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let (mut db, _faults, id) = failed_commit_on_disk(&path);
    let reader = Archive::open(&path).unwrap();
    let live: Vec<i64> = reader
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|r| r.ts)
        .collect();
    assert_eq!(live, vec![1, 2], "a reader sees the failed commit");

    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1], "only the synced commit is framed");
    // The publisher put the handle's own view back.
    assert_eq!(reader.live_wal(id, "s").unwrap().len(), 2);

    db.insert_wal_rows(id, &[row(3)]).unwrap();
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 3]);
}

/// A tailing publisher opened while the failed commit is the last record
/// does not count it as sent, and ships the commit that replaces it.
#[test]
fn a_tailing_publisher_skips_a_failed_commit_and_ships_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.dendro");
    let (mut db, _faults, id) = failed_commit_on_disk(&path);
    let reader = Archive::open(&path).unwrap();
    let (mut publisher, _) = ArchivePublisher::tailing(&reader).unwrap();
    assert_eq!(
        shipped(&publisher.next(&reader).unwrap()),
        Vec::<i64>::new()
    );
    db.insert_wal_rows(id, &[row(3)]).unwrap();
    db.insert_wal_rows(id, &[row(4)]).unwrap();
    assert_eq!(shipped(&publisher.next(&reader).unwrap()), vec![3, 4]);
}

/// The marker after each commit's sync lets the publisher ship the newest
/// commit without waiting for another.
#[test]
fn the_newest_synced_commit_is_published_without_waiting_for_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("n.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let reader = Archive::open(&path).unwrap();
    let (mut publisher, _) = ArchivePublisher::tailing(&reader).unwrap();
    db.insert_wal_rows(id, &[row(5)]).unwrap();
    assert_eq!(shipped(&publisher.next(&reader).unwrap()), vec![5]);
}

/// A writer opening a file makes the records it holds durable before it
/// appends: a reader takes a record with bytes after it as synced, and the
/// previous writer may have been killed between a write and its sync. So
/// the open's first call to the file is a sync, and an open whose sync
/// fails is refused.
#[test]
fn a_writer_open_syncs_before_it_appends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("o.dendro");
    {
        let mut db = ArchiveMut::create(&path).unwrap();
        db.insert_source(&meta()).unwrap();
    }
    let faults = Faults::new();
    faults.fail_next();
    let err = ArchiveMut::open_with_faults(&path, &faults).unwrap_err();
    assert!(matches!(err, dendro::Error::Io { .. }), "{err:?}");
    faults.clear();
    ArchiveMut::open_with_faults(&path, &faults).unwrap();
}

/// Every row a fresh publisher over `reader` frames, catching up from the
/// start and then once more.
fn publish_all(reader: &Archive) -> Vec<i64> {
    let (mut publisher, opening) = ArchivePublisher::catching_up(reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(reader).unwrap()));
    sent
}

/// An archive holding rows 1 and 2, each committed and synced, whose
/// marker after row 2 was never written: the writer crashed at the marker,
/// so nothing it would have done after reaches the file. The writer is
/// dropped, which releases its lock and writes nothing.
fn synced_commit_without_marker(path: &std::path::Path) -> i64 {
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row(1)]).unwrap();
    // Call 1 is the commit's write, 2 its sync, 3 the marker's write.
    faults.crash_in(3, None);
    db.insert_wal_rows(id, &[row(2)]).unwrap();
    assert!(faults.fired());
    drop(db);
    id
}

/// An image in memory holds nothing back: no writer is syncing it, and a
/// serialized image is a complete copy. The file it was read from holds its
/// last commit back, because no marker follows it.
#[test]
fn an_image_in_memory_publishes_every_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.dendro");
    let id = synced_commit_without_marker(&path);
    assert_eq!(publish_all(&Archive::open(&path).unwrap()), vec![1]);
    let image = Archive::open_bytes(std::fs::read(&path).unwrap()).unwrap();
    let live: Vec<i64> = image
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|r| r.ts)
        .collect();
    assert_eq!(live, vec![1, 2]);
    assert_eq!(publish_all(&image), vec![1, 2]);
}

/// A writer killed between a commit's sync and its marker leaves that
/// commit held back. The next writer open syncs the file and writes the
/// marker, so the commit ships.
#[test]
fn a_reopened_writer_writes_the_missing_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    synced_commit_without_marker(&path);
    let reader = Archive::open(&path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1]);
    // The killed writer kept zeros ahead of its log (FORMAT-v6.md §10.1).
    // The log ends after its last nonzero byte, `end_sync`'s last byte.
    // A region file keeps its zeros inside the head region and its length
    // whole regions (FORMAT-v6-regions §R7.5), so this holds for the
    // linear layout only.
    let bytes = std::fs::read(&path).unwrap();
    let log_end = bytes.len() - bytes.iter().rev().take_while(|&&b| b == 0).count();
    assert!(log_end < bytes.len(), "zeros follow the log");
    let _db = ArchiveMut::open(&path).unwrap();
    if std::env::var_os("DENDRO_TEST_LAYOUT").is_none() {
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            log_end as u64 + 64,
            "the open removes the zeros and appends one 64-byte marker"
        );
    }
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2]);
}

/// A region file (FORMAT-v6-regions §R10): a commit whose write landed
/// and whose sync failed is in the head region, and a reader's plain view
/// takes it, since a record after it checks; the publisher reads through
/// the synced view (§R2.5, §R8), which does not, and ships it never. The
/// next commit, after the writer left the region (§R6.4), ships.
#[test]
fn an_unsynced_commit_of_a_region_file_is_not_published() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("g.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_layout_and_faults(
        &path,
        dendro::archive::Layout::regions(),
        &faults,
    )
    .unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row(1)]).unwrap();
    // Call 1 is the commit's write; every later call fails, its sync
    // among them.
    faults.fail_from_in(2);
    assert!(db.insert_wal_rows(id, &[row(2)]).is_err());
    faults.clear();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        u16::from_le_bytes([bytes[50], bytes[51]]) & 1,
        1,
        "a region file"
    );

    let reader = Archive::open(&path).unwrap();
    let live: Vec<i64> = reader
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|r| r.ts)
        .collect();
    assert_eq!(live, vec![1, 2], "a reader's plain view takes the commit");
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1], "only the synced commit is framed");

    db.insert_wal_rows(id, &[row(3)]).unwrap();
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 3]);
    drop(db);
    assert_eq!(publish_all(&Archive::open(&path).unwrap()), vec![1, 3]);
}

#[path = "support/region_files.rs"]
mod region_files;

/// Every test in this file again, on region files: the replication stream
/// does not depend on the layout, and the publisher reads a region file
/// through its synced view (FORMAT-v6-regions §R10, §R8).
#[test]
fn every_test_here_passes_on_region_files() {
    region_files::rerun_on_region_files("every_test_here_passes_on_region_files", &[]);
}
