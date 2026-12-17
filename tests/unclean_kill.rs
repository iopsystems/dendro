// Spawns a writer and kills it, so it needs both the writer and the
// test-support constructors the fixture binary uses.
#![cfg(all(feature = "write", feature = "test-support"))]

//! What a SIGKILL leaves behind.
//!
//! `DESIGN.md` quotes recovery numbers for an unclean kill and, until now,
//! nothing asserted them: every "kill" test in the crate was a `drop`, which
//! joins the writer and is by definition a clean close. These stage the real
//! thing — a writer in its own process, killed with no chance to run `Drop` —
//! and check what it leaves: one file holding everything committed, a copy
//! of that file holding the same, and a file whose last record is torn
//! (read to its last whole record, FORMAT-v6.md §4.2).

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use dendro::archive::{Archive, ArchiveMut, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};

struct Tags;

impl SegmentEncoder for Tags {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        let ts: Vec<String> = rows.iter().map(|r| r.ts.to_string()).collect();
        Ok(Some(Segment {
            bytes: ts.join(",").into_bytes(),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

/// Run the fixture writer until it has committed `rows` appends (sealing once
/// after `seal_after`), then SIGKILL it. Returns once the process is reaped,
/// so the archive on disk is in the state the kill left it.
fn write_then_kill(path: &std::path::Path, rows: i64, seal_after: i64) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_append-until-killed"))
        .arg(path)
        .arg(rows.to_string())
        .arg(seal_after.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the fixture writer");
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    out.read_line(&mut line).expect("read readiness");
    assert_eq!(line.trim(), "ready", "the fixture writer did not commit");

    // SIGKILL on unix: no unwinding, no `Drop`, no clean close.
    child.kill().expect("kill");
    child.wait().expect("reap");
}

/// The files in the archive's directory other than the archive.
fn beside(path: &std::path::Path) -> Vec<String> {
    let name = path.file_name().unwrap();
    std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n != name)
        .map(|n| n.to_string_lossy().into_owned())
        .collect()
}

fn rows_of(db: &Archive) -> Vec<String> {
    read::read_archive(db, &Tags)
        .expect("a killed archive still opens")
        .into_iter()
        .flat_map(|src| src.streams)
        .flat_map(|(_, segments)| segments)
        .map(|b| String::from_utf8(b).expect("utf8 fixture bytes"))
        .collect()
}

/// The headline claim: an unclean kill costs nothing that was committed. The
/// archive opens, both halves come back — the sealed segment and the live WAL
/// tail past it — and the source reads as unfinished, which is how a consumer
/// knows it was killed rather than closed.
#[test]
fn an_unclean_kill_keeps_every_committed_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path, 5, 3);

    // Every commit is in the archive itself: a kill leaves no other file.
    assert!(beside(&path).is_empty(), "{:?}", beside(&path));

    let db = Archive::open(&path).expect("a killed archive opens");
    assert_eq!(
        rows_of(&db),
        vec!["1,2,3".to_string(), "4,5".to_string()],
        "the sealed segment and the live tail past it both come back"
    );
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 1);
    assert!(
        !sources[0].complete,
        "a killed source is not complete, which is how a reader knows"
    );
    assert!(sources[0].uuid.is_some(), "identity survives a kill");
}

/// The recovery open: `ArchiveMut::open` on a killed archive, then a drop,
/// leaves the archive reading every committed row, with nothing beside it.
#[test]
fn a_write_open_of_a_killed_archive_keeps_every_committed_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path, 5, 3);

    drop(ArchiveMut::open(&path).expect("a killed archive opens for writing"));
    assert!(beside(&path).is_empty(), "{:?}", beside(&path));
    assert_eq!(
        rows_of(&Archive::open(&path).unwrap()),
        vec!["1,2,3".to_string(), "4,5".to_string()],
    );
}

/// A killed writer leaves its file longer than its log: zeros it wrote
/// ahead of the log so that a commit overwrites blocks inside the file
/// (FORMAT-v6.md §10.1). A reader and an image in memory read the log
/// through them. A writing session's open cuts the file to its log, and its
/// close keeps the length it reached and leaves zeros after the log
/// (§4.4).
#[test]
fn a_killed_archive_is_longer_than_its_log_and_a_close_leaves_zeros() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path, 5, 3);
    let bytes = std::fs::read(&path).unwrap();
    let zeros = bytes.iter().rev().take_while(|&&b| b == 0).count();
    assert!(zeros > 0, "zeros follow the log of a killed writer");
    let want = vec!["1,2,3".to_string(), "4,5".to_string()];
    assert_eq!(rows_of(&Archive::open(&path).unwrap()), want);
    assert_eq!(rows_of(&Archive::open_bytes(bytes.clone()).unwrap()), want);

    let db = ArchiveMut::open(&path).expect("a killed archive opens for writing");
    drop(db);
    let closed = std::fs::read(&path).unwrap();
    let log_end = closed.len() - closed.iter().rev().take_while(|&&b| b == 0).count();
    assert_eq!(
        closed[log_end - 1],
        0x44,
        "the log ends in the last record's end_sync"
    );
    assert!(log_end < closed.len(), "zeros follow the closed log");
    assert!(log_end < bytes.len() - zeros + 4096);
    assert_eq!(rows_of(&Archive::open(&path).unwrap()), want);
}

/// A copy of the archive file, which is what a `cp` of a live recording
/// gets you, holds everything committed: there is no sidecar to leave
/// behind.
#[test]
fn a_copy_of_a_killed_archive_holds_every_committed_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path, 5, 3);

    let alone = dir.path().join("alone.dendro");
    std::fs::copy(&path, &alone).unwrap();

    let copied = rows_of(&Archive::open(&alone).expect("the copy opens"));
    let whole = rows_of(&Archive::open(&path).expect("the original opens"));
    assert_eq!(copied, whole);
    let rows: usize = whole.iter().map(|s| s.split(',').count()).sum();
    assert_eq!(rows, 5, "the file holds everything committed");
    for src in read::catalog(&Archive::open(&alone).unwrap()).unwrap() {
        assert!(src.uuid.is_some());
    }
}

/// A file whose last record is torn (a kill during an append, or a
/// partial copy) is read to its last whole record rather than refused
/// (FORMAT-v6.md §4.2).
#[test]
fn a_torn_last_record_is_read_to_the_record_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path, 5, 3);

    // Lop a few bytes off the end of the file, inside its last record.
    let len = std::fs::metadata(&path).unwrap().len();
    let torn = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    torn.set_len(len - 3).unwrap();
    drop(torn);

    // Opens, and answers with whatever whole records survived: never more
    // than the five that were committed, and never an error.
    let db = Archive::open(&path).expect("a torn last record is read past, not refused");
    let rows: usize = rows_of(&db).iter().map(|s| s.split(',').count()).sum();
    assert!(
        rows <= 5,
        "a torn log cannot yield more than was written: {rows}"
    );
    assert_eq!(db.read_sources().unwrap().len(), 1);
}

/// A killed source can be picked up where it stopped: the archive reopens for
/// append, `resume_source` refuses to run backwards over what the kill left,
/// and the sequence continues. The recovery path and the resume path meet
/// here, and nothing had tested them together.
#[test]
fn a_killed_source_can_be_resumed() {
    use dendro::writer::Writer;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path, 5, 3);

    let id = Archive::open(&path).unwrap().read_sources().unwrap()[0].id;
    let mut archive = Writer::open(&path, Box::new(Tags)).expect("reopen after a kill");
    // The newest row the killed writer left is 5, so an anchor at or before
    // it is refused and one after it is taken.
    assert!(archive.resume_source(id, 5).is_err(), "5 is not after 5");
    let (mut w, last) = archive.resume_source(id, 6).expect("resume");
    assert_eq!(last, Some(5), "resumed after the killed writer's last row");

    w.wal(vec![WalRow {
        stream: "s".to_string(),
        ts: 7,
        wall_offset: 0,
        row: vec![1],
    }])
    .unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    archive.finalize_single(w, (7, 0)).unwrap();

    let db = Archive::open(&path).unwrap();
    assert!(
        db.read_sources().unwrap()[0].complete,
        "finalized this time"
    );
    let seqs: Vec<u64> = db
        .read_segment_meta(id, "s")
        .unwrap()
        .into_iter()
        .map(|(seq, _)| seq)
        .collect();
    assert_eq!(
        seqs,
        vec![0, 1],
        "the killed writer's seq 0 was continued, not reused"
    );
    let sessions: Vec<serde_json::Value> =
        serde_json::from_str(&db.source_metadata(id).unwrap()[dendro::keys::WRITER_SESSIONS])
            .unwrap();
    assert_eq!(
        sessions.len(),
        2,
        "the kill and the resume are both on record"
    );
    assert_eq!(sessions[1]["resumed_after_ts"], 5);
}
