// Spawns a writer and kills it, so it needs the writer and the fixture
// binary behind `test-support`. Its own binary, so the child cannot inherit
// the lock descriptors of other tests running alongside it.
#![cfg(all(feature = "write", feature = "test-support", unix))]

//! A refused `ArchiveMut::open` must leave a live writer's `-wal` alone.
//!
//! The open used to admit the file, turn checkpoint-on-close back on, and
//! only then take the writer lock. When the writer's process had called
//! `sniff` (closing a descriptor drops the process's POSIX locks, SQLite's
//! among them), SQLite admitted the second process, the lock refused it, and
//! its connection's drop checkpointed and unlinked the writer's `-wal`:
//! commits made after that were lost on a kill.

use std::io::{BufRead, BufReader, Write as _};
use std::process::{Command, Stdio};

use dendro::archive::{Archive, ArchiveMut, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::Error;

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

fn line(out: &mut impl BufRead) -> String {
    let mut s = String::new();
    out.read_line(&mut s).unwrap();
    s.trim().to_string()
}

#[test]
fn a_refused_write_open_keeps_a_live_writers_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.dendro");
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    let wal = std::path::PathBuf::from(wal);

    // The writer commits 1..=3 (sealing them), sniffs its own archive, and
    // waits for the go.
    let mut child = Command::new(env!("CARGO_BIN_EXE_append-until-killed"))
        .arg(&path)
        .arg("3")
        .arg("3")
        .arg("3")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the fixture writer");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    assert_eq!(line(&mut out), "ready");

    // Another process's write open is refused as in use ...
    assert!(
        matches!(ArchiveMut::open(&path), Err(Error::InUse { .. })),
        "the writer's lock must refuse a second write open"
    );
    // ... and the refusal left the writer's `-wal` in place.
    assert!(wal.exists(), "a refused open deleted the live -wal");

    // The writer commits 4..=6 and is killed.
    writeln!(stdin, "go").unwrap();
    assert_eq!(line(&mut out), "committed");
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(wal.exists(), "the -wal is there before recovery");
    let db = Archive::open(&path).expect("a killed archive opens");
    let rows: Vec<String> = read::read_archive(&db, &Tags)
        .unwrap()
        .into_iter()
        .flat_map(|src| src.streams)
        .flat_map(|(_, segments)| segments)
        .map(|b| String::from_utf8(b).unwrap())
        .collect();
    assert_eq!(rows, vec!["1,2,3".to_string(), "4,5,6".to_string()]);
}
