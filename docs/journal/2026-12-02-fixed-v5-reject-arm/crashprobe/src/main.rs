//! Crash and fault probe for the storage audit's uncovered cases, and the
//! harness for the container entry's Gate 1.
//!
//! Uses dendro's public API (`Writer`, `Archive`, `ArchiveMut`, `read`,
//! `archive::sniff`, `segment`'s `SegmentEncoder` and its types, `keys`)
//! and three `test-support` items: `Writer::single`,
//! `Writer::finalize_single` and `Writer::commits_for_test`. It is written to build
//! against v6 too (error variants matched by name, `refresh` found by method
//! lookup); that has not been tried. Faults are injected at the libc
//! boundary by `faultshim.so` (LD_PRELOAD), which matches calls by path,
//! whatever container makes them.
//!
//! Subcommands:
//!   child <scenario> <path>          the writer under test (run by sweep)
//!   sweep <scenario> <dir> <shim> [points]
//!                                    trace one run, then one child per fault point
//!   refused-open-peer <path>         the second process of `refused-open`
//!   convert-setup <path>             the v5 input of `convert` (run by sweep)
//!   shimtest <dir> <shim>            check every shim class and FAULT_MODE=short (Linux)
//!   twouser-create <path>            a finished archive, closed cleanly
//!   twouser-resume <path> <secs>     resume it and write for <secs>
//!   twouser-read <path> <secs>       hold one read handle, verify it in a loop
//!   twouser-reopen <path> <secs>     a fresh read handle per iteration
//!   view <path> <secs>               row F2 (b): a held view while another process writes
//!   copies <dir>                     row F3: four kinds of copy, each written to while another process reads
//!   fulldisk <APFS|HFS+>             row F5 on macOS: a writer on a full RAM disk
//!
//! Scenarios: create, seal, checkpoint, vacuum, ioerr (the fixed-v5 entry's
//! section 2); refused-open, addresume, tick2 (Gate 1 rows F1, F8, F13; they
//! run on v5 and v6); index, punch, rebase, convert (Gate 1 rows L2, L3, L4,
//! C1 (k); sweep refuses them unless a fresh archive sniffs as
//! `Stamped { version: 6 }`). The README says what each one does and checks.
//!
//! Fault placement comes from the shim's environment (faultshim.c); sweep
//! sets it per scenario, and the environment variables FAULT_MODE,
//! FAULT_OPS and FAULT_FILES, when set, override the scenario's defaults.
//! CRASHPROBE_MUTATE=drop-wal deletes the `-wal` after each kill, so the
//! check must report missing rows: the test that the check can fail.
//! CRASHPROBE_MUTATE=cover inserts a segment over live rows without deleting
//! them (a half-applied seal), so the check must report covered WAL rows.
//! CRASHPROBE_MUTATE=tick2-split commits each source's rows of a `tick2`
//! tick on their own and drops the last tick's second half, so the check
//! must report a torn tick.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dendro::archive::{Archive, ArchiveMut, Depth, Sniff, SourceMeta, WalRow};
use dendro::read;
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};

const STREAMS: usize = 4;
const ROW_BYTES: usize = 1925;

/// `Rows` with a version, so `add_source` records the `encoder` key
/// (`addresume` checks it). A separate type so that the other scenarios make
/// the same calls they made at fd5f378, where the `targeted` points came from.
struct VRows;

impl SegmentEncoder for VRows {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        Rows.encode(ctx, rows)
    }
    fn version(&self) -> Option<&str> {
        Some("crashprobe-rows-1")
    }
}

// ---------------------------------------------------------------- errors

/// The variant name of a dendro error. Matched by name, not by pattern, so
/// the probe compiles against v5, which has no `Evicted` or `Corrupt`.
fn variant(e: &dendro::Error) -> String {
    let d = format!("{e:?}");
    d.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("").to_string()
}

/// Fallback for builds whose `Archive` has no `refresh` (v5, where every
/// read is its own transaction and sees the newest commit).
trait RefreshFallback {
    #[allow(dead_code)]
    fn refresh(&mut self) -> dendro::Result<()>;
}

impl RefreshFallback for Archive {
    fn refresh(&mut self) -> dendro::Result<()> {
        Ok(())
    }
}

/// v6's `Archive::refresh` where the build has one, else the no-op above.
/// `(*db).refresh()` starts method lookup at `Archive`; at each autoref step
/// an inherent method is chosen before a trait method, and the fallback
/// takes `&mut self`, so an inherent `refresh(&self)` or `refresh(&mut self)`
/// wins over it.
fn refresh(db: &mut Archive) -> dendro::Result<()> {
    #[allow(clippy::needless_question_mark)]
    let r = (*db).refresh().map(|_| ());
    r
}

/// Run a read; on `Error::Evicted`, refresh and run it again, up to three
/// times. `retries` counts the refreshes.
fn retrying<T>(
    db: &mut Archive,
    retries: &mut usize,
    mut f: impl FnMut(&Archive) -> dendro::Result<T>,
) -> dendro::Result<T> {
    let mut tries = 0;
    loop {
        match f(db) {
            Err(e) if variant(&e) == "Evicted" && tries < 3 => {
                tries += 1;
                *retries += 1;
                refresh(db)?;
            }
            r => return r,
        }
    }
}

/// `Error::InUse` is the refusal rows F1 expects; anything else is reported.
fn refusal<T>(r: dendro::Result<T>) -> String {
    match r {
        Ok(_) => "ADMITTED".to_string(),
        Err(e) if variant(&e) == "InUse" => "refused-InUse".to_string(),
        Err(e) => format!("error-{}: {e}", variant(&e)),
    }
}

fn version_of(path: &Path) -> String {
    match dendro::archive::sniff(path) {
        Ok(Sniff::Stamped { version }) => format!("v{version}"),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("sniff error: {e}"),
    }
}

fn is_v6(path: &Path) -> bool {
    matches!(dendro::archive::sniff(path), Ok(Sniff::Stamped { version: 6 }))
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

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

/// The shim's count of calls so far, or `None` when it is not preloaded.
fn shim_count() -> Option<i64> {
    let name = c"faultshim_count";
    // SAFETY: as in `shim_arm`; the symbol is `long faultshim_count(void)`.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if f.is_null() {
            return None;
        }
        let f: extern "C" fn() -> libc::c_long = std::mem::transmute(f);
        Some(f() as i64)
    }
}

/// The shim's count of calls made on the calling thread, or `None` when it
/// is not preloaded.
fn shim_thread_count() -> Option<i64> {
    let name = c"faultshim_thread_count";
    // SAFETY: as in `shim_arm`; the symbol is `long faultshim_thread_count(void)`.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if f.is_null() {
            return None;
        }
        let f: extern "C" fn() -> libc::c_long = std::mem::transmute(f);
        Some(f() as i64)
    }
}

/// Wait until the shim's count has not moved for `quiet`, up to `limit`.
/// Returns whether it went quiet. With no shim, returns at once.
fn wait_idle(quiet: Duration, limit: Duration) -> bool {
    let Some(mut last) = shim_count() else { return true };
    let start = Instant::now();
    let mut since = Instant::now();
    while start.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(10));
        let now = shim_count().unwrap_or(last);
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= quiet {
            return true;
        }
    }
    false
}

fn fmt_count(c: Option<i64>) -> String {
    c.map_or("n/a".to_string(), |c| c.to_string())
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
    match scenario {
        "refused-open" => return child_refused_open(path),
        "addresume" => return child_addresume(path),
        "tick2" => return child_tick2(path),
        "convert" => return child_convert(path),
        "rebase" => return child_rebase(path),
        _ => {}
    }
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
        // of segment each). Armed for the seal and its sync, the 20 ticks
        // after it and the join: v6 punches the tick records the seal
        // retired only after an `Index` follows the seal (FORMAT-v6 §10.3),
        // and the join writes one, so the window holds the punch.
        "seal" => {
            for ts in 1..=600 {
                commit(&mut w, ts);
            }
            shim_arm(true);
            let r = w.seal(all_streams()).and_then(|()| w.sync());
            match r {
                Ok(()) => say("S"),
                Err(e) => say(&format!("X seal {e}")),
            }
            for ts in 601..=620 {
                commit(&mut w, ts);
            }
            drop(w);
            let mut archive = archive;
            match archive.join() {
                Ok(()) => say("J ok"),
                Err(e) => say(&format!("J err {e}")),
            }
            shim_arm(false);
            say("DONE");
            loop {
                std::thread::sleep(Duration::from_secs(3600));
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
            // Row L6: the writer's count of dropped ticks, read after a sync.
            let _ = w.sync();
            say(&format!("D dropped={}", w.dropped_ticks()));
            drop(w);
            let mut archive = archive;
            match archive.join() {
                Ok(()) => say("J ok"),
                Err(e) => say(&format!("J err {e}")),
            }
            say("DONE");
            std::process::exit(0);
        }
        // Row L2: `checkpoint` with every file counted, since every v6 write
        // is to the archive file. Armed from after the create, so the window
        // holds every `Index` the cadence writes.
        "index" => {
            shim_arm(true);
            for ts in 1..=3000 {
                commit(&mut w, ts);
                if ts % 500 == 0 {
                    let _ = w.seal(all_streams());
                }
            }
            shim_arm(false);
        }
        // Row L3: `vacuum`'s eviction, armed through the 20 ticks after it
        // so the window holds the `Index` after the eviction commit and the
        // punches that follow it. The shim logs each `fallocate` mode.
        "punch" => {
            for ts in 1..=1000 {
                commit(&mut w, ts);
                if ts % 100 == 0 {
                    let _ = w.seal(all_streams());
                }
            }
            let _ = w.sync();
            shim_arm(true);
            match w.evict_before(901).and_then(|e| w.sync().map(|()| e)) {
                Ok(e) => say(&format!("E segments={} wal_rows={}", e.segments, e.wal_rows)),
                Err(e) => say(&format!("X evict {e}")),
            }
            for ts in 1001..=1020 {
                commit(&mut w, ts);
            }
            shim_arm(false);
        }
        // Row C2: append, sealing every 250, until killed. sweep kills it
        // after a random delay (and, on Linux in `short` mode, at a random
        // call).
        "random" => {
            shim_arm(true);
            for ts in 1..=3000 {
                commit(&mut w, ts);
                if ts % 250 == 0 {
                    let _ = w.seal(all_streams());
                }
            }
            shim_arm(false);
        }
        other => panic!("unknown scenario {other}"),
    }
    say("DONE");
    wait_forever(archive, w);
}

/// Row F1. A writer appends; a thread of the same process opens and closes
/// the archive with `std::fs::File`, `sniff` and `Archive::open`; then
/// `ArchiveMut::open` and `Writer::open` from this process and from a second
/// one must be refused with `InUse`; then the writer appends again. Each
/// result is an `R` line, which `scenario_verdict` judges. The shim, when
/// preloaded, is armed from tick 100 (the control, whose count must be above
/// 0) through the opens; `counted_calls` is taken around the opens alone,
/// in a window where the writer is idle: after tick 100's sync, the probe
/// waits until the shim's count has not moved for 500 ms (the sync marker
/// the writer appends after a sync has then been written), so a non-zero
/// count is a call the opens made, unless a heartbeat or the 10 s idle sync
/// fell inside the window. `thread_calls` (calls counted on the threads that
/// ran the opens, from the shim's per-thread count) tells those apart.
fn child_refused_open(path: &Path) {
    let (archive, mut w) = match Writer::single(path, Box::new(Rows), seed("crash")) {
        Ok(x) => x,
        Err(e) => {
            say(&format!("X create {e}"));
            say("DONE");
            std::process::exit(0);
        }
    };
    for ts in 1..=99 {
        commit(&mut w, ts);
    }
    shim_arm(true);
    // The positive control: tick 100's commit must be counted when the
    // shim is loaded, so a `counted_calls 0` below means the opens made no
    // call, not that the shim saw nothing.
    let c0 = shim_count();
    commit(&mut w, 100);
    say(&format!(
        "R same-process control_calls {}",
        fmt_count(shim_count().zip(c0).map(|(a, b)| a - b))
    ));
    let idle = wait_idle(Duration::from_millis(500), Duration::from_secs(5));
    let before = shim_count();
    let main_before = shim_thread_count();
    let p = path.to_path_buf();
    let (f, s, a, thread_calls) = std::thread::spawn(move || {
        let f = std::fs::File::open(&p).map(drop).map_err(|e| e.to_string());
        let s = dendro::archive::sniff(&p).map(|s| format!("{s:?}")).map_err(|e| e.to_string());
        let a = Archive::open(&p).map(drop).map_err(|e| e.to_string());
        (f, s, a, shim_thread_count())
    })
    .join()
    .expect("thread");
    let show = |r: Result<String, String>| match r {
        Ok(v) => format!("ok {v}"),
        Err(e) => format!("error {e}"),
    };
    say(&format!("R thread file-open-close {}", show(f.map(|()| String::new()))));
    say(&format!("R thread sniff {}", show(s)));
    say(&format!("R thread archive-open-close {}", show(a.map(|()| String::new()))));
    say(&format!("R same-process archivemut-open {}", refusal(ArchiveMut::open(path))));
    say(&format!("R same-process writer-open {}", refusal(Writer::open(path, Box::new(Rows)))));
    let after = shim_count();
    let main_after = shim_thread_count();
    say(&format!(
        "R same-process counted_calls {}",
        fmt_count(after.zip(before).map(|(a, b)| a - b))
    ));
    say(&format!(
        "I same-process idle_before={idle} thread_calls={}",
        fmt_count(main_after.zip(main_before).map(|(a, b)| a - b).zip(thread_calls).map(|(m, t)| m + t))
    ));
    shim_arm(false);
    let exe = std::env::current_exe().expect("exe");
    match Command::new(exe).arg("refused-open-peer").arg(path).env("FAULT_AT", "0").output() {
        Ok(out) => {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                say(line);
            }
        }
        Err(e) => say(&format!("R second-process spawn error {e}")),
    }
    for ts in 101..=200 {
        commit(&mut w, ts);
    }
    say("DONE");
    wait_forever(archive, w);
}

/// The second process of `refused-open`: two writing opens, which must be
/// refused, and the shim's count of calls they made on the archive's files.
fn refused_open_peer(path: &Path) {
    shim_arm(true);
    let before = shim_count();
    say(&format!("R second-process archivemut-open {}", refusal(ArchiveMut::open(path))));
    say(&format!("R second-process writer-open {}", refusal(Writer::open(path, Box::new(Rows)))));
    let after = shim_count();
    shim_arm(false);
    say(&format!(
        "R second-process counted_calls {}",
        fmt_count(after.zip(before).map(|(a, b)| a - b))
    ));
}

/// Row F8. A source with 50 ticks is finalized; then, armed, `add_source` of
/// a second source and `resume_source` of the first, each followed by a
/// barrier, then 10 ticks on the resumed source. `check_addresume` judges the
/// sources after each kill.
fn child_addresume(path: &Path) {
    let setup = (|| -> dendro::Result<(Writer, i64)> {
        let mut archive = Writer::create(path, Box::new(VRows))?;
        let mut w = archive.add_source(seed("crash"))?;
        for ts in 1..=50 {
            commit(&mut w, ts);
        }
        let id = w.source_id();
        w.finalize((50, 0))?;
        archive.commits_for_test(); // a barrier: the finalize has committed
        Ok((archive, id))
    })();
    let (mut archive, id) = match setup {
        Ok(x) => x,
        Err(e) => {
            say(&format!("X setup {e}"));
            say("DONE");
            std::process::exit(0);
        }
    };
    // The resumed source's beat before the resume: `resume_source`'s third
    // commit (`start_heartbeat`) raises it, which `check_addresume` checks.
    let beat = Archive::open(path)
        .and_then(|db| db.read_sources())
        .ok()
        .and_then(|v| v.into_iter().find(|s| s.id == id))
        .and_then(|s| s.heartbeat);
    say(&format!("FINALIZED beat={}", beat.map_or("none".to_string(), |b| b.to_string())));
    shim_arm(true);
    say("PHASE add");
    let added = match archive.add_source(seed("added")) {
        Ok(mut a) => {
            let _ = a.sync();
            say("ADDED");
            Some(a)
        }
        Err(e) => {
            say(&format!("X add {e}"));
            None
        }
    };
    say("PHASE resume");
    let resumed = match archive.resume_source(id, now_ns()) {
        Ok((mut r, last)) => {
            let _ = r.sync();
            say(&format!("RESUMED last={last:?}"));
            Some(r)
        }
        Err(e) => {
            say(&format!("X resume {e}"));
            None
        }
    };
    shim_arm(false);
    std::mem::forget(added);
    let Some(mut r) = resumed else {
        say("DONE");
        std::mem::forget(archive);
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    };
    for ts in 51..=60 {
        commit(&mut r, ts);
    }
    say("DONE");
    wait_forever(archive, r);
}

/// Bytes of the archive and of its `-wal` (v5's sidecar), for the
/// unknown-source half of `tick2`.
fn sizes(path: &Path) -> (u64, u64) {
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    (len(path), len(Path::new(&wal)))
}

/// The last v6 record of the file at `path`, found from its tail (FORMAT-v6
/// §2.2: the last 16 bytes are `record_len`, `meta_crc` and `end_sync`
/// "RDND"), as its offset and bytes. `None` when the file is not v6 or its
/// end is not a record's tail.
fn last_record(path: &Path) -> Option<(u64, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    if !is_v6(path) || bytes.len() < 16 {
        return None;
    }
    let t = &bytes[bytes.len() - 16..];
    if &t[12..16] != b"RDND" {
        return None;
    }
    let len = u64::from_le_bytes(t[0..8].try_into().unwrap()) as usize;
    if len < 56 || len > bytes.len() {
        return None;
    }
    let at = bytes.len() - len;
    (&bytes[at..at + 4] == b"DNDR").then(|| (at as u64, bytes[at..].to_vec()))
}

/// `<offset>:<len>:<kind>:<fnv1a of the bytes>` of the last record, or
/// `none`.
fn last_record_id(path: &Path) -> String {
    match last_record(path) {
        Some((at, b)) => {
            let h = b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3));
            format!("{at}:{}:{}:{h:016x}", b.len(), b[4])
        }
        None => "none".to_string(),
    }
}

/// Row F13. Two sources; 10 two-source ticks, then, armed, 50 more through
/// `Writer::wal_tick` (ts 11 to 60), each acknowledged by a `sync`. Then,
/// unarmed, a tick at ts 61 naming the first source and a source id the
/// archive does not hold: it must write nothing, and an error must name the
/// unknown id. The `U` line reports it; `scenario_verdict` judges it.
fn child_tick2(path: &Path) {
    let setup = (|| -> dendro::Result<_> {
        let mut archive = Writer::create(path, Box::new(Rows))?;
        let a = archive.add_source(seed("crash"))?;
        let b = archive.add_source(seed("crash2"))?;
        Ok((archive, a, b))
    })();
    let (mut archive, mut a, b) = match setup {
        Ok(x) => x,
        Err(e) => {
            say(&format!("X create {e}"));
            say("DONE");
            std::process::exit(0);
        }
    };
    let (ia, ib) = (a.source_id(), b.source_id());
    // The checker's mutation test: each source's rows as their own commit
    // (what v5's per-source fallback does), and the last tick's second half
    // never sent, so `check_tick2` must report a torn tick.
    let split = std::env::var("CRASHPROBE_MUTATE").as_deref() == Ok("tick2-split");
    let mut b = b;
    let mut two = |archive: &mut Writer, a: &mut SourceWriter, ts: i64| -> bool {
        if split {
            let first = a.wal(tick(ts)).and_then(|()| a.sync());
            let second = if ts == TICK2_LAST { Ok(()) } else { b.wal(tick(ts)).and_then(|()| b.sync()) };
            return match first.and(second) {
                Ok(()) => {
                    say(&format!("C {ts}"));
                    true
                }
                Err(e) => {
                    say(&format!("X {ts} split {e}"));
                    false
                }
            };
        }
        if let Err(e) = archive.wal_tick(vec![(ia, tick(ts)), (ib, tick(ts))]) {
            say(&format!("X {ts} wal_tick {e}"));
            return false;
        }
        match a.sync() {
            Ok(()) => {
                say(&format!("C {ts}"));
                true
            }
            Err(e) => {
                say(&format!("X {ts} sync {e}"));
                false
            }
        }
    };
    for ts in 1..=10 {
        two(&mut archive, &mut a, ts);
    }
    shim_arm(true);
    for ts in 11..=TICK2_LAST {
        two(&mut archive, &mut a, ts);
    }
    shim_arm(false);
    // The unknown source.
    let unknown = ia.max(ib) + 1000;
    let before = sizes(path);
    let last_before = last_record_id(path);
    let queued = archive.wal_tick(vec![(ia, tick(TICK2_LAST + 1)), (unknown, tick(TICK2_LAST + 1))]);
    let synced = a.sync();
    let after = sizes(path);
    let last_after = last_record_id(path);
    let written = match Archive::open(path) {
        Ok(db) => all_streams()
            .iter()
            .map(|s| {
                db.live_wal(ia, s)
                    .map(|rows| rows.iter().filter(|r| r.ts == TICK2_LAST + 1).count())
                    .map_err(|e| variant(&e))
            })
            .try_fold(0usize, |n, r| r.map(|c| n + c))
            .map_or_else(|v| format!("read-error({v})"), |n| n.to_string()),
        Err(e) => format!("open-error({e})"),
    };
    let err = match (&queued, &synced) {
        (Err(e), _) | (Ok(()), Err(e)) => e.to_string(),
        (Ok(()), Ok(())) => String::new(),
    };
    let names = !err.is_empty() && err.contains(&unknown.to_string());
    say(&format!(
        "U unknown={unknown} wal_tick={} sync={} error_names_source={names} known_rows_written={written} \
         size_before={} size_after={} wal_before={} wal_after={} last_before={last_before} last_after={last_after} format={}",
        if queued.is_ok() { "ok" } else { "err" },
        if synced.is_ok() { "ok" } else { "err" },
        before.0,
        after.0,
        before.1,
        after.1,
        version_of(path),
    ));
    if !err.is_empty() {
        say(&format!("U error: {err}"));
    }
    drop(two);
    std::mem::forget(b);
    say("DONE");
    wait_forever(archive, a);
}

const TICK2_LAST: i64 = 60;

/// Row L4. 1,000 ticks sealed every 100, `evict_before(801)` (eight of ten
/// segments dead), finalize, then, armed, the join, at which v6 rebases a
/// file whose dead bytes exceed 25% (FORMAT-v6 §10.6).
fn child_rebase(path: &Path) {
    let (mut archive, mut w) = match Writer::single(path, Box::new(Rows), seed("crash")) {
        Ok(x) => x,
        Err(e) => {
            say(&format!("X create {e}"));
            say("DONE");
            std::process::exit(0);
        }
    };
    for ts in 1..=1000 {
        commit(&mut w, ts);
        if ts % 100 == 0 {
            let _ = w.seal(all_streams());
        }
    }
    match w.evict_before(801).and_then(|e| w.sync().map(|()| e)) {
        Ok(e) => say(&format!("E segments={} wal_rows={}", e.segments, e.wal_rows)),
        Err(e) => say(&format!("X evict {e}")),
    }
    if let Err(e) = w.finalize((1000, 0)) {
        say(&format!("X finalize {e}"));
    }
    shim_arm(true);
    match archive.join() {
        Ok(()) => say("J ok"),
        Err(e) => say(&format!("J err {e}")),
    }
    shim_arm(false);
    say("DONE");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The input of `convert`: a finished archive written as v5 (sweep runs this
/// with `DENDRO_FORMAT=5`), 400 ticks sealed every 100 and 50 live.
fn convert_setup(path: &Path) {
    let (archive, mut w) = Writer::single(path, Box::new(Rows), seed("crash")).expect("create");
    for ts in 1..=450 {
        commit(&mut w, ts);
        if ts % 100 == 0 {
            w.seal(all_streams()).expect("seal");
        }
    }
    archive.finalize_single(w, (450, 0)).expect("finalize");
    say(&format!("FORMAT {}", version_of(path)));
}

/// Row C1 (k): armed, an in-place conversion (`ArchiveMut::open` of the v5
/// input sweep copied to `path`), then drop.
fn child_convert(path: &Path) {
    shim_arm(true);
    let r = ArchiveMut::open(path).map(drop);
    shim_arm(false);
    match r {
        Ok(()) => say(&format!("CONVERTED format={}", version_of(path))),
        Err(e) => say(&format!("X convert {e}")),
    }
    say("DONE");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

// ---------------------------------------------------------------- check

#[derive(Default)]
struct Read {
    rows: BTreeMap<String, Vec<i64>>,
    bad_content: usize,
    live_rows: usize,
    errors: Vec<String>,
    /// Reads that returned `Error::Evicted` and were retried after a refresh.
    evicted_retries: usize,
    /// Reads that returned `Error::Corrupt` (also in `errors`, so a failure).
    corrupt: usize,
    /// Reads that still returned `Error::Evicted` after three refreshes (in
    /// `errors`).
    evicted: usize,
}

impl Read {
    fn fail(&mut self, what: String, e: &dendro::Error) {
        match variant(e).as_str() {
            "Corrupt" => self.corrupt += 1,
            "Evicted" => self.evicted += 1,
            _ => {}
        }
        self.errors.push(format!("{what}: {}: {e}", variant(e)));
    }
}

/// Every row of the source labelled `source`, segments and live rows. A read
/// that returns `Error::Evicted` (v6, under a live writer) is retried after a
/// `refresh`; `Error::Corrupt` and any other error is recorded in `errors`.
fn collect(db: &mut Archive, source: &str) -> Read {
    let mut out = Read::default();
    let mut retries = 0;
    let sources = match retrying(db, &mut retries, read::catalog) {
        Ok(s) => s,
        Err(e) => {
            out.fail("catalog".to_string(), &e);
            out.evicted_retries = retries;
            return out;
        }
    };
    for src in sources {
        if src.labels.get("source").map(String::as_str) != Some(source) {
            continue;
        }
        for st in &src.streams {
            let k: usize = st.name.trim_start_matches('s').parse().unwrap_or(99);
            let mut got = Vec::new();
            match retrying(db, &mut retries, |db| db.read_segments(src.id, &st.name)) {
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
                                    got.push(ts);
                                }
                            }
                            Err(e) => out.errors.push(format!("{} seg {}: {e}", st.name, seg.seq)),
                        }
                    }
                }
                Err(e) => out.fail(format!("segments {}", st.name), &e),
            }
            match retrying(db, &mut retries, |db| db.live_wal(src.id, &st.name)) {
                Ok(rows) => {
                    out.live_rows += rows.len();
                    for r in rows {
                        if r.row != row_bytes(k, r.ts) {
                            out.bad_content += 1;
                        }
                        got.push(r.ts);
                    }
                }
                Err(e) => out.fail(format!("live {}", st.name), &e),
            }
            out.rows.entry(st.name.clone()).or_default().extend(got);
        }
    }
    out.evicted_retries = retries;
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
fn check(scenario: &str, path: &Path, acks: &BTreeSet<i64>, cutoff: i64, lines: &[String]) -> (bool, String) {
    // A kill before create's rename leaves nothing at the path (row F10: "a
    // valid archive or nothing"; `random` can be killed that early too). That
    // passes when nothing was acknowledged and `create` of the path then
    // succeeds; a `.dendro-create-*` file may remain.
    if matches!(scenario, "create" | "random") && path.symlink_metadata().is_err() {
        let recreate = match Writer::create(path, Box::new(Rows)).and_then(|mut a| a.join()) {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("error: {e}"),
        };
        let ok = acks.is_empty() && recreate == "ok";
        return (ok, format!("nothing_at_path acked={} recreate=[{recreate}] left={:?}", acks.len(), leftovers(path)));
    }
    let mut notes = Vec::new();
    let mut ok = true;
    let mut corrupt = 0;
    let mut evicted_retries = 0;
    // 1. A read-only open, before anything recovers the file.
    let (ro_rows, ro_verify) = match Archive::open(path) {
        Ok(mut db) => {
            let r = collect(&mut db, "crash");
            corrupt += r.corrupt;
            evicted_retries += r.evicted_retries;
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
    let mut extra_check = String::new();
    let (rows, full_verify, bad, errs, hidden) = match Archive::open(path) {
        Ok(mut db) => {
            let r = collect(&mut db, "crash");
            corrupt += r.corrupt;
            evicted_retries += r.evicted_retries;
            // Live rows every source returns, against the WAL rows `verify`
            // says the file holds (v5). Every source, not only "crash":
            // `tick2` and `addresume` write more than one.
            let live: usize = live_rows_all(&mut db).unwrap_or(r.live_rows);
            let held = db.verify(Depth::Quick).map(|rep| rep.wal_rows).unwrap_or(usize::MAX);
            // On v6 `verify` counts the catalog's live rows, the same rows
            // `live_wal` returns, so the difference is always 0 there; a
            // covered row is a live row at or below a segment's `last_ts`.
            let covered = covered_live_rows(&mut db).unwrap_or(0);
            let hidden = held.saturating_sub(live).max(covered) as i64;
            // The scenario's own check of the recovered archive.
            let (extra_ok, line) = match scenario {
                "addresume" => check_addresume(&db, lines),
                "tick2" => check_tick2(&mut db, acks),
                "ioerr" => check_ioerr(&r, lines),
                _ => (true, String::new()),
            };
            if !extra_ok {
                ok = false;
            }
            extra_check = line;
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
    // Its tick must read back: a next writer that appended after a torn tail
    // without truncating it would leave its record where no read reaches
    // (row C2's mutation).
    // An `flock` is shared with a child that another sweep worker forks
    // while this worker holds the lock, until the child execs (FORMAT-v6
    // §8.1), so the open can meet a transient `InUse`. Retry it for up to
    // a second and report the retries; a lock still held after that fails.
    let mut inuse_retries = 0usize;
    let next = (|| -> dendro::Result<()> {
        let mut archive = loop {
            match Writer::open(path, Box::new(Rows)) {
                Err(e) if variant(&e) == "InUse" && inuse_retries < 50 => {
                    inuse_retries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                r => break r?,
            }
        };
        let mut w = archive.add_source(seed("next"))?;
        w.wal(tick(1))?;
        w.sync()?;
        drop(w);
        archive.join()?;
        let mut db = Archive::open(path)?;
        let r = collect(&mut db, "next");
        let n: usize = r.rows.values().map(|v| v.iter().filter(|ts| **ts == 1).count()).sum();
        if n != STREAMS || !r.errors.is_empty() {
            return Err(dendro::Error::Message(format!(
                "the next writer's tick reads back in {n} of {STREAMS} streams ({:?})",
                r.errors
            )));
        }
        Ok(())
    })();
    if inuse_retries > 0 {
        notes.push(format!("next writer retried InUse {inuse_retries} time(s)"));
    }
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
    // After the next writer: a v6 rebase or conversion leaves only the
    // archive; a stale `<path>.dendro-rebase` or `.dendro-convert-*` is
    // removed by the next writing open (FORMAT-v6 §10.6, §14.3).
    if matches!(scenario, "rebase" | "convert") {
        let left = leftovers(path);
        if !left.is_empty() {
            notes.push(format!("left beside the archive: {left:?}"));
            ok = false;
        }
    }
    if corrupt > 0 {
        ok = false;
    }
    let line = format!(
        "acked={} acked_max={} present_max={} missing={missing} unacked_present={extra} dups={dups} \
         bad_content={bad} hidden_wal_rows={hidden} corrupt={corrupt} evicted_retries={evicted_retries} \
         ro_open_verify=[{ro_verify}] recover=[{recover}] full_verify=[{full_verify}] \
         next_writer=[{next}] recreate=[{recreate}] verify_after_next=[{after}]{}{extra_check} errors={:?} notes={:?}",
        acks.len(),
        acks.iter().max().copied().unwrap_or(0),
        if present_max == i64::MIN { 0 } else { present_max },
        if extra_check.is_empty() { "" } else { " " },
        errs,
        notes
    );
    (ok, line)
}

/// Live rows of every source and stream, as readers see them.
fn live_rows_all(db: &mut Archive) -> dendro::Result<usize> {
    let mut retries = 0;
    let sources = retrying(db, &mut retries, read::catalog)?;
    let mut n = 0;
    for src in sources {
        for st in &src.streams {
            n += retrying(db, &mut retries, |db| db.live_wal(src.id, &st.name))?.len();
        }
    }
    Ok(n)
}

/// Live rows, over every source and stream, at or below the `last_ts` of the
/// stream's newest segment: rows a seal should have retired in the commit
/// that wrote the segment (a half-applied seal, row L1).
fn covered_live_rows(db: &mut Archive) -> dendro::Result<usize> {
    let mut retries = 0;
    let sources = retrying(db, &mut retries, read::catalog)?;
    let mut n = 0;
    for src in sources {
        for st in &src.streams {
            let segs = retrying(db, &mut retries, |db| db.segments_overlapping(src.id, &st.name, i64::MIN, i64::MAX))?;
            let Some(top) = segs.iter().map(|g| g.meta.last_ts).max() else { continue };
            let live = retrying(db, &mut retries, |db| db.live_wal(src.id, &st.name))?;
            n += live.iter().filter(|r| r.ts <= top).count();
        }
    }
    Ok(n)
}

/// Files in the archive's directory whose names start with the archive's,
/// other than the archive itself and v5's `-wal`, `-shm` and `-lock`.
fn leftovers(path: &Path) -> Vec<String> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return vec![];
    };
    let name = name.to_string_lossy().to_string();
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with(&name) && n != name && !["-wal", "-shm", "-lock"].iter().any(|s| n == format!("{name}{s}")) {
            out.push(n);
        }
    }
    out
}

/// Row F8: the source `add_source` made is absent, or present with its
/// session, encoder, heartbeat interval and beat; the resumed source's
/// `complete = 0`, second session entry and raised beat (its heartbeat
/// above the `FINALIZED beat=` the child printed) are all present or all
/// absent.
fn check_addresume(db: &Archive, lines: &[String]) -> (bool, String) {
    let before: Option<i64> = lines
        .iter()
        .find_map(|l| l.strip_prefix("FINALIZED beat="))
        .and_then(|v| v.parse().ok());
    let sources = match db.read_sources() {
        Ok(s) => s,
        Err(e) => return (false, format!("sources=[error {e}]")),
    };
    let label = |s: &dendro::archive::SourceRow| s.meta.labels.get("source").cloned().unwrap_or_default();
    let sessions = |s: &dendro::archive::SourceRow| {
        s.meta
            .metadata
            .get(dendro::keys::WRITER_SESSIONS)
            .map_or(0, |v| v.matches("\"session\"").count())
    };
    let mut ok = true;
    let added = match sources.iter().find(|s| label(s) == "added") {
        None => "absent".to_string(),
        Some(s) => {
            let mut lacks = Vec::new();
            if sessions(s) != 1 {
                lacks.push(format!("sessions={}", sessions(s)));
            }
            if !s.meta.metadata.contains_key(dendro::keys::ENCODER) {
                lacks.push("encoder".to_string());
            }
            if s.heartbeat_interval_ns.is_none() {
                lacks.push("heartbeat_interval".to_string());
            }
            if s.heartbeat.is_none() {
                lacks.push("beat".to_string());
            }
            if lacks.is_empty() {
                "complete".to_string()
            } else {
                ok = false;
                format!("TORN(lacks {})", lacks.join(","))
            }
        }
    };
    let resumed = match sources.iter().find(|s| label(s) == "crash") {
        None => {
            ok = false;
            "MISSING".to_string()
        }
        Some(s) => {
            let n = sessions(s);
            // Unknown when the child could not read the beat before the
            // resume (`FINALIZED beat=none`); then only `complete` and the
            // sessions are judged, and the line says `beat_before=none`.
            let beat_raised = match (before, s.heartbeat) {
                (Some(b), Some(h)) => Some(h > b),
                (Some(_), None) => Some(false),
                (None, _) => None,
            };
            match (s.complete, n, beat_raised) {
                (true, 1, Some(false)) => "not-resumed".to_string(),
                (false, 2, Some(true)) => "resumed".to_string(),
                (true, 1, None) => "not-resumed,beat_before=none".to_string(),
                (false, 2, None) => "resumed,beat_before=none".to_string(),
                (c, n, b) => {
                    ok = false;
                    format!("TORN(complete={c},sessions={n},beat_raised={b:?})")
                }
            }
        }
    };
    (ok, format!("added=[{added}] resumed=[{resumed}]"))
}

/// Rows L5 and L6: the writer's `dropped_ticks` equals the ticks it accepted
/// (`wal` returned `Ok`) that are not in the file, and once it has dropped 30
/// in a row some call reports the consecutive-failure error. Judged when the
/// child reached its `D` line; the error is required only when 30 or more
/// ticks were dropped.
fn check_ioerr(r: &Read, lines: &[String]) -> (bool, String) {
    let Some(dropped) = lines.iter().find_map(|l| l.strip_prefix("D dropped=")).and_then(|v| v.parse::<usize>().ok()) else {
        return (true, "ioerr=[not reached]".to_string());
    };
    let refused: BTreeSet<i64> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("X ")?.split_once(" wal ").map(|(ts, _)| ts.parse().ok()))
        .flatten()
        .collect();
    let present: BTreeSet<i64> = r.rows.get("s0").map(|v| v.iter().copied().collect()).unwrap_or_default();
    let accepted_absent = (1..=300).filter(|ts| !refused.contains(ts) && !present.contains(ts)).count();
    let reported = lines.iter().any(|l| l.starts_with("X ") && l.contains("consecutive"));
    let ok = dropped == accepted_absent && (dropped < 30 || reported);
    (
        ok,
        format!(
            "ioerr=[dropped_ticks={dropped} accepted_not_in_file={accepted_absent} refused_by_wal={} limit_error_reported={reported}]",
            refused.len()
        ),
    )
}

/// Row F13: every tick 1 to `TICK2_LAST` has rows in all four streams of
/// both sources, or in none of either; and every acknowledged tick is in the
/// second source too (the common check covers the first).
fn check_tick2(db: &mut Archive, acks: &BTreeSet<i64>) -> (bool, String) {
    let a = collect(db, "crash");
    let b = collect(db, "crash2");
    let mut ok = a.errors.is_empty() && b.errors.is_empty();
    let has = |r: &Read, ts: i64| {
        all_streams().iter().filter(|s| r.rows.get(*s).is_some_and(|v| v.contains(&ts))).count()
    };
    let mut torn = Vec::new();
    let mut missing_b = 0;
    for ts in 1..=TICK2_LAST {
        let (na, nb) = (has(&a, ts), has(&b, ts));
        if !((na == STREAMS && nb == STREAMS) || (na == 0 && nb == 0)) {
            torn.push(format!("{ts}:{na}/{nb}"));
        }
        if acks.contains(&ts) && nb != STREAMS {
            missing_b += 1;
        }
    }
    if !torn.is_empty() || missing_b > 0 {
        ok = false;
    }
    (
        ok,
        format!(
            "tick2=[torn_ticks={} missing_second_source={missing_b} first_torn={:?} errors={}]",
            torn.len(),
            torn.first(),
            a.errors.len() + b.errors.len()
        ),
    )
}

/// What a scenario's child reported, judged: rows F1's refusals and F13's
/// unknown-source tick. `None` when the scenario reports nothing of its own
/// or the child was killed before it; a child that reached `DONE` without
/// the lines fails.
fn scenario_verdict(scenario: &str, lines: &[String], shim_given: bool) -> Option<(bool, String)> {
    let done = lines.iter().any(|l| l == "DONE");
    match scenario {
        "refused-open" => {
            let r: Vec<&String> = lines.iter().filter(|l| l.starts_with("R ")).collect();
            if r.is_empty() {
                return done.then(|| (false, "refusals=[child reached DONE with no R lines]".to_string()));
            }
            let mut bad = Vec::new();
            for l in &r {
                let f: Vec<&str> = l.splitn(4, ' ').collect();
                let (who, what, result) = (f.get(1).copied().unwrap_or(""), f.get(2).copied().unwrap_or(""), f.get(3).copied().unwrap_or(""));
                let good = match (who, what) {
                    ("thread", _) => result.starts_with("ok"),
                    (_, "archivemut-open" | "writer-open") => result == "refused-InUse",
                    // With a shim given, its counts must be numbers: `n/a`
                    // means it did not load, and the control must be positive.
                    ("second-process", "counted_calls") => result == "0" || (!shim_given && result == "n/a"),
                    ("same-process", "control_calls") => {
                        result.parse::<i64>().is_ok_and(|n| n > 0) || (!shim_given && result == "n/a")
                    }
                    // Taken while the writer is idle (`child_refused_open`).
                    ("same-process", "counted_calls") => result == "0" || (!shim_given && result == "n/a"),
                    _ => false,
                };
                if !good {
                    bad.push(format!("{who} {what} {result}"));
                }
            }
            // Seven results from this process and three from the peer.
            if r.len() < 10 {
                bad.push(format!("only {} of 10 results", r.len()));
            }
            Some((bad.is_empty(), format!("refusals=[{}]", if bad.is_empty() { "all ok".to_string() } else { bad.join("; ") })))
        }
        "tick2" => {
            let Some(u) = lines.iter().find(|l| l.starts_with("U unknown=")) else {
                return done.then(|| (false, "unknown_source=[child reached DONE with no U line]".to_string()));
            };
            let field = |k: &str| {
                u.split(' ').find_map(|f| f.strip_prefix(&format!("{k}="))).unwrap_or("").to_string()
            };
            let mut ok = field("known_rows_written") == "0" && field("error_names_source") == "true";
            // One file on v6, so its size must not move and its last record
            // must be the same record, byte for byte; v5's tick lands in the
            // `-wal` and is judged by its rows.
            if field("format") == "v6"
                && (field("size_before") != field("size_after")
                    || field("last_before") == "none"
                    || field("last_before") != field("last_after"))
            {
                ok = false;
            }
            Some((ok, format!("unknown_source=[{}]", u.trim_start_matches("U "))))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- sweep

struct ScenarioEnv {
    files: &'static str,
    ops: &'static str,
    mode: &'static str,
    cutoff: i64,
    /// Every call of the trace is a fault point, not 80 spread over it (the
    /// rows that say "at every write and sync").
    every: bool,
    /// Counting starts at process start (FAULT_ARMED=1), not at shim_arm.
    armed_at_start: bool,
    /// Refused unless a fresh archive made by this build sniffs as v6.
    v6_only: bool,
    /// No fault points by default: the trace run (never acts, killed at
    /// DONE) is the test.
    trace_only: bool,
}

const OLD_OPS: &str = "write,sync,trunc";
const ALL_OPS: &str = "write,sync,trunc,name";

fn scenario_env(s: &str) -> ScenarioEnv {
    let base = ScenarioEnv {
        files: "any",
        ops: OLD_OPS,
        mode: "kill",
        cutoff: i64::MIN,
        every: false,
        armed_at_start: false,
        v6_only: false,
        trace_only: false,
    };
    // The fixed-v5 entry's v5 runs use this probe as it was at 3dc5c1b, whose
    // scenarios count the classes they counted at fd5f378. Here `create` and
    // `seal` count all four, since Gate 1's rows F10 and L1 need create's
    // rename and directory sync.
    match s {
        "create" => ScenarioEnv { armed_at_start: true, ops: ALL_OPS, ..base },
        "seal" => ScenarioEnv { ops: ALL_OPS, ..base },
        "checkpoint" => ScenarioEnv { files: "main", ..base },
        "vacuum" => ScenarioEnv { cutoff: 901, ..base },
        "ioerr" => ScenarioEnv { ops: "sync", mode: "eio", ..base },
        "refused-open" => ScenarioEnv { ops: ALL_OPS, trace_only: true, ..base },
        "addresume" => ScenarioEnv { ops: ALL_OPS, every: true, ..base },
        "tick2" => ScenarioEnv { ops: ALL_OPS, every: true, ..base },
        "index" => ScenarioEnv { ops: ALL_OPS, v6_only: true, ..base },
        "punch" => ScenarioEnv { ops: ALL_OPS, cutoff: 901, v6_only: true, ..base },
        // Ticks 1 to 800 are evicted before the armed window.
        "rebase" => ScenarioEnv { ops: ALL_OPS, cutoff: 801, every: true, v6_only: true, ..base },
        "convert" => ScenarioEnv { ops: ALL_OPS, every: true, v6_only: true, ..base },
        "random" => ScenarioEnv { ops: ALL_OPS, ..base },
        other => {
            eprintln!("unknown scenario {other}; see the README for the list");
            std::process::exit(2);
        }
    }
}

/// FAULT_MODE as the child will see it.
fn fault_mode(env: &ScenarioEnv) -> String {
    std::env::var("FAULT_MODE").unwrap_or_else(|_| env.mode.to_string())
}

struct Outcome {
    acks: BTreeSet<i64>,
    lines: Vec<String>,
    signalled: bool,
}

fn run_child(scenario: &str, path: &Path, shim: &Path, at: u64, log: &Path) -> Outcome {
    run_child_killed(scenario, path, shim, at, log, None)
}

/// `run_child`, with the child also sent SIGKILL after `kill_after` (row C2).
fn run_child_killed(scenario: &str, path: &Path, shim: &Path, at: u64, log: &Path, kill_after: Option<Duration>) -> Outcome {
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
        .env("FAULT_MODE", fault_mode(&env))
        .env("FAULT_AT", at.to_string())
        .env("FAULT_LOG", log)
        .env("FAULT_ARMED", if env.armed_at_start { "1" } else { "0" })
        .env("RUST_LOG", "warn")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");
    if let Some(d) = kill_after {
        let pid = child.id() as libc::pid_t;
        std::thread::spawn(move || {
            std::thread::sleep(d);
            // SAFETY: kill(2) on the child's pid; it is not reaped until the
            // parent's wait below, so the pid is not reused before this.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        });
    }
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

/// For a `SHORT=` line of the shim's log: whether the half write is the end
/// of its file, so the file ends in a torn write. `yes` when the half write
/// wrote at least one byte, the file's length is the write's offset plus
/// the bytes written, and the full write would have reached past it; `no` when the file runs past the half write
/// (the rest of the range holds older bytes); `n/a` for a write with no
/// offset. Read before anything reopens the file.
fn torn_final(path: &Path, line: &str) -> String {
    let f: Vec<&str> = line.split(' ').collect();
    let num = |k: &str| f.iter().find_map(|x| x.strip_prefix(k)).and_then(|v| v.parse::<i64>().ok());
    let (Some(off), Some(len), Some(written)) = (num("off="), num("len="), num("SHORT=")) else {
        return "n/a".to_string();
    };
    if off < 0 {
        return "n/a".to_string();
    }
    let suffix = f.get(2).copied().unwrap_or("(main)");
    let file = if suffix == "(main)" {
        path.to_path_buf()
    } else {
        let mut p = path.as_os_str().to_os_string();
        p.push(suffix);
        PathBuf::from(p)
    };
    let size = std::fs::metadata(&file).map(|m| m.len() as i64).unwrap_or(-1);
    let torn = written > 0 && size == off + written && written < len;
    format!("{} file={} off={off} len={len} written={written} size={size}", if torn { "yes" } else { "no" }, suffix)
}

/// The bytes of a shim log line's `head=` field (a write's first bytes).
fn head_bytes(line: &str) -> Option<Vec<u8>> {
    let h = line.split(' ').find_map(|f| f.strip_prefix("head="))?;
    (0..h.len() / 2).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()).collect()
}

/// The v6 record kind of a logged write that starts a record (FORMAT-v6
/// §2.2: `sync` "DNDR" at 0, `kind` at 4): 2 `Commit`, 3 `Index`, ...
fn record_kind(line: &str) -> Option<u8> {
    let b = head_bytes(line)?;
    (b.len() >= 5 && &b[0..4] == b"DNDR").then(|| b[4])
}

/// The `index_offset` field (bytes 16 to 23) of a logged record write.
fn record_index_offset(line: &str) -> Option<u64> {
    let b = head_bytes(line)?;
    (b.len() >= 24 && &b[0..4] == b"DNDR").then(|| u64::from_le_bytes(b[16..24].try_into().unwrap()))
}

fn field_num(line: &str, key: &str) -> Option<i64> {
    line.split(' ').find_map(|f| f.strip_prefix(key)).and_then(|v| v.parse().ok())
}

/// The shim log's operation (second field) is one of the classes Gate 1
/// makes a fault point with its neighbours: sync, truncate (`fallocate`
/// included) and name.
fn is_bracketed_op(line: &str) -> bool {
    matches!(
        line.split(' ').nth(1).unwrap_or(""),
        "fsync" | "fdatasync" | "ftruncate" | "fallocate" | "rename" | "renameat" | "renameat2" | "link" | "linkat"
            | "unlink" | "unlinkat"
    )
}

/// Row L3, from one child's shim log: the eviction commit is the first
/// `Commit` written to the archive in the window that is longer than a sync
/// marker (64 bytes); its `index_offset` is the last `Index` written before
/// it. Counts the punches that ran (not the call the fault hit) on the
/// archive file, before any rename onto the archive (a rebase replaces the
/// file, and offsets after it are in the new file), whose range reaches past
/// the start of that `Index`: bytes between it and the eviction commit, which
/// a punch before the next `Index` would leave as zeros inside the log. Returns `(index_offset, punches, punches after it,
/// rebased)`, or `None` when the log holds no eviction commit.
fn fmt_punch(p: Option<(u64, usize, usize, bool)>) -> String {
    match p {
        Some((at, punches, after, rebased)) => {
            format!("index_before_eviction={at} punches={punches} after_index={after} rebased={rebased}")
        }
        None => "no eviction commit in the log".to_string(),
    }
}

fn punches_after_index(log: &str) -> Option<(u64, usize, usize, bool)> {
    let lines: Vec<&str> = log.lines().collect();
    let evict = lines.iter().position(|l| {
        l.split(' ').nth(2) == Some("(main)") && record_kind(l) == Some(2) && field_num(l, "len=").is_some_and(|n| n > 64)
    })?;
    let at = record_index_offset(lines[evict])?;
    let (mut punches, mut after, mut rebased) = (0, 0, false);
    for l in &lines[evict..] {
        if l.contains(" to=(main)") {
            rebased = true;
            break;
        }
        let acted = l.ends_with(" KILL") || l.ends_with(" EIO") || l.contains(" SHORT=");
        if l.split(' ').nth(1) == Some("fallocate") && l.contains("PUNCH_HOLE") && l.split(' ').nth(2) == Some("(main)") && !acted {
            punches += 1;
            let end = field_num(l, "off=").zip(field_num(l, "len=")).map(|(o, n)| o + n);
            if end.is_some_and(|e| e > 0 && e as u64 > at) {
                after += 1;
            }
        }
    }
    Some((at, punches, after, rebased))
}

/// Refuse a v6-only scenario unless an archive this build creates sniffs as
/// `Stamped { version: 6 }`.
fn require_v6(scenario: &str, dir: &Path) {
    let probe = dir.join(format!("{scenario}-format-probe.dendro"));
    remove(&probe);
    let made = Writer::create(&probe, Box::new(Rows)).and_then(|mut a| a.join());
    let found = version_of(&probe);
    let v6 = made.is_ok() && is_v6(&probe);
    remove(&probe);
    if !v6 {
        eprintln!(
            "scenario {scenario} runs only against v6: an archive this build creates sniffs as {found}{}. \
             Build the probe against a v6 checkout (on the measurement branch, with DENDRO_FORMAT=6).",
            made.err().map(|e| format!(" (create failed: {e})")).unwrap_or_default()
        );
        std::process::exit(3);
    }
}

/// `convert`'s input: a finished v5 archive, made once by a child with
/// DENDRO_FORMAT=5, and the ticks it acknowledged. With `CRASHPROBE_V5_BIN`
/// set, the child is that binary instead: this probe built against a v5
/// dendro (the commit before the v6 stages, 3dc5c1b), for a v6 build that
/// cannot write v5.
fn convert_template(dir: &Path) -> (PathBuf, BTreeSet<i64>) {
    let template = dir.join("convert-template.dendro");
    remove(&template);
    let exe = std::env::var_os("CRASHPROBE_V5_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().expect("exe"));
    let out = Command::new(exe)
        .arg("convert-setup")
        .arg(&template)
        .env("DENDRO_FORMAT", "5")
        .env_remove("LD_PRELOAD")
        .output()
        .expect("convert-setup");
    let text = String::from_utf8_lossy(&out.stdout);
    let acks: BTreeSet<i64> = text.lines().filter_map(|l| l.strip_prefix("C ")).filter_map(|t| t.parse().ok()).collect();
    let found = version_of(&template);
    if !out.status.success() || found != "v5" {
        eprintln!(
            "convert needs a v5 input: convert-setup with DENDRO_FORMAT=5 made {found} (status {}). \
             This build cannot write v5 at create.",
            out.status
        );
        std::process::exit(3);
    }
    (template, acks)
}

fn copy_archive(from: &Path, to: &Path) {
    remove(to);
    for suffix in ["", "-wal"] {
        let mut a = from.as_os_str().to_os_string();
        a.push(suffix);
        let mut b = to.as_os_str().to_os_string();
        b.push(suffix);
        if Path::new(&a).exists() {
            std::fs::copy(&a, &b).expect("copy the v5 input");
        }
    }
}

fn sweep(scenario: &str, dir: &Path, shim: &Path, points: Option<&str>) {
    let env = scenario_env(scenario);
    std::fs::create_dir_all(dir).expect("dir");
    // The shim matches the resolved path of each descriptor, so the prefix it
    // is given must be absolute and symlink-free or it counts nothing.
    let dir = &std::fs::canonicalize(dir).expect("canonicalize dir");
    if env.v6_only {
        require_v6(scenario, dir);
    }
    let template = if scenario == "convert" { Some(convert_template(dir)) } else { None };
    let prepare = |path: &Path| {
        remove(path);
        if let Some((t, _)) = &template {
            copy_archive(t, path);
        }
    };
    let acks_of = |o: &Outcome| {
        let mut a = o.acks.clone();
        if let Some((_, t)) = &template {
            a.extend(t.iter().copied());
        }
        a
    };
    let mode = fault_mode(&env);
    // Trace: armed, never acts, logs every counted call.
    let trace_path = dir.join(format!("{scenario}-trace.dendro"));
    let trace_log = dir.join(format!("{scenario}-trace.log"));
    prepare(&trace_path);
    let _ = std::fs::remove_file(&trace_log);
    let trace_started = Instant::now();
    let t = run_child(scenario, &trace_path, shim, 0, &trace_log);
    let trace_secs = trace_started.elapsed().as_secs_f64();
    let calls = std::fs::read_to_string(&trace_log).unwrap_or_default();
    let k = calls.lines().count() as u64;
    println!("TRACE scenario={scenario} mode={mode} counted_calls={k} acked={} child_lines={:?}", t.acks.len(), t.lines);
    // refused-open without points is not stopped here: an empty trace means
    // the shim did not load or matched nothing, and its check then fails
    // with `same-process control_calls 0` (or `n/a`).
    if k == 0 && shim.exists() && !(env.trace_only && points.is_none()) {
        eprintln!("the shim counted no calls on {}: every point would pass unreached", dir.display());
        std::process::exit(2);
    }
    // A positive control with an empty trace means the shim loaded and
    // counted calls but wrote no line to `FAULT_LOG`.
    let control_calls = t.lines.iter().find_map(|l| l.strip_prefix("R same-process control_calls ")?.parse::<u64>().ok());
    if k == 0 && control_calls.is_some_and(|n| n > 0) {
        eprintln!("the shim counted calls but wrote none to {}", trace_log.display());
        std::process::exit(2);
    }
    let (mut ok, mut line) = check(scenario, &trace_path, &acks_of(&t), env.cutoff, &t.lines);
    if let Some((vok, v)) = scenario_verdict(scenario, &t.lines, shim.exists()) {
        ok &= vok;
        line = format!("{v} {line}");
    }
    println!("TRACE_CHECK ok={ok} {line}");
    let mut trace_failed = !ok;
    // Row C2: CRASHPROBE_RUNS runs (default 100), each killed after a
    // random delay up to the trace's duration and, with the shim in `short`
    // or `kill` mode, at a random call of the trace. The seed is printed.
    let seed = std::env::var("CRASHPROBE_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| now_ns() as u64 | 1);
    let mut rng = seed;
    let mut next_rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let random_plan: BTreeMap<u64, (u64, Duration)> = if scenario == "random" {
        let runs: u64 = std::env::var("CRASHPROBE_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
        println!("RANDOM seed={seed} runs={runs} trace_secs={trace_secs:.2}");
        (1..=runs)
            .map(|i| {
                let at = if k > 0 { 1 + next_rand() % k } else { 0 };
                let ms = next_rand() % ((trace_secs * 1000.0) as u64).max(1);
                (i, (at, Duration::from_millis(ms)))
            })
            .collect()
    } else {
        BTreeMap::new()
    };
    let ns: Vec<u64> = match points {
        None if scenario == "random" => random_plan.keys().copied().collect(),
        Some(p) => p.split(',').map(|s| s.parse().unwrap()).collect(),
        None if env.trace_only => vec![],
        None => {
            // Gate 1's rule: calls 1 to 20, 60 more spread over the rest,
            // every sync, truncate (`fallocate` included) and name call with
            // the call before and after it, and the control after the last.
            let max = 80u64;
            if k < max || env.every {
                (1..=k + 1).collect()
            } else {
                let mut v: BTreeSet<u64> = (1..=20).collect();
                for i in 0..(max - 20) {
                    v.insert(21 + i * (k - 20) / (max - 20));
                }
                for l in calls.lines() {
                    if is_bracketed_op(l) {
                        if let Some(n) = l.split(' ').next().and_then(|n| n.parse::<u64>().ok()) {
                            v.extend([n.saturating_sub(1).max(1), n, n + 1]);
                        }
                    }
                }
                v.insert(k + 1);
                v.into_iter().filter(|n| *n <= k + 1).collect()
            }
        }
    };
    // CRASHPROBE_PLAN=1: report the points the sweep would run, and stop.
    if std::env::var_os("CRASHPROBE_PLAN").is_some() {
        let ops: BTreeMap<&str, usize> = calls.lines().fold(BTreeMap::new(), |mut m, l| {
            *m.entry(l.split(' ').nth(1).unwrap_or("?")).or_default() += 1;
            m
        });
        println!("PLAN scenario={scenario} mode={mode} counted_calls={k} points={} ops={ops:?}", ns.len());
        return;
    }
    // Row L3: what the trace's punches were (reported; the requirement is
    // judged on the kill points below).
    if scenario == "punch" {
        println!("TRACE_PUNCH {}", fmt_punch(punches_after_index(&calls)));
    }
    let workers: usize = std::env::var("CRASHPROBE_JOBS").ok().and_then(|v| v.parse().ok()).unwrap_or(1).max(1);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let tally = std::sync::Mutex::new((0usize, 0usize, 0usize, 0usize, 0usize));
    let run_point = |n: u64| {
        let path = dir.join(format!("{scenario}-{n}.dendro"));
        let log = dir.join(format!("{scenario}-{n}.log"));
        prepare(&path);
        let _ = std::fs::remove_file(&log);
        let o = match random_plan.get(&n) {
            Some(&(at, after)) => run_child_killed(scenario, &path, shim, at, &log, Some(after)),
            None => run_child(scenario, &path, shim, n, &log),
        };
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        let at_call = log_text
            .lines()
            .find(|l| l.ends_with(" KILL") || l.ends_with(" EIO") || l.contains(" SHORT="))
            .unwrap_or("(not reached)")
            .to_string();
        let torn = if at_call.contains(" SHORT=") { torn_final(&path, &at_call) } else { "n/a".to_string() };
        let torn_yes = torn.starts_with("yes");
        // Row L2: the torn final write is an `Index` record.
        let torn_index = torn_yes && record_kind(&at_call) == Some(3);
        let punch = (scenario == "punch").then(|| punches_after_index(&log_text));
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
        let (mut ok, mut line) = check(scenario, &path, &acks_of(&o), env.cutoff, &o.lines);
        if let Some((vok, v)) = scenario_verdict(scenario, &o.lines, shim.exists()) {
            ok &= vok;
            line = format!("{v} {line}");
        }
        let kind = record_kind(&at_call).map_or(String::new(), |k| format!(" fault_record_kind={k}"));
        let punch_line = punch.map_or(String::new(), |p| format!(" punch=[{}]", fmt_punch(p)));
        {
            let mut t = tally.lock().unwrap();
            if ok { t.0 += 1 } else { t.1 += 1 }
            t.2 += torn_yes as usize;
            t.3 += torn_index as usize;
            t.4 += punch.flatten().is_some_and(|(_, _, after, _)| after > 0) as usize;
            println!(
                "RUN scenario={scenario} mode={mode} n={n} ok={ok} killed={} fault=[{at_call}]{kind} torn_final_write=[{torn}]{punch_line} child={:?} {line}",
                o.signalled, o.lines
            );
        }
        // Keep failures for inspection; remove passes to bound disk use.
        if ok {
            remove(&path);
            let _ = std::fs::remove_file(&log);
        }
    };
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&n) = ns.get(i) else { break };
                run_point(n);
            });
        }
    });
    let (mut pass, mut fail, torn_points, torn_index_points, l3_points) = tally.into_inner().unwrap();
    if env.trace_only && points.is_none() {
        // The trace run is the test: count it.
        if trace_failed { fail += 1 } else { pass += 1 }
        trace_failed = false;
    }
    // The scenario's requirement on the sweep as a whole: L2 needs a `short`
    // point that left a torn final `Index`; L3 needs a point (or the trace)
    // at which a punch ran after the last `Index` written before the
    // eviction commit.
    let requirement = match (scenario, mode.as_str()) {
        // Both are read from the shim's log; without it there is nothing to judge.
        ("index", "short") | ("punch", _) if !shim.exists() => " requirement=[n/a without the shim]".to_string(),
        ("index", "short") => format!(" requirement=[{} torn_final_index={torn_index_points}]", if torn_index_points > 0 { "ok" } else { "FAILED" }),
        ("punch", _) => format!(" requirement=[{} punch_after_index_points={l3_points}]", if l3_points > 0 { "ok" } else { "FAILED" }),
        _ => String::new(),
    };
    println!(
        "SUMMARY scenario={scenario} mode={mode} pass={pass} fail={fail} torn_final_writes={torn_points} torn_final_index={torn_index_points}{requirement}{}",
        if trace_failed { " trace_check=FAILED" } else { "" }
    );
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

/// One pass of a two-user reader. `Ok(None)` is a pass whose only errors
/// were `Error::Evicted` after three refreshes (v6 under a live writer):
/// counted apart, as neither sound nor unsound. `Error::Corrupt` is unsound.
fn scan(db: &mut Archive) -> Result<Option<usize>, String> {
    let r = collect(db, "crash");
    if r.bad_content > 0 {
        return Err(format!("{} rows with wrong content", r.bad_content));
    }
    if !r.errors.is_empty() {
        if r.evicted == r.errors.len() {
            return Ok(None);
        }
        return Err(r.errors[0].clone());
    }
    Ok(Some(r.rows.values().map(Vec::len).sum()))
}

fn twouser_read(path: &Path, secs: u64, reopen: bool) {
    let start = Instant::now();
    let mut held = if reopen { None } else { Some(Archive::open(path).expect("first open")) };
    let mut passes = 0u64;
    let mut sound = 0u64;
    let mut evicted = 0u64;
    let mut failures: BTreeMap<String, u64> = BTreeMap::new();
    let mut open_errors: BTreeMap<String, u64> = BTreeMap::new();
    while start.elapsed() < Duration::from_secs(secs) {
        let mut fresh;
        let db = if reopen {
            match Archive::open(path) {
                Ok(db) => {
                    fresh = db;
                    &mut fresh
                }
                Err(e) => {
                    *open_errors.entry(e.to_string()).or_default() += 1;
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
        } else {
            held.as_mut().unwrap()
        };
        passes += 1;
        // `verify` under a live writer may return `Evicted` (the file changed
        // under it, for example by a rebase), which tells the reader to
        // refresh: counted with the evicted passes, not as unsound.
        let v = match db.verify(Depth::Quick) {
            Ok(r) if r.problems.is_empty() => "ok".to_string(),
            Ok(r) => format!("{} problem(s): {:?}", r.problems.len(), r.problems.first()),
            Err(dendro::Error::Evicted { .. }) => "evicted".to_string(),
            Err(e) => format!("verify error: {e}"),
        };
        let s = scan(db);
        match (&v[..], &s) {
            ("ok", Ok(Some(_))) => sound += 1,
            ("ok", Ok(None)) => evicted += 1,
            ("evicted", Ok(_)) => evicted += 1,
            _ => {
                let key = if v != "ok" { v.clone() } else { s.clone().unwrap_err() };
                let key: String = key.chars().take(160).collect();
                *failures.entry(key).or_default() += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    held.take();
    println!(
        "READER reopen={reopen} passes={passes} sound={sound} evicted={evicted} unsound={}",
        passes - sound - evicted
    );
    for (k, v) in failures {
        println!("READER failure x{v}: {k}");
    }
    for (k, v) in open_errors {
        println!("READER open refused x{v}: {k}");
    }
}

// ---------------------------------------------------------------- held view

/// One read of every row of the source labelled `crash` through `db`, with
/// no refresh: `Ok(rows per stream)`, or `Err(variant)` of the first error.
/// Rows whose bytes are not the bytes written are an `Err("WrongBytes")`.
fn read_view(db: &Archive) -> Result<BTreeMap<String, Vec<i64>>, String> {
    let mut out = BTreeMap::new();
    let sources = read::catalog(db).map_err(|e| variant(&e))?;
    for src in sources.iter().filter(|s| s.labels.get("source").map(String::as_str) == Some("crash")) {
        for st in &src.streams {
            let k: usize = st.name.trim_start_matches('s').parse().unwrap_or(99);
            let mut got = Vec::new();
            for seg in db.read_segments(src.id, &st.name).map_err(|e| variant(&e))? {
                for (ts, b) in decode(&seg.bytes).map_err(|_| "WrongBytes".to_string())? {
                    if b != row_bytes(k, ts) {
                        return Err("WrongBytes".to_string());
                    }
                    got.push(ts);
                }
            }
            for r in db.live_wal(src.id, &st.name).map_err(|e| variant(&e))? {
                if r.row != row_bytes(k, r.ts) {
                    return Err("WrongBytes".to_string());
                }
                got.push(r.ts);
            }
            out.insert(st.name.clone(), got);
        }
    }
    Ok(out)
}

/// Gate 1 row F2 (b): a reader holds one view of a finished archive (inside
/// one `read_snapshot`, entered before the writer starts: each public read
/// outside one refreshes, FORMAT-v6 §12.1) while a writer in another process
/// (`twouser-resume`) resumes it and writes for `secs` with seals, retention
/// every 250 ticks (whose punches follow the next `Index`) and any rebase the
/// writer makes. Every read must return the view's first answer or
/// `Error::Evicted`; at least one must be `Evicted`. Prints one `VIEW` line
/// and exits 1 unless it passes.
fn view(path: &Path, secs: u64) {
    remove(path);
    twouser_create(path);
    let db = Archive::open(path).expect("open the view");
    let exe = std::env::current_exe().expect("exe");
    let mut writer = None;
    let counts = db.read_snapshot(|v| {
        let first = read_view(v).expect("the first read of the view");
        writer = Some(
            Command::new(&exe)
                .arg("twouser-resume")
                .arg(path)
                .arg(secs.to_string())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn the writer"),
        );
        let w = writer.as_mut().unwrap();
        let (mut same, mut evicted, mut other) = (0u64, 0u64, BTreeMap::<String, u64>::new());
        while w.try_wait().expect("try_wait").is_none() {
            match read_view(v) {
                Ok(r) if r == first => same += 1,
                Ok(_) => *other.entry("DifferentRows".to_string()).or_default() += 1,
                Err(e) if e == "Evicted" => evicted += 1,
                Err(e) => *other.entry(e).or_default() += 1,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok((same, evicted, other))
    });
    let (same, evicted, other) = counts.expect("read_snapshot");
    let out = writer.expect("writer").wait_with_output().expect("writer output");
    let ok = other.is_empty() && evicted > 0 && out.status.success();
    println!(
        "VIEW ok={ok} reads_same={same} reads_evicted={evicted} reads_other={other:?} writer=[{}] writer_status={}",
        String::from_utf8_lossy(&out.stdout).trim(),
        out.status
    );
    if !ok {
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------- copies

/// The reader of `copies`, in its own process: refreshes and reads the
/// source labelled `crash` until every stream holds `count` rows ending at
/// `last`, or 60 s pass. Prints `COPYREADER ok=...`.
fn copies_reader(path: &Path, count: usize, last: i64) {
    let mut db = match Archive::open(path) {
        Ok(db) => db,
        Err(e) => {
            println!("COPYREADER ok=false open error: {e}");
            return;
        }
    };
    let start = Instant::now();
    let mut seen = (0usize, 0i64);
    let mut errors = BTreeMap::<String, u64>::new();
    while start.elapsed() < Duration::from_secs(60) {
        let r = collect(&mut db, "crash");
        for e in &r.errors {
            *errors.entry(e.chars().take(120).collect()).or_default() += 1;
        }
        let per: Vec<(usize, i64)> = all_streams()
            .iter()
            .map(|s| r.rows.get(s).map_or((0, 0), |v| (v.len(), v.iter().copied().max().unwrap_or(0))))
            .collect();
        seen = per[0];
        if r.bad_content == 0 && per.iter().all(|x| *x == (count, last)) {
            println!("COPYREADER ok=true rows_per_stream={count} last={last} errors={errors:?}");
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
        let _ = refresh(&mut db);
    }
    println!("COPYREADER ok=false seen={seen:?} want=({count}, {last}) errors={errors:?}");
}

/// Gate 1 row F3: a `snapshot_into` copy of a live archive, a `serialize`
/// image written to a file, the file an in-place conversion of a v5 archive
/// leaves, and a `rewrite::copy_forward` copy of it. Each is a v6 file that a
/// `Writer` opens and appends 50 ticks to (resuming the source labelled
/// `crash`), while a reader in another process, opened before the writer,
/// refreshes and reads every appended tick. The v5 input comes from
/// `convert-setup` run by `CRASHPROBE_V5_BIN` (or this binary with
/// `DENDRO_FORMAT=5`). Prints one `COPY` line per kind and exits 1 unless
/// all pass.
fn copies(dir: &Path) {
    std::fs::create_dir_all(dir).expect("dir");
    let dir = &std::fs::canonicalize(dir).expect("canonicalize");
    // A live source archive: 300 ticks sealed every 100, writer still open.
    let live = dir.join("live.dendro");
    remove(&live);
    let (live_writer, mut w) = Writer::single(&live, Box::new(Rows), seed("crash")).expect("create");
    for ts in 1..=300 {
        commit(&mut w, ts);
        if ts % 100 == 0 {
            w.seal(all_streams()).expect("seal");
        }
    }
    let (v5, _) = convert_template(dir);
    let mut ok_all = true;
    let kinds: [(&str, Box<dyn Fn(&Path) -> dendro::Result<()>>); 4] = [
        ("snapshot_into", Box::new(|d: &Path| Archive::open(&live)?.snapshot_into(d))),
        ("serialize", Box::new(|d: &Path| {
            let image = Archive::open(&live)?.serialize()?;
            std::fs::write(d, image).map_err(|e| dendro::Error::Message(e.to_string()))
        })),
        ("in-place conversion", Box::new(|d: &Path| {
            copy_archive(&v5, d);
            ArchiveMut::open(d).map(drop)
        })),
        ("copy_forward", Box::new(|d: &Path| dendro::rewrite::copy_forward(&v5, d))),
    ];
    for (kind, make) in kinds.iter() {
        let path = dir.join(format!("copy-{}.dendro", kind.replace([' ', '_'], "-")));
        remove(&path);
        let line = (|| -> Result<String, String> {
            make(&path).map_err(|e| format!("making the copy: {e}"))?;
            let format = version_of(&path);
            let db = Archive::open(&path).map_err(|e| format!("open: {e}"))?;
            let id = read::catalog(&db)
                .map_err(|e| format!("catalog: {e}"))?
                .into_iter()
                .find(|s| s.labels.get("source").map(String::as_str) == Some("crash"))
                .ok_or("no source labelled crash")?
                .id;
            let before = collect(&mut Archive::open(&path).map_err(|e| e.to_string())?, "crash");
            let had = before.rows.get("s0").map_or(0, Vec::len);
            let newest = before.rows.get("s0").and_then(|v| v.iter().copied().max()).unwrap_or(0);
            drop(db);
            let exe = std::env::current_exe().expect("exe");
            let reader = Command::new(exe)
                .arg("copies-reader")
                .arg(&path)
                .arg((had + 50).to_string())
                .arg((newest + 50).to_string())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            std::thread::sleep(Duration::from_millis(300));
            let mut writer = Writer::open(&path, Box::new(Rows)).map_err(|e| format!("Writer::open: {e}"))?;
            let (mut sw, last) = writer.resume_source(id, now_ns()).map_err(|e| format!("resume_source: {e}"))?;
            let mut acked = 0;
            for ts in newest + 1..=newest + 50 {
                acked += commit(&mut sw, ts) as usize;
            }
            drop(sw);
            writer.join().map_err(|e| format!("join: {e}"))?;
            let out = reader.wait_with_output().map_err(|e| e.to_string())?;
            let r = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let ok = acked == 50 && r.starts_with("COPYREADER ok=true") && last == Some(newest);
            Ok(format!("ok={ok} format={format} rows_before={had} last_before={newest} resumed_last={last:?} acked={acked} reader=[{r}]"))
        })();
        let line = line.unwrap_or_else(|e| format!("ok=false error={e}"));
        ok_all &= line.starts_with("ok=true");
        println!("COPY kind={kind} {line}");
    }
    std::mem::forget(w);
    std::mem::forget(live_writer);
    println!("COPIES ok={ok_all}");
    std::process::exit(if ok_all { 0 } else { 1 });
}

// ---------------------------------------------------------------- full disk

/// Gate 1 row F5 on macOS: a writer on a full RAM disk. `fs` is `APFS` or
/// `HFS+`. The probe attaches a 64 MiB RAM disk, writes 50 ticks, fills the
/// rest of the volume with a filler file until `ENOSPC`, then appends ticks
/// (each followed by `sync`) until the writer refuses them; after every
/// failed tick it sends a `clock_offset` commit, which is small enough to
/// land in the last block's slack, and syncs. Then it removes the filler,
/// reads the archive back and judges: no tick acknowledged by `sync` is
/// missing; `dropped_ticks` equals the accepted ticks not in the file; and
/// the writer stopped after 30 dropped ticks in a row counted from the last
/// tick that committed, whether or not a non-tick commit succeeded between
/// them. Prints one `FULLDISK` line; exits 1 unless it passes.
#[cfg(target_os = "macos")]
fn fulldisk(fs: &str) {
    let out = Command::new("hdiutil").args(["attach", "-nomount", "ram://131072"]).output().expect("hdiutil");
    let dev = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let name = format!("dendrofull{}", std::process::id());
    let st = Command::new("diskutil").args(["erasevolume", fs, &name, &dev]).stdout(Stdio::null()).status().expect("diskutil");
    assert!(st.success(), "diskutil erasevolume {fs} {dev}");
    let mnt = PathBuf::from(format!("/Volumes/{name}"));
    let path = mnt.join("a.dendro");
    let verdict = std::panic::catch_unwind(|| fulldisk_run(&path));
    let _ = Command::new("hdiutil").args(["detach", "-force", &dev]).stdout(Stdio::null()).status();
    match verdict {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(_) => {
            println!("FULLDISK ok=false panicked");
            std::process::exit(1)
        }
    }
}

#[cfg(target_os = "macos")]
fn fulldisk_run(path: &Path) -> bool {
    use std::io::Write as _;
    let (archive, mut w) = Writer::single(path, Box::new(Rows), seed("crash")).expect("create");
    let mut acked = BTreeSet::new();
    let mut refused = BTreeSet::new();
    for ts in 1..=50 {
        if commit(&mut w, ts) {
            acked.insert(ts);
        }
    }
    // Fill the volume.
    let filler = path.with_file_name("filler");
    let mut f = std::fs::File::create(&filler).expect("filler");
    let mut filled = 0u64;
    for chunk in [1 << 20, 64 << 10, 4 << 10, 512] {
        let buf = vec![0xa5u8; chunk];
        while f.write_all(&buf).and_then(|()| f.sync_all()).is_ok() {
            filled += chunk as u64;
        }
    }
    let mut first_failed = None;
    let mut offsets_ok_between = 0usize;
    let mut last_err = String::new();
    for ts in 51..=20_000 {
        if let Err(e) = w.wal(tick(ts)) {
            refused.insert(ts);
            last_err = e.to_string();
            break;
        }
        match w.sync() {
            Ok(()) => {
                acked.insert(ts);
            }
            Err(e) => {
                last_err = e.to_string();
                first_failed.get_or_insert(ts);
            }
        }
        if first_failed.is_some() {
            if w.clock_offset(ts, 1).and_then(|()| w.sync()).is_ok() {
                offsets_ok_between += 1;
            }
        }
    }
    let dropped = w.dropped_ticks() as usize;
    drop(f);
    let _ = std::fs::remove_file(&filler);
    drop(w);
    let mut archive = archive;
    let joined = archive.join().map_err(|e| e.to_string());
    let mut db = match Archive::open(path) {
        Ok(db) => db,
        Err(e) => {
            println!("FULLDISK ok=false reopen error: {e}");
            return false;
        }
    };
    let r = collect(&mut db, "crash");
    let present: BTreeSet<i64> = r.rows.get("s0").map(|v| v.iter().copied().collect()).unwrap_or_default();
    let missing_acked = acked.difference(&present).count();
    let max_ts = refused.iter().next().copied().unwrap_or(20_001) - 1;
    let accepted_absent = (1..=max_ts).filter(|ts| !present.contains(ts)).count();
    let last_committed = present.iter().copied().max().unwrap_or(0);
    let run_after_last = (last_committed + 1..=max_ts).filter(|ts| !present.contains(ts)).count();
    let stopped = !refused.is_empty();
    let ok = missing_acked == 0
        && r.errors.is_empty()
        && r.bad_content == 0
        && dropped == accepted_absent
        && stopped
        && run_after_last == 30
        && first_failed.is_some();
    println!(
        "FULLDISK ok={ok} filler_bytes={filled} acked={} first_failed_tick={first_failed:?} refused_from={:?} \
         dropped_ticks={dropped} accepted_not_in_file={accepted_absent} missing_acked={missing_acked} \
         dropped_after_last_committed_tick={run_after_last} clock_offset_commits_ok_between_failures={offsets_ok_between} \
         last_error=[{last_err}] join=[{joined:?}] read_errors={:?}",
        acked.len(),
        refused.iter().next(),
        r.errors
    );
    ok
}

// ---------------------------------------------------------------- shim self-test

/// The calls `shimtest` makes on `<dir>/st.dendro` and its names, through
/// std and libc as v6 would, under the shim (Linux).
#[cfg(target_os = "linux")]
fn shimtest_child(dir: &Path) {
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;
    let path = dir.join("st.dendro");
    let f = std::fs::OpenOptions::new().create(true).read(true).write(true).open(&path).expect("open");
    let fd = f.as_raw_fd();
    f.write_all_at(&[1u8; 8192], 0).expect("pwrite");
    // SAFETY: plain libc calls on a descriptor this function owns.
    unsafe {
        say(&format!("prealloc {}", libc::fallocate(fd, libc::FALLOC_FL_KEEP_SIZE, 8192, 65536)));
        say(&format!(
            "punch {}",
            libc::fallocate(fd, libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, 0, 4096)
        ));
        say(&format!("fdatasync {}", libc::fdatasync(fd)));
    }
    f.set_len(8192).expect("ftruncate");
    f.sync_all().expect("fsync");
    let tmp = dir.join("st.dendro.dendro-rebase");
    std::fs::write(&tmp, b"x").expect("write tmp");
    std::fs::rename(&tmp, dir.join("st.dendro.renamed")).expect("rename");
    std::fs::hard_link(&path, dir.join("st.dendro.link")).expect("hard_link");
    std::fs::remove_file(dir.join("st.dendro.link")).expect("unlink");
    std::fs::File::open(dir).expect("open dir").sync_all().expect("fsync dir");
    say("DONE");
}

/// Checks the shim on this host: every class and the fallocate mode appear
/// in its log, and FAULT_MODE=short leaves half a write at the end of the
/// file. Prints the log and one SHIMTEST line; exits 1 on a failure.
fn shimtest(dir: &Path, shim: &Path) {
    std::fs::create_dir_all(dir).expect("dir");
    let dir = std::fs::canonicalize(dir).expect("canonicalize");
    for e in std::fs::read_dir(&dir).expect("read dir").flatten() {
        let _ = std::fs::remove_file(e.path());
    }
    let exe = std::env::current_exe().expect("exe");
    let prefix = dir.join("st.dendro");
    let log = dir.join("shimtest.log");
    let out = Command::new(&exe)
        .arg("shimtest-child")
        .arg(&dir)
        .env("LD_PRELOAD", shim)
        .env("FAULT_PREFIX", &prefix)
        .env("FAULT_OPS", ALL_OPS)
        .env("FAULT_ARMED", "1")
        .env("FAULT_AT", "0")
        .env("FAULT_LOG", &log)
        .output()
        .expect("spawn");
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    print!("{text}");
    let mut bad = Vec::new();
    if !String::from_utf8_lossy(&out.stdout).contains("DONE") {
        bad.push(format!("child did not finish: {:?}", String::from_utf8_lossy(&out.stderr)));
    }
    let want = [
        ("pwrite ", "pwrite"),
        ("fallocate (main) off=8192 len=65536 mode=0x1(KEEP_SIZE)", "preallocation"),
        ("fallocate (main) off=0 len=4096 mode=0x3(PUNCH_HOLE|KEEP_SIZE)", "punch"),
        ("fdatasync (main)", "fdatasync"),
        ("ftruncate (main)", "ftruncate"),
        ("fsync (main)", "fsync"),
        ("rename .dendro-rebase", "rename"),
        // std's hard_link is linkat on Linux, remove_file is unlink.
        ("link (main) off=-1 len=-1 to=.link", "link or linkat"),
        ("link .link off=-1", "unlink or unlinkat"),
        ("fsync (dir)", "directory fsync"),
    ];
    for (needle, what) in want {
        let hit = |l: &str| l.contains(needle) || l.replace("linkat ", "link ").contains(needle);
        if !text.lines().any(hit) {
            bad.push(format!("no {what} line ({needle})"));
        }
    }
    // Short mode: the first write, a 1000-byte pwrite at 0, runs as 500
    // bytes and the process dies.
    let short_log = dir.join("shimtest-short.log");
    let status = Command::new(&exe)
        .arg("shimtest-child")
        .arg(&dir)
        .env("LD_PRELOAD", shim)
        .env("FAULT_PREFIX", dir.join("short.dendro"))
        .env("FAULT_OPS", "write")
        .env("FAULT_ARMED", "1")
        .env("FAULT_AT", "1")
        .env("FAULT_MODE", "short")
        .env("FAULT_LOG", &short_log)
        .env("SHIMTEST_SHORT", "1")
        .status()
        .expect("spawn");
    let short_text = std::fs::read_to_string(&short_log).unwrap_or_default();
    print!("{short_text}");
    let size = std::fs::metadata(dir.join("short.dendro")).map(|m| m.len()).unwrap_or(0);
    use std::os::unix::process::ExitStatusExt;
    if status.signal() != Some(libc::SIGKILL) || size != 500 || !short_text.contains("SHORT=500") {
        bad.push(format!("short mode: signal {:?}, size {size}, log {short_text:?}", status.signal()));
    }
    println!("SHIMTEST ok={} {:?}", bad.is_empty(), bad);
    if !bad.is_empty() {
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
fn shimtest_short(dir: &Path) {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::create(dir.join("short.dendro")).expect("create");
    f.write_all_at(&[7u8; 1000], 0).expect("pwrite");
    say("NOT KILLED");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["child", s, p] => child(s, Path::new(p)),
        ["sweep", s, d, shim] => sweep(s, Path::new(d), Path::new(shim), None),
        ["sweep", s, d, shim, pts] => sweep(s, Path::new(d), Path::new(shim), Some(pts)),
        ["refused-open-peer", p] => refused_open_peer(Path::new(p)),
        ["convert-setup", p] => convert_setup(Path::new(p)),
        ["shimtest", d, shim] => shimtest(Path::new(d), Path::new(shim)),
        #[cfg(target_os = "linux")]
        ["shimtest-child", d] => {
            if std::env::var_os("SHIMTEST_SHORT").is_some() {
                shimtest_short(Path::new(d))
            } else {
                shimtest_child(Path::new(d))
            }
        }
        ["twouser-create", p] => twouser_create(Path::new(p)),
        ["view", p, s] => view(Path::new(p), s.parse().unwrap()),
        ["copies", d] => copies(Path::new(d)),
        #[cfg(target_os = "macos")]
        ["fulldisk", fs] => fulldisk(fs),
        ["copies-reader", p, n, last] => copies_reader(Path::new(p), n.parse().unwrap(), last.parse().unwrap()),
        ["twouser-resume", p, s] => twouser_resume(Path::new(p), s.parse().unwrap()),
        ["twouser-read", p, s] => twouser_read(Path::new(p), s.parse().unwrap(), false),
        ["twouser-reopen", p, s] => twouser_read(Path::new(p), s.parse().unwrap(), true),
        _ => {
            eprintln!("see the module comment in src/main.rs for usage");
            std::process::exit(2);
        }
    }
}
