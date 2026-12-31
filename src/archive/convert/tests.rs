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

/// A writer opened with the regions layout converts a v5 file in place to
/// a region file (FORMAT-v6-regions §R9) with the file's contents, which
/// verifies, and which a linear writer then refuses.
#[test]
fn a_regions_writer_converts_a_v5_file_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    v5_file(&path);
    let want = contents_v5(&path);
    let layout = crate::archive::Layout::regions();
    drop(ArchiveMut::open_with_layout(&path, layout).unwrap());
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 6 });
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.converted_from(), None);
    assert_eq!(contents!(&db), want);
    assert_eq!(db.document_history("view", "main").unwrap().len(), 2);
    let rep = db.verify(crate::archive::Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
    drop(db);
    assert_eq!(
        crate::archive::store::copy_tests::region_bytes_of(&path),
        Some(8 << 20)
    );
    let e = ArchiveMut::open(&path).unwrap_err();
    assert!(matches!(e, Error::UnsupportedFeature { .. }), "{e:?}");
    drop(ArchiveMut::open_with_layout(&path, layout).unwrap());
    assert_eq!(contents!(&Archive::open(&path).unwrap()), want);
    // Only the archive is left in the directory.
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from("v5.dendro")]);
}

/// A v5 file large enough to fill several regions converts to a dense
/// region file (FORMAT-v6-regions §R9): head regions filled in order,
/// rows first, segments in order of `last_ts`, documents last, an `Index`
/// at each region start and before `Closed`, none over T, with parts, and
/// one commit in each head region.
#[test]
fn a_large_v5_file_converts_to_a_dense_region_file() {
    use crate::archive::store::copy_tests::{check_dense, head_logs, regions, small_parts, S};
    use crate::archive::v6::record::Kind;
    let _p = small_parts();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    {
        let mut db = sqlite::ArchiveMut::create(&path).unwrap();
        let mut ids = Vec::new();
        for n in 0..3 {
            let mut m = meta(&format!("s{n}"));
            for i in 0..40 {
                m.metadata.insert(
                    format!("key{i:02}"),
                    format!("value {n} {i} {}", "x".repeat(40)),
                );
            }
            ids.push(db.insert_source(&m).unwrap());
        }
        for seq in 0..40u64 {
            for (n, &id) in ids.iter().enumerate() {
                for (k, stream) in ["cpu", "net"].into_iter().enumerate() {
                    let first = seq as i64 * 10 + k as i64 * 3;
                    db.insert_segment_with_index(
                        id,
                        stream,
                        seq,
                        &SegmentMeta {
                            rows: 2,
                            first_ts: first,
                            last_ts: first + 2,
                        },
                        &vec![(seq as usize + n * 7 + k) as u8; 48 << 10],
                        (seq % 2 == 0).then_some(&b"index"[..]),
                    )
                    .unwrap();
                }
            }
        }
        for &id in &ids {
            db.insert_wal_rows(id, &[row("cpu", 1000), row("net", 1001)])
                .unwrap();
        }
        db.put_document("view", "main", "v/1", "{\"x\":1}").unwrap();
    }
    let want = rows_of_v5(&path);
    drop(ArchiveMut::open_with_layout(&path, regions()).unwrap());
    assert_eq!(
        crate::archive::store::copy_tests::region_bytes_of(&path),
        Some(S)
    );
    check_dense(&path);
    // A commit that starts a region is sized to the region's room, not to
    // the room left in the region before: each head region holds one.
    let bytes = std::fs::read(&path).unwrap();
    for (i, log) in head_logs(&bytes, S).iter().enumerate() {
        let commits = log.iter().filter(|r| r.0 == Kind::Commit as u8).count();
        assert_eq!(commits, 1, "head {i}: {log:?}");
    }
    assert_eq!(rows_of_v5_copy(&Archive::open(&path).unwrap()), want);
}

/// A v5 file whose caller rows of one name, and live rows of one stream,
/// each exceed an 8 MiB region converts to a region file (FORMAT-v6-regions
/// §R9), in row operations that each fit a region, with the file's
/// contents; a linear conversion of the same file has the same contents.
#[test]
fn rows_of_one_name_or_stream_over_a_region_convert_to_a_region_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    {
        let mut db = sqlite::ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta("s")).unwrap();
        for i in 0..1000 {
            let blob = vec![i as u8; 10 << 10];
            db.insert_caller_rows(id, "events", &[CallerRow { ts: i, blob }])
                .unwrap();
            let mut r = row("cpu", i);
            r.row = vec![i as u8; 10 << 10];
            db.insert_wal_rows(id, &[r]).unwrap();
        }
    }
    let linear = dir.path().join("linear.dendro");
    std::fs::copy(&path, &linear).unwrap();
    let want = contents_v5(&path);
    drop(ArchiveMut::open_with_layout(&path, crate::archive::Layout::regions()).unwrap());
    assert_eq!(
        crate::archive::store::copy_tests::region_bytes_of(&path),
        Some(8 << 20)
    );
    let db = Archive::open(&path).unwrap();
    assert_eq!(contents!(&db), want);
    let rep = db.verify(crate::archive::Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
    drop(ArchiveMut::open(&linear).unwrap());
    assert_eq!(contents!(&Archive::open(&linear).unwrap()), want);
}

/// A fault armed on each call of an in-place conversion.
#[derive(Clone, Copy, Debug)]
enum Interrupt {
    /// A crash; a write at the call lands its first `short` bytes.
    Crash(Option<usize>),
    /// The call fails, and later calls go through.
    Fail,
    /// The call and every later one fail, as on a medium that has died.
    FailFrom,
}

/// An in-place conversion to a region file whose copy changes region and
/// writes `Index` parts, with each of its writes, syncs, truncates,
/// renames and directory syncs interrupted in turn by each of `modes`.
/// After each, the path holds the v5 file or the v6 copy with the file's
/// contents, and the next writer open succeeds, with the contents, and
/// leaves a file that `verify` at `Depth::Full` accepts.
fn interrupted_conversions_to_regions_lose_nothing(modes: &[Interrupt]) {
    use crate::archive::store::copy_tests::{head_logs, regions, small_parts, S};
    use crate::archive::{Depth, Faults};
    let _p = small_parts();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    {
        let mut db = sqlite::ArchiveMut::create(&path).unwrap();
        for n in 0..2 {
            let mut m = meta(&format!("s{n}"));
            for i in 0..30 {
                m.metadata.insert(format!("key{i:02}"), "v".repeat(60));
            }
            let id = db.insert_source(&m).unwrap();
            for seq in 0..30u64 {
                let m = SegmentMeta {
                    rows: 1,
                    first_ts: seq as i64 * 10 + 1,
                    last_ts: seq as i64 * 10 + 2,
                };
                db.insert_segment(id, "cpu", seq, &m, &vec![seq as u8; 150 << 10])
                    .unwrap();
            }
            db.insert_wal_rows(id, &[row("cpu", 1000)]).unwrap();
        }
        db.put_document("view", "main", "v/1", "{}").unwrap();
    }
    let image = std::fs::read(&path).unwrap();
    let want = contents_v5(&path);
    let dry = Faults::new();
    drop(ArchiveMut::open_with_layout_and_faults(&path, regions(), &dry).unwrap());
    assert_eq!(contents!(&Archive::open(&path).unwrap()), want);
    // The fault-free run changes region and writes parts, so the calls
    // below include those of a region change and of a part write.
    let heads = head_logs(&std::fs::read(&path).unwrap(), S).len();
    assert!(heads >= 3, "{heads} head regions");
    let o = crate::archive::v6::log::open(&std::fs::File::open(&path).unwrap(), "t").unwrap();
    assert!(
        o.regions.unwrap().parts.refs().next().is_some(),
        "the newest Index names parts"
    );
    let calls = dry.calls();
    for (m, &mode) in modes.iter().enumerate() {
        for n in 1..=calls {
            let case = format!("{mode:?} at call {n} of {calls}");
            let p = dir.path().join(format!("{m}-{n}.dendro"));
            std::fs::write(&p, &image).unwrap();
            let faults = Faults::new();
            match mode {
                Interrupt::Crash(short) => faults.crash_in(n, short),
                Interrupt::Fail => faults.fail_in(n),
                Interrupt::FailFrom => faults.fail_from_in(n),
            }
            let r = ArchiveMut::open_with_layout_and_faults(&p, regions(), &faults).map(drop);
            assert!(faults.fired(), "{case}: never reached");
            let sniffed = sniff(&p).unwrap();
            assert!(
                matches!(sniffed, Sniff::Stamped { version: 5 | 6 }),
                "{case}: {sniffed:?} ({r:?})"
            );
            assert_eq!(contents!(&Archive::open(&p).unwrap()), want, "{case}");
            crate::archive::clear_conversion_cache();
            let mut opened = false;
            for _ in 0..100 {
                match ArchiveMut::open_with_layout(&p, regions()) {
                    Ok(_) => {
                        opened = true;
                        break;
                    }
                    Err(Error::InUse { .. }) => {
                        std::thread::sleep(std::time::Duration::from_millis(20))
                    }
                    Err(e) => panic!("{case}: {e}"),
                }
            }
            assert!(opened, "{case}: in use for 2 s");
            assert_eq!(sniff(&p).unwrap(), Sniff::Stamped { version: 6 });
            let a = Archive::open(&p).unwrap();
            assert_eq!(contents!(&a), want, "{case}");
            let rep = a.verify(Depth::Full).unwrap();
            assert!(rep.problems.is_empty(), "{case}: {:?}", rep.problems);
            drop(a);
            std::fs::remove_file(&p).unwrap();
        }
    }
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 1, "only the first file is left");
}

/// [`interrupted_conversions_to_regions_lose_nothing`] with each call a
/// crash, and once a single failure (as `tests/convert.rs` does with a
/// smaller file that fits one region).
#[test]
fn a_conversion_to_regions_with_changes_and_parts_interrupted_at_any_call_loses_nothing() {
    interrupted_conversions_to_regions_lose_nothing(&[Interrupt::Crash(None), Interrupt::Fail]);
}

/// The same with each call a crash that tears a write after 1 or 100,000
/// bytes, and with the medium dead from each call on.
#[test]
fn a_conversion_to_regions_torn_or_on_a_dead_medium_at_any_call_loses_nothing() {
    interrupted_conversions_to_regions_lose_nothing(&[
        Interrupt::Crash(Some(1)),
        Interrupt::Crash(Some(100_000)),
        Interrupt::FailFrom,
    ]);
}

/// Each stream's segment metadata and bytes, and live rows, by source
/// labels.
type Streams = Vec<(
    String,
    String,
    Vec<(u64, SegmentMeta)>,
    Vec<Vec<u8>>,
    Vec<WalRow>,
)>;

macro_rules! streams {
    ($db:expr) => {{
        let db = $db;
        let mut out: Streams = Vec::new();
        for s in db.read_sources().unwrap() {
            for name in ["cpu", "net"] {
                let metas = db.read_segment_meta(s.id, name).unwrap();
                let bytes = metas
                    .iter()
                    .map(|(seq, _)| db.read_segment_bytes(s.id, name, *seq).unwrap().unwrap())
                    .collect();
                out.push((
                    format!("{:?}", s.meta.labels),
                    name.to_string(),
                    metas,
                    bytes,
                    db.live_wal(s.id, name).unwrap(),
                ));
            }
        }
        out
    }};
}

fn rows_of_v5(path: &Path) -> Streams {
    let db = sqlite::Archive::open_for_copy(path, None).unwrap();
    streams!(&db)
}

fn rows_of_v5_copy(db: &Archive) -> Streams {
    streams!(db)
}

/// A conversion to the regions layout leaves the file whole regions
/// (FORMAT-v6-regions §R6.1): a small v5 file's copy is region 0, whole,
/// at 64 MiB regions, more than the zeros its commits write ahead.
#[test]
fn a_small_v5_file_converts_to_one_whole_region() {
    use crate::archive::v6::writer::regions::ZEROS_AHEAD;
    const N: u64 = 64 << 20;
    const { assert!(N > 4 * ZEROS_AHEAD) };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    {
        let mut db = sqlite::ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta("s")).unwrap();
        db.insert_wal_rows(id, &[row("cpu", 1)]).unwrap();
    }
    let layout = crate::archive::Layout::Regions { region_bytes: N };
    drop(ArchiveMut::open_with_layout(&path, layout).unwrap());
    let len = std::fs::metadata(&path).unwrap().len();
    assert_eq!(len, crate::archive::v6::region::FIRST_REGION + N);
}

/// A v4 or v5 file with a blob that does not fit a region is refused by a
/// region writer and left as it was, and converts at a larger
/// `region_bytes`: a 5 MiB segment at 4 MiB and at 8 MiB regions.
#[test]
fn a_v5_segment_over_a_region_is_refused_and_converts_at_a_larger_region() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.dendro");
    let data = vec![1u8; 5 << 20];
    let m = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 2,
    };
    {
        let mut db = sqlite::ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta("s")).unwrap();
        db.insert_segment(id, "cpu", 0, &m, &data).unwrap();
    }
    let bytes = std::fs::read(&path).unwrap();
    let rg = |mib: u64| crate::archive::Layout::Regions {
        region_bytes: mib << 20,
    };
    let e = ArchiveMut::open_with_layout(&path, rg(4)).unwrap_err();
    assert!(e.to_string().contains("does not fit a region"), "{e}");
    assert!(
        bytes == std::fs::read(&path).unwrap(),
        "the v5 file changed"
    );
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
    let copies = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            let n = e.as_ref().unwrap().file_name();
            n.to_string_lossy().contains(".dendro-convert-")
        })
        .count();
    assert_eq!(copies, 0, "the refused copy is removed");
    drop(ArchiveMut::open_with_layout(&path, rg(8)).unwrap());
    let db = Archive::open(&path).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    assert_eq!(db.read_segment_bytes(id, "cpu", 0).unwrap(), Some(data));
}
