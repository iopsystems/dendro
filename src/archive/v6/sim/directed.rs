//! Directed cases on the simulated filesystem: one writer step put at one
//! point of another handle's calls with [`SimFs::before_call`] (or a
//! failed sync with [`SimFs::before_failed_sync`]), for the mutations of
//! the journal entry (`docs/journal/2026-12-09-deterministic-io-simulation.md`,
//! "Mutation checks") that random scheduling does not reach, and for its
//! finding 7.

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
    // The open's release of preallocation (a grow by one byte and a shrink)
    // may have left a rewrite of the last block pending before the commit.
    let pending = fs.pending_writes("a.dendro");
    let &(off, len) = pending.last().expect("the commit's write");
    assert_eq!(
        off, before,
        "the commit was written at the end: {pending:?}"
    );
    assert_eq!(
        fs.len_of("a.dendro").unwrap(),
        off + len,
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

/// A segment's bytes: no all-zero sector, so a punch or a hole shows.
fn seg_bytes(seq: u64, n: usize) -> Vec<u8> {
    (0..n).map(|i| (i as u8) ^ (seq as u8) | 1).collect()
}

fn seg_meta(seq: u64) -> crate::archive::SegmentMeta {
    crate::archive::SegmentMeta {
        rows: 1,
        first_ts: seq as i64,
        last_ts: seq as i64,
    }
}

/// The writer of [`an_open_restarts_when_a_failed_record_was_overwritten_by_two`]
/// up to the record that fails: a source, a segment, and the row commit
/// `X`.
fn written_after_prefix(fs: &Arc<SimFs>, faults: Faults) -> (ArchiveMut, i64) {
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create_with(&path, faults).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_segment(id, "s", 1, &seg_meta(1), &seg_bytes(1, 4000))
        .unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    (w, id)
}

/// The end of the log after an acknowledged commit: the end of the commit's
/// sync marker, the one write since the commit's sync.
fn log_end(fs: &SimFs) -> u64 {
    let pending = fs.pending_writes("a.dendro");
    assert_eq!(pending.len(), 1, "only the marker is unsynced: {pending:?}");
    assert_eq!(pending[0].1, 64);
    pending[0].0 + 64
}

/// The length of the record a segment of `n` bytes at `seq` commits after
/// [`written_after_prefix`], without its marker.
fn segment_record_len(seq: u64, n: usize) -> u64 {
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let (mut w, id) = written_after_prefix(&fs, Faults::none());
    let e = log_end(&fs);
    w.insert_segment(id, "s", seq, &seg_meta(seq), &seg_bytes(seq, n))
        .unwrap();
    log_end(&fs) - 64 - e
}

/// FORMAT-v6.md §4.2 step 6 (`written_after` in `log.rs`): a record at the
/// end of the log an open found counts as written after the search only
/// when it is numbered next.
///
/// The writer's commit `F` (a segment) is written at the end of the log
/// and its sync fails; before the writer truncates, a reader's
/// `log::open` reads `F` as the last record and stops before step 6's read
/// of the length. The writer truncates the file to the log's end, then
/// commits `G` (a segment 64 bytes shorter than `F`) and its 64-byte
/// marker, which together end where `F` ended, and a row commit `H` that
/// starts there. The length changed, and the record at `F`'s end checks
/// whole but is numbered two past `F`. The open restarts and returns the
/// log as the writer left it. If `written_after` took a record of any
/// number (mutation `written-after-any-number`), the open would return the
/// log ending at `F`, whose bytes `G` and its marker overwrote.
///
/// `Archive::open` does not show the mutation in this case: its first
/// refresh (`refresh_view` in `store/mod.rs`) reads the last record's
/// 12-byte tail, finds `F`'s gone, and opens again. So the test calls
/// `log::open`.
#[test]
fn an_open_restarts_when_a_failed_record_was_overwritten_by_two() {
    use std::sync::mpsc::channel;
    use std::time::Duration;

    // `F` is as long as `G` and its marker.
    let g_len = 3000;
    let target = segment_record_len(11, g_len) + 64;
    let f_len = g_len + (target - segment_record_len(10, g_len)) as usize;
    assert_eq!(
        segment_record_len(10, f_len),
        target,
        "F's record is as long as G's and a marker"
    );

    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let faults = Faults::none();
    let (mut w, id) = written_after_prefix(&fs, faults.clone());
    let e = log_end(&fs);
    let len0 = fs.len_of("a.dendro").unwrap();
    assert!(len0 > e + (1 << 20), "zeros ahead of the log");
    let f_end = e + segment_record_len(10, f_len);

    // The reader stops at step 6's read of the length, after it read `F`.
    let (at_step6, wait_at_step6) = channel::<()>();
    let (go, wait_go) = channel::<()>();
    let mut read_f = false;
    fs.before_call(
        move |who, call| {
            match (who, call) {
                (Who::Reader, SimCall::Read { off, len }) if off <= e && e < off + len => {
                    read_f = true
                }
                (Who::Reader, SimCall::Len) if read_f => return true,
                _ => {}
            }
            false
        },
        move || {
            at_step6.send(()).unwrap();
            wait_go.recv_timeout(Duration::from_secs(5)).unwrap();
        },
    );
    // The reader runs once `F` is written and its sync failed, before the
    // truncate's read of the length. (The fault hook fails the sync before
    // the simulated call.)
    let reader = Arc::new(Mutex::new(None));
    {
        let path = path.clone();
        let reader = reader.clone();
        let mut wrote_f = false;
        fs.before_call(
            move |who, call| {
                match (who, call) {
                    (Who::Writer, SimCall::Write { off, .. }) if off == e => wrote_f = true,
                    (Who::Writer, SimCall::Len) if wrote_f => return true,
                    _ => {}
                }
                false
            },
            move || {
                *reader.lock().unwrap() = Some(std::thread::spawn(move || {
                    let h = crate::archive::v6::sys::open(
                        &path,
                        crate::archive::v6::sys::OpenHow::Read,
                    )
                    .unwrap();
                    crate::archive::v6::log::open(&h, "reader").map(|o| o.end)
                }));
                wait_at_step6
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the reader reached step 6 after reading F");
            },
        );
    }
    // `F`: its write, then its sync, which fails.
    faults.set(Some(Fault::Fail {
        at: faults.count() + 2,
    }));
    assert!(w
        .insert_segment(id, "s", 10, &seg_meta(10), &seg_bytes(10, f_len))
        .is_err());
    faults.set(None);
    assert_eq!(fs.len_of("a.dendro").unwrap(), e, "F was truncated");
    // `G` and its marker end where `F` did; `H` starts there.
    w.insert_segment(id, "s", 11, &seg_meta(11), &seg_bytes(11, g_len))
        .unwrap();
    assert_eq!(log_end(&fs), f_end, "G and its marker end where F ended");
    w.insert_wal_rows(id, &[row(2)]).unwrap();
    assert_ne!(fs.len_of("a.dendro").unwrap(), len0, "the length changed");
    go.send(()).unwrap();
    let handle = reader.lock().unwrap().take().expect("the reader started");
    let end = handle.join().unwrap().unwrap();
    assert_eq!(fs.hooks_pending(), 0, "both hooks ran");
    assert_ne!(
        end, f_end,
        "the open returned the log ending at the failed F"
    );
    assert_eq!(end, log_end(&fs), "the open returned the writer's log");
}

/// The scenario of finding 7 (the journal entry's Findings): writer `A`'s
/// commit `C` (a segment spanning several blocks) is written; when `fail`,
/// its sync fails as a writeback error does, which marks `C`'s pages clean
/// without writing them. `A` is then killed. Writer `B`'s open finds `C` as
/// the last record and syncs (§2.4): its own sync, on a new description,
/// succeeds and writes nothing of `C` but the block its truncate rewrites.
/// `B` commits row 2, acknowledged, after `C`. The power then fails,
/// keeping nothing that was not synced. The file must hold `C` and row 2,
/// and `verify` must pass.
fn a_failed_sync_then_a_new_writer(fail: bool) {
    a_failed_sync_then_a_new_writer_after(fail, row(1), false);
}

/// [`a_failed_sync_then_a_new_writer`] with `row1` as the row commit before
/// `C`; with `open_sync_fails`, `B`'s open's first sync fails too.
fn a_failed_sync_then_a_new_writer_after(fail: bool, row1: WalRow, open_sync_fails: bool) {
    use crate::archive::Depth;

    let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let faults = Faults::none();
    let mut a = ArchiveMut::create_with(&path, faults.clone()).unwrap();
    let id = a.insert_source(&source()).unwrap();
    a.insert_wal_rows(id, &[row1]).unwrap();
    // `A` is killed at its first counted call after `C`'s sync: its
    // truncate after the failure, or `C`'s marker after a success.
    let on_sync = {
        let faults = faults.clone();
        move || {
            faults.set(Some(Fault::Crash {
                at: faults.count() + 1,
                short: None,
            }))
        }
    };
    if fail {
        fs.before_failed_sync(Who::Writer, on_sync);
    } else {
        fs.before_call(
            |who, call| who == Who::Writer && call == SimCall::Sync,
            on_sync,
        );
    }
    let c = seg_bytes(1, 40_000);
    let r = a.insert_segment(id, "s", 1, &seg_meta(1), &c);
    assert_eq!(r.is_err(), fail, "C's commit: {r:?}");
    drop(a);
    assert_eq!(fs.hooks_pending(), 0, "the hook ran");

    if open_sync_fails {
        fs.before_failed_sync(Who::Writer, || {});
    }
    let mut b = ArchiveMut::open(&path).unwrap();
    assert_eq!(fs.hooks_pending(), 0, "the hook ran");
    b.insert_wal_rows(id, &[row(2)]).unwrap();
    drop(b);
    fs.crash(&mut |_| 0);
    let db = Archive::open(&path).unwrap();
    assert_eq!(live(&db, id), vec![1, 2], "row 2 was acknowledged");
    match db.read_segment_bytes(id, "s", 1) {
        Ok(Some(got)) => assert!(got == c, "C's bytes changed"),
        r => panic!(
            "C, which row 2's commit follows, does not survive: {:?}",
            r.map(|b| b.map(|b| b.len()))
        ),
    }
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.is_sound(), "verify: {:?}", rep.problems);
}

/// The control of
/// [`a_record_whose_sync_failed_survives_the_next_writers_open_and_commit`]:
/// `C`'s sync succeeds.
#[test]
fn a_synced_record_survives_the_next_writers_open_and_commit() {
    a_failed_sync_then_a_new_writer(false);
}

/// Finding 7: a record whose sync failed in a writer that was then killed,
/// and an acknowledged commit after it. The next writer's open syncs the
/// record (§2.4), but its pages are clean, so the sync writes nothing and
/// succeeds: the error was reported to the killed writer's description.
/// The power loss loses the record's bytes, which the acknowledged commit
/// follows, and `C` reads as damaged. A possible fix: the open writes the
/// unsynced last record's bytes again before its sync, so its pages are
/// dirty.
#[test]
fn a_record_whose_sync_failed_survives_the_next_writers_open_and_commit() {
    a_failed_sync_then_a_new_writer(true);
}

/// A row commit of `n` bytes of row data, with no all-zero run.
fn row_of(ts: i64, n: usize) -> WalRow {
    WalRow {
        stream: "w".into(),
        ts,
        wall_offset: 0,
        row: (0..n).map(|i| (i as u8) ^ (ts as u8) | 1).collect(),
    }
}

/// Where the sync marker after the last row commit starts, in a log of a
/// source and one row commit per row of `rows`.
fn marker_after(rows: &[WalRow]) -> u64 {
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create(&path).unwrap();
    let id = w.insert_source(&source()).unwrap();
    for r in rows {
        w.insert_wal_rows(id, std::slice::from_ref(r)).unwrap();
    }
    log_end(&fs) - 64
}

/// A row size for `K`, the row commit after `before`'s, that puts its
/// marker at `at` within a 4 KiB block.
fn k_len_for_marker_at(before: &[WalRow], at: u64, ts: i64) -> usize {
    let mut n = 2000usize;
    for _ in 0..8 {
        let mut rows = before.to_vec();
        rows.push(row_of(ts, n));
        let m = marker_after(&rows) % 4096;
        if m == at {
            return n;
        }
        n += ((at + 4096 - m) % 4096) as usize;
    }
    panic!("no row size puts K's marker at {at} in its block");
}

/// Finding 7 within one writer: commit `K` is synced and its 64-byte sync
/// marker `M` written without a sync (§2.4), `at` bytes into a 4 KiB
/// block. The next commit's sync fails as a writeback error does, which
/// marks `M`'s pages clean without writing them. The writer's cleanup
/// truncates to the end of its log, which keeps `M`, and syncs; that sync
/// succeeds on the same description. The writer then commits row 4,
/// acknowledged, and closes. The power then fails, keeping nothing that
/// was not synced. A truncate rewrites only the block it cuts into, and
/// the next commit only the blocks it writes: when `M` crosses a block
/// boundary its first part is in neither, and when it ends at a boundary
/// all of it is. Without a rewrite of `M` before the cleanup's sync, `M`
/// is lost and row 4 behind it. With `fail` false (the control) the sync
/// succeeds and row 3 is kept too.
fn a_failed_sync_after_a_marker(at: u64, fail: bool) {
    use crate::archive::Depth;

    let n = k_len_for_marker_at(&[row(1)], at, 2);
    let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create(&path).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    w.insert_wal_rows(id, &[row_of(2, n)]).unwrap();
    assert_eq!(log_end(&fs) % 4096, (at + 64) % 4096, "M is where asked");
    if fail {
        fs.before_failed_sync(Who::Writer, || {});
    }
    let r = w.insert_wal_rows(id, &[row(3)]);
    assert_eq!(r.is_err(), fail, "row 3's commit: {r:?}");
    assert_eq!(fs.hooks_pending(), 0, "the hook ran");
    w.insert_wal_rows(id, &[row(4)]).unwrap();
    drop(w);
    fs.crash(&mut |_| 0);
    let db = Archive::open(&path).unwrap();
    let want = if fail {
        vec![1, 2, 4]
    } else {
        vec![1, 2, 3, 4]
    };
    assert_eq!(live(&db, id), want, "row 4 was acknowledged");
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.is_sound(), "verify: {:?}", rep.problems);
}

/// [`a_failed_sync_after_a_marker`] with `M` crossing a block boundary
/// (random seed 7546's shape).
#[test]
fn a_marker_across_a_block_boundary_survives_a_failed_sync_after_it() {
    a_failed_sync_after_a_marker(4096 - 16, true);
}

/// [`a_failed_sync_after_a_marker`] with `M` ending at a block boundary
/// (punch seed 346's shape).
#[test]
fn a_marker_ending_at_a_block_boundary_survives_a_failed_sync_after_it() {
    a_failed_sync_after_a_marker(4096 - 64, true);
}

/// The control of the two cases above: the sync after `M` succeeds.
#[test]
fn a_marker_survives_a_successful_sync_after_it() {
    a_failed_sync_after_a_marker(4096 - 16, false);
    a_failed_sync_after_a_marker(4096 - 64, false);
}

/// [`a_failed_sync_then_a_new_writer`] with the sync marker after row 1
/// crossing a block boundary. `C`'s failed sync drops the marker's write
/// too. The open's rewrite of `C` dirties the block the marker ends in, not
/// the one it starts in, so the open must rewrite the markers before the
/// last record as well.
#[test]
fn a_marker_before_a_record_whose_sync_failed_survives_the_next_writers_open() {
    let n = k_len_for_marker_at(&[], 4096 - 16, 1);
    a_failed_sync_then_a_new_writer_after(true, row_of(1, n), false);
}

/// [`a_failed_sync_then_a_new_writer`] where `B`'s open's first sync, in
/// the truncate of the zeros `A` kept after the log, fails too. Its pages
/// are clean again; the open falls back to overwriting the zeros (§10.1, "A
/// full volume") and syncs once more, and that sync must rewrite `C`
/// again.
#[test]
fn a_record_whose_sync_failed_survives_a_failed_sync_in_the_next_writers_open() {
    a_failed_sync_then_a_new_writer_after(true, row(1), true);
}

/// A writer whose commit of `row(2)` failed, and whose truncate of that
/// commit's bytes failed too: every counted call from the failed sync on
/// fails until `faults` is cleared.
fn a_failed_commit_and_truncate() -> (Arc<SimFs>, std::path::PathBuf, Faults, ArchiveMut, i64) {
    let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let faults = Faults::none();
    let mut w = ArchiveMut::create_with(&path, faults.clone()).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    fs.before_failed_sync(Who::Writer, {
        let faults = faults.clone();
        move || {
            faults.set(Some(Fault::FailFrom {
                at: faults.count() + 1,
            }))
        }
    });
    assert!(w.insert_wal_rows(id, &[row(2)]).is_err());
    assert_eq!(fs.hooks_pending(), 0, "the hook ran");
    (fs, path, faults, w, id)
}

/// An empty commit after a failed commit whose truncate also failed must
/// not report success while the truncate is owed. It returns the
/// truncate's error, and `Ok` once the truncate has run; the failed commit
/// is then not in the file after a power loss. The crash comes before the
/// handle is dropped, because a close truncates the failed bytes itself.
#[test]
fn an_empty_commit_reports_a_failed_commits_unfinished_truncate() {
    let (fs, path, faults, mut w, id) = a_failed_commit_and_truncate();
    for _ in 0..2 {
        assert!(w.transaction(|_| Ok(())).is_err());
        assert!(w.discard_live_rows(id, &|_| false).is_err());
    }
    faults.set(None);
    let commits = w.commits();
    w.transaction(|_| Ok(())).unwrap();
    assert_eq!(w.commits(), commits);
    fs.crash(&mut |n| n - 1);
    drop(w);
    let db = Archive::open(&path).unwrap();
    assert_eq!(
        live(&db, id),
        vec![1],
        "the failed commit is not in the file"
    );
}

/// The idle full sync (`sync_if_due`) truncates a failed commit's bytes
/// before it syncs, so it does not make that commit durable. The crash
/// keeps only what was synced.
#[test]
fn the_idle_sync_truncates_a_failed_commit_first() {
    let (fs, path, faults, mut w, id) = a_failed_commit_and_truncate();
    w.make_full_sync_due();
    let e = w.sync_if_due().unwrap_err();
    assert!(e.to_string().contains("truncate"), "{e}");
    faults.set(None);
    w.make_full_sync_due();
    w.sync_if_due().unwrap();
    fs.crash(&mut |_| 0);
    drop(w);
    let db = Archive::open(&path).unwrap();
    assert_eq!(
        live(&db, id),
        vec![1],
        "the failed commit is not in the file"
    );
}

/// A cleanup whose truncate succeeds but whose sync fails must not write
/// zeros past the new EOF when it retries the sync through the fallback.
#[test]
fn a_failed_cleanup_sync_does_not_extend_the_truncated_file() {
    let (fs, path, faults, mut w, id) = a_failed_commit_and_truncate();
    faults.set(None);
    faults.set_refuse_punches(true);
    let before_cleanup = fs.len_of("a.dendro").unwrap();
    let truncated_len = Arc::new(Mutex::new(None));
    fs.before_failed_sync(Who::Writer, {
        let fs = fs.clone();
        let truncated_len = truncated_len.clone();
        move || {
            let len = fs.len_of("a.dendro").unwrap();
            assert!(len < before_cleanup, "the truncate succeeded");
            *truncated_len.lock().unwrap() = Some(len);
        }
    });
    w.make_full_sync_due();
    w.sync_if_due().unwrap();
    assert_eq!(fs.hooks_pending(), 0, "the cleanup sync failed");
    let after_cleanup = fs.len_of("a.dendro").unwrap();
    assert!(after_cleanup <= before_cleanup);
    assert_eq!(
        Some(after_cleanup),
        *truncated_len.lock().unwrap(),
        "the fallback kept the truncated length"
    );
    fs.crash(&mut |_| 0);
    drop(w);
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![1]);
}

/// A full APFS volume refuses the failed commit's truncate with ENOSPC.
/// Hold the cleanup until the idle check, then allow either punching the
/// zeros past the log or only overwriting allocated bytes. Both paths
/// must let the full sync run without making the failed commit durable.
fn an_idle_sync_after_a_failed_commit_on_a_full_apfs_volume(punch: bool) {
    let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Apfs);
    let path = fs.path("a.dendro");
    let faults = Faults::none();
    let mut w = ArchiveMut::create_with(&path, faults.clone()).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    fs.set_free_blocks(Some(0));
    faults.set_refuse_punches(true);
    fs.before_failed_sync(Who::Writer, {
        let faults = faults.clone();
        move || {
            // Let the truncate reach the full filesystem, then fail the
            // zero write so cleanup is still owed at the idle check.
            faults.set(Some(Fault::FailFrom {
                at: faults.count() + 2,
            }));
        }
    });
    let before = fs.stats();
    assert!(w.insert_wal_rows(id, &[row(2)]).is_err());
    assert_eq!(fs.hooks_pending(), 0, "the failed sync ran");
    assert_eq!(fs.stats().enospc, before.enospc + 1, "truncate got ENOSPC");
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![1, 2]);

    faults.set(None);
    faults.set_refuse_punches(!punch);
    let before = fs.stats();
    let len = fs.len_of("a.dendro").unwrap();
    w.make_full_sync_due();
    w.sync_if_due().unwrap();
    assert_eq!(
        fs.stats().syncs,
        before.syncs + 2,
        "the cleanup sync and idle full sync both ran"
    );
    assert!(
        fs.stats().enospc > before.enospc,
        "truncate still got ENOSPC"
    );
    if punch {
        assert!(fs.stats().punches > before.punches);
        assert!(fs.len_of("a.dendro").unwrap() < len);
    } else {
        assert_eq!(fs.stats().punches, before.punches);
        assert_eq!(
            fs.len_of("a.dendro").unwrap(),
            len,
            "zeroing kept the length"
        );
    }
    fs.crash(&mut |_| 0);
    drop(w);
    let db = Archive::open(&path).unwrap();
    assert_eq!(
        live(&db, id),
        vec![1],
        "the failed commit is not in the file"
    );
}

#[test]
fn the_idle_sync_punches_a_failed_commit_on_a_full_apfs_volume() {
    an_idle_sync_after_a_failed_commit_on_a_full_apfs_volume(true);
}

#[test]
fn the_idle_sync_zeros_a_failed_commit_on_a_full_apfs_volume() {
    an_idle_sync_after_a_failed_commit_on_a_full_apfs_volume(false);
}

/// Close with a shrinking truncate refused by a full APFS volume. The
/// last index is already written, so close only appends Closed before
/// cleaning up: no extension or retention punch can free space first.
fn close_on_a_full_apfs_volume(punch: bool) -> (Arc<SimFs>, std::path::PathBuf, i64, u64) {
    use crate::archive::v6::io::ReadAt;
    use crate::archive::v6::ops::{Op, WalRowOp};
    use crate::archive::v6::record::{read_framed, Kind};
    use crate::archive::v6::writer::LogWriter;

    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Apfs);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create(&path).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    drop(w);

    let faults = Faults::none();
    let mut w = LogWriter::open(&path, faults.clone()).unwrap();
    let (&stream_id, _) = w.catalog().sources[&(id as u32)]
        .streams
        .iter()
        .find(|(_, s)| s.name == "w")
        .unwrap();
    w.commit(&[Op::WalRows {
        source_id: id as u32,
        rows: vec![WalRowOp {
            stream_id,
            ts: 2,
            wall_offset: 0,
            row: row(2).row,
        }],
    }])
    .unwrap();
    w.write_index().unwrap();
    let closed_at = w.end();
    let len = fs.len_of("a.dendro").unwrap();
    fs.set_free_blocks(Some(0));
    faults.set_refuse_punches(!punch);
    let before = fs.stats();

    w.close_in_place().unwrap();
    let after = fs.stats();
    assert_eq!(after.enospc, before.enospc + 1, "truncate got ENOSPC");
    assert_eq!(
        after.syncs,
        before.syncs + 3,
        "Closed append, cleanup and close synced"
    );
    assert_eq!(
        after.full_syncs,
        before.full_syncs + 1,
        "close fully synced"
    );
    let end = w.end();
    let closed = read_framed(w.media(), closed_at, end).unwrap().unwrap();
    assert_eq!(closed.head.kind, Kind::Closed as u8);
    assert_eq!(closed.end(), end);
    if punch {
        assert_eq!(after.punches, before.punches + 1);
        assert_eq!(after.shrinks, before.shrinks + 1, "retry truncated");
        assert_eq!(fs.len_of("a.dendro").unwrap(), end, "only the log remains");
    } else {
        assert_eq!(after.punches, before.punches);
        assert_eq!(after.shrinks, before.shrinks);
        assert!(len > end);
        assert_eq!(
            fs.len_of("a.dendro").unwrap(),
            len,
            "zeroing kept the length"
        );
        assert!(w
            .media()
            .read_vec_at(end, (len - end) as usize)
            .unwrap()
            .iter()
            .all(|&b| b == 0));
    }
    drop(w);
    // Discard every unsynced operation: the Closed record and all rows
    // must survive, including when cleanup retained the trailing zeros.
    fs.crash(&mut |_| 0);
    (fs, path, id, end)
}

#[test]
fn close_punches_then_truncates_on_a_full_apfs_volume() {
    let (_fs, path, id, _) = close_on_a_full_apfs_volume(true);
    assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![1, 2]);
}

#[test]
fn a_closed_log_with_trailing_zeros_opens_for_reading() {
    let (_fs, path, id, _) = close_on_a_full_apfs_volume(false);
    let db = Archive::open(&path).unwrap();
    assert_eq!(live(&db, id), vec![1, 2]);
    assert_eq!(db.live_wal(id, "w").unwrap(), vec![row(1), row(2)]);
}

#[test]
fn a_closed_log_with_trailing_zeros_verifies() {
    use crate::archive::Depth;

    let (_fs, path, _, _) = close_on_a_full_apfs_volume(false);
    let db = Archive::open(&path).unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        let report = db.verify(depth).unwrap();
        assert!(report.is_sound(), "{depth:?}: {:?}", report.problems);
    }
}

#[test]
fn the_next_writer_opens_a_closed_log_with_trailing_zeros() {
    for free in [Some(0), None] {
        let (fs, path, id, end) = close_on_a_full_apfs_volume(false);
        // Test both a still-full volume (open punches then truncates) and
        // one where space has become available (open truncates directly).
        fs.set_free_blocks(free);
        let mut w = ArchiveMut::open(&path).unwrap();
        assert_eq!(fs.len_of("a.dendro").unwrap(), end);
        w.insert_wal_rows(id, &[row(3)]).unwrap();
        drop(w);
        assert_eq!(live(&Archive::open(&path).unwrap(), id), vec![1, 2, 3]);
    }
}

/// FORMAT-v6.md §8.1 and §9: a writer's open syncs the directory, so a
/// create whose directory sync failed (`crash` false) or was killed
/// (`crash` true) does not lose the file, and the commits acknowledged in
/// it, at the next power loss.
///
/// The create renames its temporary file to the path and its directory
/// sync fails, so the rename is not durable. A second create of the path
/// returns `AlreadyExists`; a writer then opens the file and commits row 1,
/// acknowledged. The power fails, keeping no directory operation that was
/// not synced (the adversarial mode keeps a file's synced bytes but not a
/// rename whose directory sync never ran). The file must open and hold
/// row 1. Without the open's directory sync the path does not exist after
/// the power loss (the journal entry's "The five linear seeds that
/// failed at c47bd32": seeds 249 and 770, random profile, adversarial, in
/// order).
fn a_create_whose_directory_sync_failed(crash: bool) {
    use crate::archive::v6::fault::FaultPoint;
    use crate::error::Error;

    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    // The create's counted calls: two writes, a sync, the rename, the
    // directory sync.
    let at = 5;
    let faults = Faults::new(if crash {
        Fault::Crash { at, short: None }
    } else {
        Fault::Fail { at }
    });
    let r = ArchiveMut::create_with(&path, faults.clone());
    assert!(r.is_err(), "the create's directory sync failed");
    drop(r);
    assert_eq!(faults.calls().last(), Some(&FaultPoint::SyncDir));
    assert!(fs.len_of("a.dendro").is_some(), "the rename happened");
    match ArchiveMut::create(&path) {
        Err(Error::AlreadyExists(_)) => {}
        r => panic!("a second create: {:?}", r.map(|_| ())),
    }
    let mut w = ArchiveMut::open(&path).unwrap();
    let id = w.insert_source(&source()).unwrap();
    w.insert_wal_rows(id, &[row(1)]).unwrap();
    drop(w);
    fs.crash(&mut |_| 0);
    let db = Archive::open(&path).unwrap_or_else(|e| {
        panic!("the file a writer acknowledged commits in is gone after a power loss: {e}")
    });
    assert_eq!(live(&db, id), vec![1], "row 1 was acknowledged");
}

#[test]
fn a_writers_open_makes_a_create_whose_directory_sync_failed_durable() {
    a_create_whose_directory_sync_failed(false);
}

#[test]
fn a_writers_open_makes_a_create_killed_at_its_directory_sync_durable() {
    a_create_whose_directory_sync_failed(true);
}

/// FORMAT-v6.md §12.1 and §12.3: a synced read whose open is cut at an
/// unsynced commit (`open_view` over `Capped`) does not report damage when
/// the writer punches the cut view's records during that open.
///
/// The writer commits four segments one after another, then a row commit
/// `C`.
/// Before `C`'s sync a reader's first synced read opens the file: `C` is
/// the last record and no marker follows it, so the read opens the file
/// again cut at `C`'s start. That second open is paused at its first read;
/// meanwhile the writer finishes `C`, evicts the first three segments and
/// reclaims, which writes an index past the cut and punches the evicted
/// records. The cut open cannot see the length change that marks a record
/// as punched (§10.1), so it reads the punched records its newest index
/// names as damage and fails with `Corrupt`; without the reopen
/// (`open_view`) the synced read returns that error (the journal
/// entry's finding 4: random profile, adversarial, in order, seeds 103, 631
/// and 914). The read must succeed with a view that holds `C`'s row or
/// leaves it out.
#[test]
fn a_synced_read_cut_at_an_unsynced_commit_survives_a_punch_during_its_open() {
    use crate::archive::v6::sim::fs::SimCall;
    use std::sync::Barrier;

    let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create(&path).unwrap();
    let id = w.insert_source(&source()).unwrap();
    for seq in 1..=4u64 {
        w.insert_segment(id, "s", seq, &seg_meta(seq), &seg_bytes(seq, 256 << 10))
            .unwrap();
    }
    let db = Archive::open(&path).unwrap();

    // `go`: the writer is about to sync `C`; `cut`: the reader's cut open
    // has begun; `done`: the writer has punched.
    let go = Arc::new(Barrier::new(2));
    let cut = Arc::new(Barrier::new(2));
    let done = Arc::new(Barrier::new(2));
    {
        let fs2 = fs.clone();
        let (go, cut, done) = (go.clone(), cut.clone(), done.clone());
        let cut2 = cut.clone();
        fs.before_call(
            |who, call| who == Who::Writer && call == SimCall::Sync,
            move || {
                // The second read of the magic in the reader's synced read
                // is the cut open's first read.
                let mut magic = 0;
                fs2.before_call(
                    move |who, call| {
                        if who == Who::Reader && matches!(call, SimCall::Read { off: 0, .. }) {
                            magic += 1;
                        }
                        magic == 2
                    },
                    move || {
                        cut2.wait();
                        done.wait();
                    },
                );
                go.wait();
                cut.wait();
            },
        );
    }
    std::thread::scope(|s| {
        let go = &go;
        let reader = s.spawn(move || {
            go.wait();
            db.read_synced(|r| {
                Ok((
                    live(r, id),
                    r.read_segment_meta(id, "s")?
                        .iter()
                        .map(|(s, _)| *s)
                        .collect::<Vec<_>>(),
                ))
            })
        });
        // Before `C`'s sync the hook starts the reader and waits until its
        // cut open has begun; that open then waits on `done`.
        w.insert_wal_rows(id, &[row(5)]).unwrap();
        w.evict_before(id, 4).unwrap();
        assert!(w.reclaim().unwrap() > 0, "the reclaim punched");
        done.wait();
        let got = reader.join().unwrap();
        let (rows, segs) = got.unwrap_or_else(|e| panic!("the synced read: {e}"));
        assert!(
            rows.is_empty() || rows == vec![5],
            "the synced read's rows: {rows:?}"
        );
        assert!(
            segs == vec![1, 2, 3, 4] || segs == vec![4],
            "segments {segs:?}"
        );
    });
    assert_eq!(fs.hooks_pending(), 0, "both hooks ran");
}

/// FORMAT-v6-regions §R3, §R6.4: a writer open reads the newest `Index` a
/// second time for its `Regions` section, which holds the `end` of each
/// left head region whose successor has since been freed. When that read
/// fails, the open fails; it does not go on without the section and write
/// an `Index` that gives the region no `end`.
#[test]
fn a_writer_open_whose_read_of_the_newest_index_fails_returns_the_error() {
    // Positions this test names would move under a cleaning.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    use crate::archive::Layout;
    let layout = Layout::Regions {
        region_bytes: 4 << 20,
    };
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create_with_layout(&path, layout).unwrap();
    let id = w.insert_source(&source()).unwrap();
    // Region seq 1 keeps a live row; seq 2 holds only segment 2, which is
    // evicted; seq 4 is the base, so that no `Index` in its log names seq 2.
    w.insert_wal_rows(id, &[row(1000)]).unwrap();
    for seq in 1..=4 {
        w.insert_segment(id, "s", seq, &seg_meta(seq), &seg_bytes(seq, 3 << 20))
            .unwrap();
        if seq == 3 {
            w.evict_before(id, 3).unwrap();
        }
    }
    drop(w);
    // This open frees seq 2; seq 1's `end` is then only in the `Regions`
    // section of each `Index` written after it.
    let mut w = ArchiveMut::open_with_layout(&path, layout).unwrap();
    w.insert_wal_rows(id, &[row(1001)]).unwrap();
    drop(w);
    let w = ArchiveMut::open_with_layout(&path, layout).unwrap();
    let ends = w.region_check_for_sim().unwrap();
    drop(w);
    let end_of_1 = |ends: &[(u64, u64)]| ends.iter().find(|e| e.0 == 1).map(|e| e.1);
    let end1 = end_of_1(&ends);
    assert!(end1.is_some_and(|e| e != 0), "{ends:?}");

    // The read after the open's directory sync is the second read of the
    // newest `Index`.
    let synced = fs.stats().dir_syncs;
    let fs2 = fs.clone();
    fs.fail_read(Who::Writer, move |_, _| fs2.stats().dir_syncs > synced);
    let opened = ArchiveMut::open_with_layout(&path, layout);
    assert_eq!(fs.hooks_pending(), 0, "the read failed");
    if let Ok(mut w) = opened {
        // An open that goes on without the section: the next `Index`
        // (here the close's) gives seq 1 no `end`.
        w.insert_wal_rows(id, &[row(1002)]).unwrap();
        drop(w);
        let w = ArchiveMut::open_with_layout(&path, layout).unwrap();
        panic!(
            "the open went on after the failed read: {:?}",
            w.region_check_for_sim()
        );
    }
    let mut w = ArchiveMut::open_with_layout(&path, layout).unwrap();
    w.insert_wal_rows(id, &[row(1002)]).unwrap();
    drop(w);
    let w = ArchiveMut::open_with_layout(&path, layout).unwrap();
    assert_eq!(end_of_1(&w.region_check_for_sim().unwrap()), end1);
    drop(w);
    let db = Archive::open(&path).unwrap();
    assert_eq!(live(&db, id), vec![1000, 1001, 1002]);
}

/// The region writer's end, as a file offset, after `rows` (one row
/// commit each, with its marker) in a new region file.
#[cfg(feature = "write")]
fn region_end_after(rows: &[WalRow]) -> u64 {
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let mut w = ArchiveMut::create_with_layout_faults(&path, REGIONS, Faults::none()).unwrap();
    let id = w.insert_source(&source()).unwrap();
    for r in rows {
        w.insert_wal_rows(id, std::slice::from_ref(r)).unwrap();
    }
    w.with_log_writer(|w| w.end_file_for_test())
}

#[cfg(feature = "write")]
const REGIONS: crate::archive::Layout = crate::archive::Layout::Regions {
    region_bytes: 4 << 20,
};

/// [`a_marker_before_a_record_whose_sync_failed_survives_the_next_writers_open`]
/// in a region file (FORMAT-v6-regions §R6.4 step 2, random seed 809 of
/// the regions sweep): row 1's commit is synced and its marker `M`
/// written after it, crossing a block boundary; `C`'s sync fails and
/// drops `M`'s write too, and the writer is killed. The writer open
/// writes the base's unsynced tail again: every record after the last
/// commit with operations that a record follows, so `M` as well as `C`.
/// Its change of region (an unclean end) and row 2 follow; the power
/// fails, keeping only what was synced. Without `M`, the base's log ends
/// before the `prev_end` its successor names, which verify reports.
#[cfg(feature = "write")]
#[test]
fn a_marker_before_a_region_record_whose_sync_failed_survives_the_next_writers_open() {
    use crate::archive::Depth;

    // A row 1 whose marker starts 16 bytes before a block's end.
    let mut n = 2000usize;
    for _ in 0..8 {
        let m = (region_end_after(&[row_of(1, n)]) - 64) % 4096;
        if m == 4096 - 16 {
            break;
        }
        n += ((4096 - 16 + 4096 - m) % 4096) as usize;
    }
    assert_eq!((region_end_after(&[row_of(1, n)]) - 64) % 4096, 4096 - 16);
    let fs = SimFs::new(CrashMode::Ext4Ordered, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let faults = Faults::none();
    let mut a = ArchiveMut::create_with_layout_faults(&path, REGIONS, faults.clone()).unwrap();
    let id = a.insert_source(&source()).unwrap();
    a.insert_wal_rows(id, &[row_of(1, n)]).unwrap();
    {
        let faults = faults.clone();
        fs.before_failed_sync(Who::Writer, move || {
            faults.set(Some(Fault::Crash {
                at: faults.count() + 1,
                short: None,
            }))
        });
    }
    let c = seg_bytes(1, 40_000);
    assert!(a.insert_segment(id, "s", 1, &seg_meta(1), &c).is_err());
    drop(a);
    assert_eq!(fs.hooks_pending(), 0, "the hook ran");
    let mut b = ArchiveMut::open_with_layout_faults(&path, REGIONS, Faults::none()).unwrap();
    b.insert_wal_rows(id, &[row(2)]).unwrap();
    drop(b);
    fs.crash(&mut |_| 0);
    let db = Archive::open(&path).unwrap();
    assert_eq!(live(&db, id), vec![1, 2], "row 2 was acknowledged");
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.is_sound(), "verify: {:?}", rep.problems);
}

/// A file left with a head header at a growth position it holds only in
/// part (FORMAT-v6-regions §R6.4, "A position held in part"), by the steps
/// of [`one_seq_in_use_at_two_positions`] up to its first power loss.
#[cfg(feature = "write")]
fn a_header_at_a_position_held_in_part(fs: &Arc<SimFs>, path: &std::path::Path) -> HeldInPart {
    let mut w = ArchiveMut::create_with_layout(path, REGIONS).unwrap();
    let id = w.insert_source(&source()).unwrap();
    let mut q = 1u64;
    let mut seg = |w: &mut ArchiveMut| {
        q += 1;
        w.insert_segment(id, "s", q, &seg_meta(q), &seg_bytes(q, 100))
            .map(|_| q)
    };
    let force = |w: &ArchiveMut| w.with_log_writer(|l| l.force_region_change());
    seg(&mut w).unwrap();
    force(&w);
    let b = seg(&mut w).unwrap(); // region B holds only this segment
    force(&w);
    seg(&mut w).unwrap();
    w.transaction(|tx| tx.delete_segment(id, "s", b)).unwrap();
    force(&w);
    seg(&mut w).unwrap(); // region D's Index does not name B
                          // Two failed header syncs, then the power fails before a third's: its
                          // header block lands, its length change does not.
    force(&w);
    for _ in 0..2 {
        fs.before_failed_sync(Who::Writer, || {});
        assert!(seg(&mut w).is_err());
        assert_eq!(fs.hooks_pending(), 0);
    }
    let len_before = fs.len_of("a.dendro").unwrap();
    let f2 = fs.clone();
    fs.before_call(
        |who, c| who == Who::Writer && c == SimCall::Sync,
        move || f2.crash(&mut |k| usize::from(k == 3)),
    );
    assert!(seg(&mut w).is_err());
    drop(w);
    // The header block landed past the length the growth's lost
    // `ftruncate` would have set, and holds a header.
    let len = fs.len_of("a.dendro").unwrap();
    assert_eq!(
        len,
        len_before + 4096,
        "the file holds the position in part"
    );
    let mut block = vec![0u8; 4096];
    fs.bytes_of("a.dendro", &mut block, len - 4096);
    assert!(block.iter().any(|&b| b != 0), "the header block landed");
    HeldInPart {
        id,
        q,
        position: len - 4096,
        header: block,
    }
}

/// What [`a_header_at_a_position_held_in_part`] left.
#[cfg(feature = "write")]
struct HeldInPart {
    /// The source's id.
    id: i64,
    /// The last segment's sequence number.
    q: u64,
    /// The offset of the position held in part.
    position: u64,
    /// The header block that landed there.
    header: Vec<u8>,
}

/// After a writer open of a file `a_header_at_a_position_held_in_part`
/// left: two region changes, then a change into the growth position whose
/// length lands and whose header is lost in a power loss. Then every open
/// succeeds and `verify` at `Depth::Full` reports nothing.
#[cfg(feature = "write")]
fn grow_into_it_and_lose_the_header(fs: &Arc<SimFs>, path: &std::path::Path, held: &HeldInPart) {
    use crate::archive::Depth;

    let (id, mut q) = (held.id, held.q);
    let mut w = ArchiveMut::open_with_layout(path, REGIONS).unwrap();
    let mut seg = |w: &mut ArchiveMut| {
        q += 1;
        w.insert_segment(id, "s", q, &seg_meta(q), &seg_bytes(q, 100))
            .map(|_| q)
    };
    let force = |w: &ArchiveMut| w.with_log_writer(|l| l.force_region_change());
    for _ in 0..2 {
        force(&w);
        seg(&mut w).unwrap();
    }
    // A change into the growth position; the power fails before its
    // header's sync: the length lands, the header does not.
    force(&w);
    let f2 = fs.clone();
    fs.before_call(
        |who, c| who == Who::Writer && c == SimCall::Sync,
        move || f2.crash(&mut |k| usize::from(k == 2)),
    );
    assert!(seg(&mut w).is_err());
    drop(w);
    // The change was into the position held in part: its length landed and
    // its header did not, so the block reads as the open left it (zeros) or
    // as the first power loss left it.
    let len = fs.len_of("a.dendro").unwrap();
    assert!(len >= held.position + (4 << 20), "the length landed: {len}");
    let mut block = vec![0u8; 4096];
    fs.bytes_of("a.dendro", &mut block, held.position);
    assert!(
        block.iter().all(|&b| b == 0) || block == held.header,
        "the change's header did not land"
    );
    let db = Archive::open(path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.is_sound(), "verify: {:?}", rep.problems);
    drop(db);
    ArchiveMut::open_with_layout(path, REGIONS).unwrap();
    let db = Archive::open(path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.is_sound(), "verify: {:?}", rep.problems);
}

/// FORMAT-v6-regions §R6.4, "A position held in part": a writer open
/// zeroes and syncs the header block of a last position the file holds
/// only in part before it issues any `seq`. Such a block is left when a
/// region header written at a growth position lands, extending the file to
/// the region's start plus 4096 bytes, while the growth's length change is
/// lost (`CrashMode::Adversarial`). The header vector holds only positions
/// the file holds whole (§R5 step 2), so its `seq` is not counted, and the
/// next writer issues that `seq` again at a lower position. Left in place,
/// the old header reads again once a later growth into the position keeps
/// its length change and loses its header: two positions hold one `seq`,
/// and readers and writer opens fail ("no region at position 1 holds that
/// seq"). Red without `clear_partial_header`.
#[cfg(feature = "write")]
#[test]
fn one_seq_in_use_at_two_positions() {
    // Positions this test names would move under a cleaning.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let held = a_header_at_a_position_held_in_part(&fs, &path);
    grow_into_it_and_lose_the_header(&fs, &path, &held);
}

/// [`one_seq_in_use_at_two_positions`] in the simulation's xfs mode, which
/// reaches the case by another order: a write that lands whole moves the
/// length, though the earlier length change was cut. Red without
/// `clear_partial_header`.
#[cfg(feature = "write")]
#[test]
fn one_seq_in_use_at_two_positions_in_xfs_mode() {
    // Positions this test names would move under a cleaning.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let fs = SimFs::new(CrashMode::Xfs, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let held = a_header_at_a_position_held_in_part(&fs, &path);
    grow_into_it_and_lose_the_header(&fs, &path, &held);
}

/// The zeros of §R6.4, "A position held in part", come before the open
/// issues any `seq`, so they cannot land over a header the open writes
/// itself. With every lower position in use, the open's own change takes
/// the growth position: a commit whose sync failed with its write pending
/// is left past the last synced byte, the power then fails as a header at
/// a growth position lands without its length change, and a reader shows
/// the commit (3 segments). The writer open makes that commit durable and
/// writes its own region change into the position; the power fails at the
/// first sync after the file has grown, keeping the length change and not
/// the header. The commit must still read. Red without
/// `clear_partial_header`, and with it called after the open's change.
/// The zeros are written and synced before the open issues any `seq`, so
/// the old header is gone before the open's own change grows the file
/// over it.
#[cfg(feature = "write")]
#[test]
fn the_opens_own_change_into_a_position_held_in_part_keeps_what_a_reader_saw() {
    use crate::archive::Depth;

    let mut reached = 0;
    for at in 1..8u64 {
        let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
        let path = fs.path("a.dendro");
        let faults = Faults::none();
        let mut w = ArchiveMut::create_with_layout_faults(&path, REGIONS, faults.clone()).unwrap();
        let id = w.insert_source(&source()).unwrap();
        for q in 2..4u64 {
            w.insert_segment(id, "s", q, &seg_meta(q), &seg_bytes(q, 100))
                .unwrap();
        }
        let len0 = fs.len_of("a.dendro").unwrap();
        // The commit's sync fails as a call that never ran: its write stays
        // pending.
        faults.set(Some(Fault::Fail {
            at: faults.count() + at,
        }));
        if w.insert_segment(id, "s", 4, &seg_meta(4), &seg_bytes(4, 100))
            .is_ok()
        {
            continue;
        }
        faults.set(None);
        let f2 = fs.clone();
        fs.before_call(
            |who, c| who == Who::Writer && c == SimCall::Sync,
            move || f2.crash(&mut |k| usize::from(k == 3)),
        );
        assert!(w
            .insert_segment(id, "s", 5, &seg_meta(5), &seg_bytes(5, 100))
            .is_err());
        drop(w);
        let len = fs.len_of("a.dendro").unwrap();
        let n = || {
            Archive::open(&path)
                .and_then(|d| {
                    let rep = d.verify(Depth::Full)?;
                    assert!(rep.is_sound(), "verify: {:?}", rep.problems);
                    d.read_segments(id, "s")
                })
                .map(|v| v.len())
                .map_err(|e| e.to_string())
        };
        if len != len0 + 4096 || n() != Ok(3) {
            continue;
        }
        reached += 1;
        // The power fails before the first sync at which the file has
        // grown: the length lands, the header does not.
        let (f2, f3) = (fs.clone(), fs.clone());
        fs.before_call(
            move |who, c| {
                who == Who::Writer && c == SimCall::Sync && f3.len_of("a.dendro").unwrap() > len
            },
            move || f2.crash(&mut |k| usize::from(k == 2)),
        );
        let crashes = fs.stats().crashes;
        let _ = ArchiveMut::open_with_layout(&path, REGIONS);
        assert_eq!(
            fs.stats().crashes,
            crashes + 1,
            "the power failed in the open"
        );
        assert_eq!(n(), Ok(3), "a commit a reader saw is gone");
        ArchiveMut::open_with_layout(&path, REGIONS).unwrap();
        assert_eq!(n(), Ok(3));
    }
    assert!(reached > 0, "no fault point reached the case");
}

/// As [`one_seq_in_use_at_two_positions`], with a writer open between that
/// makes no change: the power fails at its first sync, which is the sync
/// of the zeroed header block, keeping every pending write or none. The
/// next writer open finds the header block zeroed or as it was, and zeroes
/// it again in the second case, before it issues any `seq`.
#[cfg(feature = "write")]
#[test]
fn a_header_held_in_part_survives_an_open_that_makes_no_change() {
    // Positions this test names would move under a cleaning.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    for keep in [0usize, 1] {
        let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
        let path = fs.path("a.dendro");
        let held = a_header_at_a_position_held_in_part(&fs, &path);
        let f2 = fs.clone();
        fs.before_call(
            |who, c| who == Who::Writer && c == SimCall::Sync,
            move || f2.crash(&mut |_| keep),
        );
        assert!(ArchiveMut::open_with_layout(&path, REGIONS).is_err());
        assert_eq!(fs.hooks_pending(), 0, "the power failed in the open");
        grow_into_it_and_lose_the_header(&fs, &path, &held);
    }
}

/// As [`one_seq_in_use_at_two_positions`], with a writer open between
/// whose sync of the zeroed header block fails, dropping the write: the
/// page cache reads zeros, the disk still holds the header. The next
/// writer open, with no power loss between, must not take the zeros it
/// reads for the disk's: it writes them again and syncs.
#[cfg(feature = "write")]
#[test]
fn a_header_held_in_part_survives_a_failed_sync_of_its_zeros() {
    // Positions this test names would move under a cleaning.
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("a.dendro");
    let held = a_header_at_a_position_held_in_part(&fs, &path);
    fs.before_failed_sync(Who::Writer, || {});
    assert!(ArchiveMut::open_with_layout(&path, REGIONS).is_err());
    assert_eq!(fs.hooks_pending(), 0, "the open's sync failed");
    grow_into_it_and_lose_the_header(&fs, &path, &held);
}
