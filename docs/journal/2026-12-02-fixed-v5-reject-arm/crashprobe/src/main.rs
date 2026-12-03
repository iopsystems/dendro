//! Crash and fault probe for the storage audit's uncovered cases.
//!
//! Written against dendro's public `Writer` and `Archive` API only, so the
//! same driver runs against any container behind that API (a v6 prototype
//! selected at create, as the container entry's criteria plan). Faults are injected at
//! the libc boundary by `faultshim.so` (LD_PRELOAD), which does not know
//! which container is writing.
//!
//! Subcommands:
//!   child <scenario> <path>          the writer under test (run by sweep)
//!   sweep <scenario> <dir> <shim> [points]
//!                                    trace one run, then one child per fault point
//!   twouser-create <path>            a finished archive, closed cleanly
//!   twouser-resume <path> <secs>     resume it and write for <secs>
//!   twouser-read <path> <secs>       hold one read handle, verify it in a loop
//!   twouser-reopen <path> <secs>     a fresh read handle per iteration
//!
//! Scenarios: create, seal, checkpoint, vacuum, ioerr. Fault placement comes from the
//! shim's environment (faultshim.c); sweep sets it per scenario, and the
//! environment variables FAULT_MODE, FAULT_OPS and FAULT_FILES, when set,
//! override the scenario's defaults. CRASHPROBE_MUTATE=drop-wal deletes the
//! `-wal` after each kill, so the check must report missing rows: the test
//! that the check can fail. CRASHPROBE_MUTATE=cover inserts a segment over
//! live rows without deleting them (a half-applied seal), so the check must
//! report covered WAL rows.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dendro::archive::{Archive, ArchiveMut, Depth, SourceMeta, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};

const STREAMS: usize = 4;
const ROW_BYTES: usize = 1925;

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

fn seed(name: &str) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    }
}

fn all_streams() -> Vec<String> {
    (0..STREAMS).map(stream_name).collect()
}

// ---------------------------------------------------------------- the shim

fn shim_arm(on: bool) {
    let name = c"faultshim_arm";
    // SAFETY: dlsym with RTLD_DEFAULT and a NUL-terminated name; the symbol,
    // when present, is `void faultshim_arm(int)` from faultshim.c.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if f.is_null() {
            return; // not preloaded: a trace-free run
        }
        let f: extern "C" fn(libc::c_int) = std::mem::transmute(f);
        f(on as libc::c_int);
    }
}

// ---------------------------------------------------------------- the child

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Append tick `ts` and wait for the writer to commit it. "C ts" means
/// `sync` returned Ok after the tick was queued.
fn commit(w: &mut SourceWriter, ts: i64) -> bool {
    if let Err(e) = w.wal(tick(ts)) {
        say(&format!("X {ts} wal {e}"));
        return false;
    }
    match w.sync() {
        Ok(()) => {
            say(&format!("C {ts}"));
            true
        }
        Err(e) => {
            say(&format!("X {ts} sync {e}"));
            false
        }
    }
}

fn wait_forever(archive: Writer, w: SourceWriter) -> ! {
    // No Drop: a drop joins the writer, which is a clean close.
    std::mem::forget(w);
    std::mem::forget(archive);
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn child(scenario: &str, path: &Path) {
    let (archive, mut w) = match Writer::single(path, Box::new(Rows), seed("crash")) {
        Ok(x) => x,
        Err(e) => {
            say(&format!("X create {e}"));
            say("DONE");
            std::process::exit(0);
        }
    };
    match scenario {
        // Armed from process start (FAULT_ARMED=1), so the fault lands in
        // the create itself or in the first ticks after it.
        "create" => {
            say("CREATED");
            for ts in 1..=5 {
                commit(&mut w, ts);
            }
        }
        // 600 ticks live, then one seal of all four streams (about 1.15 MB
        // of segment each, so the commit spans many WAL frames and is
        // followed by an autocheckpoint). Armed for the seal and its sync.
        "seal" => {
            for ts in 1..=600 {
                commit(&mut w, ts);
            }
            shim_arm(true);
            let r = w.seal(all_streams()).and_then(|()| w.sync());
            shim_arm(false);
            match r {
                Ok(()) => say("S"),
                Err(e) => say(&format!("X seal {e}")),
            }
            for ts in 601..=620 {
                commit(&mut w, ts);
            }
        }
        // Armed from the start with FAULT_FILES=main: in WAL mode only a
        // checkpoint writes the archive file itself.
        "checkpoint" => {
            shim_arm(true);
            for ts in 1..=3000 {
                commit(&mut w, ts);
                if ts % 500 == 0 {
                    let _ = w.seal(all_streams());
                }
            }
            shim_arm(false);
        }
        // Ten seals of 100 ticks, then a retention pass that evicts nine of
        // them; the writer then reclaims the freed pages with
        // `incremental_vacuum`. Armed for the eviction, the reclaim and the
        // sync after them.
        "vacuum" => {
            for ts in 1..=1000 {
                commit(&mut w, ts);
                if ts % 100 == 0 {
                    let _ = w.seal(all_streams());
                }
            }
            let _ = w.sync();
            shim_arm(true);
            let r = w.evict_before(901).and_then(|e| w.sync().map(|()| e));
            shim_arm(false);
            match r {
                Ok(e) => say(&format!("E segments={} wal_rows={}", e.segments, e.wal_rows)),
                Err(e) => say(&format!("X evict {e}")),
            }
            for ts in 1001..=1020 {
                commit(&mut w, ts);
            }
        }
        // Armed after 100 ticks; the shim fails a call with EIO. Ends with
        // a clean join, whose result is reported, unless the shim kills it.
        "ioerr" => {
            for ts in 1..=100 {
                commit(&mut w, ts);
            }
            shim_arm(true);
            for ts in 101..=300 {
                commit(&mut w, ts);
            }
            shim_arm(false);
            drop(w);
            let mut archive = archive;
            match archive.join() {
                Ok(()) => say("J ok"),
                Err(e) => say(&format!("J err {e}")),
            }
            say("DONE");
            std::process::exit(0);
        }
        other => panic!("unknown scenario {other}"),
    }
    say("DONE");
    wait_forever(archive, w);
}

// ---------------------------------------------------------------- check

#[derive(Default)]
struct Read {
    rows: BTreeMap<String, Vec<i64>>,
    bad_content: usize,
    live_rows: usize,
    errors: Vec<String>,
}

fn collect(db: &Archive, source: &str) -> Read {
    let mut out = Read::default();
    let sources = match read::catalog(db) {
        Ok(s) => s,
        Err(e) => {
            out.errors.push(format!("catalog: {e}"));
            return out;
        }
    };
    for src in sources {
        if src.labels.get("source").map(String::as_str) != Some(source) {
            continue;
        }
        for st in &src.streams {
            let k: usize = st.name.trim_start_matches('s').parse().unwrap_or(99);
            let entry = out.rows.entry(st.name.clone()).or_default();
            match db.read_segments(src.id, &st.name) {
                Ok(segs) => {
                    for seg in segs {
                        match decode(&seg.bytes) {
                            Ok(rows) => {
                                if rows.len() as u64 != seg.meta.rows {
                                    out.errors.push(format!("{} seg {} rows", st.name, seg.seq));
                                }
                                for (ts, b) in rows {
                                    if b != row_bytes(k, ts) {
                                        out.bad_content += 1;
                                    }
                                    entry.push(ts);
                                }
                            }
                            Err(e) => out.errors.push(format!("{} seg {}: {e}", st.name, seg.seq)),
                        }
                    }
                }
                Err(e) => out.errors.push(format!("segments {}: {e}", st.name)),
            }
            match db.live_wal(src.id, &st.name) {
                Ok(rows) => {
                    out.live_rows += rows.len();
                    for r in rows {
                        if r.row != row_bytes(k, r.ts) {
                            out.bad_content += 1;
                        }
                        entry.push(r.ts);
                    }
                }
                Err(e) => out.errors.push(format!("live {}: {e}", st.name)),
            }
        }
    }
    out
}

fn problems(db: &Archive, depth: Depth) -> String {
    match db.verify(depth) {
        Ok(r) if r.problems.is_empty() => "ok".to_string(),
        Ok(r) => format!("{} problem(s): {:?}", r.problems.len(), r.problems.first()),
        Err(e) => format!("verify error: {e}"),
    }
}

/// What a fault left: recover, verify, compare with the acknowledged ticks,
/// and check that the next writer can append. One line of `key=value`.
fn check(path: &Path, acks: &BTreeSet<i64>, cutoff: i64) -> (bool, String) {
    let mut notes = Vec::new();
    let mut ok = true;
    // 1. A read-only open, before anything recovers the file.
    let (ro_rows, ro_verify) = match Archive::open(path) {
        Ok(db) => {
            let r = collect(&db, "crash");
            (Some(r.rows), problems(&db, Depth::Quick))
        }
        Err(e) => (None, format!("open error: {e}")),
    };
    // 2. The recovery open: a write handle folds the sidecar in on close.
    let recover = match ArchiveMut::open(path) {
        Ok(db) => {
            drop(db);
            "ok".to_string()
        }
        Err(e) => format!("error: {e}"),
    };
    // 3. Read again, with the full check. `hidden` counts WAL rows the file
    // holds that no reader sees because a segment covers them: rows a seal
    // should have deleted in its own transaction (a half-applied seal).
    let (rows, full_verify, bad, errs, hidden) = match Archive::open(path) {
        Ok(db) => {
            let r = collect(&db, "crash");
            let live: usize = r.live_rows;
            let held = db.verify(Depth::Quick).map(|rep| rep.wal_rows).unwrap_or(usize::MAX);
            let hidden = held.saturating_sub(live) as i64;
            (r.rows, problems(&db, Depth::Full), r.bad_content, r.errors, hidden)
        }
        Err(e) => (BTreeMap::new(), format!("open error: {e}"), 0, vec![], -1),
    };
    if hidden != 0 {
        notes.push(format!("{hidden} covered WAL rows"));
    }
    if ro_verify != "ok" || full_verify != "ok" || recover != "ok" || bad > 0 || !errs.is_empty() {
        ok = false;
    }
    if let Some(r) = &ro_rows {
        if *r != rows {
            notes.push("read-only open saw different rows".to_string());
            ok = false;
        }
    }
    let mut missing = 0usize;
    let mut extra = 0usize;
    let mut dups = 0usize;
    let mut present_max = i64::MIN;
    for k in 0..STREAMS {
        let name = stream_name(k);
        let got = rows.get(&name).cloned().unwrap_or_default();
        let set: BTreeSet<i64> = got.iter().copied().collect();
        dups += got.len() - set.len();
        if got.windows(2).any(|w| w[0] >= w[1]) {
            notes.push(format!("{name} out of order"));
            ok = false;
        }
        for ts in acks {
            if *ts >= cutoff && !set.contains(ts) {
                missing += 1;
            }
        }
        for ts in &set {
            if !acks.contains(ts) {
                extra += 1;
            }
            present_max = present_max.max(*ts);
        }
    }
    if missing > 0 || dups > 0 || hidden != 0 {
        ok = false;
    }
    // 4. The next writer opens, appends and closes cleanly.
    let next = (|| -> dendro::Result<()> {
        let mut archive = Writer::open(path, Box::new(Rows))?;
        let mut w = archive.add_source(seed("next"))?;
        w.wal(tick(1))?;
        w.sync()?;
        drop(w);
        archive.join()
    })();
    let next = match next {
        Ok(()) => "ok".to_string(),
        Err(e) => {
            ok = false;
            format!("error: {e}")
        }
    };
    // After a kill during create: can the path be created again?
    let recreate = if Archive::open(path).is_err() {
        match Writer::create(path, Box::new(Rows)).and_then(|mut a| a.join()) {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("error: {e}"),
        }
    } else {
        "n/a".to_string()
    };
    let after = match Archive::open(path) {
        Ok(db) => problems(&db, Depth::Quick),
        Err(e) => format!("open error: {e}"),
    };
    if after != "ok" {
        ok = false;
    }
    let line = format!(
        "acked={} acked_max={} present_max={} missing={missing} unacked_present={extra} dups={dups} \
         bad_content={bad} hidden_wal_rows={hidden} ro_open_verify=[{ro_verify}] recover=[{recover}] full_verify=[{full_verify}] \
         next_writer=[{next}] recreate=[{recreate}] verify_after_next=[{after}] errors={:?} notes={:?}",
        acks.len(),
        acks.iter().max().copied().unwrap_or(0),
        if present_max == i64::MIN { 0 } else { present_max },
        errs,
        notes
    );
    (ok, line)
}

// ---------------------------------------------------------------- sweep

struct ScenarioEnv {
    files: &'static str,
    ops: &'static str,
    mode: &'static str,
    cutoff: i64,
}

fn scenario_env(s: &str) -> ScenarioEnv {
    match s {
        "create" => ScenarioEnv { files: "any", ops: "write,sync,trunc", mode: "kill", cutoff: i64::MIN },
        "seal" => ScenarioEnv { files: "any", ops: "write,sync,trunc", mode: "kill", cutoff: i64::MIN },
        "checkpoint" => ScenarioEnv { files: "main", ops: "write,sync,trunc", mode: "kill", cutoff: i64::MIN },
        "vacuum" => ScenarioEnv { files: "any", ops: "write,sync,trunc", mode: "kill", cutoff: 901 },
        "ioerr" => ScenarioEnv { files: "any", ops: "sync", mode: "eio", cutoff: i64::MIN },
        other => panic!("unknown scenario {other}"),
    }
}

struct Outcome {
    acks: BTreeSet<i64>,
    lines: Vec<String>,
    signalled: bool,
}

fn run_child(scenario: &str, path: &Path, shim: &Path, at: u64, log: &Path) -> Outcome {
    let env = scenario_env(scenario);
    let get = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let exe = std::env::current_exe().expect("exe");
    let mut child = Command::new(exe)
        .arg("child")
        .arg(scenario)
        .arg(path)
        .env("LD_PRELOAD", shim)
        .env("FAULT_PREFIX", path)
        .env("FAULT_FILES", get("FAULT_FILES", env.files))
        .env("FAULT_OPS", get("FAULT_OPS", env.ops))
        .env("FAULT_MODE", get("FAULT_MODE", env.mode))
        .env("FAULT_AT", at.to_string())
        .env("FAULT_LOG", log)
        .env("FAULT_ARMED", if scenario == "create" { "1" } else { "0" })
        .env("RUST_LOG", "warn")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");
    let out = BufReader::new(child.stdout.take().unwrap());
    let mut acks = BTreeSet::new();
    let mut lines = Vec::new();
    for line in out.lines() {
        let Ok(line) = line else { break };
        if let Some(ts) = line.strip_prefix("C ") {
            acks.insert(ts.parse::<i64>().unwrap());
        } else {
            lines.push(line.clone());
        }
        if line == "DONE" {
            // The control: everything ran; now the unclean kill.
            let _ = child.kill();
            break;
        }
    }
    let status = child.wait().expect("wait");
    use std::os::unix::process::ExitStatusExt;
    Outcome { acks, lines, signalled: status.signal() == Some(libc::SIGKILL) }
}

fn sweep(scenario: &str, dir: &Path, shim: &Path, points: Option<&str>) {
    let env = scenario_env(scenario);
    std::fs::create_dir_all(dir).expect("dir");
    // The shim matches the resolved path of each descriptor, so the prefix it
    // is given must be absolute and symlink-free or it counts nothing.
    let dir = &std::fs::canonicalize(dir).expect("canonicalize dir");
    // Trace: armed, never acts, logs every counted call.
    let trace_path = dir.join(format!("{scenario}-trace.dendro"));
    let trace_log = dir.join(format!("{scenario}-trace.log"));
    remove(&trace_path);
    let _ = std::fs::remove_file(&trace_log);
    let t = run_child(scenario, &trace_path, shim, 0, &trace_log);
    let calls = std::fs::read_to_string(&trace_log).unwrap_or_default();
    let k = calls.lines().count() as u64;
    println!("TRACE scenario={scenario} counted_calls={k} acked={} child_lines={:?}", t.acks.len(), t.lines);
    if k == 0 && shim.exists() {
        eprintln!("the shim counted no calls on {}: every point would pass unreached", dir.display());
        std::process::exit(2);
    }
    let (ok, line) = check(&trace_path, &t.acks, env.cutoff);
    println!("TRACE_CHECK ok={ok} {line}");
    let ns: Vec<u64> = match points {
        Some(p) => p.split(',').map(|s| s.parse().unwrap()).collect(),
        None => {
            let max = 80u64;
            if k + 1 <= max {
                (1..=k + 1).collect()
            } else {
                let mut v: BTreeSet<u64> = (1..=20).collect();
                for i in 0..(max - 20) {
                    v.insert(21 + i * (k - 20) / (max - 20));
                }
                v.insert(k + 1);
                v.into_iter().collect()
            }
        }
    };
    let mut pass = 0;
    let mut fail = 0;
    for n in ns {
        let path = dir.join(format!("{scenario}-{n}.dendro"));
        let log = dir.join(format!("{scenario}-{n}.log"));
        remove(&path);
        let _ = std::fs::remove_file(&log);
        let o = run_child(scenario, &path, shim, n, &log);
        let at_call = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .find(|l| l.ends_with(" KILL") || l.ends_with(" EIO"))
            .unwrap_or("(not reached)")
            .to_string();
        if std::env::var("CRASHPROBE_MUTATE").as_deref() == Ok("drop-wal") {
            // The checker's own mutation test: lose the sidecar after the
            // kill, as finding 1 does, and expect missing rows.
            let mut p = path.as_os_str().to_os_string();
            p.push("-wal");
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
        if std::env::var("CRASHPROBE_MUTATE").as_deref() == Ok("cover") {
            // A half-applied seal: a segment over s0's newest 10 live rows,
            // with the rows left in the WAL. The check must count them.
            mutate_cover(&path);
        }
        let (ok, line) = check(&path, &o.acks, env.cutoff);
        if ok { pass += 1 } else { fail += 1 }
        println!(
            "RUN scenario={scenario} n={n} ok={ok} killed={} fault=[{at_call}] child={:?} {line}",
            o.signalled, o.lines
        );
        // Keep failures for inspection; remove passes to bound disk use.
        if ok {
            remove(&path);
        }
    }
    println!("SUMMARY scenario={scenario} pass={pass} fail={fail}");
}

fn mutate_cover(path: &Path) {
    let mut db = ArchiveMut::open(path).expect("open to mutate");
    let src = read::catalog(&db).expect("catalog")[0].id;
    let live = db.live_wal(src, "s0").expect("live");
    let seq = db.read_segments(src, "s0").expect("segments").len() as u64;
    let rows = &live[live.len().saturating_sub(10)..];
    let seg = Rows.encode_rows(rows);
    db.insert_segment(
        src,
        "s0",
        seq,
        &dendro::archive::SegmentMeta { rows: rows.len() as u64, first_ts: rows[0].ts, last_ts: rows[rows.len() - 1].ts },
        &seg,
    )
    .expect("insert covering segment");
}

impl Rows {
    fn encode_rows(&self, rows: &[WalRow]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for r in rows {
            bytes.extend_from_slice(&r.ts.to_le_bytes());
            bytes.extend_from_slice(&(r.row.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&r.row);
        }
        bytes
    }
}

fn remove(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-lock"] {
        let mut p = path.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

// ---------------------------------------------------------------- two users

fn twouser_create(path: &Path) {
    let (archive, mut w) = Writer::single(path, Box::new(Rows), seed("crash")).expect("create");
    for ts in 1..=400 {
        w.wal(tick(ts)).expect("wal");
        if ts % 100 == 0 {
            w.seal(all_streams()).expect("seal");
        }
    }
    w.sync().expect("sync");
    archive.finalize_single(w, (400, 0)).expect("finalize");
    println!("created and finalized {}", path.display());
}

fn twouser_resume(path: &Path, secs: u64) {
    let mut archive = Writer::open(path, Box::new(Rows)).expect("open for write");
    let id = read::catalog(&Archive::open(path).expect("open")).expect("catalog")[0].id;
    // The anchor must be later than every row the source holds.
    let anchor = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let (mut w, last) = archive.resume_source(id, anchor).expect("resume");
    let mut ts = last.unwrap_or(0) + 1;
    let start = Instant::now();
    let mut n = 0;
    while start.elapsed() < Duration::from_secs(secs) {
        w.wal(tick(ts)).expect("wal");
        if ts % 100 == 0 {
            w.seal(all_streams()).expect("seal");
        }
        if ts % 250 == 0 {
            // Retention rewrites old pages in place once checkpointed.
            w.evict_before(ts - 200).expect("evict");
        }
        w.sync().expect("sync");
        ts += 1;
        n += 1;
    }
    drop(w);
    archive.join().expect("join");
    println!("resumed writer committed {n} ticks, last ts {}", ts - 1);
}

fn scan(db: &Archive) -> Result<usize, String> {
    let r = collect(db, "crash");
    if !r.errors.is_empty() {
        return Err(r.errors[0].clone());
    }
    if r.bad_content > 0 {
        return Err(format!("{} rows with wrong content", r.bad_content));
    }
    Ok(r.rows.values().map(Vec::len).sum())
}

fn twouser_read(path: &Path, secs: u64, reopen: bool) {
    let start = Instant::now();
    let mut held = if reopen { None } else { Some(Archive::open(path).expect("first open")) };
    let mut passes = 0u64;
    let mut sound = 0u64;
    let mut failures: BTreeMap<String, u64> = BTreeMap::new();
    let mut open_errors: BTreeMap<String, u64> = BTreeMap::new();
    while start.elapsed() < Duration::from_secs(secs) {
        let fresh;
        let db = if reopen {
            match Archive::open(path) {
                Ok(db) => {
                    fresh = db;
                    &fresh
                }
                Err(e) => {
                    *open_errors.entry(e.to_string()).or_default() += 1;
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
        } else {
            held.as_ref().unwrap()
        };
        passes += 1;
        let v = problems(db, Depth::Quick);
        let s = scan(db);
        match (&v[..], &s) {
            ("ok", Ok(_)) => sound += 1,
            _ => {
                let key = if v != "ok" { v.clone() } else { s.clone().unwrap_err() };
                let key: String = key.chars().take(160).collect();
                *failures.entry(key).or_default() += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    held.take();
    println!("READER reopen={reopen} passes={passes} sound={sound} unsound={}", passes - sound);
    for (k, v) in failures {
        println!("READER failure x{v}: {k}");
    }
    for (k, v) in open_errors {
        println!("READER open refused x{v}: {k}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["child", s, p] => child(s, Path::new(p)),
        ["sweep", s, d, shim] => sweep(s, Path::new(d), Path::new(shim), None),
        ["sweep", s, d, shim, pts] => sweep(s, Path::new(d), Path::new(shim), Some(pts)),
        ["twouser-create", p] => twouser_create(Path::new(p)),
        ["twouser-resume", p, s] => twouser_resume(Path::new(p), s.parse().unwrap()),
        ["twouser-read", p, s] => twouser_read(Path::new(p), s.parse().unwrap(), false),
        ["twouser-reopen", p, s] => twouser_read(Path::new(p), s.parse().unwrap(), true),
        _ => {
            eprintln!("see the module comment in src/main.rs for usage");
            std::process::exit(2);
        }
    }
}
