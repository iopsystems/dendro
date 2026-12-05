//! The copy-forward over v5 files written by the SQLite store this build
//! keeps (FORMAT-v6.md §14.3). The cases that need a v5 writer in another
//! process are in `tests/convert.rs`, with the helper built against dendro
//! 0.8.3.

use std::collections::BTreeMap;
use std::path::Path;

use crate::archive::sqlite;
use crate::archive::types::*;
use crate::archive::{sniff, Archive, ArchiveMut, SegmentMeta, WalRow};
use crate::error::Error;

fn meta(name: &str) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::from([("k".to_string(), "v".to_string())]),
        clock_anchor_wall_ns: 1_700_000_000_000_000_000,
    }
}

fn row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: ts * 10,
        row: format!("{stream}:{ts}").into_bytes(),
    }
}

/// A v5 file with two sources: segments with and without an index, live
/// rows above them, caller rows, clock offsets, a bound, documents with a
/// revision and a deletion, and one finished source.
pub(super) fn v5_file(path: &Path) {
    let mut db = sqlite::ArchiveMut::create(path).unwrap();
    let a = db.insert_source(&meta("a")).unwrap();
    let b = db.insert_source(&meta("b")).unwrap();
    db.insert_segment_with_index(
        a,
        "cpu",
        0,
        &SegmentMeta {
            rows: 3,
            first_ts: 1,
            last_ts: 3,
        },
        b"segment-a-0",
        Some(b"index-a-0"),
    )
    .unwrap();
    db.insert_segment_with_index(
        a,
        "cpu",
        1,
        &SegmentMeta {
            rows: 2,
            first_ts: 4,
            last_ts: 5,
        },
        b"segment-a-1",
        None,
    )
    .unwrap();
    db.insert_wal_rows(a, &[row("cpu", 6), row("cpu", 7), row("mem", 2)])
        .unwrap();
    db.insert_wal_rows(b, &[row("net", 1)]).unwrap();
    db.insert_caller_rows(
        a,
        "events",
        &[
            CallerRow {
                ts: 3,
                blob: b"e3".to_vec(),
            },
            CallerRow {
                ts: 3,
                blob: b"e3b".to_vec(),
            },
            CallerRow {
                ts: 9,
                blob: b"e9".to_vec(),
            },
        ],
    )
    .unwrap();
    db.transaction(|tx| {
        tx.insert_clock_offset(a, 3, 17)?;
        tx.record_stream_bound(a, "disk", 40)?;
        tx.set_heartbeat(b, Some(7), Some(1_000_000_000))
    })
    .unwrap();
    db.put_document("view", "main", "v/1", "{\"x\":1}").unwrap();
    db.put_document("view", "main", "v/1", "{\"x\":2}").unwrap();
    db.put_document("note", "n", "n/1", "[]").unwrap();
    db.delete_document("note", "n").unwrap();
    db.mark_complete(b).unwrap();
    drop(db);
    assert_eq!(sniff(path).unwrap(), Sniff::Stamped { version: 5 });
}

/// One stream as a reader returns it: the source's position, the name,
/// the segments' metadata and bytes, and the live rows.
type StreamContents = (
    i64,
    String,
    Vec<(u64, SegmentMeta)>,
    Vec<Vec<u8>>,
    Vec<WalRow>,
);

/// Everything a reader returns, from either kind of handle.
#[derive(Debug, PartialEq)]
struct Contents {
    sources: Vec<(SourceMeta, Option<String>, bool, Option<i64>)>,
    streams: Vec<StreamContents>,
    caller: Vec<(i64, String, Vec<CallerRow>)>,
    offsets: Vec<Vec<(i64, i64)>>,
    documents: Vec<Option<Document>>,
}

macro_rules! contents {
    ($db:expr) => {{
        let db = $db;
        let rows = db.read_sources().unwrap();
        let mut streams = Vec::new();
        let mut caller = Vec::new();
        let mut offsets = Vec::new();
        for (i, s) in rows.iter().enumerate() {
            let pos = i as i64;
            for name in ["cpu", "mem", "net"] {
                let metas = db.read_segment_meta(s.id, name).unwrap();
                let bytes = metas
                    .iter()
                    .map(|(seq, _)| db.read_segment_bytes(s.id, name, *seq).unwrap().unwrap())
                    .collect();
                streams.push((
                    pos,
                    name.to_string(),
                    metas,
                    bytes,
                    db.live_wal(s.id, name).unwrap(),
                ));
            }
            for name in db.caller_row_streams(s.id).unwrap() {
                let r = db
                    .read_caller_rows(s.id, &name, i64::MIN, i64::MAX)
                    .unwrap();
                caller.push((pos, name, r));
            }
            offsets.push(db.read_clock_offsets(s.id).unwrap());
        }
        let mut documents = Vec::new();
        for (k, n) in [("view", "main"), ("note", "n")] {
            documents.push(db.document(k, n).unwrap().map(|mut d| {
                d.id = 0;
                d.supersedes = None;
                d
            }));
        }
        Contents {
            sources: rows
                .into_iter()
                .map(|s| (s.meta, s.uuid, s.complete, s.heartbeat))
                .collect(),
            streams,
            caller,
            offsets,
            documents,
        }
    }};
}

fn contents_v5(path: &Path) -> Contents {
    let db = sqlite::Archive::open_for_copy(path, None).unwrap();
    contents!(&db)
}

#[test]
fn archive_open_of_a_v5_file_reads_a_v6_copy_and_leaves_the_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let want = contents_v5(&path);
    let before = std::fs::read(&path).unwrap();
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let db = Archive::open_converting_in(&path, tmp.path()).unwrap();
    assert_eq!(db.converted_from(), Some(5));
    assert_eq!(db.schema_version().unwrap(), 6);
    assert_eq!(contents!(&db), want);
    // The bound and the document history came across too.
    assert_eq!(db.stream_bound(1, "disk").unwrap(), Some(40));
    assert_eq!(db.document_history("view", "main").unwrap().len(), 2);
    assert_eq!(db.document_history("note", "n").unwrap().len(), 2);
    // The copy is unlinked: nothing in the temporary directory.
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
}

#[test]
fn open_bytes_of_a_v5_image_converts_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let want = contents_v5(&path);
    let db = Archive::open_bytes(std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(db.converted_from(), Some(5));
    assert_eq!(contents!(&db), want);
}

#[test]
fn copy_forward_writes_a_v6_file_and_leaves_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    let dest = dir.path().join("v6.dendro");
    v5_file(&path);
    let want = contents_v5(&path);
    let before = std::fs::read(&path).unwrap();
    crate::rewrite::copy_forward(&path, &dest).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(sniff(&dest).unwrap(), Sniff::Stamped { version: 6 });
    let db = Archive::open(&dest).unwrap();
    assert_eq!(db.converted_from(), None);
    assert_eq!(contents!(&db), want);
    // A destination that exists is refused.
    assert!(matches!(
        crate::rewrite::copy_forward(&path, &dest),
        Err(Error::AlreadyExists(_))
    ));
}

#[test]
fn archive_mut_open_converts_in_place_and_leaves_only_the_archive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let want = contents_v5(&path);
    let mut db = ArchiveMut::open(&path).unwrap();
    assert_eq!(contents!(&*db), want);
    db.insert_wal_rows(1, &[row("cpu", 8)]).unwrap();
    drop(db);
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 6 });
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["v5.dendro".to_string()]);
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.live_wal(1, "cpu").unwrap().len(), 3);
}

#[test]
fn a_hard_linked_v5_file_is_refused_for_writing_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    let other = dir.path().join("other.dendro");
    v5_file(&path);
    std::fs::hard_link(&path, &other).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        ArchiveMut::open(&path),
        Err(Error::HardLinked { links: 2, .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(&other).unwrap(), before);
}

fn sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(suffix);
    p.into()
}

/// FORMAT-v6.md §15 conversion case (p): a finished v5 file whose `-wal`
/// holds a commit, opened and dropped by `Archive::open` and by
/// `rewrite::copy_forward`, keeps the file and its `-wal` byte for byte.
#[test]
fn the_copy_forward_read_changes_neither_the_file_nor_its_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let mut db = sqlite::ArchiveMut::open(&path).unwrap();
    db.mark_complete(1).unwrap();
    drop(db);
    // A commit left in the `-wal`: a connection whose close does not
    // checkpoint, as a writer killed after its commit leaves one.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO wal(source_id, stream, ts, wall_offset, row) VALUES (1, 'cpu', 99, 0, x'01')",
        [],
    )
    .unwrap();
    drop(conn);
    let wal = sidecar(&path, "-wal");
    let before = (std::fs::read(&path).unwrap(), std::fs::read(&wal).ok());
    assert!(
        before.1.as_ref().is_some_and(|w| !w.is_empty()),
        "the -wal holds the commit"
    );

    let db = Archive::open(&path).unwrap();
    assert_eq!(db.live_wal(1, "cpu").unwrap().last().unwrap().ts, 99);
    drop(db);
    assert_eq!(
        (std::fs::read(&path).unwrap(), std::fs::read(&wal).ok()),
        before,
        "Archive::open changed the source"
    );
    crate::rewrite::copy_forward(&path, &dir.path().join("copy.dendro")).unwrap();
    assert_eq!(
        (std::fs::read(&path).unwrap(), std::fs::read(&wal).ok()),
        before,
        "copy_forward changed the source"
    );
}
