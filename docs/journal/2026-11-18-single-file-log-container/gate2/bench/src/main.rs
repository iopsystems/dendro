//! Gate 2 bench for docs/journal/2026-11-18-single-file-log-container.md,
//! section "Gate 2: performance and size". Both formats are linked into this
//! one binary: `dendro5` is dendro at 3dc5c1b (format v5, the library source
//! of 0.8.4-alpha.0 at fd5f378) and `dendro6` is the v6 tree, each with its
//! Gate 2 instrumentation patch. See ../README.md.
//!
//! Output: one `RESULT key=value ...` line per measurement on stdout.

use std::path::{Path, PathBuf};
use std::time::Duration;

mod common {
    pub const STREAMS: usize = 26;
    pub const ROW_BYTES: usize = 1925;

    pub struct Rng(pub u64);
    impl Rng {
        pub fn new(seed: u64) -> Self {
            Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
        }
        pub fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        pub fn fill(&mut self, buf: &mut [u8]) {
            for chunk in buf.chunks_mut(8) {
                let v = self.next().to_le_bytes();
                chunk.copy_from_slice(&v[..chunk.len()]);
            }
        }
        pub fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    pub fn stream_name(i: usize) -> String {
        format!("stream-{i:02}")
    }

    /// One tick of I1: 26 rows of 1,925 bytes from a fixed seed. Returned
    /// as plain tuples; each arm builds its own `WalRow`.
    pub struct Row {
        pub stream: String,
        pub ts: i64,
        pub row: Vec<u8>,
    }

    pub fn tick_rows_plain(seq: u64) -> Vec<Row> {
        let mut rng = Rng::new(seq);
        (0..STREAMS)
            .map(|i| {
                let mut row = vec![0u8; ROW_BYTES];
                rng.fill(&mut row);
                Row {
                    stream: stream_name(i),
                    ts: (seq as i64 + 1) * 1_000_000_000,
                    row,
                }
            })
            .collect()
    }

    pub fn fnv(b: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &x in b {
            h ^= x as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    pub fn median(v: &[f64]) -> f64 {
        if v.is_empty() {
            return f64::NAN;
        }
        let mut v = v.to_vec();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    }

    /// Nearest-rank percentile, `p` in [0, 1].
    pub fn pct(v: &[f64], p: f64) -> f64 {
        if v.is_empty() {
            return f64::NAN;
        }
        let mut v = v.to_vec();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let rank = (p * v.len() as f64).ceil().max(1.0) as usize;
        v[rank - 1]
    }

    /// One arm's I1 trial.
    pub struct TickOut {
        pub tick_us: Vec<f64>,
        pub timer_us: Vec<f64>,
        pub seal_iter_us: Vec<f64>,
        pub other: usize,
        pub seal_commit_us: Vec<f64>,
        pub seal_e2e_us: Vec<f64>,
        pub punch_ns: u64,
        pub punches: u64,
        pub timer_syncs: u64,
        /// Heartbeats and timer syncs by the kind of iteration they ran in:
        /// index `kind * 2 + what` (kind 0 timer, 1 tick, 2 seal, 3 other;
        /// what 0 heartbeat, 1 sync).
        pub timer_work: [u64; 8],
    }

    impl TickOut {
        pub fn from_hooks(
            iters: Vec<(u8, u64)>,
            seals: Vec<u64>,
            seal_e2e_us: Vec<f64>,
            punch_ns: u64,
            punches: u64,
            timer_syncs: u64,
            timer_work: [u64; 8],
        ) -> Self {
            let us = |k: u8| -> Vec<f64> {
                iters.iter().filter(|i| i.0 == k).map(|i| i.1 as f64 / 1e3).collect()
            };
            TickOut {
                timer_us: us(0),
                tick_us: us(1),
                seal_iter_us: us(2),
                other: iters.iter().filter(|i| i.0 == 3).count(),
                seal_commit_us: seals.iter().map(|&n| n as f64 / 1e3).collect(),
                seal_e2e_us,
                punch_ns,
                punches,
                timer_syncs,
                timer_work,
            }
        }
    }
}

macro_rules! arm_module {
    ($name:ident, $krate:ident) => {
        pub mod $name {
            extern crate $krate as dendro;
            mod rows {
                pub fn tick_rows(seq: u64) -> Vec<super::dendro::archive::WalRow> {
                    crate::common::tick_rows_plain(seq)
                        .into_iter()
                        .map(|r| super::dendro::archive::WalRow {
                            stream: r.stream,
                            ts: r.ts,
                            wall_offset: 0,
                            row: r.row,
                        })
                        .collect()
                }
            }
            include!("arm.rs");
        }
    };
}

arm_module!(a5, dendro5);
arm_module!(a6, dendro6);

use common::{median, pct, Rng};

fn usage() -> ! {
    eprintln!(
        "usage: gate2bench <tick|open|opens|scan|fetch|fingerprint|copyforward|convert|live|stat> ...\n\
         see ../README.md"
    );
    std::process::exit(2)
}

/// `--key value` flags and `name=path` arms.
struct Args {
    flags: std::collections::BTreeMap<String, String>,
    arms: Vec<(String, PathBuf)>,
}

impl Args {
    fn parse(v: &[String]) -> Self {
        let mut flags = std::collections::BTreeMap::new();
        let mut arms = Vec::new();
        let mut i = 0;
        while i < v.len() {
            if let Some(k) = v[i].strip_prefix("--") {
                flags.insert(k.to_string(), v.get(i + 1).cloned().unwrap_or_default());
                i += 2;
            } else if let Some((n, p)) = v[i].split_once('=') {
                arms.push((n.to_string(), PathBuf::from(p)));
                i += 1;
            } else {
                usage();
            }
        }
        Args { flags, arms }
    }
    fn get<T: std::str::FromStr>(&self, k: &str, d: T) -> T {
        self.flags.get(k).and_then(|v| v.parse().ok()).unwrap_or(d)
    }
    fn s(&self, k: &str, d: &str) -> String {
        self.flags.get(k).cloned().unwrap_or_else(|| d.to_string())
    }
}

/// Which crate an arm name uses: names starting `v5` use dendro at 3dc5c1b,
/// the rest the v6 tree.
fn is_v5(arm: &str) -> bool {
    arm.starts_with("v5")
}

/// v6 on macOS: an arm name holding `fsync` or `full` sets what a commit's
/// sync calls (`v6fsync`, `v6full`, `v6fsyncnomark`).
fn commit_sync(arm: &str) -> u8 {
    if arm.contains("fsync") {
        1
    } else if arm.contains("full") {
        2
    } else {
        0
    }
}

/// Drop the page cache before a cold measurement.
fn drop_caches(mode: &str) {
    match mode {
        "none" | "" => {}
        "linux" => {
            unsafe { libc::sync() };
            std::fs::write("/proc/sys/vm/drop_caches", "3\n").expect("drop_caches (needs root)");
        }
        "purge" => {
            let ok = std::process::Command::new("purge").status().map(|s| s.success()).unwrap_or(false);
            assert!(ok, "purge failed (needs root)");
        }
        other => panic!("unknown --cold {other}"),
    }
}

/// Read a file in full, for the warm state.
fn warm_file(p: &Path) {
    use std::io::Read;
    let mut f = std::fs::File::open(p).expect("open for warm");
    let mut buf = vec![0u8; 1 << 20];
    while f.read(&mut buf).expect("read") > 0 {}
    for suffix in ["-wal", "-shm"] {
        let mut s = p.as_os_str().to_owned();
        s.push(suffix);
        if let Ok(mut f) = std::fs::File::open(PathBuf::from(s)) {
            while f.read(&mut buf).expect("read") > 0 {}
        }
    }
}

fn prepare(cold: &str, p: &Path) {
    if cold == "none" {
        warm_file(p);
    } else {
        drop_caches(cold);
    }
}

fn remove_archive(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-lock", "-journal", ".space-stats"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// The arms of trial `t`, rotated so the starting arm moves by one each trial.
fn rotated<T: Clone>(arms: &[T], t: usize) -> Vec<T> {
    let n = arms.len();
    (0..n).map(|i| arms[(t + i) % n].clone()).collect()
}

fn alloc_bytes(p: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(p) {
        Ok(m) => (m.blocks() * 512, m.len()),
        Err(_) => (0, 0),
    }
}

/// Allocated and apparent bytes over every file the archive is.
fn archive_space(p: &Path) -> (u64, u64) {
    let mut a = 0;
    let mut s = 0;
    for suffix in ["", "-wal", "-shm"] {
        let mut q = p.as_os_str().to_owned();
        q.push(suffix);
        let (x, y) = alloc_bytes(&PathBuf::from(q));
        a += x;
        s += y;
    }
    (a, s)
}

fn fmt_list(v: &[f64]) -> String {
    v.iter().map(|x| format!("{x:.1}")).collect::<Vec<_>>().join(",")
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() < 2 {
        usage();
    }
    let a = Args::parse(&argv[2..]);
    match argv[1].as_str() {
        // W1, W2 on I1.
        "tick" => {
            let dir = PathBuf::from(a.s("dir", "."));
            let trials: usize = a.get("trials", 15);
            let warm: usize = a.get("warm", 200);
            let ticks: usize = a.get("ticks", 3000);
            let pace = Duration::from_millis(a.get("pace-ms", 20));
            let set = a.s("set", "1");
            let arms: Vec<String> = a.s("arms", "v5a,v5b,v5c,v6a").split(',').map(String::from).collect();
            for t in 0..trials {
                for (pos, arm) in rotated(&arms, t).iter().enumerate() {
                    let path = dir.join(format!("g2-{arm}.dendro"));
                    remove_archive(&path);
                    let o = if is_v5(arm) {
                        a5::tick_trial(&path, warm, ticks, pace, 0, false, false)
                    } else {
                        // `v6noext`: v6 as it was before it kept the file longer
                        // than its log (FORMAT-v6 §10.1).
                        dendro6::gate2::NO_EXTEND
                            .store(arm.contains("noext"), std::sync::atomic::Ordering::Relaxed);
                        a6::tick_trial(&path, warm, ticks, pace, commit_sync(arm), arm.contains("nomark"), arm.contains("noprealloc"))
                    };
                    let (alloc, app) = archive_space(&path);
                    remove_archive(&path);
                    println!(
                        "RESULT crit=W1W2 set={set} trial={t} pos={pos} arm={arm} \
                         tick_n={} tick_med_us={:.1} tick_p99_us={:.1} \
                         timer_n={} timer_sum_ms={:.3} timer_med_us={:.1} \
                         seal_iters={} other_iters={} \
                         seal_n={} seal_med_us={:.1} seal_p90_us={:.1} \
                         seal_e2e_med_us={:.1} seal_e2e_p90_us={:.1} \
                         punch_ms={:.3} punches={} timer_syncs={} alloc={alloc} apparent={app} \
                         tick_sum_ms={:.3} seal_iter_sum_ms={:.3} busy_ms={:.3} \
                         beats_in=timer:{},tick:{},seal:{},other:{} syncs_in=timer:{},tick:{},seal:{},other:{}",
                        o.tick_us.len(),
                        median(&o.tick_us),
                        pct(&o.tick_us, 0.99),
                        o.timer_us.len(),
                        o.timer_us.iter().sum::<f64>() / 1e3,
                        median(&o.timer_us),
                        o.seal_iter_us.len(),
                        o.other,
                        o.seal_commit_us.len(),
                        median(&o.seal_commit_us),
                        pct(&o.seal_commit_us, 0.90),
                        median(&o.seal_e2e_us),
                        pct(&o.seal_e2e_us, 0.90),
                        o.punch_ns as f64 / 1e6,
                        o.punches,
                        o.timer_syncs,
                        o.tick_us.iter().sum::<f64>() / 1e3,
                        o.seal_iter_us.iter().sum::<f64>() / 1e3,
                        (o.tick_us.iter().sum::<f64>() + o.timer_us.iter().sum::<f64>() + o.seal_iter_us.iter().sum::<f64>()) / 1e3,
                        o.timer_work[0], o.timer_work[2], o.timer_work[4], o.timer_work[6],
                        o.timer_work[1], o.timer_work[3], o.timer_work[5], o.timer_work[7],
                    );
                }
            }
        }
        // R1 on finished files: `trials` rounds, each arm once per round.
        "open" => {
            let trials: usize = a.get("trials", 15);
            let cold = a.s("cold", "none");
            let set = a.s("set", "1");
            for t in 0..trials {
                for (pos, (arm, p)) in rotated(&a.arms, t).iter().enumerate() {
                    prepare(&cold, p);
                    let (dt, segs) = if is_v5(arm) { a5::open_catalog(p) } else { a6::open_catalog(p) };
                    let (il, sr, sb, rs) = if is_v5(arm) { (0, 0, 0, 0) } else { a6::last_open() };
                    println!(
                        "RESULT crit=R1 set={set} cold={cold} trial={t} pos={pos} arm={arm} ms={:.3} segments={segs} \
                         index_len={il} since_records={sr} since_bytes={sb} restarts={rs}",
                        dt * 1e3
                    );
                }
            }
        }
        // R2 on live files: `n` rounds at random instants within `spread-s`.
        "opens" => {
            let n: usize = a.get("n", 15);
            let spread: f64 = a.get("spread-s", 120.0);
            let point = a.s("point", "?");
            let mut rng = Rng::new(a.get("seed", 7));
            for t in 0..n {
                let wait = spread / n as f64 * (rng.below(1000) as f64 / 1000.0);
                std::thread::sleep(Duration::from_secs_f64(wait));
                for (pos, (arm, p)) in rotated(&a.arms, t).iter().enumerate() {
                    let (dt, segs) = if is_v5(arm) { a5::open_catalog(p) } else { a6::open_catalog(p) };
                    let (il, sr, sb, rs) = if is_v5(arm) { (0, 0, 0, 0) } else { a6::last_open() };
                    println!(
                        "RESULT crit=R2 point={point} trial={t} pos={pos} arm={arm} ms={:.3} segments={segs} \
                         index_len={il} since_records={sr} since_bytes={sb} restarts={rs}",
                        dt * 1e3
                    );
                }
            }
        }
        // R3.
        "scan" => {
            let trials: usize = a.get("trials", 15);
            let cold = a.s("cold", "none");
            let set = a.s("set", "1");
            for t in 0..trials {
                for (pos, (arm, p)) in rotated(&a.arms, t).iter().enumerate() {
                    prepare(&cold, p);
                    let (dt, sb, lb) = if is_v5(arm) { a5::scan(p) } else { a6::scan(p) };
                    println!(
                        "RESULT crit=R3 set={set} cold={cold} trial={t} pos={pos} arm={arm} s={dt:.4} \
                         seg_bytes={sb} live_bytes={lb} mbps={:.1}",
                        sb as f64 / dt / 1e6
                    );
                }
            }
        }
        // R4.
        "fetch" => {
            let trials: usize = a.get("trials", 15);
            let cold = a.s("cold", "none");
            let set = a.s("set", "1");
            let n: usize = a.get("n", 1000);
            let lists: Vec<Vec<(i64, String, u64)>> = a
                .arms
                .iter()
                .map(|(arm, p)| if is_v5(arm) { a5::all_segments(p) } else { a6::all_segments(p) })
                .collect();
            let total = lists[0].len();
            for l in &lists {
                assert_eq!(l.len(), total, "arms hold different segment counts");
            }
            // Without replacement, fixed seed, uniform over all segments.
            let mut idx: Vec<usize> = (0..total).collect();
            let mut rng = Rng::new(a.get("seed", 1));
            for i in (1..idx.len()).rev() {
                idx.swap(i, rng.below(i as u64 + 1) as usize);
            }
            idx.truncate(n.min(total));
            for t in 0..trials {
                for (pos, k) in rotated(&(0..a.arms.len()).collect::<Vec<_>>(), t).into_iter().enumerate() {
                    let (arm, p) = &a.arms[k];
                    let picks: Vec<_> = idx.iter().map(|&i| lists[k][i].clone()).collect();
                    prepare(&cold, p);
                    let r = if is_v5(arm) { a5::fetch(p, &picks) } else { a6::fetch(p, &picks) };
                    let band = |lo: usize, hi: usize| -> Vec<f64> {
                        r.iter().filter(|x| x.1 >= lo && x.1 < hi).map(|x| x.0 * 1e6).collect()
                    };
                    let all: Vec<f64> = r.iter().map(|x| x.0 * 1e6).collect();
                    let small = band(0, 64 << 10);
                    let mid = band(64 << 10, 1 << 20);
                    let big = band(1 << 20, usize::MAX);
                    println!(
                        "RESULT crit=R4 set={set} cold={cold} trial={t} pos={pos} arm={arm} n={} \
                         med_us={:.1} p99_us={:.1} small_n={} small_med_us={:.1} small_p99_us={:.1} \
                         mid_n={} mid_med_us={:.1} mid_p99_us={:.1} big_n={} big_med_us={:.1} big_p99_us={:.1}",
                        all.len(),
                        median(&all),
                        pct(&all, 0.99),
                        small.len(),
                        median(&small),
                        pct(&small, 0.99),
                        mid.len(),
                        median(&mid),
                        pct(&mid, 0.99),
                        big.len(),
                        median(&big),
                        pct(&big, 0.99),
                    );
                }
            }
        }
        // Correctness check 1: the v5 file read by the v5 code against its v6
        // copy read by the v6 code.
        "fingerprint" => {
            let mut out = Vec::new();
            for (arm, p) in &a.arms {
                out.push(if is_v5(arm) { a5::fingerprint(p) } else { a6::fingerprint(p) });
            }
            let base = &out[0];
            for (k, o) in out.iter().enumerate().skip(1) {
                let differ = base.len() != o.len() || base.iter().zip(o).any(|(x, y)| x != y);
                let first = base.iter().zip(o).position(|(x, y)| x != y);
                println!(
                    "RESULT crit=equiv a={} b={} lines_a={} lines_b={} equal={} first_diff={:?}",
                    a.arms[0].0,
                    a.arms[k].0,
                    base.len(),
                    o.len(),
                    !differ,
                    first.map(|i| (&base[i], &o[i]))
                );
            }
            if let Some(dump) = a.flags.get("dump") {
                std::fs::write(dump, out[0].join("\n")).unwrap();
            }
        }
        // Correctness check 1, second half: convert a byte copy in place
        // (`ArchiveMut::open` in the v6 build).
        "inplace" => {
            let p = PathBuf::from(a.s("path", ""));
            let t = std::time::Instant::now();
            drop(dendro6::archive::ArchiveMut::open(&p).expect("open in place"));
            println!("RESULT crit=inplace s={:.3}", t.elapsed().as_secs_f64());
        }
        "copyforward" => {
            let src = PathBuf::from(a.s("src", ""));
            let dst = PathBuf::from(a.s("dst", ""));
            let t = std::time::Instant::now();
            dendro6::rewrite::copy_forward(&src, &dst).expect("copy_forward");
            println!("RESULT crit=copyforward s={:.3}", t.elapsed().as_secs_f64());
        }
        // R5: open a v5 file in the v6 build, converting into `tmp`, and
        // convert a byte copy in place.
        "convert" => {
            let trials: usize = a.get("trials", 15);
            let cold = a.s("cold", "none");
            let src = PathBuf::from(a.s("src", ""));
            let tmp = PathBuf::from(a.s("tmp", "."));
            let (src_bytes, _) = archive_space(&src);
            for t in 0..trials {
                dendro6::archive::clear_conversion_cache();
                prepare(&cold, &src);
                let t0 = std::time::Instant::now();
                let ar = dendro6::archive::Archive::open_converting_in(&src, &tmp).expect("open converting");
                let _ = dendro6::read::catalog(&ar).expect("catalog");
                let open_s = t0.elapsed().as_secs_f64();
                drop(ar);
                let copy = tmp.join("inplace.dendro");
                remove_archive(&copy);
                for suffix in ["", "-wal", "-shm"] {
                    let mut s = src.as_os_str().to_owned();
                    s.push(suffix);
                    let mut d = copy.as_os_str().to_owned();
                    d.push(suffix);
                    let _ = std::fs::copy(PathBuf::from(s), PathBuf::from(d));
                }
                prepare(&cold, &copy);
                let t1 = std::time::Instant::now();
                let m = dendro6::archive::ArchiveMut::open(&copy).expect("open in place");
                let inplace_s = t1.elapsed().as_secs_f64();
                drop(m);
                let (copy_alloc, _) = archive_space(&copy);
                remove_archive(&copy);
                println!(
                    "RESULT crit=R5 cold={cold} trial={t} open_convert_s={open_s:.3} inplace_s={inplace_s:.3} \
                     src_bytes={src_bytes} converted_alloc={copy_alloc} open_mbps={:.1} inplace_mbps={:.1}",
                    src_bytes as f64 / open_s / 1e6,
                    src_bytes as f64 / inplace_s / 1e6
                );
            }
        }
        // S2/S3's L, and each file's allocated bytes.
        "live" => {
            for (arm, p) in &a.arms {
                let (alloc, app) = archive_space(p);
                let (seg, live, nseg, nlive) =
                    if is_v5(arm) { a5::live_payload(p) } else { a6::live_payload(p) };
                let (il, _, _, _) = if is_v5(arm) { (0, 0, 0, 0) } else { a6::last_open() };
                // v6: the live records' lengths from the catalog and their
                // heads, the segment blobs, and the newest index record.
                let (nrec, rec_bytes, nblob, blob_bytes) = if is_v5(arm) {
                    (0, 0, 0, 0)
                } else {
                    let ar = dendro6::archive::Archive::open(p).expect("open");
                    ar.gate2_live_records(p).expect("live records")
                };
                let l = rec_bytes + blob_bytes + il;
                println!(
                    "RESULT crit=live arm={arm} alloc={alloc} apparent={app} seg_bytes={seg} live_row_bytes={live} \
                     segments={nseg} live_rows={nlive} index_len={il} row_records={nrec} row_record_bytes={rec_bytes} \
                     blobs={nblob} blob_bytes={blob_bytes} L={l} live_records={}",
                    nrec + nblob + 1
                );
            }
        }
        "stat" => {
            for (arm, p) in &a.arms {
                let (alloc, app) = archive_space(p);
                // Each file on its own too: v5's main file, -wal and -shm.
                let mut parts = String::new();
                for (name, suffix) in [("main", ""), ("wal", "-wal"), ("shm", "-shm")] {
                    let mut q = p.as_os_str().to_owned();
                    q.push(suffix);
                    let (x, y) = alloc_bytes(&PathBuf::from(q));
                    parts.push_str(&format!(" alloc_{name}={x} apparent_{name}={y}"));
                }
                println!("RESULT crit=space arm={arm} alloc={alloc} apparent={app}{parts}");
            }
        }
        _ => usage(),
    }
    let _ = fmt_list;
}
