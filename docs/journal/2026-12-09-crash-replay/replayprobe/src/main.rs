//! Crash replay probe: the workloads that run on a filesystem recorded by
//! dm-log-writes, and the check that runs at each replay point.
//!
//! Subcommands:
//!   workload <name> <path>     run one workload on the archive at <path>
//!   fingerprint <path>         one line naming every segment and live row
//!   check <workload> <path> <marks file> [<reference fingerprint file>]
//!                              open, verify, read and recover the archive
//!                              left at one replay point; prints one CHECK line
//!   entries <log>              list the dm-log-writes log's entries
//!   replay <workload> <log> <replay dev> <cow dev> <mnt> <fs> <out dir> [<ref>]
//!                              replay to each chosen point and check it
//!
//! Workloads: control, append, evict, rebase, kill-a, kill-b (the two
//! processes of `kill`), convert. Each writes its marks with `dmsetup message <dev> 0 mark
//! <name>`, where <dev> is `$REPLAY_DM`, after the call the mark names has
//! returned, and prints `M <name>` on stdout (the side channel, which the
//! caller writes to a file that is not on the recorded device).
//! dm-log-writes logs plain writes in completion order, each when the first
//! flush sent after it completes; a FUA write when it completes; a mark
//! when it is sent. So every write that a flush covered before a call
//! returned is logged before that call's mark. A plain write that no flush
//! has covered yet is logged after any mark sent before the next flush.
//!
//! Marks: `N` (the archive and its source exist), `A<ts>` (`sync` returned
//! `Ok` after tick <ts> was queued; the `control` workload writes it early),
//! `e<cutoff>` (`evict_before(<cutoff>)` is about to be called),
//! `E<cutoff>` (it and a `sync` returned), `F` (`finalize` returned), `J` (`join` returned),
//! `K` (the `kill` workload's first process is dead, written by run.sh),
//! `O` (`Writer::open` returned in the second), `C` (the conversion's
//! `ArchiveMut::open` and drop returned).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use dendro::archive::{Archive, ArchiveMut, Depth, RebaseWhileWriting, Sniff, SourceMeta, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};

const STREAMS: usize = 4;
const ROW_BYTES: usize = 1925;
/// Ticks the `kill` workload's first process queues without a `sync` before
/// it kills itself.
const KILL_UNSYNCED: i64 = 5;

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn env_i64(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

/// Insert mark `m` in the dm-log-writes log, and print it on the side
/// channel. Without `$REPLAY_DM` (a dry run), only prints it.
fn mark(m: &str) {
    if let Ok(dev) = std::env::var("REPLAY_DM") {
        let st = Command::new("dmsetup")
            .args(["message", &dev, "0", "mark", m])
            .status()
            .expect("run dmsetup");
        if !st.success() {
            say(&format!("X mark {m} failed: {st}"));
            std::process::exit(4);
        }
    }
    say(&format!("M {m}"));
}

// ---------------------------------------------------------------- rows

/// Rows laid end to end: ts (i64 LE), length (u32 LE), bytes.
struct Rows;

impl SegmentEncoder for Rows {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(rows.len() * (ROW_BYTES + 12));
        for r in rows {
            bytes.extend_from_slice(&r.ts.to_le_bytes());
            bytes.extend_from_slice(&(r.row.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&r.row);
        }
        Ok(Some(Segment {
            bytes,
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn decode(bytes: &[u8]) -> Result<Vec<(i64, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if at + 12 > bytes.len() {
            return Err(format!("truncated row header at {at}"));
        }
        let ts = i64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let len = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap()) as usize;
        at += 12;
        if at + len > bytes.len() {
            return Err(format!("truncated row at {at}"));
        }
        out.push((ts, bytes[at..at + len].to_vec()));
        at += len;
    }
    Ok(out)
}

fn stream_name(k: usize) -> String {
    format!("s{k}")
}

fn row_bytes(k: usize, ts: i64) -> Vec<u8> {
    let mut v = vec![0u8; ROW_BYTES];
    v[..8].copy_from_slice(&ts.to_le_bytes());
    v[8] = k as u8;
    for (i, b) in v.iter_mut().enumerate().skip(9) {
        *b = ((ts as usize).wrapping_mul(31) ^ i.wrapping_mul(7) ^ k.wrapping_mul(131)) as u8;
    }
    v
}

fn tick(ts: i64) -> Vec<WalRow> {
    (0..STREAMS)
        .map(|k| WalRow {
            stream: stream_name(k),
            ts,
            wall_offset: 0,
            row: row_bytes(k, ts),
        })
        .collect()
}

fn seed() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "crash".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    }
}

fn all_streams() -> Vec<String> {
    (0..STREAMS).map(stream_name).collect()
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

/// The file at `path` by inode and birth time: a change is a rebase (a new
/// file renamed onto the path). The inode alone is not enough, since a
/// filesystem can give a new file the inode a deleted one had.
fn file_id(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(path) {
        Ok(m) => {
            let born = m
                .created()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or("none".to_string(), |d| d.as_nanos().to_string());
            format!("ino={} born={born}", m.ino())
        }
        Err(e) => format!("error={e}"),
    }
}

// ---------------------------------------------------------------- workloads

/// Queue tick `ts`, `sync`, and mark `A<ts>` if the sync returned `Ok`.
fn commit(w: &mut SourceWriter, ts: i64) {
    if let Err(e) = w.wal(tick(ts)) {
        say(&format!("X {ts} wal {e}"));
        return;
    }
    match w.sync() {
        Ok(()) => mark(&format!("A{ts}")),
        Err(e) => say(&format!("X {ts} sync {e}")),
    }
}

/// The positive control's tick: mark `A<ts>`, write and fsync 4 KiB to
/// another file in the same directory, then queue the tick and `sync`. The
/// mark claims the tick before it is even handed to the writer, and the
/// side file's write and flush put entries between the mark and the tick's
/// own write, so the check must fail at those points. (Marking after `wal`
/// is not enough: the writer thread commits a tick as soon as it receives
/// it, and its write and flush can reach the log before `dmsetup` does.)
fn commit_early(w: &mut SourceWriter, ts: i64, dir: &Path) {
    mark(&format!("A{ts}"));
    let side = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("control-side"))?;
        f.write_all(&[ts as u8; 4096])?;
        f.sync_all()
    })();
    if let Err(e) = side {
        say(&format!("X {ts} side file {e}"));
    }
    if let Err(e) = w.wal(tick(ts)) {
        say(&format!("X {ts} wal {e}"));
        return;
    }
    if let Err(e) = w.sync() {
        say(&format!("X {ts} sync {e}"));
    }
}

/// `evict_before(cutoff)` and a `sync`, marked `e<cutoff>` before the call
/// (rows below the cutoff may be gone from here on) and `E<cutoff>` after
/// it returns.
fn evict(w: &mut SourceWriter, cutoff: i64) {
    mark(&format!("e{cutoff}"));
    match w.evict_before(cutoff).and_then(|e| w.sync().map(|()| e)) {
        Ok(e) => {
            say(&format!("EVICTED cutoff={cutoff} segments={}", e.segments));
            mark(&format!("E{cutoff}"));
        }
        Err(e) => say(&format!("X evict {e}")),
    }
}

fn seal(w: &mut SourceWriter) {
    if let Err(e) = w.seal(all_streams()) {
        say(&format!("X seal {e}"));
    }
}

fn create(path: &Path) -> (Writer, SourceWriter) {
    let mut archive = Writer::create(path, Box::new(Rows)).expect("create");
    let w = archive.add_source(seed()).expect("add_source");
    mark("N");
    (archive, w)
}

fn finish(mut archive: Writer, w: SourceWriter, last: i64) {
    match w.finalize((last, 0)) {
        Ok(()) => mark("F"),
        Err(e) => say(&format!("X finalize {e}")),
    }
    match archive.join() {
        Ok(()) => mark("J"),
        Err(e) => say(&format!("X join {e}")),
    }
}

fn workload(name: &str, path: &Path) {
    let ticks = env_i64("CR_TICKS", 200);
    match name {
        // 1. Ticks with a sync after each, then a finalize and a join.
        "append" => {
            let (archive, mut w) = create(path);
            for ts in 1..=ticks {
                commit(&mut w, ts);
            }
            finish(archive, w, ticks);
        }
        // The positive control: `append` with each tick's mark written
        // before it is durable (`commit_early`).
        "control" => {
            let (archive, mut w) = create(path);
            let dir = path.parent().expect("a directory");
            for ts in 1..=ticks {
                commit_early(&mut w, ts, dir);
            }
            finish(archive, w, ticks);
        }
        // 2. Seals every 40 ticks; every 100 ticks an eviction of all but
        // the newest 50, so the writer writes `Index` records and punches.
        "evict" => {
            let (archive, mut w) = create(path);
            for ts in 1..=ticks {
                commit(&mut w, ts);
                if ts % 40 == 0 {
                    seal(&mut w);
                }
                if ts % 100 == 0 {
                    evict(&mut w, ts - 50);
                }
            }
            finish(archive, w, ticks);
        }
        // 3. Phase 1: `evict` (cutoff `ts - 30`) with the rebase while
        // writing's thresholds lowered so it runs on a small file. Phase 2:
        // the default thresholds back (so no rebase while writing runs),
        // 100 more ticks sealed every 20, and an eviction of all but the
        // last 10, so the punched bytes pass a quarter of the file and the
        // close rebases (FORMAT-v6 §10.6). `FILE` lines on the side channel
        // name the file at the path; a change is a rename onto it.
        "rebase" => {
            let (mut archive, mut w) = create(path);
            let limits = RebaseWhileWriting {
                min_apparent: 1 << 20,
                live_factor: 2,
                max_live: 1 << 30,
                min_unpunched: 1 << 20,
                budget: Duration::from_secs(5),
                retry_after: Duration::from_millis(200),
                max_retry_after: Duration::from_secs(1),
            };
            archive
                .set_rebase_while_writing(limits)
                .expect("set_rebase_while_writing");
            say(&format!("FILE start {}", file_id(path)));
            for ts in 1..=ticks {
                commit(&mut w, ts);
                if ts % 40 == 0 {
                    seal(&mut w);
                }
                if ts % 100 == 0 {
                    evict(&mut w, ts - 30);
                    // Give the writer's retry timer a chance to fire.
                    std::thread::sleep(Duration::from_millis(500));
                    let _ = w.sync();
                    say(&format!("FILE ts={ts} {}", file_id(path)));
                }
            }
            archive
                .set_rebase_while_writing(RebaseWhileWriting::default())
                .expect("set_rebase_while_writing");
            let last = ticks + 100;
            for ts in ticks + 1..=last {
                commit(&mut w, ts);
                if ts % 20 == 0 {
                    seal(&mut w);
                }
            }
            evict(&mut w, last - 10);
            say(&format!("FILE before-close {}", file_id(path)));
            finish(archive, w, last);
            say(&format!("FILE after-close {}", file_id(path)));
        }
        // 4a. Ticks with a sync after each, then KILL_UNSYNCED ticks queued
        // without one, a pause for the writer to write them, and SIGKILL.
        "kill-a" => {
            let (archive, mut w) = create(path);
            for ts in 1..=ticks {
                commit(&mut w, ts);
            }
            for ts in ticks + 1..=ticks + KILL_UNSYNCED {
                if let Err(e) = w.wal(tick(ts)) {
                    say(&format!("X {ts} wal {e}"));
                }
                say(&format!("Q {ts}"));
            }
            std::thread::sleep(Duration::from_millis(env_i64("CR_KILL_DELAY_MS", 20) as u64));
            say("KILLING");
            std::mem::forget(w);
            std::mem::forget(archive);
            // SAFETY: sends SIGKILL to this process.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            }
            unreachable!();
        }
        // 4b. Reopen the killed archive (the open truncates a torn tail and
        // syncs an unsynced last record), resume the source, append ticks
        // after the last one it holds, and close.
        "kill-b" => {
            let id = Archive::open(path)
                .and_then(|db| db.read_sources())
                .expect("read sources")
                .into_iter()
                .find(|s| s.meta.labels.get("source").map(String::as_str) == Some("crash"))
                .expect("the source")
                .id;
            let mut archive = Writer::open(path, Box::new(Rows)).expect("Writer::open");
            mark("O");
            let (mut w, last) = archive.resume_source(id, now_ns()).expect("resume_source");
            let first = last.unwrap_or(0) + 1;
            say(&format!("RESUMED last={last:?}"));
            for ts in first..first + ticks {
                commit(&mut w, ts);
            }
            finish(archive, w, first + ticks - 1);
        }
        // 5. An in-place conversion of the v5 file at `path`.
        "convert" => {
            say(&format!("FORMAT before {}", version_of(path)));
            match ArchiveMut::open(path).map(drop) {
                Ok(()) => mark("C"),
                Err(e) => say(&format!("X convert {e}")),
            }
            say(&format!("FORMAT after {}", version_of(path)));
        }
        other => {
            eprintln!("unknown workload {other}");
            std::process::exit(2);
        }
    }
    say("DONE");
}

fn version_of(path: &Path) -> String {
    match dendro::archive::sniff(path) {
        Ok(Sniff::Stamped { version }) => format!("v{version}"),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("sniff-error:{e}"),
    }
}

// ---------------------------------------------------------------- reading

#[derive(Default)]
struct Rows2 {
    /// Timestamps per stream, in the order the reads returned them.
    rows: BTreeMap<String, Vec<i64>>,
    bad_content: usize,
    errors: Vec<String>,
    complete: Option<bool>,
}

fn variant(e: &dendro::Error) -> String {
    let d = format!("{e:?}");
    d.split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("")
        .to_string()
}

/// Every row of the source labelled `crash`: segments, then live rows.
fn collect(db: &Archive) -> Rows2 {
    let mut out = Rows2::default();
    let sources = match read::catalog(db) {
        Ok(s) => s,
        Err(e) => {
            out.errors.push(format!("catalog: {}: {e}", variant(&e)));
            return out;
        }
    };
    for src in sources {
        if src.labels.get("source").map(String::as_str) != Some("crash") {
            continue;
        }
        out.complete = Some(src.complete);
        for st in &src.streams {
            let k: usize = st.name.trim_start_matches('s').parse().unwrap_or(99);
            let mut got = Vec::new();
            match db.read_segments(src.id, &st.name) {
                Ok(segs) => {
                    for seg in segs {
                        match decode(&seg.bytes) {
                            Ok(rows) => {
                                if rows.len() as u64 != seg.meta.rows {
                                    out.errors
                                        .push(format!("{} seg {} row count", st.name, seg.seq));
                                }
                                for (ts, b) in rows {
                                    if b != row_bytes(k, ts) {
                                        out.bad_content += 1;
                                    }
                                    got.push(ts);
                                }
                            }
                            Err(e) => out.errors.push(format!("{} seg {}: {e}", st.name, seg.seq)),
                        }
                    }
                }
                Err(e) => out
                    .errors
                    .push(format!("segments {}: {}: {e}", st.name, variant(&e))),
            }
            match db.live_wal(src.id, &st.name) {
                Ok(rows) => {
                    for r in rows {
                        if r.row != row_bytes(k, r.ts) {
                            out.bad_content += 1;
                        }
                        got.push(r.ts);
                    }
                }
                Err(e) => out
                    .errors
                    .push(format!("live {}: {}: {e}", st.name, variant(&e))),
            }
            out.rows.insert(st.name.clone(), got);
        }
    }
    out
}

/// One line naming every source, segment and live row by content, for the
/// conversion check: the same rows before and after must give the same line.
fn fingerprint(db: &Archive) -> Result<String, String> {
    let sources = read::catalog(db).map_err(|e| format!("catalog: {e}"))?;
    let mut h = 0xcbf29ce484222325u64;
    let (mut segs, mut live, mut rows) = (0u64, 0u64, 0u64);
    let mut keyed: Vec<_> = sources
        .iter()
        .map(|s| (format!("{:?}", s.labels), s))
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    for (labels, src) in keyed {
        fnv(&mut h, labels.as_bytes());
        let mut names: Vec<&str> = src.streams.iter().map(|s| s.name.as_str()).collect();
        names.sort();
        for name in names {
            fnv(&mut h, name.as_bytes());
            for seg in db
                .read_segments(src.id, name)
                .map_err(|e| format!("segments {name}: {e}"))?
            {
                segs += 1;
                rows += seg.meta.rows;
                fnv(&mut h, &seg.meta.rows.to_le_bytes());
                fnv(&mut h, &seg.bytes);
            }
            for r in db
                .live_wal(src.id, name)
                .map_err(|e| format!("live {name}: {e}"))?
            {
                live += 1;
                fnv(&mut h, &r.ts.to_le_bytes());
                fnv(&mut h, &r.row);
            }
        }
    }
    Ok(format!(
        "sources={} segments={segs} segment_rows={rows} live_rows={live} hash={h:016x}",
        sources.len()
    ))
}

fn verify(db: &Archive, depth: Depth) -> String {
    match db.verify(depth) {
        Ok(r) if r.problems.is_empty() => "ok".to_string(),
        Ok(r) => format!("{} problem(s): {:?}", r.problems.len(), r.problems.first()),
        Err(e) => format!("verify error: {e}"),
    }
}

// ---------------------------------------------------------------- check

struct Marks {
    created: bool,
    acked: BTreeSet<i64>,
    /// The highest cutoff of an eviction that had returned.
    floor: i64,
    /// The highest cutoff of an eviction that had been called. Rows below
    /// it may be gone, so acknowledged ticks below it are not required.
    pending_floor: i64,
    finalized: bool,
    converted: bool,
}

fn read_marks(file: &Path) -> Marks {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let mut m = Marks {
        created: false,
        acked: BTreeSet::new(),
        floor: 0,
        pending_floor: 0,
        finalized: false,
        converted: false,
    };
    for line in text.lines() {
        let line = line.trim();
        if line == "N" {
            m.created = true;
        } else if line == "F" || line == "J" {
            m.finalized = true;
        } else if line == "C" {
            m.converted = true;
        } else if let Some(ts) = line.strip_prefix('A').and_then(|v| v.parse().ok()) {
            m.acked.insert(ts);
        } else if let Some(c) = line.strip_prefix('E').and_then(|v| v.parse::<i64>().ok()) {
            m.floor = m.floor.max(c);
        } else if let Some(c) = line.strip_prefix('e').and_then(|v| v.parse::<i64>().ok()) {
            m.pending_floor = m.pending_floor.max(c);
        }
    }
    m
}

/// The rows read at one stage, judged against the marks. Returns the
/// problems found.
fn judge(
    stage: &str,
    r: &Rows2,
    m: &Marks,
    ahead_limit: i64,
    problems: &mut Vec<String>,
) -> (usize, i64) {
    let mut missing = 0usize;
    let mut present_max = 0i64;
    if !r.errors.is_empty() {
        problems.push(format!("{stage}: read errors {:?}", r.errors));
    }
    if r.bad_content > 0 {
        problems.push(format!("{stage}: {} rows with wrong bytes", r.bad_content));
    }
    if m.created && r.rows.len() != STREAMS && !m.acked.is_empty() {
        problems.push(format!(
            "{stage}: {} streams, expected {STREAMS}",
            r.rows.len()
        ));
    }
    let mut first_set: Option<BTreeSet<i64>> = None;
    for (name, ts) in &r.rows {
        if ts.windows(2).any(|w| w[0] >= w[1]) {
            problems.push(format!("{stage}: {name} out of order or duplicated"));
        }
        let set: BTreeSet<i64> = ts.iter().copied().collect();
        for a in &m.acked {
            if *a >= m.pending_floor && !set.contains(a) {
                missing += 1;
            }
        }
        if let (Some(lo), Some(hi)) = (set.first(), set.last()) {
            if (hi - lo + 1) as usize != set.len() {
                problems.push(format!("{stage}: {name} has holes between {lo} and {hi}"));
            }
            present_max = present_max.max(*hi);
        }
        match &first_set {
            None => first_set = Some(set),
            Some(f) if *f != set => problems.push(format!("{stage}: streams disagree ({name})")),
            _ => {}
        }
    }
    if missing > 0 {
        problems.push(format!("{stage}: {missing} acknowledged rows missing"));
    }
    let acked_max = m.acked.last().copied().unwrap_or(0);
    if present_max > acked_max + ahead_limit {
        problems.push(format!(
            "{stage}: holds ts {present_max}, more than {ahead_limit} past the last acknowledged {acked_max}"
        ));
    }
    if m.finalized && r.complete != Some(true) {
        problems.push(format!(
            "{stage}: finalize returned but complete={:?}",
            r.complete
        ));
    }
    (missing, present_max)
}

fn check(workload: &str, path: &Path, marks: &Path, reference: Option<&Path>) {
    let m = read_marks(marks);
    let mut problems = Vec::new();
    let mut notes = Vec::new();
    if path.symlink_metadata().is_err() {
        let ok = !m.created && !m.converted && workload != "convert" && workload != "kill-b";
        say(&format!(
            "CHECK ok={ok} state=absent acked={} leftovers={:?}",
            m.acked.len(),
            leftovers(path)
        ));
        return;
    }
    let before = version_of(path);
    let ahead_limit = if workload.starts_with("kill") {
        1 + KILL_UNSYNCED
    } else {
        1
    };
    let reference = reference.map(|p| {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .trim()
            .to_string()
    });
    // 1. A read-only open, before anything recovers the file.
    let mut ro_max = 0;
    let ro_verify = match Archive::open(path) {
        Ok(db) => {
            let v = verify(&db, Depth::Quick);
            if v != "ok" {
                problems.push(format!("ro verify: {v}"));
            }
            if workload == "convert" {
                match fingerprint(&db) {
                    Ok(fp) if Some(&fp) == reference.as_ref() => {}
                    Ok(fp) => problems.push(format!("ro fingerprint {fp} != reference")),
                    Err(e) => problems.push(format!("ro fingerprint: {e}")),
                }
            } else {
                let r = collect(&db);
                ro_max = judge("ro", &r, &m, ahead_limit, &mut problems).1;
            }
            v
        }
        Err(e) => {
            problems.push(format!("ro open: {}: {e}", variant(&e)));
            format!("open error: {e}")
        }
    };
    // 2. The recovery open and close.
    let recover = match ArchiveMut::open(path) {
        Ok(db) => {
            drop(db);
            "ok".to_string()
        }
        Err(e) => {
            problems.push(format!("ArchiveMut::open: {}: {e}", variant(&e)));
            format!("error: {}: {e}", variant(&e))
        }
    };
    // 3. The rows again, with the full check.
    let after = version_of(path);
    let mut rw_max = 0;
    match Archive::open(path) {
        Ok(db) => {
            let v = verify(&db, Depth::Full);
            if v != "ok" {
                problems.push(format!("verify after recovery: {v}"));
            }
            if workload == "convert" {
                match fingerprint(&db) {
                    Ok(fp) if Some(&fp) == reference.as_ref() => {}
                    Ok(fp) => {
                        problems.push(format!("fingerprint after recovery {fp} != reference"))
                    }
                    Err(e) => problems.push(format!("fingerprint after recovery: {e}")),
                }
                if m.converted && before != "v6" {
                    problems.push(format!("conversion returned but the file was {before}"));
                }
            } else {
                let r = collect(&db);
                rw_max = judge("after-recovery", &r, &m, ahead_limit, &mut problems).1;
                if rw_max < ro_max {
                    problems.push(format!(
                        "recovery lost rows: ro max {ro_max}, after {rw_max}"
                    ));
                }
            }
        }
        Err(e) => problems.push(format!("open after recovery: {}: {e}", variant(&e))),
    }
    if after != "v6" {
        problems.push(format!("after recovery the file is {after}"));
    }
    let left = leftovers(path);
    if !left.is_empty() {
        notes.push(format!("beside the archive: {left:?}"));
    }
    say(&format!(
        "CHECK ok={} state=present format_before={before} format_after={after} acked={} acked_max={} floor={} pending_floor={} \
         present_max_ro={ro_max} present_max_after={rw_max} ro_verify=[{ro_verify}] recover=[{recover}] \
         problems={problems:?} notes={notes:?}",
        problems.is_empty(),
        m.acked.len(),
        m.acked.last().copied().unwrap_or(0),
        m.floor,
        m.pending_floor,
    ));
}

/// Files beside the archive whose names start with its name.
fn leftovers(path: &Path) -> Vec<String> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return vec![];
    };
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n != name && n.starts_with(name))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

// ---------------------------------------------------------------- the log

const LOG_FLUSH: u64 = 1;
const LOG_FUA: u64 = 2;
const LOG_DISCARD: u64 = 4;
const LOG_MARK: u64 = 8;

struct Entry {
    flags: u64,
    mark: Option<String>,
}

/// The entries of a dm-log-writes log (xfstests src/log-writes/log-writes.h:
/// a super block in sector 0, then per entry one header sector, followed by
/// the data sectors unless the entry is a discard).
fn read_log(path: &Path) -> Vec<Entry> {
    let mut f = std::fs::File::open(path).expect("open log");
    let mut sup = [0u8; 28];
    f.read_exact(&mut sup).expect("read super");
    let magic = u64::from_le_bytes(sup[0..8].try_into().unwrap());
    assert_eq!(magic, 0x6a736677736872, "not a dm-log-writes log");
    let n = u64::from_le_bytes(sup[16..24].try_into().unwrap());
    let ss = u32::from_le_bytes(sup[24..28].try_into().unwrap()) as u64;
    let mut pos = ss;
    let mut out = Vec::with_capacity(n as usize);
    let mut sector = vec![0u8; ss as usize];
    for _ in 0..n {
        f.seek(SeekFrom::Start(pos)).expect("seek");
        f.read_exact(&mut sector).expect("read entry");
        let nr = u64::from_le_bytes(sector[8..16].try_into().unwrap());
        let flags = u64::from_le_bytes(sector[16..24].try_into().unwrap());
        let len = u64::from_le_bytes(sector[24..32].try_into().unwrap()) as usize;
        let mark = (flags & LOG_MARK != 0).then(|| {
            String::from_utf8_lossy(&sector[32..32 + len.min(ss as usize - 32)])
                .trim_end_matches('\0')
                .to_string()
        });
        pos += ss;
        if flags & LOG_DISCARD == 0 {
            pos += nr * ss;
        }
        out.push(Entry { flags, mark });
    }
    out
}

fn entries(log: &Path) {
    let e = read_log(log);
    let count = |f: u64| e.iter().filter(|x| x.flags & f != 0).count();
    say(&format!(
        "LOG entries={} flush={} fua={} discard={} marks={}",
        e.len(),
        count(LOG_FLUSH),
        count(LOG_FUA),
        count(LOG_DISCARD),
        count(LOG_MARK)
    ));
}

/// A small deterministic generator for the sample, so a rerun picks the
/// same points.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn run(cmd: &mut Command) -> (bool, String) {
    match cmd.output() {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            (o.status.success(), s)
        }
        Err(e) => (false, format!("spawn: {e}")),
    }
}

fn sh(cmd: &str) -> (bool, String) {
    run(Command::new("bash").args(["-c", cmd]))
}

/// Replay the log to each chosen point and check the archive there.
///
/// Points: every flush or FUA entry after the mark `start`, the last entry,
/// and `CR_SAMPLE` (default 100) entries drawn from the other entries after
/// `start` with seed `CR_SEED` (default 1); with `CR_SAMPLE=all`, every
/// entry after `start`. When the flush and FUA entries
/// number more than `CR_MAX_POINTS` (default 5000), that many of them are
/// drawn instead, and the line `PLAN` says so.
///
/// At a point: replay-log brings the replay device up to and including the
/// entry; a non-persistent dm snapshot of it is mounted normally (journal
/// replay included), `check` runs in a child process with the marks logged
/// before the entry, the snapshot is unmounted, the filesystem checker runs
/// read-only on it, and the snapshot is removed. Nothing is written to the
/// replay device except by replay-log.
#[allow(clippy::too_many_arguments)]
fn replay(
    workload: &str,
    log: &Path,
    dev: &str,
    cow: &str,
    mnt: &Path,
    fs: &str,
    out: &Path,
    reference: Option<&str>,
) {
    let tool = std::env::var("REPLAY_LOG").unwrap_or_else(|_| "replay-log".to_string());
    let sample = match std::env::var("CR_SAMPLE").as_deref() {
        Ok("all") => usize::MAX,
        _ => env_i64("CR_SAMPLE", 100) as usize,
    };
    let max_points = env_i64("CR_MAX_POINTS", 5000) as usize;
    let mut rng = Lcg(env_i64("CR_SEED", 1) as u64);
    let e = read_log(log);
    let start = e
        .iter()
        .position(|x| x.mark.as_deref() == Some("start"))
        .expect("no `start` mark in the log");
    let mut flushes: Vec<usize> = (start + 1..e.len())
        .filter(|&i| e[i].flags & (LOG_FLUSH | LOG_FUA) != 0)
        .collect();
    let total_flushes = flushes.len();
    let mut sampled_flushes = false;
    if flushes.len() > max_points {
        sampled_flushes = true;
        let mut keep = BTreeSet::new();
        while keep.len() < max_points {
            keep.insert(flushes[rng.next() as usize % flushes.len()]);
        }
        flushes = keep.into_iter().collect();
    }
    let others: Vec<usize> = (start + 1..e.len())
        .filter(|&i| e[i].flags & (LOG_FLUSH | LOG_FUA | LOG_MARK) == 0)
        .collect();
    let mut extra = BTreeSet::new();
    if sample >= others.len() {
        extra.extend(others.iter().copied());
    } else if !others.is_empty() {
        while extra.len() < sample.min(others.len()) {
            extra.insert(others[rng.next() as usize % others.len()]);
        }
    }
    let mut points: BTreeSet<usize> = flushes.iter().copied().collect();
    let n_flush_points = points.len();
    points.extend(extra.iter().copied());
    points.insert(e.len() - 1);
    say(&format!(
        "PLAN workload={workload} fs={fs} entries={} start={start} flush_or_fua_after_start={total_flushes} \
         flush_points={n_flush_points} flushes_sampled={sampled_flushes} between_flush_samples={} points={}",
        e.len(),
        extra.len(),
        points.len()
    ));
    let (_, sz) = sh(&format!("blockdev --getsz {dev}"));
    let sectors: u64 = sz.trim().parse().expect("blockdev --getsz");
    let snap = "crsnap";
    let snapdev = format!("/dev/mapper/{snap}");
    let me = std::env::current_exe().expect("current_exe");
    let marks_file = out.join("marks.tmp");
    std::fs::create_dir_all(mnt).expect("mkdir mnt");
    let mut next = 0usize;
    let (mut n_ok, mut n_fail, mut n_fsck_fail) = (0usize, 0usize, 0usize);
    let t0 = Instant::now();
    let mut results = std::fs::File::create(out.join(format!("points-{workload}-{fs}.txt")))
        .expect("results file");
    for &p in &points {
        let (ok, o) = run(Command::new(&tool).args([
            "--log",
            &log.to_string_lossy(),
            "--replay",
            dev,
            "--start-entry",
            &next.to_string(),
            "--limit",
            &(p + 1 - next).to_string(),
        ]));
        if !ok {
            say(&format!("REPLAY-ERROR entry={p} {o}"));
            std::process::exit(5);
        }
        next = p + 1;
        let marks: Vec<&str> = e[..p].iter().filter_map(|x| x.mark.as_deref()).collect();
        std::fs::write(&marks_file, marks.join("\n")).expect("write marks");
        let last_mark = marks.last().copied().unwrap_or("");
        let (ok, o) = sh(&format!(
            "dmsetup create {snap} --table '0 {sectors} snapshot {dev} {cow} N 8'"
        ));
        if !ok {
            say(&format!("SNAPSHOT-ERROR entry={p} {o}"));
            std::process::exit(5);
        }
        let (mounted, mo) = sh(&format!("mount {snapdev} {}", mnt.display()));
        let line = if mounted {
            let mut c = Command::new(&me);
            c.args([
                "check",
                workload,
                &mnt.join("a.dendro").to_string_lossy(),
                &marks_file.to_string_lossy(),
            ]);
            if let Some(r) = reference {
                c.arg(r);
            }
            let (_, o) = run(&mut c);
            let line = o
                .lines()
                .find(|l| l.starts_with("CHECK "))
                .map(str::to_string)
                .unwrap_or_else(|| format!("CHECK ok=false crashed=[{}]", o.replace('\n', " | ")));
            let (u, uo) = sh(&format!("umount {}", mnt.display()));
            if !u {
                say(&format!("UMOUNT-ERROR entry={p} {uo}"));
                std::process::exit(5);
            }
            line
        } else {
            format!(
                "CHECK ok=false mount_failed=[{}]",
                mo.trim().replace('\n', " | ")
            )
        };
        let fsck = if fs == "xfs" {
            format!("xfs_repair -n {snapdev}")
        } else {
            format!("e2fsck -fn {snapdev}")
        };
        let (fsck_ok, fo) = sh(&format!("{fsck} >/dev/null 2>&1; echo $?"));
        let fsck_rc = fo.trim().to_string();
        let fsck_clean = fsck_ok && fsck_rc == "0";
        let (ok, o) = sh(&format!("dmsetup remove {snap}"));
        if !ok {
            say(&format!("SNAPSHOT-REMOVE-ERROR entry={p} {o}"));
            std::process::exit(5);
        }
        let kind = if e[p].flags & LOG_FLUSH != 0 && e[p].flags & LOG_FUA != 0 {
            "flush+fua"
        } else if e[p].flags & LOG_FLUSH != 0 {
            "flush"
        } else if e[p].flags & LOG_FUA != 0 {
            "fua"
        } else if e[p].flags & LOG_MARK != 0 {
            "mark"
        } else {
            "write"
        };
        let pass = line.starts_with("CHECK ok=true");
        if pass {
            n_ok += 1;
        } else {
            n_fail += 1;
        }
        if !fsck_clean {
            n_fsck_fail += 1;
        }
        let rec = format!(
            "POINT workload={workload} fs={fs} entry={p} kind={kind} last_mark={last_mark} fsck_rc={fsck_rc} {line}"
        );
        let _ = writeln!(results, "{rec}");
        if !pass || !fsck_clean {
            say(&rec);
        }
    }
    say(&format!(
        "RESULT workload={workload} fs={fs} points={} pass={n_ok} fail={n_fail} fsck_not_clean={n_fsck_fail} \
         flush_points={n_flush_points} flushes_sampled={sampled_flushes} between_flush_samples={} secs={}",
        points.len(),
        extra.len(),
        t0.elapsed().as_secs()
    ));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["workload", name, path] => workload(name, Path::new(path)),
        ["fingerprint", path] => match Archive::open(Path::new(path))
            .map_err(|e| e.to_string())
            .and_then(|db| fingerprint(&db))
        {
            Ok(fp) => say(&fp),
            Err(e) => {
                eprintln!("fingerprint: {e}");
                std::process::exit(1);
            }
        },
        ["check", w, path, marks] => check(w, Path::new(path), Path::new(marks), None),
        ["check", w, path, marks, reference] => check(
            w,
            Path::new(path),
            Path::new(marks),
            Some(Path::new(reference)),
        ),
        ["entries", log] => entries(Path::new(log)),
        ["replay", w, log, dev, cow, mnt, fs, out] => replay(
            w,
            Path::new(log),
            dev,
            cow,
            Path::new(mnt),
            fs,
            &PathBuf::from(out),
            None,
        ),
        ["replay", w, log, dev, cow, mnt, fs, out, reference] => replay(
            w,
            Path::new(log),
            dev,
            cow,
            Path::new(mnt),
            fs,
            &PathBuf::from(out),
            Some(reference),
        ),
        _ => {
            eprintln!("usage: see the comment at the top of src/main.rs");
            std::process::exit(2);
        }
    }
}
