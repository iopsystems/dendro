//! The copy-forward of v5 archives written, held and resumed by dendro
//! 0.8.3 in another process (FORMAT-v6.md §14.3; §15 conversion cases (i),
//! (j), (k), (l), (m), (o), (q), and finding 2's (c) and (g)), and the
//! hard-link re-checks of §14.3, "Hard links".
//!
//! The v5 writer is `tools/old-format-helper`, a crate outside the
//! workspace. Build it and point `DENDRO_OLD_FORMAT_HELPER` at the binary:
//!
//! ```text
//! cargo build --release --manifest-path tools/old-format-helper/Cargo.toml
//! DENDRO_OLD_FORMAT_HELPER=target/release/old-format-helper \
//!   cargo test --features test-support --test convert -- --include-ignored
//! ```
//!
//! Every test that runs the helper is `#[ignore]`d, so a plain `cargo
//! test` without it skips them by name rather than passing them silently.
//! The tests on `tests/fixtures/v5-dendro-0.8.3.dendro` alone always run.
#![cfg(all(feature = "test-support", feature = "read-v5", unix))]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use dendro::archive::test_hooks::{self, Point};
use dendro::archive::{sniff, Archive, ArchiveMut, Sniff};
use dendro::Error;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

const NEEDS: &str = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)";

fn helper_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("DENDRO_OLD_FORMAT_HELPER").expect(NEEDS))
}

fn helper(args: &[&str]) -> String {
    let out = Command::new(helper_bin())
        .arg("083")
        .args(args)
        .output()
        .expect("spawn the helper");
    assert!(
        out.status.success(),
        "helper {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `ROW <source> <stream> <ts> <hex payload>` lines, as the helper's `read`
/// prints them.
fn helper_rows(path: &Path) -> BTreeSet<String> {
    helper(&["read", p(path)])
        .lines()
        .filter(|l| l.starts_with("ROW "))
        .map(String::from)
        .collect()
}

/// The same lines from a v6 handle: every segment's parquet rows and every
/// live row.
fn rows(db: &Archive) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for s in db.read_sources().unwrap() {
        for stream in db.all_streams(s.id).unwrap() {
            for seg in db.read_segments(s.id, &stream).unwrap() {
                let reader =
                    ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(seg.bytes))
                        .unwrap()
                        .build()
                        .unwrap();
                for batch in reader {
                    let batch = batch.unwrap();
                    let ts = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .unwrap();
                    let pl = batch
                        .column(1)
                        .as_any()
                        .downcast_ref::<arrow::array::BinaryArray>()
                        .unwrap();
                    for i in 0..batch.num_rows() {
                        out.insert(format!(
                            "ROW {} {stream} {} {}",
                            s.id,
                            ts.value(i),
                            hex(pl.value(i))
                        ));
                    }
                }
            }
            for r in db.live_wal(s.id, &stream).unwrap() {
                out.insert(format!("ROW {} {stream} {} {}", s.id, r.ts, hex(&r.row)));
            }
        }
    }
    out
}

fn listing(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    s.into()
}

/// A helper process holding a `Writer`, driven over stdin.
struct Held {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Held {
    fn start(args: &[&str]) -> Held {
        let mut child = Command::new(helper_bin())
            .arg("083")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut h = Held {
            child,
            stdin,
            stdout,
        };
        assert_eq!(h.line(), "READY");
        h
    }

    fn line(&mut self) -> String {
        let mut l = String::new();
        self.stdout.read_line(&mut l).unwrap();
        l.trim_end().to_string()
    }

    /// One tick; its `ACK` lines.
    fn tick(&mut self, streams: usize) -> Vec<String> {
        writeln!(self.stdin, "tick").unwrap();
        (0..streams)
            .map(|_| {
                let l = self.line();
                assert!(l.starts_with("ACK "), "{l}");
                l
            })
            .collect()
    }

    fn quit(mut self) {
        writeln!(self.stdin, "quit").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

/// A v5 file the helper created, with `ticks` ticks on one source and one
/// stream, sealed every 3, finished when `finish`.
fn v5(dir: &Path, name: &str, ticks: u32, finish: bool) -> PathBuf {
    let path = dir.join(name);
    helper(&["create", p(&path)]);
    let t = ticks.to_string();
    let mut args = vec!["write", p(&path), "--ticks", &t, "--seal-every", "3"];
    if finish {
        args.push("--finish");
    }
    helper(&args);
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
    path
}

/// §15 (i): `Archive::open` of a finished v5 file with no sidecar, of one
/// whose `-wal` holds commits, and of an unfinished one returns the rows
/// the 0.8.3 helper reads, adds no byte to the file, leaves the directory
/// as it was apart from `-wal` and `-shm`, and leaves nothing in the
/// temporary directory.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn archive_open_reads_what_the_helper_reads_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let finished = v5(dir.path(), "finished.dendro", 7, true);
    let unfinished = v5(dir.path(), "unfinished.dendro", 7, false);
    // Commits left in the `-wal`: a held writer killed after its ticks,
    // before its 10 s checkpoint.
    let walled = v5(dir.path(), "walled.dendro", 7, true);
    let mut held = Held::start(&["hold", p(&walled)]);
    held.tick(1);
    held.tick(1);
    held.child.kill().unwrap();
    held.child.wait().unwrap();
    assert!(std::fs::metadata(sidecar(&walled, "-wal")).unwrap().len() > 0);

    for path in [&finished, &walled, &unfinished] {
        let want = helper_rows(path);
        assert!(!want.is_empty());
        let before = std::fs::read(path).unwrap();
        let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
        let listed = listing(dir.path());
        let tmp = tempfile::tempdir().unwrap();
        let db = Archive::open_converting_in(path, tmp.path()).unwrap();
        assert_eq!(db.converted_from(), Some(5));
        assert_eq!(rows(&db), want, "{}", path.display());
        drop(db);
        assert_eq!(std::fs::read(path).unwrap(), before, "{}", path.display());
        assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), mtime);
        let added: BTreeSet<String> = listing(dir.path()).difference(&listed).cloned().collect();
        let name = path.file_name().unwrap().to_string_lossy();
        let allowed: BTreeSet<String> = [format!("{name}-wal"), format!("{name}-shm")].into();
        assert!(added.is_subset(&allowed), "{added:?}");
        assert!(listed.is_subset(&listing(dir.path())));
        assert_eq!(listing(tmp.path()).len(), 0, "the copy is still named");
        assert_eq!(helper_rows(path), want);
    }
}

fn convert_open(path: &Path, pause: Option<&Path>) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_convert-open"));
    c.arg(path);
    if let Some(g) = pause {
        c.arg("--pause-after-sniff").arg(g);
    }
    c.stdout(Stdio::piped()).spawn().unwrap()
}

fn outcome(c: Child) -> String {
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// §15 (j): two processes open one v5 file for writing. The second,
/// paused after its first sniff until the first has converted and dropped
/// its handle, opens the v6 file, and nothing is left beside it. Then 100
/// unpaused races: exactly one converts each time.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn two_writing_opens_convert_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = v5(dir.path(), "a.dendro", 4, true);
    let gate = dir.path().join("gate");
    let second = convert_open(&path, Some(&gate));
    let reached = sidecar(&gate, ".reached");
    while !reached.exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(outcome(convert_open(&path, None)), "CONVERTED");
    std::fs::write(&gate, b"").unwrap();
    assert_eq!(outcome(second), "OPENED");
    std::fs::remove_file(&gate).unwrap();
    std::fs::remove_file(&reached).unwrap();
    assert_eq!(
        listing(dir.path()),
        BTreeSet::from(["a.dendro".to_string()])
    );

    let template = v5(dir.path(), "t.dendro", 4, true);
    for i in 0..100 {
        let path = dir.path().join(format!("race-{i}.dendro"));
        std::fs::copy(&template, &path).unwrap();
        let a = convert_open(&path, None);
        let b = convert_open(&path, None);
        let mut got = [outcome(a), outcome(b)];
        got.sort();
        assert!(
            got == ["CONVERTED", "INUSE"] || got == ["CONVERTED", "OPENED"],
            "run {i}: {got:?}"
        );
        assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 6 });
    }
}

/// §15 (l): a 0.8.3 `Writer::open` started while an in-place conversion is
/// paused after step 4 waits on SQLite's lock, then meets the 1005 stamp
/// and fails, and the v6 file holds none of its rows.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn an_older_writer_waiting_on_the_conversion_meets_the_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let path = v5(dir.path(), "a.dendro", 4, false);
    let want = helper_rows(&path);
    let helper_path = path.clone();
    let child = Arc::new(std::sync::Mutex::new(None));
    let slot = child.clone();
    test_hooks::set(Point::AfterStep4, &path, move |_: &Path| {
        let c = Command::new(helper_bin())
            .args(["083", "writer-first", p(&helper_path), "--ticks", "3"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        *slot.lock().unwrap() = Some(c);
        // Long enough for the helper to open the file and wait on its
        // lock, well inside its 5 s busy timeout.
        std::thread::sleep(Duration::from_millis(1500));
    });
    let db = ArchiveMut::open(&path).unwrap();
    drop(db);
    test_hooks::clear(&path);
    let out = child
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .wait_with_output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "the helper's writer opened: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("1005") || stderr.to_lowercase().contains("schema"),
        "{stderr}"
    );
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.converted_from(), None);
    assert_eq!(rows(&db), want);
}

/// §15 (m): the conversion cache.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn the_conversion_cache_converts_an_unchanged_file_once() {
    let dir = tempfile::tempdir().unwrap();
    for (name, finish) in [("finished.dendro", true), ("unfinished.dendro", false)] {
        let path = v5(dir.path(), name, 5, finish);
        let a = Archive::open(&path).unwrap();
        let b = Archive::open(&path).unwrap();
        assert_eq!(test_hooks::conversions(&path), 1, "{name}");
        assert_eq!(rows(&a), rows(&b));
    }

    // Live: a 0.8.3 writer holds the file, with no source beating, and its
    // 10 s checkpoint has run.
    let path = v5(dir.path(), "live.dendro", 5, false);
    let mut held = Held::start(&["resume", p(&path), "--source", "1"]);
    held.tick(1);
    std::thread::sleep(Duration::from_secs(11));
    assert!(sidecar(&path, "-wal").exists());
    let a = Archive::open(&path).unwrap();
    let b = Archive::open(&path).unwrap();
    assert_eq!(test_hooks::conversions(&path), 1);
    assert_eq!(rows(&a), rows(&b));
    // One more tick, into the `-wal` only.
    let ack = held.tick(1).remove(0);
    let ts = ack.split(' ').nth(3).unwrap().to_string();
    let c = Archive::open(&path).unwrap();
    assert_eq!(test_hooks::conversions(&path), 2);
    assert!(
        rows(&c).iter().any(|r| r.split(' ').nth(3) == Some(&ts)),
        "{ack}"
    );
    held.quit();

    // Five distinct files evict the first.
    let files: Vec<PathBuf> = (0..5)
        .map(|i| v5(dir.path(), &format!("e{i}.dendro"), 2, true))
        .collect();
    for f in &files {
        drop(Archive::open(f).unwrap());
    }
    drop(Archive::open(&files[0]).unwrap());
    assert_eq!(test_hooks::conversions(&files[0]), 2);
    drop(Archive::open(&files[4]).unwrap());
    assert_eq!(test_hooks::conversions(&files[4]), 1);
}

/// §15 (o): while an in-place conversion is paused after step 4, `sniff`
/// and `Archive::open` in another thread wait, and a SQLite open of the
/// file in another process is refused, because nothing in this process
/// closed a descriptor on the file and released the conversion's locks.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn openers_in_the_process_wait_for_an_in_place_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let path = v5(dir.path(), "a.dendro", 4, true);
    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p1, r1) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterStep4, &path, move |_: &Path| {
        p1.wait();
        r1.wait();
    });
    let conv_path = path.clone();
    let conversion = std::thread::spawn(move || ArchiveMut::open(&conv_path).map(drop));
    paused.wait();
    let open_path = path.clone();
    let openers = std::thread::spawn(move || {
        let s = sniff(&open_path);
        let o = Archive::open(&open_path).map(drop);
        (s, o)
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!openers.is_finished(), "an opener did not wait");
    // 0.8.3's read open, in another process: refused while the
    // conversion's lock stands.
    let out = Command::new(helper_bin())
        .args(["083", "read", p(&path)])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "another process read the file under conversion"
    );
    resume.wait();
    conversion.join().unwrap().unwrap();
    test_hooks::clear(&path);
    let (s, o) = openers.join().unwrap();
    for r in [s.map(drop), o] {
        assert!(matches!(r, Ok(()) | Err(Error::InUse { .. })), "{r:?}");
    }
}

/// Finding 2 (c): `ArchiveMut::open` of a v5 file whose `-lock` a 0.8.3
/// writer holds is refused with `InUse` before any SQLite open, and the
/// file and the directory are unchanged.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn a_writing_open_of_a_file_an_older_writer_holds_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = v5(dir.path(), "a.dendro", 4, true);
    let held = Held::start(&["hold", p(&path)]);
    let before = std::fs::read(&path).unwrap();
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let listed = listing(dir.path());
    assert!(matches!(ArchiveMut::open(&path), Err(Error::InUse { .. })));
    // Refused at `-lock`, before any SQLite open.
    assert_eq!(test_hooks::sqlite_opens(&path), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    assert_eq!(listing(dir.path()), listed);
    held.quit();
}

/// Finding 2 (g): `Archive::open` of a v5 file a 0.8.3 writer holds and
/// appends to succeeds, as of one commit: every row it returns was
/// acknowledged, and they are a prefix of what the writer committed.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn archive_open_of_a_held_file_reads_one_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = v5(dir.path(), "a.dendro", 4, false);
    let first = helper_rows(&path);
    let mut held = Held::start(&["hold", p(&path)]);
    let mut acked: Vec<i64> = Vec::new();
    for round in 0..5 {
        for _ in 0..3 {
            let a = held.tick(1).remove(0);
            acked.push(a.split(' ').nth(3).unwrap().parse().unwrap());
        }
        let db = Archive::open(&path).unwrap();
        let got = rows(&db);
        assert!(first.is_subset(&got), "round {round}");
        let mut new: Vec<i64> = got
            .difference(&first)
            .map(|r| r.split(' ').nth(3).unwrap().parse().unwrap())
            .collect();
        new.sort();
        assert_eq!(new, acked[..new.len()].to_vec(), "round {round}");
        assert_eq!(
            new.len(),
            acked.len(),
            "round {round}: every acked tick was committed"
        );
    }
    held.quit();
}

/// Gate 1 row C3 (docs/journal/2026-11-18-single-file-log-container.md):
/// a 0.7.1 `Writer` on a rollback-journal file holds no
/// SQLite lock between commits, so an in-place conversion admits it. A
/// tick it sends while the conversion is paused after step 5 waits out its
/// busy timeouts and is dropped; after the rename its next commit fails
/// (`SQLITE_READONLY_DBMOVED`); its commit count never advances; and the
/// v6 file holds exactly the ticks committed before step 4.
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn an_older_writer_on_a_rollback_journal_file_writes_nothing_during_the_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let wal = v5(dir.path(), "wal.dendro", 4, false);
    let path = dir.path().join("journal.dendro");
    let out = Command::new(helper_bin())
        .args(["071", "vacuum-into", p(&wal), p(&path)])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut child = Command::new(helper_bin())
        .args(["071", "hold", p(&path)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut held = Held {
        stdin: child.stdin.take().unwrap(),
        stdout: BufReader::new(child.stdout.take().unwrap()),
        child,
    };
    assert_eq!(held.line(), "READY");
    held.tick(1);
    held.tick(1);
    writeln!(held.stdin, "commits").unwrap();
    let before = held.line();
    let want = helper_rows(&path);

    let held = Arc::new(std::sync::Mutex::new(held));
    let h = held.clone();
    test_hooks::set(Point::AfterStep5, &path, move |_: &Path| {
        writeln!(h.lock().unwrap().stdin, "tick").unwrap();
        // Four 5 s busy waits and 310 ms of backoff, plus a tick interval.
        std::thread::sleep(Duration::from_secs(25));
    });
    let mut converted = None;
    for _ in 0..5 {
        match ArchiveMut::open(&path) {
            Ok(db) => {
                converted = Some(db);
                break;
            }
            // Step 4 can meet a helper commit (1 s against its 5 s).
            Err(Error::InUse { .. }) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => panic!("{e}"),
        }
    }
    drop(converted.expect("the conversion ran"));
    test_hooks::clear(&path);
    let mut held = Arc::try_unwrap(held).ok().unwrap().into_inner().unwrap();
    let during = held.line();
    assert!(
        during.starts_with("ERR "),
        "the tick during the pause: {during}"
    );
    writeln!(held.stdin, "tick").unwrap();
    let after = held.line();
    assert!(
        after.starts_with("ERR "),
        "the tick after the rename: {after}"
    );
    writeln!(held.stdin, "commits").unwrap();
    // Measured on macOS: the count reads 0 here, below `before`. It does
    // not advance; that it resets is 0.7.1's writer replacing its
    // connection after the failed commits. The rows below are the check
    // that nothing it sent reached the v6 file.
    let count = |l: &str| -> u64 { l.strip_prefix("COMMITS ").unwrap().parse().unwrap() };
    let now = held.line();
    assert!(
        count(&now) <= count(&before),
        "the 0.7.1 writer's commit count advanced: {before} -> {now}"
    );
    writeln!(held.stdin, "quit").unwrap();
    let _ = held.child.wait();
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.converted_from(), None);
    assert_eq!(rows(&db), want);
}

const FIXTURE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

/// §15 (q): an `Archive::open` conversion paused after its first segment
/// holds its SQLite read connection's lock on the source. Meanwhile this
/// process's `sniff`, a second `Archive::open` (which reads the file's head
/// for the conversion-cache key and then waits for the first) and an
/// `ArchiveMut::open` (whose step 1 opens the file read-write, and which is
/// refused with `InUse` at the in-process registry) each open a descriptor
/// on the file. None of them closes it while the reader reads, so another
/// process's in-place conversion is refused with `InUse` at step 4.
/// Closing any of the three descriptors at once, or not counting the
/// paused conversion as a reader, turns this red: the other process
/// converts the file under the reader.
#[test]
fn a_reader_conversion_keeps_its_lock_while_other_threads_sniff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p1, r1) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterFirstSegment, &path, move |_: &Path| {
        p1.wait();
        r1.wait();
    });
    let reader_path = path.clone();
    let reader = std::thread::spawn(move || {
        let db = Archive::open(&reader_path).unwrap();
        rows(&db)
    });
    paused.wait();

    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
    let second_path = path.clone();
    let second = std::thread::spawn(move || rows(&Archive::open(&second_path).unwrap()));
    assert!(matches!(ArchiveMut::open(&path), Err(Error::InUse { .. })));
    assert!(!second.is_finished(), "the second reader did not wait");

    assert_eq!(outcome(convert_open(&path, None)), "INUSE");
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });

    resume.wait();
    let first = reader.join().unwrap();
    assert!(!first.is_empty());
    assert_eq!(second.join().unwrap(), first);
    test_hooks::clear(&path);
    assert_eq!(std::fs::read(&path).unwrap(), FIXTURE);
}

/// §15 (q): a reader conversion that starts while a `sniff` in another
/// thread has the file open, with no reader yet, waits for that sniff to
/// close its descriptor before its SQLite open. So the close releases no
/// lock of the reader's, and another process's in-place conversion is
/// refused with `InUse` while the reader is paused after its first
/// segment. Letting the reader start without waiting for the sniff turns
/// this red: the sniff's close drops the reader's lock and the other
/// process converts the file under it.
#[test]
fn a_reader_conversion_waits_for_a_sniff_that_will_close_its_descriptor() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();

    let opened = Arc::new(Barrier::new(2));
    let close = Arc::new(Barrier::new(2));
    let armed = Arc::new(AtomicBool::new(true));
    let (o1, c1) = (opened.clone(), close.clone());
    test_hooks::set(Point::TransientDescriptor, &path, move |_: &Path| {
        if armed.swap(false, Ordering::SeqCst) {
            o1.wait();
            c1.wait();
        }
    });
    let sniff_path = path.clone();
    let sniffer = std::thread::spawn(move || sniff(&sniff_path).unwrap());
    opened.wait();

    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p1, r1) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterFirstSegment, &path, move |_: &Path| {
        p1.wait();
        r1.wait();
    });
    let reader_path = path.clone();
    let reader = std::thread::spawn(move || rows(&Archive::open(&reader_path).unwrap()));
    // Without the wait, the reader opens its SQLite connection and pauses
    // after its first segment in this time.
    std::thread::sleep(Duration::from_millis(300));
    close.wait();
    assert_eq!(sniffer.join().unwrap(), Sniff::Stamped { version: 5 });
    paused.wait();

    assert_eq!(outcome(convert_open(&path, None)), "INUSE");

    resume.wait();
    assert!(!reader.join().unwrap().is_empty());
    test_hooks::clear(&path);
    assert_eq!(std::fs::read(&path).unwrap(), FIXTURE);
}

/// §15 (q) for `rewrite::copy_forward`: its read, paused after its first
/// segment, holds its SQLite connection's lock on the source while this
/// process's `sniff` and `ArchiveMut::open` open descriptors on it, so
/// another process's in-place conversion is refused with `InUse`, and the
/// source is unchanged. Not counting the copy's read as a reader turns
/// this red.
#[test]
fn a_copy_forward_keeps_its_lock_while_other_threads_sniff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let dest = dir.path().join("b.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p1, r1) = (paused.clone(), resume.clone());
    test_hooks::set(Point::AfterFirstSegment, &path, move |_: &Path| {
        p1.wait();
        r1.wait();
    });
    let (src, to) = (path.clone(), dest.clone());
    let copy = std::thread::spawn(move || dendro::rewrite::copy_forward(&src, &to));
    paused.wait();

    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
    assert!(matches!(ArchiveMut::open(&path), Err(Error::InUse { .. })));
    assert_eq!(outcome(convert_open(&path, None)), "INUSE");

    resume.wait();
    copy.join().unwrap().unwrap();
    test_hooks::clear(&path);
    assert_eq!(std::fs::read(&path).unwrap(), FIXTURE);
    assert_eq!(sniff(&dest).unwrap(), Sniff::Stamped { version: 6 });
    assert_eq!(
        rows(&Archive::open(&dest).unwrap()),
        rows(&Archive::open_bytes(FIXTURE.to_vec()).unwrap())
    );
}

/// FORMAT-v6.md §14.3, "Hard links": a name linked to the file after step 1's
/// check, while the conversion is paused after step 4 or after step 5, is
/// refused with `HardLinked` before step 6's stamp; a link made after step
/// 4 is refused before the copy starts. Both names then hold the
/// unchanged v5 file, and no copy is left beside it. Removing the re-check
/// before step 6 turns the step-5 half red: the conversion stamps the file
/// and renames the copy over one name, and the other keeps the stamped v5
/// file. Removing the re-check after step 4 turns the step-4 half red: the
/// copy is made before the refusal.
#[test]
fn a_link_made_during_an_in_place_conversion_is_refused_before_the_stamp() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for point in [Point::AfterStep4, Point::AfterStep5] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dendro");
        let other = dir.path().join("b.dendro");
        std::fs::write(&path, FIXTURE).unwrap();
        let (from, to) = (path.clone(), other.clone());
        test_hooks::set(point, &path, move |_: &Path| {
            std::fs::hard_link(&from, &to).unwrap();
        });
        let copied = Arc::new(AtomicBool::new(false));
        let c = copied.clone();
        test_hooks::set(Point::AfterFirstSegment, &path, move |_: &Path| {
            c.store(true, Ordering::SeqCst);
        });
        let r = ArchiveMut::open(&path).map(drop);
        test_hooks::clear(&path);
        assert!(
            matches!(r, Err(Error::HardLinked { links: 2, .. })),
            "{point:?}: {r:?}"
        );
        assert_eq!(
            copied.load(Ordering::SeqCst),
            point == Point::AfterStep5,
            "{point:?}: whether the copy started"
        );
        for name in [&path, &other] {
            assert_eq!(std::fs::read(name).unwrap(), FIXTURE, "{point:?}");
        }
        let left: Vec<String> = listing(dir.path())
            .into_iter()
            .filter(|n| n.contains("dendro-convert"))
            .collect();
        assert!(left.is_empty(), "{point:?}: {left:?}");
    }
}

/// `ArchiveMut::open`, retried while it is refused with `InUse`. The
/// conversion before it closed every descriptor holding the v6 file's
/// flock, but a child process that another test thread is spawning at that
/// moment holds a copy of the descriptor until its exec closes it, and the
/// lock with it. On macOS, with four threads spawning `/usr/bin/true`, an
/// open-lock-close loop on one file met a held lock 618 times in 20000.
fn open_mut_retrying(path: &Path) -> ArchiveMut {
    for _ in 0..100 {
        match ArchiveMut::open(path) {
            Err(Error::InUse { .. }) => std::thread::sleep(Duration::from_millis(20)),
            r => return r.unwrap(),
        }
    }
    panic!("{} stayed in use for 2 s", path.display());
}

/// §15 (k), through the fault hook: an in-place conversion of the fixture
/// with each of its writes, syncs, truncates, renames and directory syncs
/// failed in turn, once as a crash (that call and every later one fail,
/// and the copy is not removed, as after a kill) and once as a single
/// failure. After each, the path holds the v5 file (stamped or not) or
/// the v6 copy, an `Archive::open` of it returns the fixture's rows, and
/// the next `ArchiveMut::open` succeeds and leaves only the archive in the
/// directory. SQLite's own writes in step 6 (the stamp and its
/// checkpoint) do not pass through the hook; they need the Gate 1 fault
/// shim, which this test does not run. Renaming the copy over the path
/// before copying into it turns this red, with the link re-check after
/// step 5 removed (it otherwise refuses the replaced path in the
/// fault-free run): a crash partway through the copy leaves a path that
/// holds neither archive. (Writing the copy over the source itself,
/// without a temporary file, corrupts the source with no fault at all.)
/// Skipping
/// step 3's removal of stale copies turns it red too: a crashed
/// conversion's copy stays in the directory.
#[test]
fn an_in_place_conversion_interrupted_at_any_call_loses_nothing() {
    use dendro::archive::Faults;
    let want = rows(&Archive::open_bytes(FIXTURE.to_vec()).unwrap());
    assert!(!want.is_empty());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    let dry = Faults::new();
    drop(ArchiveMut::open_with_faults(&path, &dry).unwrap());
    let calls = dry.calls();
    assert!(calls > 3, "{calls} calls");

    for crash in [true, false] {
        for n in 1..=calls {
            let case = format!("{} at call {n}", if crash { "crash" } else { "failure" });
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.dendro");
            std::fs::write(&path, FIXTURE).unwrap();
            let faults = Faults::new();
            if crash {
                faults.crash_in(n, None);
            } else {
                faults.fail_in(n);
            }
            let r = ArchiveMut::open_with_faults(&path, &faults).map(drop);
            assert!(faults.fired(), "{case}: never reached");
            let sniffed = sniff(&path).unwrap();
            assert!(
                matches!(sniffed, Sniff::Stamped { version: 5 | 6 }),
                "{case}: {sniffed:?} ({r:?})"
            );
            assert_eq!(rows(&Archive::open(&path).unwrap()), want, "{case}");
            dendro::archive::clear_conversion_cache();
            drop(open_mut_retrying(&path));
            assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 6 });
            assert_eq!(
                listing(dir.path()),
                BTreeSet::from(["a.dendro".to_string()]),
                "{case}"
            );
            assert_eq!(rows(&Archive::open(&path).unwrap()), want, "{case}");
        }
    }
}

/// The `ArchiveMut` session after an in-place conversion appends nothing,
/// so it writes nothing at close (FORMAT-v6.md §4.4) and leaves the
/// conversion's `Index` in place: the converted file has no hole (its
/// allocated size is at least its apparent size less one block). The same
/// holds for `copy_forward`. A copy of this file stays under the index
/// cadence of §4.3, so the test does not reach a part-way `Index`.
#[cfg(unix)]
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)"]
fn a_conversion_leaves_no_hole() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let src = v5(dir.path(), "big.dendro", 13_000, true);
    let no_hole = |path: &Path| {
        let m = std::fs::metadata(path).unwrap();
        let (apparent, allocated) = (m.len(), m.blocks() * 512);
        assert!(
            allocated + m.blksize() >= apparent,
            "{}: apparent {apparent}, allocated {allocated}",
            path.display()
        );
    };
    let copied = dir.path().join("copied.dendro");
    dendro::rewrite::copy_forward(&src, &copied).unwrap();
    no_hole(&copied);
    drop(ArchiveMut::open(&src).unwrap());
    assert_eq!(sniff(&src).unwrap(), Sniff::Stamped { version: 6 });
    no_hole(&src);
}

/// The `origin` the third source of [`repeated_uuid`] carries in the v5 file.
const OWN_ORIGIN: &str = "0e0e0e0e-1111-4222-8333-444444444444";

/// The fixture with two more `sources` rows under source 1's uuid, as an
/// archive written by dendro 0.7 or earlier can hold: source 2 with no
/// `origin`, source 3 with an `origin` of its own. The `UNIQUE` index
/// `sources_by_uuid` is dropped, as a file created before it has none.
/// Each added source gets source 1's streams, segments, clock observations
/// and bounds, and live rows 100 × id later than source 1's. Returns the
/// file, the repeated uuid, and the rows every source holds.
fn repeated_uuid(dir: &Path) -> (PathBuf, String, BTreeSet<String>) {
    let path = dir.join("repeated.dendro");
    std::fs::write(&path, FIXTURE).unwrap();
    let mut want = BTreeSet::new();
    let uuid = {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch("DROP INDEX sources_by_uuid").unwrap();
        for (id, origin) in [(2, None), (3, Some(OWN_ORIGIN))] {
            c.execute(
                "INSERT INTO sources(id, labels, metadata, complete, clock_anchor_wall_ns,
                     uuid, heartbeat, heartbeat_interval_ns, origin)
                 SELECT ?1, json_object('source', 'src' || ?1), metadata, complete,
                     clock_anchor_wall_ns, uuid, heartbeat, heartbeat_interval_ns, ?2
                 FROM sources WHERE id = 1",
                rusqlite::params![id, origin],
            )
            .unwrap();
            for sql in [
                "INSERT INTO segments SELECT ?1, stream, seq, rows, first_ts, last_ts, bytes
                 FROM segments WHERE source_id = 1",
                "INSERT INTO segment_indexes SELECT ?1, stream, seq, bytes
                 FROM segment_indexes WHERE source_id = 1",
                "INSERT INTO wal SELECT ?1, stream, ts + 100 * ?1, wall_offset, row
                 FROM wal WHERE source_id = 1",
                "INSERT INTO clock_offsets SELECT ?1, ts, offset_ns
                 FROM clock_offsets WHERE source_id = 1",
                "INSERT INTO bounds SELECT ?1, kind, name, ts FROM bounds WHERE source_id = 1",
            ] {
                c.execute(sql, [id]).unwrap();
            }
        }
        let uuid: String = c
            .query_row("SELECT uuid FROM sources WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM sources WHERE uuid = ?1",
                [&uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3);
        // Live rows, which `rows` prints alongside the segments' rows.
        let mut q = c
            .prepare("SELECT source_id, stream, ts, row FROM wal ORDER BY 1, 2, 3")
            .unwrap();
        let live = q
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        assert_eq!(live.iter().filter(|r| r.0 == 2).count(), 2, "{live:?}");
        for (id, stream, ts, row) in live {
            want.insert(format!("ROW {id} {stream} {ts} {}", hex(&row)));
        }
        uuid
    };
    // The segments' rows, read from a conversion of the unchanged fixture,
    // repeated for each source.
    let plain = dir.join("plain.dendro");
    std::fs::write(&plain, FIXTURE).unwrap();
    let live_ts: BTreeSet<String> = want
        .iter()
        .filter(|l| l.starts_with("ROW 1 "))
        .cloned()
        .collect();
    for line in rows(&Archive::open(&plain).unwrap()) {
        if live_ts.contains(&line) {
            continue;
        }
        let rest = line.strip_prefix("ROW 1 ").unwrap();
        for id in 1..=3 {
            want.insert(format!("ROW {id} {rest}"));
        }
    }
    (path, uuid, want)
}

/// A copy of [`repeated_uuid`]'s file: source 1 keeps the uuid; sources 2
/// and 3 each have a fresh one, source 2 with the repeated uuid as its
/// `origin` and source 3 with the origin it had; every row of each reads
/// back under its own id; and `verify` finds nothing.
fn check_repeated_uuid(db: &Archive, uuid: &str, want: &BTreeSet<String>) {
    let sources = db.read_sources().unwrap();
    let got: Vec<_> = sources
        .iter()
        .map(|s| (s.id, s.meta.labels["source"].clone(), s.origin.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, "src0".to_string(), None),
            (2, "src2".to_string(), Some(uuid.to_string())),
            (3, "src3".to_string(), Some(OWN_ORIGIN.to_string())),
        ]
    );
    assert_eq!(sources[0].uuid.as_deref(), Some(uuid));
    let fresh: BTreeSet<&str> = sources[1..]
        .iter()
        .map(|s| s.uuid.as_deref().unwrap())
        .collect();
    assert_eq!(fresh.len(), 2);
    assert!(!fresh.contains(uuid));
    assert_eq!(&rows(db), want);
    let report = db.verify(dendro::archive::Depth::Full).unwrap();
    assert_eq!(report.problems, vec![], "{report:?}");
    assert_eq!(report.sources, 3);
}

/// `Archive::open` of a v5 file whose `sources` repeat a uuid, which dendro
/// 0.7 and earlier could write, converts it with the later rows under
/// fresh uuids, where 0.9.0-alpha.1 and alpha.2 refused it with "a source
/// with uuid … is already in the archive".
#[test]
fn archive_open_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids() {
    let dir = tempfile::tempdir().unwrap();
    let (path, uuid, want) = repeated_uuid(dir.path());
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.converted_from(), Some(5));
    check_repeated_uuid(&db, &uuid, &want);
}

/// [`archive_open_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids`]
/// for the in-place conversion.
#[test]
fn archive_mut_open_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids() {
    let dir = tempfile::tempdir().unwrap();
    let (path, uuid, want) = repeated_uuid(dir.path());
    drop(ArchiveMut::open(&path).unwrap());
    assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 6 });
    check_repeated_uuid(&Archive::open(&path).unwrap(), &uuid, &want);
}

/// [`archive_open_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids`]
/// for `rewrite::copy_forward`.
#[test]
fn copy_forward_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids() {
    let dir = tempfile::tempdir().unwrap();
    let (path, uuid, want) = repeated_uuid(dir.path());
    let dest = dir.path().join("copied.dendro");
    dendro::rewrite::copy_forward(&path, &dest).unwrap();
    check_repeated_uuid(&Archive::open(&dest).unwrap(), &uuid, &want);
}

/// [`archive_open_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids`]
/// for `Archive::open_bytes`.
#[test]
fn open_bytes_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids() {
    let dir = tempfile::tempdir().unwrap();
    let (path, uuid, want) = repeated_uuid(dir.path());
    let db = Archive::open_bytes(std::fs::read(&path).unwrap()).unwrap();
    check_repeated_uuid(&db, &uuid, &want);
}
