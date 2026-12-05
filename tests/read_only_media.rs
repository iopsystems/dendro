//! `Archive::open` on read-only media.
//!
//! A reader opens the archive read-only and creates nothing beside it
//! (FORMAT-v6.md §12), so it reads from a directory nothing can write to: a
//! finished archive, and one a killed writer left. A write handle there is
//! refused by name.

#![cfg(all(unix, feature = "write", feature = "test-support"))]

use std::collections::BTreeMap;
use std::fs::Permissions;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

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

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![1],
    }
}

/// Five rows, sealed after three, finalized and joined: one file, no sidecars.
fn write_clean(path: &Path) {
    let seed = SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    };
    let (mut archive, mut w) = Writer::single(path, Box::new(Tags), seed).expect("create");
    for ts in 1..=5 {
        w.wal(vec![row(ts)]).expect("append");
        if ts == 3 {
            w.seal(vec!["s".to_string()]).expect("seal");
        }
    }
    w.finalize((5, 0)).expect("finalize");
    archive.join().expect("join");
}

/// The same five rows, committed by a writer that is then killed before it
/// finalizes.
fn write_then_kill(path: &Path) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_append-until-killed"))
        .arg(path)
        .arg("5")
        .arg("3")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the fixture writer");
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    out.read_line(&mut line).expect("read readiness");
    assert_eq!(line.trim(), "ready");
    child.kill().expect("kill");
    child.wait().expect("reap");
}

fn rows_of(db: &Archive) -> Vec<String> {
    read::read_archive(db, &Tags)
        .expect("read")
        .into_iter()
        .flat_map(|src| src.streams)
        .flat_map(|(_, segments)| segments)
        .map(|b| String::from_utf8(b).expect("utf8 fixture bytes"))
        .collect()
}

/// Everything under `dir` made read-only, restored on drop so the temporary
/// directory can be removed. `None` when the process can write to a `0o555`
/// directory regardless (root), in which case there is nothing to test.
struct ReadOnlyDir(PathBuf);

impl ReadOnlyDir {
    fn new(dir: &Path) -> Option<Self> {
        for entry in std::fs::read_dir(dir).unwrap() {
            std::fs::set_permissions(entry.unwrap().path(), Permissions::from_mode(0o444)).unwrap();
        }
        std::fs::set_permissions(dir, Permissions::from_mode(0o555)).unwrap();
        let guard = ReadOnlyDir(dir.to_path_buf());
        if std::fs::File::create(dir.join("probe")).is_ok() {
            let _ = std::fs::remove_file(dir.join("probe"));
            return None;
        }
        Some(guard)
    }
}

impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o755));
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = std::fs::set_permissions(entry.path(), Permissions::from_mode(0o644));
            }
        }
    }
}

/// A finalized archive on read-only media opens and reads every row. A
/// write handle is refused as `ReadOnly::Media`.
#[test]
fn a_clean_archive_opens_on_read_only_media() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clean.dendro");
    write_clean(&path);
    let Some(_guard) = ReadOnlyDir::new(dir.path()) else {
        eprintln!("running as root; read-only media cannot be staged");
        return;
    };

    let db = Archive::open(&path).expect("read-only media opens read-only");
    assert_eq!(rows_of(&db), vec!["1,2,3".to_string(), "4,5".to_string()]);
    drop(db);

    let err = ArchiveMut::open(&path).expect_err("a write handle on read-only media is refused");
    assert!(
        matches!(err, dendro::Error::ReadOnly(dendro::ReadOnly::Media)),
        "refused by name, not by a failed write later: {err}"
    );
}

/// A killed archive on read-only media opens, and every committed row is
/// read: the commits are in the archive itself.
#[test]
fn a_killed_archive_opens_on_read_only_media() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("killed.dendro");
    write_then_kill(&path);
    let Some(_guard) = ReadOnlyDir::new(dir.path()) else {
        eprintln!("running as root; read-only media cannot be staged");
        return;
    };

    let db = Archive::open(&path).expect("a killed archive opens");
    assert_eq!(
        rows_of(&db),
        vec!["1,2,3".to_string(), "4,5".to_string()],
        "every committed row is read"
    );
    assert!(!db.read_sources().unwrap()[0].complete);
    #[cfg(feature = "write")]
    {
        let err = Writer::open(&path, Box::new(Tags)).expect_err("refused");
        assert!(
            matches!(err, dendro::Error::ReadOnly(dendro::ReadOnly::Media)),
            "{err}"
        );
    }
}
