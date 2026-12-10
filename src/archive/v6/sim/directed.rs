//! Directed cases on the simulated filesystem: one writer step put at one
//! point of another handle's calls with [`SimFs::before_call`], for the
//! mutations of the journal entry
//! (`docs/journal/2026-12-09-deterministic-io-simulation.md`, "Mutation
//! checks") that random scheduling does not reach.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::fs::{CrashMode, FullVolume, SimCall, SimFs, Who};
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::{Archive, ArchiveMut, SourceMeta, WalRow};

fn source() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "w".into(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8 | 1; 100],
    }
}

/// The timestamps of the live rows `db` reads through its current view.
fn live(db: &Archive, id: i64) -> Vec<i64> {
    db.live_wal(id, "w").unwrap().iter().map(|r| r.ts).collect()
}

/// FORMAT-v6.md §2.4, §8.1: a writer's open syncs a last record that a
/// killed writer left unsynced, before it appends after it.
///
/// A closed file ends at its log, so a writer's first commit after opening
/// it crosses the length. That writer is killed after the commit's bytes
/// (row 2) landed in the page cache and before the zeros after them or its
/// sync: the file ends at the commit, unsynced. The next writer's open
/// finds the length equal to the log's end and syncs. Its first commit
/// (row 3) writes after row 2; before that commit's sync, a reader's synced
/// read takes row 2 as synced, because a record follows it (§2.4). The
/// power then fails, keeping nothing that was not synced. Row 2 must
/// survive: a synced read saw it. Without the open's sync it is lost
/// (mutation `no-open-sync`).
#[test]
fn a_record_a_killed_writer_left_unsynced_survives_a_power_loss_after_a_synced_read() {
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create(&path).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    drop(w);
    assert!(fs.pending_writes("a.dendro").is_empty());

    // The first writer: killed in its first commit, after the commit's
    // whole write.
    let faults = Faults::none();
    let mut w = ArchiveMut::open_with(&path, faults.clone()).unwrap();
    let before = fs.len_of("a.dendro").unwrap();
    faults.set(Some(Fault::Crash {
        at: faults.count() + 1,
        short: Some(usize::MAX),
    }));
    assert!(w.insert_wal_rows(id, &[row(2)]).is_err());
    drop(w);
    let pending = fs.pending_writes("a.dendro");
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].0, before, "the commit was written at the end");
    assert_eq!(
        fs.len_of("a.dendro").unwrap(),
        pending[0].0 + pending[0].1,
        "no zeros after the commit"
    );

    // The next writer; a synced read and a power loss before its first
    // commit's sync.
    let mut w = ArchiveMut::open(&path).unwrap();
    let seen = Arc::new(Mutex::new(None));
    {
        let fs2 = fs.clone();
        let path = path.clone();
        let seen = seen.clone();
        fs.before_call(
            |who, call| who == Who::Writer && call == SimCall::Sync,
            move || {
                let db = Archive::open(&path).unwrap();
                let rows = db.read_synced(|r| Ok(live(r, id))).unwrap();
                *seen.lock().unwrap() = Some(rows);
                fs2.crash(&mut |_| 0);
            },
        );
    }
    assert!(w.insert_wal_rows(id, &[row(3)]).is_err());
    drop(w);
    assert_eq!(fs.hooks_pending(), 0, "the hook ran");
    let seen = seen.lock().unwrap().clone().unwrap();
    assert_eq!(seen, vec![1, 2], "the synced read took row 2 as synced");
    let db = Archive::open(&path).unwrap();
    assert_eq!(
        live(&db, id),
        vec![1, 2],
        "the power loss kept what was read as synced"
    );
}
