//! Each test drives the built binary, as a v6 build's tests will.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const VERSIONS: [&str; 2] = ["083", "071"];

fn helper(v: &str, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_old-format-helper"))
        .arg(v)
        .args(args)
        .output()
        .expect("spawn");
    assert!(
        out.status.success(),
        "{v} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// `ACK <source> <stream> <ts>` as the `ROW` line `read` prints for it.
fn ack_to_row(ack: &str) -> String {
    let f: Vec<&str> = ack.split(' ').collect();
    assert_eq!(f[0], "ACK", "{ack}");
    let payload = format!("{}:{}:{}", f[1], f[2], f[3]);
    format!("ROW {} {} {} {}", f[1], f[2], f[3], hex(&payload))
}

fn lines(s: &str, prefix: &str) -> Vec<String> {
    s.lines()
        .filter(|l| l.starts_with(prefix))
        .map(String::from)
        .collect()
}

fn rows(v: &str, path: &Path) -> BTreeSet<String> {
    let all = lines(&helper(v, &["read", path.to_str().unwrap()]), "ROW");
    let set: BTreeSet<String> = all.iter().cloned().collect();
    assert_eq!(all.len(), set.len(), "read returned a duplicate row");
    set
}

fn acks_as_rows(acks: &[String]) -> BTreeSet<String> {
    acks.iter().map(|a| ack_to_row(a)).collect()
}

struct Held {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl Held {
    fn start(v: &str, args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_old-format-helper"))
            .arg(v)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut l = String::new();
        stdout.read_line(&mut l).unwrap();
        assert_eq!(l.trim(), "READY");
        Self {
            child,
            stdin,
            stdout,
        }
    }

    /// Send `tick` and read the `per_tick` `ACK` lines it prints.
    fn tick(&mut self, per_tick: usize) -> Vec<String> {
        writeln!(self.stdin, "tick").unwrap();
        (0..per_tick)
            .map(|_| {
                let mut l = String::new();
                self.stdout.read_line(&mut l).unwrap();
                let l = l.trim().to_string();
                assert!(l.starts_with("ACK "), "{l}");
                l
            })
            .collect()
    }

    fn line(&mut self, send: &str) -> String {
        writeln!(self.stdin, "{send}").unwrap();
        let mut l = String::new();
        self.stdout.read_line(&mut l).unwrap();
        l.trim().to_string()
    }

    fn quit(mut self) {
        writeln!(self.stdin, "quit").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

#[test]
fn write_seal_finish_then_read_returns_the_acknowledged_ticks() {
    for v in VERSIONS {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.dendro");
        let p = p.to_str().unwrap();
        helper(v, &["create", p, "--sources", "2", "--streams", "2"]);
        let out = helper(
            v,
            &[
                "write",
                p,
                "--ticks",
                "100",
                "--seal-every",
                "25",
                "--finish",
            ],
        );
        let acks = lines(&out, "ACK");
        assert_eq!(acks.len(), 100 * 2 * 2, "{v}");
        assert_eq!(rows(v, Path::new(p)), acks_as_rows(&acks), "{v}");
    }
}

#[test]
fn hold_three_ticks_then_quit_leaves_exactly_those_three() {
    for v in VERSIONS {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.dendro");
        let p = p.to_str().unwrap();
        helper(v, &["create", p]);
        let mut h = Held::start(v, &["hold", p]);
        let mut acks = Vec::new();
        for _ in 0..3 {
            acks.extend(h.tick(1));
        }
        assert_eq!(h.line("commits"), "COMMITS 3", "{v}: one commit per tick");
        h.quit();
        assert_eq!(acks.len(), 3);
        assert_eq!(rows(v, Path::new(p)), acks_as_rows(&acks), "{v}");
    }
}

#[test]
fn resume_continues_a_source_after_a_hold() {
    for v in VERSIONS {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.dendro");
        let p = p.to_str().unwrap();
        let created = helper(v, &["create", p, "--sources", "2"]);
        assert_eq!(lines(&created, "SOURCE").len(), 2);
        let mut acks = Vec::new();
        let mut h = Held::start(v, &["hold", p]);
        acks.extend(h.tick(2));
        h.quit();
        let mut h = Held::start(v, &["resume", p, "--source", "2", "--beat"]);
        acks.extend(h.tick(1));
        h.quit();
        let mut h = Held::start(v, &["resume", p, "--source", "2"]);
        acks.extend(h.tick(1));
        h.quit();
        assert_eq!(acks.len(), 4);
        assert_eq!(rows(v, Path::new(p)), acks_as_rows(&acks), "{v}");
    }
}

#[test]
fn a_held_archive_reads_while_held() {
    for v in VERSIONS {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.dendro");
        let ps = p.to_str().unwrap();
        helper(v, &["create", ps]);
        let mut h = Held::start(v, &["hold", ps]);
        let acks = h.tick(1);
        assert_eq!(rows(v, &p), acks_as_rows(&acks), "{v}");
        h.quit();
    }
}

#[test]
fn vacuum_into_copy_reads_the_same() {
    for v in VERSIONS {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.dendro");
        let c = dir.path().join("copy.dendro");
        let (ps, cs) = (p.to_str().unwrap(), c.to_str().unwrap());
        helper(v, &["create", ps, "--streams", "2"]);
        helper(v, &["write", ps, "--ticks", "60", "--seal-every", "25"]);
        helper(v, &["vacuum-into", ps, cs]);
        let original = rows(v, &p);
        assert_eq!(original.len(), 120);
        assert_eq!(rows(v, &c), original, "{v}");
    }
}

fn journal_mode(path: &Path) -> String {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    c.query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn the_071_vacuum_copy_is_a_rollback_journal_file() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.dendro");
    let c = dir.path().join("copy.dendro");
    let (ps, cs) = (p.to_str().unwrap(), c.to_str().unwrap());
    helper("071", &["create", ps]);
    helper("071", &["write", ps, "--ticks", "10"]);
    helper("071", &["vacuum-into", ps, cs]);
    assert_rollback_journal(&c, "after vacuum-into");
    // A 0.7.1 writer on the copy leaves it in rollback-journal mode.
    let mut h = Held::start("071", &["hold", cs]);
    let acks = h.tick(1);
    h.quit();
    assert_rollback_journal(&c, "after a 071 hold");
    assert!(!dir.path().join("copy.dendro-wal").exists());
    assert!(rows("071", &c).is_superset(&acks_as_rows(&acks)));
}

fn assert_rollback_journal(c: &Path, when: &str) {
    assert_eq!(journal_mode(c), "delete", "{when}");
    // The file header's write and read versions are 1 for a rollback-journal
    // file and 2 for WAL.
    let head = std::fs::read(c).unwrap();
    assert_eq!((head[18], head[19]), (1, 1), "{when}");
}

/// The value of a `COMMITS <n>` line.
fn commits(h: &mut Held) -> u64 {
    let l = h.line("commits");
    l.strip_prefix("COMMITS ")
        .unwrap_or_else(|| panic!("{l}"))
        .parse()
        .unwrap()
}

/// 0.8.3 beats every 5 s for each source with a live `SourceWriter`. Without
/// `--beat` the helper keeps none, so an idle hold or resume commits nothing;
/// with `--beat` the same wait commits at least one beat. 0.7.1 beats a
/// resumed source until the writer stops, whether or not the handle is kept.
#[test]
fn an_idle_hold_commits_a_heartbeat_only_when_a_source_beats() {
    let wait = std::time::Duration::from_millis(6500);
    let cases: [(&str, &str, bool, bool); 5] = [
        ("083", "hold", false, false),
        ("083", "hold", true, true),
        ("083", "resume", false, false),
        ("071", "hold", false, false),
        ("071", "resume", false, true),
    ];
    for (v, cmd, beat, expect_beat) in cases {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.dendro");
        let p = p.to_str().unwrap();
        helper(v, &["create", p]);
        let mut args = vec![cmd, p];
        if cmd == "resume" {
            args.extend(["--source", "1"]);
        }
        if beat {
            args.push("--beat");
        }
        let mut h = Held::start(v, &args);
        let before = commits(&mut h);
        std::thread::sleep(wait);
        let after = commits(&mut h);
        h.quit();
        if expect_beat {
            assert!(after > before, "{v} {args:?}: {before} -> {after}");
        } else {
            assert_eq!(after, before, "{v} {args:?}: {before} -> {after}");
        }
    }
}

/// 0.7.1 admits a second writer on one file. When the second one's tick
/// collides with a timestamp the first wrote, it reports `ERR`, and its next
/// tick takes the timestamp after the newest in the file.
#[test]
fn a_071_tick_after_a_timestamp_collision_moves_past_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.dendro");
    let p = p.to_str().unwrap();
    helper("071", &["create", p]);
    let mut a = Held::start("071", &["hold", p]);
    let mut b = Held::start("071", &["hold", p]);
    let mut acks = a.tick(1);
    assert_eq!(acks, ["ACK 1 s0 1"]);
    let err = b.line("tick");
    assert!(err.starts_with("ERR tick 1 not committed"), "{err}");
    let next = b.tick(1);
    assert_eq!(next, ["ACK 1 s0 2"]);
    acks.extend(next);
    a.quit();
    b.quit();
    assert_eq!(rows("071", Path::new(p)), acks_as_rows(&acks));
}

/// `writer-first` opens the writer without reading the file first, and
/// its ticks read back.
#[test]
fn writer_first_appends_ticks_that_read_back() {
    for v in VERSIONS {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dendro");
        let p = path.to_str().unwrap();
        helper(v, &["create", p, "--sources", "2", "--streams", "2"]);
        let out = helper(
            v,
            &["writer-first", p, "--sources", "2", "--streams", "2", "--ticks", "3"],
        );
        assert!(out.starts_with("OPENED\n"), "{v}: {out}");
        let acks = lines(&out, "ACK");
        assert_eq!(acks.len(), 12, "{v}: {out}");
        assert_eq!(rows(v, &path), acks_as_rows(&acks), "{v}");
    }
}
