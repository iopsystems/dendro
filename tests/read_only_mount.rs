//! Storage audit finding 2, cases (e) and (f) of FORMAT-v6.md §15: a v5
//! archive read through a read-only mount (Gate 1 row F2 in
//! docs/journal/2026-11-18-single-file-log-container.md).
//!
//! On Linux each test makes a read-only bind mount of a directory the
//! helper wrote (`mount --bind`, then `mount -o remount,bind,ro`), so it
//! needs root, or an unprivileged user under
//! `unshare --user --map-root-user --mount`. On macOS case (e) attaches a
//! read-only disk image with `hdiutil`. The v5 files are written by
//! `tools/old-format-helper` (dendro 0.8.3):
//!
//! ```text
//! cargo build --release --manifest-path tools/old-format-helper/Cargo.toml
//! DENDRO_OLD_FORMAT_HELPER=<the binary> \
//!   cargo test --all-features --test read_only_mount -- --include-ignored
//! ```
//!
//! Every test is `#[ignore]`d, so a plain `cargo test` skips them by name.
//! Run without root on Linux, they fail at the mount rather than pass.
#![cfg(all(feature = "test-support", feature = "read-v5", unix))]
// The mounts, the paused reader and the hot journal are Linux's half.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use dendro::archive::test_hooks::{self, Point};
use dendro::archive::Archive;
use dendro::Error;

const NEEDS: &str = "needs DENDRO_OLD_FORMAT_HELPER, and root on Linux for the mounts";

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

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    s.into()
}

/// Every row the helper reads, as `(source, stream, ts)`.
fn helper_rows(path: &Path) -> BTreeSet<String> {
    helper(&["read", p(path)])
        .lines()
        .filter(|l| l.starts_with("ROW "))
        .map(|l| l.splitn(5, ' ').take(4).collect::<Vec<_>>().join(" "))
        .collect()
}

/// The same from a v6 handle: the row count per stream, as
/// `(source, stream, rows)`, which is what this file compares (the payload
/// comparison is `tests/convert.rs`'s).
fn row_counts(db: &Archive) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for s in db.read_sources().unwrap() {
        for stream in db.all_streams(s.id).unwrap() {
            let sealed: u64 = db
                .read_segments(s.id, &stream)
                .unwrap()
                .iter()
                .map(|seg| seg.meta.rows)
                .sum();
            let live = db.live_wal(s.id, &stream).unwrap().len() as u64;
            out.insert(format!("{} {stream} {}", s.id, sealed + live));
        }
    }
    out
}

fn helper_counts(path: &Path) -> BTreeSet<String> {
    let mut per: std::collections::BTreeMap<String, u64> = Default::default();
    for r in helper_rows(path) {
        let f: Vec<&str> = r.split(' ').collect();
        *per.entry(format!("{} {}", f[1], f[2])).or_default() += 1;
    }
    per.into_iter().map(|(k, n)| format!("{k} {n}")).collect()
}

/// A finished v5 archive with four streams and 40 ticks sealed every 10,
/// written by the helper, so `<path>-lock` exists beside it.
fn finished_v5(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    helper(&["create", p(&path), "--streams", "4"]);
    helper(&[
        "write",
        p(&path),
        "--ticks",
        "40",
        "--seal-every",
        "10",
        "--finish",
    ]);
    assert!(sidecar(&path, "-lock").exists(), "0.8.3 leaves a -lock");
    path
}

fn run(cmd: &str, args: &[&str]) {
    let st = Command::new(cmd).args(args).status().expect(cmd);
    assert!(st.success(), "{cmd} {args:?}: {st}");
}

/// A read-only view of `src` at `at`, removed on drop.
struct ReadOnly {
    at: PathBuf,
    #[cfg(target_os = "macos")]
    image: PathBuf,
}

impl ReadOnly {
    #[cfg(target_os = "linux")]
    fn new(src: &Path, at: &Path) -> ReadOnly {
        std::fs::create_dir_all(at).unwrap();
        run("mount", &["--bind", p(src), p(at)]);
        let ro = ReadOnly { at: at.into() };
        run("mount", &["-o", "remount,bind,ro", p(at)]);
        ro
    }

    /// A read-only disk image holding a copy of `src`, attached at `at`.
    #[cfg(target_os = "macos")]
    fn new(src: &Path, at: &Path) -> ReadOnly {
        let image = at.with_extension("dmg");
        run(
            "hdiutil",
            &[
                "create",
                "-quiet",
                "-srcfolder",
                p(src),
                "-format",
                "UDRO",
                "-fs",
                "APFS",
                p(&image),
            ],
        );
        std::fs::create_dir_all(at).unwrap();
        run(
            "hdiutil",
            &[
                "attach",
                "-quiet",
                "-readonly",
                "-nobrowse",
                "-mountpoint",
                p(at),
                p(&image),
            ],
        );
        ReadOnly {
            at: at.into(),
            image,
        }
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        let _ = Command::new("umount").arg(&self.at).status();
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("hdiutil")
                .args(["detach", "-quiet", "-force"])
                .arg(&self.at)
                .status();
            let _ = std::fs::remove_file(&self.image);
        }
    }
}

fn is_sqlite_refusal(e: &Error) -> bool {
    matches!(
        e.sqlite_code(),
        Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
    )
}

/// `convert-open` (an in-place conversion in its own process) of `path`:
/// `CONVERTED`, `OPENED`, `INUSE` or `ERR ...`.
fn convert_open(path: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_convert-open"))
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The helper's `Writer::open` of `path` (its `hold` command), which takes
/// `-lock` exclusively: `READY` when admitted, `INUSE` when 0.8.3 refused it
/// for the lock (its `Error::InUse`), else the error it printed.
fn helper_hold(path: &Path) -> String {
    let mut child: Child = Command::new(helper_bin())
        .args(["083", "hold", p(path)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if line.trim() == "READY" {
        "READY".to_string()
    } else if stderr.contains("is held by another connection") {
        "INUSE".to_string()
    } else {
        stderr
    }
}

/// Opens `read` with `Archive::open` in a thread paused after its first
/// segment, runs `during` while it is paused, then lets it finish and
/// returns its row counts. The conversion cache is cleared first: an
/// earlier open of the same file would otherwise be a cache hit, which
/// copies nothing and never reaches the hook. A reader that does not reach
/// the hook within 60 s fails the test rather than leaving it waiting.
fn while_reading(read: &Path, during: impl FnOnce()) -> BTreeSet<String> {
    dendro::archive::clear_conversion_cache();
    let key = std::fs::canonicalize(read).unwrap();
    let (paused_tx, paused_rx) = mpsc::channel::<()>();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    let paused_tx = Mutex::new(paused_tx);
    let resume_rx = Mutex::new(resume_rx);
    test_hooks::set(Point::AfterFirstSegment, &key, move |_: &Path| {
        let _ = paused_tx.lock().unwrap().send(());
        let _ = resume_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(120));
    });
    let path = read.to_path_buf();
    let reader = std::thread::spawn(move || row_counts(&Archive::open(&path).unwrap()));
    if paused_rx.recv_timeout(Duration::from_secs(60)).is_err() {
        test_hooks::clear(&key);
        let how = if reader.is_finished() {
            match reader.join() {
                Ok(_) => "returned without converting".to_string(),
                Err(_) => "panicked".to_string(),
            }
        } else {
            "is still running after 60 s".to_string()
        };
        panic!("{read:?}: the paused Archive::open never reached its first segment; it {how}");
    }
    let during = std::panic::catch_unwind(std::panic::AssertUnwindSafe(during));
    let _ = resume_tx.send(());
    let got = reader.join();
    test_hooks::clear(&key);
    if let Err(p) = during {
        std::panic::resume_unwind(p);
    }
    got.unwrap()
}

/// Finding 2 (e), Linux: a finished v5 archive (with its `-lock`) seen
/// through a read-only bind mount. `Archive::open` and
/// `rewrite::copy_forward` both open it with `immutable=1`. While an
/// `Archive::open` conversion reads it (paused after its first segment),
/// the helper's `Writer::open` and an in-place conversion in another
/// process, both through the writable path, are refused: the reader holds a
/// shared lock on `-lock`. The same through a symlink in another directory
/// pointing into the mount, beside which no `-lock` exists.
///
/// Red when the shared lock is not taken on this path or is released before
/// the copy has read the source (the writing opens are admitted), or when
/// `-lock` is looked up beside the path as given (the symlink half admits
/// them).
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER, and root on Linux for the mounts"]
fn a_v5_archive_through_a_read_only_bind_mount_is_read_and_held() {
    let dir = tempfile::tempdir().unwrap();
    let w = dir.path().join("w");
    std::fs::create_dir(&w).unwrap();
    let path = finished_v5(&w, "a.dendro");
    let want = helper_counts(&path);
    let before = std::fs::read(&path).unwrap();
    let ro = ReadOnly::new(&w, &dir.path().join("ro"));
    let through = ro.at.join("a.dendro");
    let links = dir.path().join("links");
    std::fs::create_dir(&links).unwrap();
    let link = links.join("a.dendro");
    std::os::unix::fs::symlink(&through, &link).unwrap();
    assert!(!sidecar(&link, "-lock").exists());

    // Both opens read it, with `immutable=1`.
    assert_eq!(row_counts(&Archive::open(&through).unwrap()), want);
    let copy = dir.path().join("copy.dendro");
    dendro::rewrite::copy_forward(&through, &copy).unwrap();
    assert_eq!(row_counts(&Archive::open(&copy).unwrap()), want);

    for read in [&through, &link] {
        let got = while_reading(read, || {
            assert_eq!(
                helper_hold(&path),
                "INUSE",
                "{read:?}: the helper's Writer::open"
            );
            assert_eq!(
                convert_open(&path),
                "INUSE",
                "{read:?}: the in-place conversion"
            );
        });
        assert_eq!(got, want, "{read:?}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), before, "the source changed");
}

/// Finding 2 (e), macOS half: the archive on a read-only disk image opens
/// with `immutable=1` through `Archive::open` and `rewrite::copy_forward`.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER, and root on Linux for the mounts"]
fn a_v5_archive_on_a_read_only_disk_image_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let w = dir.path().join("w");
    std::fs::create_dir(&w).unwrap();
    let path = finished_v5(&w, "a.dendro");
    let want = helper_counts(&path);
    let ro = ReadOnly::new(&w, &dir.path().join("ro"));
    let through = ro.at.join("a.dendro");
    assert_eq!(row_counts(&Archive::open(&through).unwrap()), want);
    let copy = dir.path().join("copy.dendro");
    dendro::rewrite::copy_forward(&through, &copy).unwrap();
    assert_eq!(row_counts(&Archive::open(&copy).unwrap()), want);
}

/// A hot `-journal` beside a rollback-journal copy (`vacuum_into`) of
/// `src`, at `dest`: the pair copied while a transaction that spilled
/// pages into the file is open, which leaves it as a writer killed at that
/// point would (as `a_hot_journal_is_refused_by_a_read_and_rolled_back_by_a_writing_open`
/// in `src/archive/convert/tests.rs` makes it).
fn hot_journal(src: &Path, dest: &Path) {
    let copy = dest.with_extension("vacuumed");
    helper(&["vacuum-into", p(src), p(&copy)]);
    let conn = rusqlite::Connection::open(&copy).unwrap();
    conn.execute_batch("PRAGMA cache_size=1; PRAGMA cache_spill=1; BEGIN IMMEDIATE")
        .unwrap();
    for n in 0..1000 {
        conn.execute("UPDATE segments SET bytes = zeroblob(5000 + ?1)", [n])
            .unwrap();
        let mut cur = 0;
        let mut hi = 0;
        // SAFETY: a live connection handle and two out-pointers.
        unsafe {
            rusqlite::ffi::sqlite3_db_status(
                conn.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_SPILL,
                &mut cur,
                &mut hi,
                0,
            )
        };
        if cur > 0 {
            break;
        }
    }
    std::fs::copy(&copy, dest).unwrap();
    std::fs::copy(sidecar(&copy, "-journal"), sidecar(dest, "-journal")).unwrap();
    drop(conn);
    std::fs::remove_file(&copy).unwrap();
    let journal = std::fs::read(sidecar(dest, "-journal")).unwrap();
    assert_eq!(
        &journal[..8],
        &[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
        "the -journal is hot"
    );
}

/// Finding 2 (f), Linux: on a read-only mount, `Archive::open` and
/// `rewrite::copy_forward` refuse with SQLite's error (`CannotOpen` or
/// `ReadOnly`), never reading through `immutable=1`:
/// - a v5 archive with a `-wal` and no `-shm`, left by the helper's writer
///   killed with SIGKILL, opened directly;
/// - the same through a symlink in another directory, beside which no
///   `-wal` exists;
/// - a `vacuum_into` copy with a hot `-journal`.
///
/// Red when the `-wal` check is dropped (the direct case), when sidecars are
/// checked beside the path as given (the symlink case), or when the
/// `-journal` check is dropped (the journal case).
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs DENDRO_OLD_FORMAT_HELPER, and root on Linux for the mounts"]
fn a_v5_archive_with_a_sidecar_on_a_read_only_mount_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let w = dir.path().join("w");
    std::fs::create_dir(&w).unwrap();

    // A writer killed with commits in its -wal; then its -shm removed.
    let wal = w.join("wal.dendro");
    helper(&["create", p(&wal), "--streams", "4"]);
    helper(&["write", p(&wal), "--ticks", "20", "--seal-every", "10"]);
    let mut held = Command::new(helper_bin())
        .args(["083", "hold", p(&wal)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = held.stdin.take().unwrap();
    let mut out = BufReader::new(held.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "READY");
    use std::io::Write as _;
    for _ in 0..5 {
        writeln!(stdin, "tick").unwrap();
        for _ in 0..4 {
            line.clear();
            out.read_line(&mut line).unwrap();
            assert!(line.starts_with("ACK "), "{line}");
        }
    }
    held.kill().unwrap();
    held.wait().unwrap();
    assert!(
        std::fs::metadata(sidecar(&wal, "-wal")).unwrap().len() > 0,
        "the killed writer left commits in its -wal"
    );
    let _ = std::fs::remove_file(sidecar(&wal, "-shm"));

    let finished = finished_v5(&w, "finished.dendro");
    hot_journal(&finished, &w.join("hot.dendro"));

    let ro = ReadOnly::new(&w, &dir.path().join("ro"));
    let links = dir.path().join("links");
    std::fs::create_dir(&links).unwrap();
    let link = links.join("wal.dendro");
    std::os::unix::fs::symlink(ro.at.join("wal.dendro"), &link).unwrap();
    assert!(!sidecar(&link, "-wal").exists());

    let cases = [
        ("a -wal and no -shm", ro.at.join("wal.dendro")),
        ("the same through a symlink", link),
        ("a hot -journal", ro.at.join("hot.dendro")),
    ];
    for (what, path) in &cases {
        let opened = Archive::open(path).map(drop);
        let copied = dendro::rewrite::copy_forward(path, &dir.path().join("copy.dendro"));
        for (how, r) in [("Archive::open", opened), ("copy_forward", copied)] {
            let e = r.expect_err(&format!("{what}: {how} read it"));
            assert!(is_sqlite_refusal(&e), "{what}: {how}: {e}");
        }
    }
}
