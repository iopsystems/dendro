//! What makes a file an archive, and what makes a source the same source.
//!
//! The magic and the format version at the start of the file are what let a
//! file be recognized without opening it, and refused before anything
//! writes to it (FORMAT-v6.md §2.1); the source uuid is what lets two
//! archives agree they hold the same source.

// The archive, which the wire-only build (`--no-default-features`) leaves out.
#![cfg(feature = "archive")]

use std::collections::BTreeMap;

use dendro::archive::{sniff, sniff_bytes, Archive, ArchiveMut, Sniff, SourceMeta, WalRow};
use dendro::rewrite::{copy_sources_into, copy_sources_into_as_copies, shared_sources, CopySpec};
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};
use dendro::Error;

/// Never asked to encode anything here: the sources under test hold no rows.
struct Never;
impl SegmentEncoder for Never {
    fn encode(&self, _ctx: &EncodeContext<'_>, _rows: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

fn source(name: &str) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

/// A bare SQLite database with a table of its own: what detection must not
/// accept as an archive.
fn foreign_sqlite(path: &std::path::Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE moz_places(id INTEGER PRIMARY KEY, url TEXT);")
        .unwrap();
}

/// Stamp a SQLite database as v4 and v5 archives were stamped, to model one
/// written by another build. `application_id`/`user_version` are plain
/// header fields.
fn restamp(path: &std::path::Path, application_id: i64, user_version: i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.pragma_update(None, "application_id", application_id)
        .unwrap();
    conn.pragma_update(None, "user_version", user_version)
        .unwrap();
}

/// Overwrite the format version a v6 file carries at bytes 48 and 49
/// (FORMAT-v6.md §2.1), to model a file written by a newer build. The header
/// record's checksum no longer matches, which does not matter: the version
/// is read, and refused, before the record is.
fn set_v6_version(path: &std::path::Path, version: u16) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[48..50].copy_from_slice(&version.to_le_bytes());
    std::fs::write(path, bytes).unwrap();
}

fn is_not_an_archive(e: &Error) -> bool {
    matches!(e, Error::NotAnArchive { .. })
}

#[test]
fn create_stamps_the_header_and_a_copy_carries_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.dendro");
    let db = ArchiveMut::create(&path).unwrap();
    // Sniffed while the creating handle is still open: a rolling buffer is
    // sniffed while its writer holds it.
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 6 });
    // In memory too: the browser's report path serializes straight to bytes.
    let mem = ArchiveMut::create_in_memory().unwrap();
    assert_eq!(
        sniff_bytes(&mem.serialize().unwrap()),
        Sniff::Stamped { version: 6 }
    );
    // A copy of a live archive carries the stamp, or it would be refused.
    let copy = dir.path().join("copy.dendro");
    db.vacuum_into(&copy).unwrap();
    assert_eq!(sniff(&copy).unwrap(), Sniff::Stamped { version: 6 });
    Archive::open(&copy).unwrap();
}

#[test]
fn a_newer_schema_is_refused_by_name_on_every_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.dendro");
    drop(ArchiveMut::create(&path).unwrap());
    set_v6_version(&path, 7);
    // Detection still says "an archive"; the open is where the refusal
    // lands.
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 7 });
    #[cfg_attr(not(feature = "write"), allow(unused_mut))]
    let mut results = vec![
        Archive::open(&path).map(drop),
        ArchiveMut::open(&path).map(drop),
        Archive::open_bytes(std::fs::read(&path).unwrap()).map(drop),
    ];
    #[cfg(feature = "write")]
    results.push(dendro::writer::Writer::open(&path, Box::new(Never)).map(drop));
    for result in results {
        match result.unwrap_err() {
            Error::UnsupportedSchema {
                found,
                writes,
                reads,
            } => {
                assert_eq!((found, writes, reads), (7, 6, 6));
            }
            other => panic!("expected UnsupportedSchema, got {other}"),
        }
    }
}

/// A SQLite file stamped as a v4 or v5 archive whose tables are not an
/// archive's fails the copy-forward and is left as it was; one stamped 3
/// (a `.rez` format number) is an unsupported schema. Without the
/// `read-v5` feature a v4 or v5 stamp is `ReadV5Disabled`, whose message
/// names the feature.
#[test]
fn an_older_schema_is_refused_by_every_open_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    for version in [3, 4, 5] {
        let path = dir.path().join(format!("v{version}.dendro"));
        foreign_sqlite(&path);
        restamp(&path, i64::from(dendro::archive::APPLICATION_ID), version);
        assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version });
        let before = std::fs::read(&path).unwrap();
        #[cfg_attr(not(feature = "write"), allow(unused_mut))]
        let mut results = vec![
            Archive::open(&path).map(drop),
            ArchiveMut::open(&path).map(drop),
            Archive::open_bytes(before.clone()).map(drop),
        ];
        #[cfg(feature = "write")]
        results.push(dendro::writer::Writer::open(&path, Box::new(Never)).map(drop));
        for result in results {
            match (version, result) {
                (3, Err(Error::UnsupportedSchema { found: 3, .. })) => {}
                #[cfg(feature = "read-v5")]
                // The copy-forward's first query finds no `sources` table.
                (4 | 5, Err(Error::Sqlite { context, .. })) => {
                    assert_eq!(context, "failed to query sources", "v{version}")
                }
                #[cfg(not(feature = "read-v5"))]
                (4 | 5, Err(e @ Error::ReadV5Disabled { found })) => {
                    assert_eq!(found, version);
                    assert!(
                        e.to_string().contains("enable dendro's read-v5 feature"),
                        "{e}"
                    );
                }
                (_, other) => panic!("v{version}: {other:?}"),
            }
        }
        #[cfg(not(feature = "read-v5"))]
        {
            let dest = dir.path().join(format!("v{version}-copy.dendro"));
            let r = dendro::rewrite::copy_forward(&path, &dest);
            match (version, r) {
                (3, Err(Error::UnsupportedSchema { found: 3, .. })) => {}
                (4 | 5, Err(Error::ReadV5Disabled { found })) => assert_eq!(found, version),
                (_, other) => panic!("copy_forward of v{version}: {other:?}"),
            }
            assert!(!dest.exists());
        }
        assert!(
            std::fs::read(&path).unwrap() == before,
            "v{version}: an open wrote"
        );
    }
}

#[test]
fn another_applications_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("places.sqlite");
    foreign_sqlite(&path);
    // Unstamped, so the header alone settles it, and the open agrees.
    assert_eq!(sniff(&path).unwrap(), Sniff::NotAnArchive);
    let before = std::fs::read(&path).unwrap();
    let err = Archive::open(&path).unwrap_err();
    assert!(is_not_an_archive(&err), "{err}");
    let err = ArchiveMut::open(&path).unwrap_err();
    assert!(is_not_an_archive(&err), "{err}");
    // And nothing was written on the way to that refusal.
    assert!(
        std::fs::read(&path).unwrap() == before,
        "the foreign file was left alone"
    );

    // With an explicit foreign id the header alone decides.
    let stamped = dir.path().join("other.db");
    foreign_sqlite(&stamped);
    restamp(&stamped, 0x4142_4344, 7);
    assert_eq!(sniff(&stamped).unwrap(), Sniff::NotAnArchive);
    for result in [
        Archive::open(&stamped).map(drop),
        Archive::open(&stamped).map(drop),
        Archive::open_bytes(std::fs::read(&stamped).unwrap()).map(drop),
    ] {
        let err = result.unwrap_err();
        assert!(is_not_an_archive(&err), "{err}");
    }
}

/// Copy `live` and its `-wal` into a fresh directory while `conn` still
/// holds `live`, so the copy's newest commits are only in its `-wal`: the
/// state a killed process leaves. Returns the copy's directory (kept alive
/// by the caller), the copy's path, and its `-wal`'s path.
fn copy_with_wal(
    live: &std::path::Path,
    conn: rusqlite::Connection,
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let copies = tempfile::tempdir().unwrap();
    let path = copies.path().join("crashed.db");
    let wal = copies.path().join("crashed.db-wal");
    std::fs::copy(live, &path).unwrap();
    let mut live_wal = live.as_os_str().to_owned();
    live_wal.push("-wal");
    std::fs::copy(&live_wal, &wal).unwrap();
    drop(conn);
    (copies, path, wal)
}

/// Every write open refuses `path`, and the main file and `-wal` are byte
/// for byte what they were before.
fn assert_refused_untouched(
    path: &std::path::Path,
    wal: &std::path::Path,
    refused: impl Fn(&Error) -> bool,
) {
    let before = (std::fs::read(path).unwrap(), std::fs::read(wal).unwrap());
    let err = ArchiveMut::open(path).map(drop).unwrap_err();
    assert!(refused(&err), "{err}");
    #[cfg(feature = "write")]
    {
        let err = dendro::writer::Writer::open(path, Box::new(Never))
            .map(drop)
            .unwrap_err();
        assert!(refused(&err), "{err}");
    }
    let after = (
        std::fs::read(path).unwrap(),
        std::fs::read(wal).expect("the -wal sidecar is still there"),
    );
    assert!(before == after, "the refused open rewrote the files");
}

/// A refused write open leaves a foreign WAL database's files as they were.
/// The refused connection is the last one on the file, and SQLite
/// checkpoints a WAL database when that connection closes, which folded the
/// foreign `-wal` into the main file and deleted it.
#[test]
fn a_refused_write_open_leaves_a_foreign_wal_database_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.db");
    let conn = rusqlite::Connection::open(&live).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE t(x); INSERT INTO t VALUES (1), (2), (3);",
    )
    .unwrap();
    let (_copies, path, wal) = copy_with_wal(&live, conn);
    assert_refused_untouched(&path, &wal, is_not_an_archive);
}

/// The same for a finished archive of a newer format version: every write
/// open refuses it and leaves the file as it was.
#[test]
fn a_refused_write_open_leaves_a_finished_newer_archive_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&source("x")).unwrap();
    db.mark_complete(id).unwrap();
    drop(db);
    set_v6_version(&path, 7);
    let before = std::fs::read(&path).unwrap();
    let refused = |e: &Error| matches!(e, Error::UnsupportedSchema { found: 7, .. });
    let err = ArchiveMut::open(&path).map(drop).unwrap_err();
    assert!(refused(&err), "{err}");
    #[cfg(feature = "write")]
    {
        let err = dendro::writer::Writer::open(&path, Box::new(Never))
            .map(drop)
            .unwrap_err();
        assert!(refused(&err), "{err}");
    }
    assert!(
        std::fs::read(&path).unwrap() == before,
        "the refused open rewrote the file"
    );
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("live.dendro")]);
}

/// A refused write open of a WAL database that was closed cleanly leaves no
/// sidecar behind, opened directly or through a symlink. The open creates an
/// empty `-wal` (and `Writer::open` a `-shm`) beside the file SQLite opens;
/// with nothing in the `-wal` to fold in, the close checkpoint runs and
/// removes them.
#[test]
fn a_refused_write_open_of_a_cleanly_closed_wal_database_leaves_no_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let path = real.join("clean.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES (1);")
        .unwrap();
    drop(conn);
    let listing = || {
        let mut names: Vec<String> = std::fs::read_dir(&real)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(listing(), vec!["clean.db"]);
    let before = std::fs::read(&path).unwrap();

    let mut opened = vec![path.clone()];
    #[cfg(unix)]
    {
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        opened.push(link);
    }
    for open in &opened {
        let err = ArchiveMut::open(open).map(drop).unwrap_err();
        assert!(is_not_an_archive(&err), "{err}");
        assert_eq!(listing(), vec!["clean.db"], "ArchiveMut::open of {open:?}");
        #[cfg(feature = "write")]
        {
            let err = dendro::writer::Writer::open(open, Box::new(Never))
                .map(drop)
                .unwrap_err();
            assert!(is_not_an_archive(&err), "{err}");
            assert_eq!(listing(), vec!["clean.db"], "Writer::open of {open:?}");
        }
    }
    assert!(
        std::fs::read(&path).unwrap() == before,
        "the main file is unchanged"
    );
}

#[test]
fn a_file_that_is_not_sqlite_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(
        &path,
        b"not a database, and longer than a header\n".repeat(4),
    )
    .unwrap();
    assert_eq!(sniff(&path).unwrap(), Sniff::NotAnArchive);
    assert!(is_not_an_archive(&Archive::open(&path).unwrap_err()));
    assert!(is_not_an_archive(&Archive::open(&path).unwrap_err()));
    assert!(is_not_an_archive(
        &Archive::open_bytes(std::fs::read(&path).unwrap()).unwrap_err()
    ));
    // Shorter than a header is not an archive either, and not an error.
    std::fs::write(&path, b"short").unwrap();
    assert_eq!(sniff(&path).unwrap(), Sniff::NotAnArchive);
}

/// An empty WAL-mode SQLite file, SQLite's header page and nothing else, is
/// not an archive, and the refusal names the missing stamp rather than a
/// missing catalog.
#[test]
fn an_unstamped_header_page_is_refused_by_its_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.dendro");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    drop(conn);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 4096, "header page only");
    let err = Archive::open_bytes(bytes).unwrap_err();
    assert!(is_not_an_archive(&err), "{err}");
}

/// The magic is the identity, and a log is not a substitute for it: an
/// archive whose magic has been zeroed is refused by every open, however
/// complete the records after it.
#[test]
fn an_unstamped_file_is_refused_even_with_a_full_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    db.insert_source(&source("a")).unwrap();
    drop(db);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[..8].fill(0);
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(sniff(&path).unwrap(), Sniff::NotAnArchive);
    for result in [
        Archive::open(&path).map(drop),
        ArchiveMut::open(&path).map(drop),
        Archive::open_bytes(std::fs::read(&path).unwrap()).map(drop),
    ] {
        let err = result.unwrap_err();
        assert!(is_not_an_archive(&err), "{err}");
    }
}

#[test]
fn a_source_is_minted_a_v4_uuid_and_a_copy_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.dendro");
    let mut src = ArchiveMut::create(&src_path).unwrap();
    src.insert_source(&source("a")).unwrap();
    src.insert_source(&source("b")).unwrap();
    let ids: Vec<String> = src
        .read_sources()
        .unwrap()
        .into_iter()
        .map(|s| s.uuid.expect("minted"))
        .collect();
    assert_ne!(ids[0], ids[1], "two inserts, two identities");
    for u in &ids {
        assert_eq!(u.len(), 36, "{u}");
        assert_eq!(u.as_bytes()[14], b'4', "version nibble: {u}");
        assert!(
            matches!(u.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
            "variant: {u}"
        );
        assert!(u.chars().all(|c| c == '-' || c.is_ascii_hexdigit()), "{u}");
    }

    // A copy carries the identity verbatim, so the two archives can agree
    // they hold the same sources.
    let dst_path = dir.path().join("dst.dendro");
    let mut dst = ArchiveMut::create(&dst_path).unwrap();
    dst.transaction(|tx| copy_sources_into(&src, tx, &CopySpec::everything(), &Never))
        .unwrap();
    let copied: Vec<String> = dst
        .read_sources()
        .unwrap()
        .into_iter()
        .map(|s| s.uuid.unwrap())
        .collect();
    assert_eq!(copied, ids);
    let mut shared = shared_sources(&src, &dst).unwrap();
    shared.sort();
    let mut expected = ids.clone();
    expected.sort();
    assert_eq!(shared, expected);

    // A different archive with different sources shares nothing, even with
    // identical labels — labels are a name, the uuid is the identity.
    let other_path = dir.path().join("other.dendro");
    let mut other = ArchiveMut::create(&other_path).unwrap();
    other.insert_source(&source("a")).unwrap();
    assert!(shared_sources(&src, &other).unwrap().is_empty());
}

/// A uuid names one source, so copying the same archive twice into one
/// destination is refused, and the refused copy's transaction leaves
/// nothing behind. It used to succeed with two sources claiming one
/// identity, and `verify` passed it.
#[test]
fn a_second_copy_of_a_source_into_one_archive_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.dendro");
    let mut src = ArchiveMut::create(&src_path).unwrap();
    src.insert_source(&source("a")).unwrap();
    let uuid = src.read_sources().unwrap()[0].uuid.clone().unwrap();
    drop(src);
    let src = Archive::open(&src_path).unwrap();

    let dst_path = dir.path().join("dst.dendro");
    let mut dst = ArchiveMut::create(&dst_path).unwrap();
    dst.transaction(|tx| copy_sources_into(&src, tx, &CopySpec::everything(), &Never))
        .unwrap();
    let err = dst
        .transaction(|tx| copy_sources_into(&src, tx, &CopySpec::everything(), &Never))
        .unwrap_err();
    assert!(
        matches!(&err, Error::DuplicateSource { uuid: u } if *u == uuid),
        "{err}"
    );
    assert_eq!(dst.read_sources().unwrap().len(), 1);
}

/// A uuid names one source: inserting a second source under a held uuid is
/// refused, and nothing is written.
#[test]
fn a_duplicate_uuid_is_refused_on_insert() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dup.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    db.insert_source(&source("a")).unwrap();
    let uuid = db.read_sources().unwrap()[0].uuid.clone().unwrap();
    let before = db.archive_bytes().unwrap();
    let err = db
        .insert_source_with_uuid(&source("b"), Some(&uuid))
        .unwrap_err();
    assert!(matches!(err, Error::DuplicateSource { .. }), "{err}");
    assert_eq!(db.archive_bytes().unwrap(), before);
    assert_eq!(db.read_sources().unwrap().len(), 1);
}

/// Two archives that share a source combine into one destination when the
/// second copy leaves the shared source out; its other sources come across.
#[test]
fn a_combine_leaves_out_the_sources_the_destination_holds() {
    let dir = tempfile::tempdir().unwrap();
    let a_path = dir.path().join("a.dendro");
    let mut a = ArchiveMut::create(&a_path).unwrap();
    a.insert_source(&source("x")).unwrap();
    let x_uuid = a.read_sources().unwrap()[0].uuid.clone().unwrap();
    drop(a);

    // B holds the same x (a copy of A) and a source z of its own.
    let a = Archive::open(&a_path).unwrap();
    let b_path = dir.path().join("b.dendro");
    let mut b = ArchiveMut::create(&b_path).unwrap();
    b.transaction(|tx| copy_sources_into(&a, tx, &CopySpec::everything(), &Never))
        .unwrap();
    b.insert_source(&source("z")).unwrap();
    drop(b);
    let b = Archive::open(&b_path).unwrap();

    let dst_path = dir.path().join("dst.dendro");
    let mut dst = ArchiveMut::create(&dst_path).unwrap();
    dst.transaction(|tx| copy_sources_into(&a, tx, &CopySpec::everything(), &Never))
        .unwrap();
    let held = shared_sources(&b, &dst).unwrap();
    assert_eq!(held, vec![x_uuid.clone()]);
    let leave_out =
        |s: &dendro::archive::SourceRow| s.uuid.as_ref().is_none_or(|u| !held.contains(u));
    let spec = CopySpec {
        keep_sources: Some(&leave_out),
        ..CopySpec::everything()
    };
    dst.transaction(|tx| copy_sources_into(&b, tx, &spec, &Never))
        .unwrap();
    let mut names: Vec<String> = dst
        .read_sources()
        .unwrap()
        .into_iter()
        .map(|s| s.meta.labels["source"].clone())
        .collect();
    names.sort();
    assert_eq!(names, vec!["x", "z"]);
}

/// One source copied twice into one archive, the second with
/// `copy_sources_into_as_copies`: the second copy gets a fresh uuid and records the
/// first's as its origin, so both rows have one identity. A plain copy of
/// that archive carries the origin, and copying it again keeps the uuid it
/// copies as the origin, not the copy's.
#[test]
fn a_held_source_is_copied_under_a_fresh_uuid_with_its_origin() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.dendro");
    let mut src = ArchiveMut::create(&src_path).unwrap();
    src.insert_source(&source("a")).unwrap();
    let uuid = src.read_sources().unwrap()[0].uuid.clone().unwrap();
    drop(src);
    let src = Archive::open(&src_path).unwrap();
    let all = CopySpec::everything();

    let dst_path = dir.path().join("dst.dendro");
    let mut dst = ArchiveMut::create(&dst_path).unwrap();
    dst.transaction(|tx| copy_sources_into(&src, tx, &all, &Never))
        .unwrap();
    dst.transaction(|tx| copy_sources_into_as_copies(&src, tx, &all, &Never))
        .unwrap();
    let rows = dst.read_sources().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].uuid.as_deref(), rows[0].origin.as_deref()),
        (Some(&*uuid), None)
    );
    assert_ne!(rows[1].uuid.as_deref(), Some(&*uuid));
    assert_eq!(rows[1].origin.as_deref(), Some(&*uuid));
    assert!(rows.iter().all(|r| r.identity() == Some(&*uuid)));
    drop(dst);

    // A plain copy carries each row's origin; a fresh copy of the copy
    // records the uuid it copies, not a chain.
    let dst = Archive::open(&dst_path).unwrap();
    let again_path = dir.path().join("again.dendro");
    let mut again = ArchiveMut::create(&again_path).unwrap();
    again
        .transaction(|tx| copy_sources_into(&dst, tx, &all, &Never))
        .unwrap();
    again
        .transaction(|tx| copy_sources_into_as_copies(&dst, tx, &all, &Never))
        .unwrap();
    let rows = again.read_sources().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1].origin.as_deref(), Some(&*uuid));
    assert!(
        rows.iter().all(|r| r.identity() == Some(&*uuid)),
        "{rows:?}"
    );
}
