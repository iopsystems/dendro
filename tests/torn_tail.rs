#![cfg(feature = "test-support")]
//! A writer removes a torn tail before it appends (FORMAT-v6.md §2.4):
//! when it opens a file whose last record did not land whole, and when one
//! of its own appends failed. Each test leaves a torn record longer than
//! the record written after it, so bytes left behind would sit past the
//! end of the log, and compares the file with a control that never tore.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, Faults, SourceMeta, WalRow};

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64, len: usize) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![7; len],
    }
}

const BIG: usize = 16 * 1024;
const TORN: usize = 8 * 1024;

fn live(path: &Path, id: i64) -> Vec<(i64, usize)> {
    Archive::open(path)
        .unwrap()
        .live_wal(id, "s")
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.row.len()))
        .collect()
}

/// The file's length without the zeros after the log's last record, whose
/// `end_sync` ends in a nonzero byte.
fn log_len(path: &Path) -> u64 {
    let b = std::fs::read(path).unwrap();
    (b.len() - b.iter().rev().take_while(|&&x| x == 0).count()) as u64
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

#[test]
fn a_writer_opening_a_torn_file_removes_the_tail_before_appending() {
    let dir = tempfile::tempdir().unwrap();

    // Control: the same commits, with the big one crashing before any byte
    // lands.
    let ctrl = dir.path().join("ctrl.dendro");
    let torn = dir.path().join("torn.dendro");
    let mut ids = Vec::new();
    for (path, short) in [(&ctrl, None), (&torn, Some(TORN))] {
        let faults = Faults::new();
        // The file ends at its log, so its length shows what lies past it
        // (FORMAT-v6.md §10.1).
        faults.end_at_log(true);
        let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        faults.crash_in(1, short);
        db.insert_wal_rows(id, &[row(1, BIG)]).unwrap_err();
        assert!(faults.fired());
        drop(db);
        ids.push(id);
    }
    assert_eq!(
        file_len(&torn),
        file_len(&ctrl) + TORN as u64,
        "the crash did not leave a torn tail"
    );
    for (path, &id) in [&ctrl, &torn].into_iter().zip(&ids) {
        let faults = Faults::new();
        faults.end_at_log(true);
        let mut db = ArchiveMut::open_with_faults(path, &faults).unwrap();
        db.insert_wal_rows(id, &[row(1, 8)]).unwrap();
        drop(db);
        assert_eq!(live(path, id), vec![(1, 8)]);
    }
    assert_eq!(
        file_len(&torn),
        file_len(&ctrl),
        "the reopened writer left torn bytes past the end of the log"
    );
}

#[test]
fn a_writer_whose_append_failed_removes_the_record_before_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let ctrl = dir.path().join("ctrl.dendro");
    let torn = dir.path().join("torn.dendro");
    let mut lens = Vec::new();
    for (path, fail) in [(&ctrl, false), (&torn, true)] {
        let faults = Faults::new();
        // No zeros ahead of the log, so the bytes past it are what the
        // failed append left. Its cleanup zeros them and keeps the length
        // (FORMAT-v6.md §10.1).
        faults.end_at_log(true);
        let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        if fail {
            // The write lands; the sync fails, and so does the truncate
            // that would remove the record, so the next append must.
            faults.fail_from_in(2);
            db.insert_wal_rows(id, &[row(1, BIG)]).unwrap_err();
            faults.clear();
            assert!(file_len(path) > BIG as u64);
        }
        db.insert_wal_rows(id, &[row(1, 8)]).unwrap();
        lens.push(log_len(path));
        drop(db);
        assert_eq!(live(path, id), vec![(1, 8)]);
    }
    assert_eq!(
        lens[1], lens[0],
        "the append after a failed one left the failed record's bytes past the end of the log"
    );
}
