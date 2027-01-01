//! A v6 reader whose path comes to name a v4 or v5 file must not release
//! the SQLite locks of a conversion of that file running in another thread
//! (FORMAT-v6.md §14.3, "In the same process"). The reader's refresh sees
//! that the path names another file and reads its header to decide whether
//! to follow (§12.1); it reads it through the registry's descriptor, so the
//! close that would drop the conversion's locks does not happen.
//! An `Archive::open` or `ArchiveMut::open` that sniffed the path as v6
//! and finds a v5 file there when it opens it reads the header the same
//! way, and keeps no descriptor on the v5 file.
//!
//! Reverting `follow_rebase` to a plain `File::open` of the path turns
//! `a_reader_refresh_keeps_a_v5_conversions_lock` red: the other process's
//! in-place conversion runs (`CONVERTED`) while the first conversion still
//! reads the file.
#![cfg(all(feature = "test-support", feature = "read-v5", unix))]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};

use dendro::archive::test_hooks::{self, Point};
use dendro::archive::{Archive, ArchiveMut};

const FIXTURE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

fn convert_open(path: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_convert-open"))
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

fn outcome(c: Child) -> String {
    let out = c.wait_with_output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A reader holds a v6 file at the path; a v5 file is renamed over it;
/// another thread's `Archive::open` conversion of the path pauses after
/// its first segment; optionally the reader refreshes; then another
/// process tries an in-place conversion of the path. Returns that
/// process's outcome and the paused open's result.
fn run(refresh: bool) -> (String, Result<(), String>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    drop(ArchiveMut::open(&path).unwrap());
    let reader = Archive::open(&path).unwrap();

    let v5 = dir.path().join("restore.dendro");
    std::fs::write(&v5, FIXTURE).unwrap();
    std::fs::rename(&v5, &path).unwrap();

    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p, r) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterFirstSegment, &path, move |_: &Path| {
        p.wait();
        r.wait();
    });
    let opener_path = path.clone();
    let opener = std::thread::spawn(move || {
        Archive::open(&opener_path)
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    paused.wait();
    if refresh {
        reader.refresh().unwrap();
    }
    let got = outcome(convert_open(&path));
    resume.wait();
    let opened = opener.join().unwrap();
    test_hooks::clear(&path);
    (got, opened)
}

/// Control: with no refresh, the conversion's lock refuses the other
/// process.
#[test]
fn a_v5_conversions_lock_refuses_another_process() {
    let (got, opened) = run(false);
    assert!(got.starts_with("INUSE"), "{got}");
    opened.unwrap();
}

#[test]
fn a_reader_refresh_keeps_a_v5_conversions_lock() {
    let (got, opened) = run(true);
    assert!(got.starts_with("INUSE"), "{got}");
    opened.unwrap();
}

/// While an in-place conversion of the file at its path runs in this
/// process, a reader's refresh does not wait for it: it stays on its file
/// at once. Waiting (the registry's 5 s bound) turns this red: each
/// refresh takes 5 s.
#[test]
fn a_refresh_does_not_wait_for_an_in_place_conversion_of_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    drop(ArchiveMut::open(&path).unwrap());
    let reader = Archive::open(&path).unwrap();
    let before = reader.read_sources().unwrap();

    let v5 = dir.path().join("restore.dendro");
    std::fs::write(&v5, FIXTURE).unwrap();
    std::fs::rename(&v5, &path).unwrap();

    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p, r) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterStep4, &path, move |_: &Path| {
        p.wait();
        r.wait();
    });
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        ArchiveMut::open(&writer_path)
            .map(drop)
            .map_err(|e| e.to_string())
    });
    paused.wait();
    let start = std::time::Instant::now();
    for _ in 0..3 {
        reader.refresh().unwrap();
    }
    let after = reader.read_sources().unwrap();
    let took = start.elapsed();
    resume.wait();
    writer.join().unwrap().unwrap();
    test_hooks::clear(&path);
    // 3 refreshes and a read; a wait would take 5 s each.
    assert!(
        took < std::time::Duration::from_secs(2),
        "refreshes took {took:?}"
    );
    assert_eq!(before.len(), after.len(), "the reader stays on its file");
}

/// A v6 file is at the path when an `Archive::open` (or, with `write`, an
/// `ArchiveMut::open`) sniffs it; a v5 file is renamed over the path
/// before the open opens it, and another thread's `Archive::open`
/// conversion of the path is reading it. The open fails to read the v5
/// file as v6, and must not close a descriptor on it, which would release
/// the conversion's SQLite lock. Returns another process's in-place
/// conversion's outcome while the conversion still reads, the failed
/// open's result, and the conversion's result.
fn open_onto_v5(write: bool) -> (String, Result<(), String>, Result<(), String>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    drop(ArchiveMut::open(&path).unwrap());

    let gate = |point: Point| {
        let paused = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        let (p, r) = (paused.clone(), resume.clone());
        test_hooks::set(point, &path, move |_: &Path| {
            p.wait();
            r.wait();
        });
        (paused, resume)
    };
    let (sniffed, open) = gate(Point::AfterV6Sniff);
    let (converting, finish) = gate(Point::AfterFirstSegment);

    let opener_path = path.clone();
    let opener = std::thread::spawn(move || {
        if write {
            ArchiveMut::open(&opener_path).map(drop)
        } else {
            Archive::open(&opener_path).map(drop)
        }
        .map_err(|e| e.to_string())
    });
    sniffed.wait();
    let v5 = dir.path().join("restore.dendro");
    std::fs::write(&v5, FIXTURE).unwrap();
    std::fs::rename(&v5, &path).unwrap();
    let converter_path = path.clone();
    let converter = std::thread::spawn(move || {
        Archive::open(&converter_path)
            .map(drop)
            .map_err(|e| e.to_string())
    });
    converting.wait();
    open.wait();
    let opened = opener.join().unwrap();
    let got = outcome(convert_open(&path));
    finish.wait();
    let converted = converter.join().unwrap();
    test_hooks::clear(&path);
    (got, opened, converted)
}

#[test]
fn a_reader_open_that_finds_a_v5_file_keeps_its_conversions_lock() {
    let (got, opened, converted) = open_onto_v5(false);
    assert!(got.starts_with("INUSE"), "{got}");
    assert!(opened.is_err(), "the v5 file is not read as v6");
    converted.unwrap();
}

#[test]
fn a_writer_open_that_finds_a_v5_file_keeps_its_conversions_lock() {
    let (got, opened, converted) = open_onto_v5(true);
    assert!(got.starts_with("INUSE"), "{got}");
    assert!(opened.is_err(), "the v5 file is not opened as v6");
    converted.unwrap();
}

#[path = "support/region_files.rs"]
mod region_files;

/// Every test in this file again, on region files: the replication stream
/// does not depend on the layout, and the publisher reads a region file
/// through its synced view (FORMAT-v6-regions §R10, §R8).
#[test]
fn every_test_here_passes_on_region_files() {
    region_files::rerun_on_region_files("every_test_here_passes_on_region_files", &[]);
}
