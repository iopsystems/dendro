//! The copy-forward over v5 files written by the SQLite store this build
//! keeps (FORMAT-v6.md §14.3). The cases that need a v5 writer in another
//! process are in `tests/convert.rs` and, for the conversion cache,
//! `tests/convert_cache.rs`, with the helper built against dendro 0.8.3.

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
    // A publisher ships every converted commit: the synced view holds them
    // all (FORMAT-v6.md §2.4), because the copy ends in an index.
    assert_eq!(db.read_synced(|d| Ok(contents!(d))).unwrap(), want);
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
    let reader = {
        let db = ArchiveMut::open(&path).unwrap();
        assert_eq!(contents!(&*db), want);
        drop(db);
        Archive::open(&path).unwrap()
    };
    assert_eq!(reader.read_synced(|d| Ok(contents!(d))).unwrap(), want);
    let mut db = ArchiveMut::open(&path).unwrap();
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
    // Refused at step 1, before step 4's SQLite open: the re-check after
    // step 4 would refuse it too, and leave the bytes unchanged, so only
    // this tells the two apart (FORMAT-v6.md §15 (n)).
    #[cfg(feature = "test-support")]
    assert_eq!(crate::archive::test_hooks::sqlite_opens(&path), 0);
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

/// Finding 2 (d): a finished v5 file with an existing `-lock`, in a
/// directory the reader cannot write on a writable filesystem, is refused
/// by `Archive::open` and `rewrite::copy_forward` at the SQLite open:
/// `immutable=1` is only for a read-only mount. Skipped as root, which
/// can write the directory anyway.
#[cfg(unix)]
#[test]
fn a_v5_file_in_an_unwritable_directory_is_refused_at_the_sqlite_open() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: running as root");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("ro");
    std::fs::create_dir(&sub).unwrap();
    let path = sub.join("v5.dendro");
    v5_file(&path);
    let mut db = sqlite::ArchiveMut::open(&path).unwrap();
    db.mark_complete(1).unwrap();
    drop(db);
    assert!(sidecar(&path, "-lock").exists());
    assert!(!sidecar(&path, "-wal").exists());
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
    let opened = Archive::open(&path).map(drop);
    let copied = crate::rewrite::copy_forward(&path, &dir.path().join("copy.dendro"));
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (what, r) in [("Archive::open", opened), ("copy_forward", copied)] {
        let e = r.expect_err(what);
        assert!(
            matches!(
                e.sqlite_code(),
                Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
            ),
            "{what}: {e}"
        );
    }
}

/// Finding 2 (h): a rollback-journal copy (`vacuum_into`) with a hot
/// `-journal` on a writable filesystem. `Archive::open` refuses it with
/// SQLite's error rather than read the torn file through `immutable=1`;
/// `ArchiveMut::open` converts it in place, which rolls the journal back:
/// the `-journal` is gone and the rows are those before the transaction.
///
/// The hot journal is made by copying the file and its `-journal` while a
/// transaction that spilled pages into the file is open, which leaves the
/// pair as a writer killed at that point would.
#[cfg(unix)]
#[test]
fn a_hot_journal_is_refused_by_a_read_and_rolled_back_by_a_writing_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let copy = dir.path().join("copy.dendro");
    sqlite::Archive::open_for_copy(&path, None)
        .unwrap()
        .vacuum_into(&copy)
        .unwrap();
    let want = contents_v5(&copy);

    let conn = rusqlite::Connection::open(&copy).unwrap();
    conn.execute_batch("PRAGMA cache_size=1; PRAGMA cache_spill=1; BEGIN IMMEDIATE")
        .unwrap();
    let mut n = 0;
    loop {
        conn.execute(
            "INSERT INTO caller_rows(source_id, stream, ts, blob) VALUES (1, 'spill', ?1, zeroblob(3000))",
            [n],
        )
        .unwrap();
        conn.execute("UPDATE segments SET bytes = zeroblob(5000)", [])
            .unwrap();
        n += 1;
        let spilled = unsafe {
            let (mut cur, mut hi) = (0, 0);
            rusqlite::ffi::sqlite3_db_status(
                conn.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_SPILL,
                &mut cur,
                &mut hi,
                0,
            );
            cur
        };
        if spilled > 0 || n > 1000 {
            break;
        }
    }
    let hot = dir.path().join("hot.dendro");
    std::fs::copy(&copy, &hot).unwrap();
    std::fs::copy(sidecar(&copy, "-journal"), sidecar(&hot, "-journal")).unwrap();
    drop(conn);
    let journal = std::fs::read(sidecar(&hot, "-journal")).unwrap();
    assert_eq!(
        &journal[..8],
        &[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
        "the -journal is hot"
    );

    let e = Archive::open(&hot).expect_err("a read of a hot journal");
    assert!(e.sqlite_code().is_some(), "{e}");
    assert!(sidecar(&hot, "-journal").exists());

    drop(ArchiveMut::open(&hot).unwrap());
    assert!(!sidecar(&hot, "-journal").exists());
    assert_eq!(sniff(&hot).unwrap(), Sniff::Stamped { version: 6 });
    assert_eq!(contents!(&Archive::open(&hot).unwrap()), want);
}

/// `compare` refuses a copy that differs from the source in any one of the
/// things it checks. Each case copies a fresh v5 file into memory, changes
/// one row of the source with SQL, and compares the changed source with the
/// unchanged copy. The `UNIQUE` index `sources_by_uuid` is dropped first,
/// so a case can repeat a uuid as a file from before the index can.
#[test]
fn compare_refuses_a_copy_that_differs_from_the_source() {
    let cases: &[(&str, &str)] = &[
        (
            "UPDATE sources SET uuid = '0e0e0e0e-1111-4222-8333-444444444444' WHERE id = 2",
            "source 2",
        ),
        (
            "UPDATE sources SET origin = '0e0e0e0e-1111-4222-8333-444444444444' WHERE id = 1",
            "source 1",
        ),
        // The copy kept source 2 under its own uuid, where a source that
        // repeats an earlier one's has a fresh uuid and that one as origin.
        (
            "UPDATE sources SET uuid = (SELECT uuid FROM sources WHERE id = 1) WHERE id = 2",
            "source 2",
        ),
        (
            "UPDATE sources SET heartbeat = 8 WHERE heartbeat = 7",
            "source 2",
        ),
        ("UPDATE clock_offsets SET offset_ns = 18", "clock offsets"),
        ("UPDATE bounds SET ts = 41", "bounds"),
        (
            "UPDATE segments SET rows = 4 WHERE seq = 0",
            "the segments of cpu",
        ),
        (
            "UPDATE segment_indexes SET bytes = x'00'",
            "the segment indexes of cpu",
        ),
        (
            "UPDATE segments SET bytes = x'00' WHERE seq = 1",
            "segment 1 of cpu",
        ),
        (
            "UPDATE wal SET row = x'00' WHERE ts = 7",
            "the live rows of cpu",
        ),
        (
            "UPDATE caller_rows SET blob = x'00' WHERE ts = 9",
            "the caller rows of events",
        ),
        (
            "UPDATE caller_rows SET stream = 'other' WHERE ts = 9",
            "caller-row names",
        ),
        (
            "UPDATE documents SET body = '{\"x\":3}' WHERE body = '{\"x\":2}'",
            "the documents",
        ),
        ("", ""),
    ];
    for (sql, detail) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.dendro");
        v5_file(&path);
        let (copy, ids) = {
            let src = sqlite::Archive::open_for_copy(&path, None).unwrap();
            let mut w = crate::archive::v6::writer::LogWriter::create_in_memory(
                "<m>",
                crate::archive::v6::fault::Faults::none(),
            )
            .unwrap();
            let ids = src
                .read_snapshot(|s| super::copy(s, &mut w, || {}))
                .unwrap();
            w.close_in_place().unwrap();
            let image = w.into_memory().unwrap();
            (
                Archive::reader_of_bytes("<m>".into(), image, Some(5)).unwrap(),
                ids,
            )
        };
        if !sql.is_empty() {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("DROP INDEX sources_by_uuid").unwrap();
            assert_eq!(conn.execute(sql, []).unwrap(), 1, "{sql}");
        }
        let src = sqlite::Archive::open_for_copy(&path, None).unwrap();
        let got = src.read_snapshot(|s| super::compare(s, &copy, &ids, "f"));
        if sql.is_empty() {
            got.unwrap();
            continue;
        }
        match got {
            Err(Error::Message(m)) => assert!(
                m.contains("the copy differs from the source") && m.contains(detail),
                "{sql}: {m}"
            ),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

/// The in-place copy is readable only by its owner while it is written,
/// whatever the umask; it takes the source's mode only once it is complete
/// (FORMAT-v6.md §14.3 step 5).
#[cfg(all(unix, feature = "test-support"))]
#[test]
fn the_in_place_copy_is_owner_only_until_it_is_complete() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (d, s) = (dir.path().to_path_buf(), seen.clone());
    let key = std::fs::canonicalize(&path).unwrap();
    crate::archive::test_hooks::set(
        crate::archive::test_hooks::Point::AfterFirstSegment,
        &key,
        move |_: &Path| {
            for e in std::fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                if e.file_name().to_string_lossy().contains(".dendro-convert-") {
                    let mode = e.metadata().unwrap().permissions().mode() & 0o777;
                    s.lock().unwrap().push(mode);
                }
            }
        },
    );
    let db = ArchiveMut::open(&path);
    crate::archive::test_hooks::clear(&key);
    drop(db.unwrap());
    assert_eq!(*seen.lock().unwrap(), vec![0o600]);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);
}

/// The cache reuses a copy only for an open that names the directory the
/// copy is in.
#[cfg(all(unix, feature = "test-support"))]
#[test]
fn the_cache_reuses_a_copy_only_in_the_directory_it_was_written_to() {
    use crate::archive::test_hooks::conversions;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let (x, y) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let start = conversions(&path);
    drop(Archive::open_converting_in(&path, x.path()).unwrap());
    drop(Archive::open_converting_in(&path, x.path()).unwrap());
    assert_eq!(conversions(&path) - start, 1, "the second open in x");
    drop(Archive::open_converting_in(&path, y.path()).unwrap());
    assert_eq!(conversions(&path) - start, 2, "the open in y");
}

/// Step 3 removes a copy a killed conversion left, including one this
/// process may read but not write, keeps one whose lock is held, and
/// skips a FIFO under the name rather than blocking on it.
#[cfg(unix)]
#[test]
fn step_3_removes_unlocked_stale_copies_and_keeps_a_locked_one() {
    use std::os::unix::fs::PermissionsExt;
    // Root opens a 0400 file for writing, so the case would not arise.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let stale = dir.path().join("v5.dendro.dendro-convert-0123456789abcdef");
    let held = dir.path().join("v5.dendro.dendro-convert-fedcba9876543210");
    std::fs::write(&stale, b"x").unwrap();
    std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::write(&held, b"x").unwrap();
    let lock = std::fs::File::open(&held).unwrap();
    lock.try_lock().unwrap();
    let fifo = dir.path().join("v5.dendro.dendro-convert-00000000000000ff");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o400) }, 0);
    let p = path.clone();
    let t = std::thread::spawn(move || ArchiveMut::open(&p).map(drop));
    let start = std::time::Instant::now();
    while !t.is_finished() && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(t.is_finished(), "the open blocked on the FIFO");
    t.join().unwrap().unwrap();
    assert!(!stale.exists(), "the unlocked copy was kept");
    assert!(held.exists(), "the locked copy was removed");
    assert!(fifo.exists(), "the FIFO was removed");
    drop(lock);
}

/// A writer opened with the regions layout does not convert a v5 file: it
/// refuses it as a layout it does not write, and leaves it as it was.
#[test]
fn a_regions_writer_refuses_a_v5_file_and_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let before = std::fs::read(&path).unwrap();
    let e = ArchiveMut::open_with_layout(&path, crate::archive::Layout::regions()).unwrap_err();
    assert!(matches!(e, Error::UnsupportedFeature { .. }), "{e:?}");
    assert!(e.to_string().contains("Layout::Linear"), "{e}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
