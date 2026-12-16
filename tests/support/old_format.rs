//! What the tests of v5 files dendro 0.8.3 wrote share: the driver of
//! `tools/old-format-helper` and the rows a v6 handle reads. Included by
//! `#[path]` in each test binary that uses it, so each binary uses a part.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use dendro::archive::{sniff, Archive, Sniff};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

pub const NEEDS: &str = "needs DENDRO_OLD_FORMAT_HELPER (tools/old-format-helper)";

pub fn helper_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("DENDRO_OLD_FORMAT_HELPER").expect(NEEDS))
}

pub fn helper(args: &[&str]) -> String {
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

pub fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `ROW <source> <stream> <ts> <hex payload>` lines, as the helper's `read`
/// prints them.
pub fn helper_rows(path: &Path) -> BTreeSet<String> {
    helper(&["read", p(path)])
        .lines()
        .filter(|l| l.starts_with("ROW "))
        .map(String::from)
        .collect()
}

/// The same lines from a v6 handle: every segment's parquet rows and every
/// live row.
pub fn rows(db: &Archive) -> BTreeSet<String> {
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

pub fn listing(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

pub fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    s.into()
}

/// A helper process holding a `Writer`, driven over stdin.
pub struct Held {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: BufReader<ChildStdout>,
}

impl Held {
    pub fn start(args: &[&str]) -> Held {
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

    pub fn line(&mut self) -> String {
        let mut l = String::new();
        self.stdout.read_line(&mut l).unwrap();
        l.trim_end().to_string()
    }

    /// One tick; its `ACK` lines.
    pub fn tick(&mut self, streams: usize) -> Vec<String> {
        writeln!(self.stdin, "tick").unwrap();
        (0..streams)
            .map(|_| {
                let l = self.line();
                assert!(l.starts_with("ACK "), "{l}");
                l
            })
            .collect()
    }

    pub fn quit(mut self) {
        writeln!(self.stdin, "quit").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

/// A v5 file the helper created, with `ticks` ticks on one source and one
/// stream, sealed every 3, finished when `finish`.
pub fn v5(dir: &Path, name: &str, ticks: u32, finish: bool) -> PathBuf {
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
