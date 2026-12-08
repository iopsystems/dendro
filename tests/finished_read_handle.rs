//! `Archive::open` reads a v6 archive through a read-only file handle
//! (FORMAT-v6.md §12): it writes nothing to the archive, creates nothing
//! beside it, and takes no lock, finished or not, so a writer can open the
//! archive while it is read.

#![cfg(all(feature = "write", feature = "test-support"))]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;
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

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![1],
    }
}

fn seed() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    }
}

/// The files in the archive's directory other than the archive.
fn sidecars(path: &Path) -> Vec<String> {
    let name = path.file_name().unwrap();
    let mut others: Vec<String> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n != name)
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    others.sort();
    others
}

fn rows(db: &Archive) -> usize {
    read::read_archive(db, &Tags)
        .unwrap()
        .into_iter()
        .flat_map(|src| src.streams)
        .flat_map(|(_, segments)| segments)
        .map(|b| String::from_utf8(b).unwrap().split(',').count())
        .sum()
}

/// Five rows, sealed after three. `finish` finalizes the source; without it
/// the source stays unfinished. Joined either way.
fn write(path: &Path, finish: bool) {
    let (mut archive, mut w) = Writer::single(path, Box::new(Tags), seed()).unwrap();
    for ts in 1..=5 {
        w.wal(vec![row(ts)]).unwrap();
        if ts == 3 {
            w.seal(vec!["s".to_string()]).unwrap();
        }
    }
    if finish {
        archive.finalize_single(w, (0, 0)).unwrap();
    } else {
        w.sync().unwrap();
        drop(w);
        archive.join().unwrap();
    }
}

#[test]
fn reading_a_finished_archive_leaves_no_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    write(&path, true);
    assert!(
        sidecars(&path).is_empty(),
        "the writer's close removed them"
    );
    let before = std::fs::read(&path).unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(rows(&db), 5);
    drop(db);

    assert!(sidecars(&path).is_empty(), "{:?}", sidecars(&path));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "nothing to fold in, so the archive is unchanged"
    );
}

#[test]
fn a_reader_of_an_unfinished_archive_leaves_it_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    write(&path, false);
    let before = std::fs::read(&path).unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(rows(&db), 5);
    drop(db);

    assert!(sidecars(&path).is_empty(), "{:?}", sidecars(&path));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A viewer following a recording to its end: it holds a view when the
/// writer finalizes, sees the finished archive once it refreshes, and
/// leaves nothing behind.
#[test]
fn a_reader_that_outlived_the_writer_sees_it_finish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (archive, mut w) = Writer::single(&path, Box::new(Tags), seed()).unwrap();
    for ts in 1..=5 {
        w.wal(vec![row(ts)]).unwrap();
    }
    w.sync().unwrap();

    let follower = Archive::open(&path).unwrap();
    assert!(!follower.read_sources().unwrap()[0].complete);
    archive.finalize_single(w, (0, 0)).unwrap();
    follower.refresh().unwrap();
    assert!(follower.read_sources().unwrap()[0].complete);
    assert_eq!(rows(&follower), 5);
    drop(follower);
    assert!(sidecars(&path).is_empty(), "{:?}", sidecars(&path));
}

/// `ArchiveMut::open`, retried while it is refused with `InUse`. The writer
/// that wrote the archive closed its descriptor, but a child process that
/// another test thread is spawning at that moment holds a copy of the
/// descriptor, and its `flock`, until its exec closes it. On macOS, with
/// another thread spawning `/usr/bin/true` in a loop, an open right after
/// `write` was refused 18 times in 600, and 0 times in 600 without it.
fn open_mut_retrying(path: &Path) -> ArchiveMut {
    for _ in 0..100 {
        match ArchiveMut::open(path) {
            Err(Error::InUse { .. }) => std::thread::sleep(std::time::Duration::from_millis(20)),
            r => return r.unwrap(),
        }
    }
    panic!("{} stayed in use for 2 s", path.display());
}

/// A reader takes no lock, so a write handle opens while it reads, and the
/// reader sees what the writer commits once it refreshes.
#[test]
fn a_write_handle_opens_while_a_finished_archive_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    write(&path, true);

    let reader = Archive::open(&path).unwrap();
    assert_eq!(rows(&reader), 5);
    let mut db = open_mut_retrying(&path);
    db.insert_source(&seed()).unwrap();
    // A second write handle is refused: the writer holds the lock.
    match ArchiveMut::open(&path) {
        Err(Error::InUse { .. }) => {}
        other => panic!("expected InUse, got {:?}", other.map(|_| ())),
    }
    // The reader still reads, and sees the new source.
    assert_eq!(rows(&reader), 5);
    assert_eq!(reader.read_sources().unwrap().len(), 2);
}

#[test]
fn an_archive_with_one_unfinished_source_is_read_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let done = db.insert_source(&seed()).unwrap();
    db.insert_source(&seed()).unwrap();
    db.mark_complete(done).unwrap();
    drop(db);

    let before = std::fs::read(&path).unwrap();
    drop(Archive::open(&path).unwrap());
    assert!(sidecars(&path).is_empty(), "{:?}", sidecars(&path));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A file the process cannot write is read: a reader opens it read-only.
#[cfg(unix)]
#[test]
fn a_write_protected_finished_archive_is_still_read() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    write(&path, true);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(rows(&db), 5);
    drop(db);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

/// An archive with no sources, as a writer leaves it before it adds its
/// first source.
#[test]
fn an_archive_with_no_sources_is_read_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    drop(ArchiveMut::create(&path).unwrap());

    let before = std::fs::read(&path).unwrap();
    drop(Archive::open(&path).unwrap());
    assert!(sidecars(&path).is_empty(), "{:?}", sidecars(&path));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A writer adds a source to a finished archive while a read handle is
/// open, and is killed. The reader's close writes nothing, and a new reader
/// sees what the killed writer committed.
#[test]
fn a_reader_does_not_fold_in_a_writer_killed_after_it_opened() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    write(&path, true);

    let reader = Archive::open(&path).unwrap();
    assert_eq!(rows(&reader), 5);

    let mut child = Command::new(env!("CARGO_BIN_EXE_append-until-killed"))
        .arg(&path)
        .arg("200")
        .arg("0")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    child.kill().unwrap();
    child.wait().unwrap();

    let before = std::fs::read(&path).unwrap();
    drop(reader);
    assert!(sidecars(&path).is_empty(), "{:?}", sidecars(&path));
    assert_eq!(std::fs::read(&path).unwrap(), before, "the reader wrote");

    // The killed writer's committed source is there, unfinished.
    let db = Archive::open(&path).unwrap();
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 2);
    assert!(!sources[1].complete);
}
