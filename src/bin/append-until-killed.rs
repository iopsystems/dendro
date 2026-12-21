//! Appends to an archive, commits, and then waits to be killed.
//!
//! A test binary, not a tool. An unclean kill cannot be staged in-process:
//! `Writer`'s `Drop` joins the writer, and anything that runs `Drop` is by
//! definition a clean close. So the only honest way to test what a SIGKILL
//! leaves behind is to put the writer in a process and kill that.
//!
//! Usage: `append-until-killed <path> <rows> <seal_after>`. Appends rows at
//! ts `1..=rows`, seals once after `seal_after` (so the archive is killed
//! holding both sealed segments and a live WAL tail), commits everything,
//! prints `ready`, and then sleeps. It never finalizes and never joins.
//!
//! With a fourth argument `<more>`, the process also calls `sniff` on the
//! archive it holds after printing `ready`, waits for a line on stdin, then
//! appends `<more>` further rows (ts `rows+1..=rows+more`), commits, prints
//! `committed`, and sleeps. That is a writer whose process has `sniff`ed its
//! own archive, which on unix drops the writer's POSIX locks.
//!
//! When `<path>` already exists, the rows go to a new source added to it
//! (`Writer::open`, `add_source`) rather than to a new archive.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use dendro::archive::{SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (path, rows, seal_after, more) = match args.as_slice() {
        [p, r, s] => (p, r, s, None),
        [p, r, s, m] => (p, r, s, Some(m.parse::<i64>().expect("more"))),
        _ => {
            eprintln!("usage: append-until-killed <path> <rows> <seal_after> [<more>]");
            std::process::exit(2);
        }
    };
    let rows: i64 = rows.parse().expect("rows");
    let seal_after: i64 = seal_after.parse().expect("seal_after");

    let seed = SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "killed".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    };
    let path = Path::new(path);
    let (archive, mut w) = if path.exists() {
        let mut archive = Writer::open(path, Box::new(Tags)).expect("open");
        let w = archive.add_source(seed).expect("add source");
        (archive, w)
    } else {
        Writer::single(path, Box::new(Tags), seed).expect("create")
    };
    for ts in 1..=rows {
        w.wal(vec![WalRow {
            stream: "s".to_string(),
            ts,
            wall_offset: 0,
            row: vec![1],
        }])
        .expect("append");
        if ts == seal_after {
            w.seal(vec!["s".to_string()]).expect("seal");
        }
    }
    // Committed, not finalized: everything above is durable, and the source's
    // `complete` is still 0 — which is exactly the state a kill should find.
    w.sync().expect("sync");

    println!("ready");
    std::io::stdout().flush().expect("flush");

    if let Some(more) = more {
        dendro::archive::sniff(path).expect("sniff");
        let mut go = String::new();
        std::io::stdin().read_line(&mut go).expect("wait for go");
        for ts in rows + 1..=rows + more {
            w.wal(vec![WalRow {
                stream: "s".to_string(),
                ts,
                wall_offset: 0,
                row: vec![1],
            }])
            .expect("append");
        }
        w.sync().expect("sync");
        println!("committed");
        std::io::stdout().flush().expect("flush");
    }

    // Neither handle is dropped: `Drop` would join the writer and close the
    // connection cleanly, which is the one thing this binary must not do.
    std::mem::forget(w);
    std::mem::forget(archive);
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
