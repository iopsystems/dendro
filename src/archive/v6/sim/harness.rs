//! The workload and the oracle of a simulated run.
//!
//! One writer task drives an [`ArchiveMut`] on a simulated path through the
//! public API (create, add a source, append a tick, add a segment, evict,
//! rebase, sync, close and reopen) and is killed or loses power where the
//! scheduler says. Reader tasks open the path with [`Archive::open`] and
//! read everything (sources, live rows, segment metadata and every segment's
//! bytes) through one view, plain or synced, or hold their view while the
//! writer runs.
//!
//! The oracle is a tree of model states in plain Rust: each commit the
//! writer attempts adds a child of the state it was built on, acknowledged
//! or not. It checks:
//!
//! 1. every read returns exactly some state of the tree, or `Evicted`, or
//!    `Corrupt` (or an I/O error when a fault reached that reader);
//! 2. after a power loss or a kill, the state the files hold descends from
//!    every acknowledged commit;
//! 3. every state a reader read through a synced view is an ancestor of the
//!    state recovered after the next power loss or writer open;
//! 4. after a close with no fault, the file's length is its log's end; in
//!    the regions layout (FORMAT-v6-regions), which never truncates, no
//!    call shrinks the file;
//! 5. `verify` passes on every image a writer left and every crash image;
//! 6. no task panics and the run ends within its step budget;
//! 7. on a region file, after each writer open and before each close, the
//!    live counters the writer kept equal a rebuild from its catalog, and
//!    the newest `Index` gives each left head region its successor's
//!    `prev_end` as its `end`, and each one the catalog names the same
//!    `end` as every earlier `Index` checked since the last power loss
//!    (FORMAT-v6-regions §R7.1, §R3). A writer open builds its counters
//!    from the catalog, so the counter comparison can differ only before
//!    a close.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::fs::{CrashMode, FsStats, FullVolume, SimFs};
use super::sched::{self, Bytes, Chooser, Rates, Replay, Sched, Seeded};
use crate::archive::{
    Archive, ArchiveMut, Depth, Layout, Problem, SegmentMeta, SourceMeta, WalRow,
};
use crate::error::Error;

/// A writer operation, for a fixed workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WOp {
    AddSource,
    Tick,
    Segment,
    Evict,
    /// Delete one segment other than its stream's newest: in the regions
    /// layout, in place of a rebase, so that a part's entries die out of
    /// `last_ts` order and the rewrite rule rewrites it (FORMAT-v6-regions
    /// §R3.1).
    DeleteSegment,
    Rebase,
    Sync,
    /// Drop the handle (a clean close) and open the path again.
    Reopen,
    /// Make the volume full, or give it space back.
    ToggleFull,
    /// Region files: move random segment blobs to a cold region
    /// (FORMAT-v6-regions §R7.8), some of them blobs that do not exist.
    MoveBlobs,
    /// Region files: caller rows of name `c`, above every eviction cutoff.
    CallerRows,
    /// Region files: restate the live caller rows of `c` at or below a
    /// random `through_ts` (§R7.8).
    CarryCallerRows,
    /// Region files: a revision of a document.
    Document,
    /// Region files: restate a random document revision's body (§R7.8).
    CarryDocument,
}

/// A reader operation, for a fixed workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ROp {
    Open,
    Read,
    ReadSynced,
    /// Keep the view across this many scheduling points.
    Hold(u8),
    Close,
}

/// The writer's operation mix in a chosen workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mix {
    /// Ticks, segments, evictions, rebases, syncs, reopens and full-volume
    /// episodes.
    Default,
    /// Mostly segments and evictions, with failing writes ten times as
    /// often: indexes, punches, and extensions that fail after an index
    /// (§10.1, §10.3), while readers open and refresh.
    Punch,
}

/// What a run does.
#[derive(Clone, Debug)]
pub struct Config {
    pub mix: Mix,
    pub readers: usize,
    pub writer_ops: usize,
    pub reader_ops: usize,
    pub mode: CrashMode,
    pub full: FullVolume,
    pub rates: Rates,
    /// Scheduling points before the run is a hang.
    pub budget: u64,
    /// The largest segment's bytes.
    pub max_segment: usize,
    /// Whether a crash may tear a write at sectors.
    pub torn: bool,
    /// A fixed writer workload in place of a chosen one.
    pub writer_script: Option<Vec<WOp>>,
    /// A fixed workload for every reader.
    pub reader_script: Option<Vec<ROp>>,
    /// Allow full-volume episodes.
    pub full_volume: bool,
    /// Keep each file's unsynced calls in call order at a crash (see
    /// `SimFs::set_in_order`).
    pub in_order: bool,
    /// Also fail a run on a `Corrupt` from any read or open: the
    /// simulation damages no byte, and a write torn by a crash is the end
    /// of the log, not damage (§2.4).
    pub strict: bool,
    /// Also fail a run on a plain read that misses a commit acknowledged
    /// before it began, with no return of the file's length to one a
    /// reader read before a punch since the handle opened. Such reads are
    /// counted in `ReadStats::stale` either way.
    pub strict_stale: bool,
    /// The layout the writer creates and opens the file in. The regions
    /// layout has no rebase, so its runs skip [`WOp::Rebase`].
    pub layout: Layout,
}

impl Config {
    /// The punch profile ([`Mix::Punch`]).
    pub fn punch(mode: CrashMode) -> Config {
        let mut c = Config::random(mode);
        c.mix = Mix::Punch;
        c.rates.eio *= 10.0;
        c.rates.short *= 10.0;
        c.rates.switch = 0.5;
        c.reader_ops = 120;
        c
    }

    /// The randomized default: two readers, faults, kills and power losses.
    pub fn random(mode: CrashMode) -> Config {
        Config {
            mix: Mix::Default,
            readers: 2,
            writer_ops: 40,
            reader_ops: 60,
            mode,
            full: FullVolume::Linux,
            rates: Rates {
                switch: 0.3,
                crash: 0.002,
                kill: 0.004,
                eio: 0.004,
                read_eio: 0.0003,
                short: 0.004,
                split: 0.1,
                max_crashes: 2,
                max_preemptions: None,
            },
            budget: 400_000,
            max_segment: 3 << 20,
            torn: true,
            writer_script: None,
            reader_script: None,
            full_volume: true,
            in_order: false,
            strict: true,
            strict_stale: false,
            layout: Layout::Linear,
        }
    }
}

/// What a run found besides its violations.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub trace: u64,
    pub steps: u64,
    pub fs: FsStats,
    pub reads: ReadStats,
    pub commits_acked: u64,
    pub commits_failed: u64,
    pub writer_opens: u64,
    pub crashes: u32,
    /// Times invariant 7 was checked (region files only).
    pub region_checks: u64,
    /// Times a reader opened the file a writer killed (or ended by a power
    /// loss) left.
    pub dead_writer_opens: u64,
    /// A kill or power loss came before the writer's first operation:
    /// during the create, or the settle after it.
    pub create_interrupted: bool,
    /// Region files: `Index` parts written, parts the rewrite rule stopped
    /// naming with a live entry, parts not named again with every entry
    /// dead, and cold regions freed.
    pub parts: [u64; 4],
    /// Region files: `MoveBlobs`, `CarryCallerRows` and `CarryDocument`
    /// commits acknowledged.
    pub cleaning: [u64; 3],
    /// Region files: victims the writer's cleaner cleaned, left head
    /// regions freed while the writer ran, cleaning passes that ended on a
    /// failed write or sync, and victims whose cleaning was refused
    /// (FORMAT-v6-regions §R7.4).
    pub clean: [u64; 4],
    pub notes: Vec<String>,
}

/// How reads ended.
#[derive(Clone, Debug, Default)]
pub struct ReadStats {
    /// A state descending from the newest acknowledged commit when the
    /// read began.
    pub current: u64,
    /// An older state of the tree.
    pub stale: u64,
    pub evicted: u64,
    pub corrupt: u64,
    /// An I/O error after a fault reached the reader.
    pub io: u64,
    /// Reads that began after a file's length returned to a value a
    /// reader had read before a punch, by outcome:
    /// `[current, stale, evicted, corrupt, io]`.
    pub after_len_return: [u64; 5],
    pub corrupt_details: Vec<String>,
}

/// A failed run: its violations, and the report up to them.
#[derive(Debug)]
pub struct Failure {
    pub violations: Vec<String>,
    pub report: Report,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for v in &self.violations {
            writeln!(f, "violation: {v}")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The model.

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Seg {
    first_ts: i64,
    last_ts: i64,
    rows: u64,
    digest: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Src {
    rows: BTreeMap<i64, Vec<u8>>,
    segs: BTreeMap<u64, Seg>,
    /// Region files: the caller rows of name `c`, by `ts`, as digests.
    caller: BTreeMap<i64, u64>,
}

/// What the archive holds, as the workload wrote it: sources by their label,
/// the live rows of stream `w`, and the segments of stream `s`; in a region
/// file also the caller rows of name `c` and the current document of each
/// name of kind `k`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Model {
    sources: BTreeMap<String, Src>,
    docs: BTreeMap<String, u64>,
}

impl Model {
    fn digest(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

fn digest_bytes(b: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    b.hash(&mut h);
    h.finish()
}

const ROWS: &str = "w";
const SEGS: &str = "s";
const CALLER: &str = "c";
const DOC_KIND: &str = "k";

/// The model of what `db` reads, through one view: with `extras` (a region
/// file's run), its caller rows and documents too. A linear file's run
/// reads neither, so that its schedule is the same as before region files
/// wrote them.
fn observe(db: &Archive, extras: bool) -> crate::error::Result<Model> {
    let mut m = Model::default();
    if extras {
        for d in db.documents(DOC_KIND)? {
            m.docs
                .insert(d.name.clone(), digest_bytes(d.body.as_bytes()));
        }
    }
    for s in db.read_sources()? {
        let label = s.meta.labels.get("n").cloned().unwrap_or_default();
        let mut src = Src::default();
        for r in db.live_wal(s.id, ROWS)? {
            src.rows.insert(r.ts, r.row);
        }
        for (seq, meta) in db.read_segment_meta(s.id, SEGS)? {
            let bytes = db.read_segment_bytes(s.id, SEGS, seq)?.ok_or_else(|| {
                Error::Message(format!("segment {seq} is listed and has no bytes"))
            })?;
            src.segs.insert(
                seq,
                Seg {
                    first_ts: meta.first_ts,
                    last_ts: meta.last_ts,
                    rows: meta.rows,
                    digest: digest_bytes(&bytes),
                },
            );
        }
        if extras {
            for c in db.read_caller_rows(s.id, CALLER, i64::MIN, i64::MAX)? {
                src.caller.insert(c.ts, digest_bytes(&c.blob));
            }
        }
        m.sources.insert(label, src);
    }
    Ok(m)
}

// ---------------------------------------------------------------------------
// The oracle.

struct Node {
    parent: Option<usize>,
    model: Model,
}

struct Oracle {
    nodes: Vec<Node>,
    by_digest: HashMap<u64, Vec<usize>>,
    /// The writer's state: its newest acknowledged commit, or the state
    /// its open found.
    cur: usize,
    /// States read through a synced view since the last recovery: per
    /// read, every state equal to what it returned (two commits can leave
    /// equal models, as a failed eviction and a later one that succeeds).
    synced_seen: Vec<Vec<usize>>,
    /// Whether the archive has been created (an open before can fail).
    created: bool,
    /// Whether the create is known durable: it returned `Ok`, or a commit
    /// was acknowledged after it. A create whose directory sync failed
    /// leaves the file, and a power loss before anything is acknowledged
    /// may remove it again.
    create_sure: bool,
    writer_done: bool,
    /// Invariant 7: the `end` an `Index` first gave each left head region,
    /// by `seq`, since the power loss counted in `region_ends_crashes`.
    region_ends: BTreeMap<u64, u64>,
    region_ends_crashes: u32,
    violations: Vec<String>,
    report: Report,
}

impl Oracle {
    fn new() -> Oracle {
        let model = Model::default();
        let mut by_digest = HashMap::new();
        by_digest.insert(model.digest(), vec![0]);
        Oracle {
            nodes: vec![Node {
                parent: None,
                model,
            }],
            by_digest,
            cur: 0,
            synced_seen: Vec::new(),
            created: false,
            create_sure: false,
            writer_done: false,
            region_ends: BTreeMap::new(),
            region_ends_crashes: 0,
            violations: Vec::new(),
            report: Report::default(),
        }
    }

    fn push(&mut self, parent: usize, model: Model) -> usize {
        let id = self.nodes.len();
        self.by_digest.entry(model.digest()).or_default().push(id);
        self.nodes.push(Node {
            parent: Some(parent),
            model,
        });
        id
    }

    fn is_ancestor(&self, a: usize, mut b: usize) -> bool {
        loop {
            if a == b {
                return true;
            }
            match self.nodes[b].parent {
                Some(p) => b = p,
                None => return false,
            }
        }
    }

    /// The deepest state equal to `m` that descends from `cur` and from
    /// every state read as synced, if any.
    fn recovered(&self, m: &Model) -> Option<usize> {
        let ids = self.by_digest.get(&m.digest())?;
        ids.iter()
            .copied()
            .filter(|&id| self.nodes[id].model == *m)
            .filter(|&id| self.is_ancestor(self.cur, id))
            .filter(|&id| {
                self.synced_seen
                    .iter()
                    .all(|read| read.iter().any(|&s| self.is_ancestor(s, id)))
            })
            .max()
    }

    fn violation(&mut self, v: String) {
        if self.violations.len() < 20 {
            self.violations.push(v);
        }
    }

    /// Check a state the files hold after a power loss or a kill (§2): the
    /// recovered model must descend from the writer's acknowledged state and
    /// every synced read. `None` and a violation when it does not.
    fn check_recovered(&mut self, m: &Model, what: &str) -> Option<usize> {
        match self.recovered(m) {
            Some(id) => Some(id),
            None => {
                let known = self.by_digest.get(&m.digest()).cloned().unwrap_or_default();
                let why = if known.is_empty() {
                    "a state the writer never attempted".to_string()
                } else {
                    format!(
                        "a state ({known:?}) that does not descend from the acknowledged \
                         state {} and the synced reads {:?}",
                        self.cur, self.synced_seen
                    )
                };
                self.violation(format!(
                    "invariant 2/3: {what} holds {why}; acked model {:?}, found {:?}",
                    summary(&self.nodes[self.cur].model),
                    summary(m)
                ));
                None
            }
        }
    }
}

fn summary(m: &Model) -> String {
    m.sources
        .iter()
        .map(|(k, s)| {
            format!(
                "{k}:rows={:?},segs={:?}",
                s.rows.keys().collect::<Vec<_>>(),
                s.segs.keys().collect::<Vec<_>>()
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// The run.

struct Env {
    cfg: Config,
    fs: Arc<SimFs>,
    sched: Arc<Sched>,
    path: PathBuf,
    oracle: Mutex<Oracle>,
}

impl Env {
    fn oracle(&self) -> MutexGuard<'_, Oracle> {
        self.oracle.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pid_dead(&self) -> bool {
        self.fs.is_dead(sched::pid())
    }
}

/// Run one simulation with choices from `seed`.
pub fn run_seed(cfg: &Config, seed: u64) -> Result<Report, Failure> {
    run(cfg, Box::new(Seeded::new(seed)), seed)
}

/// The fuzz target's run: the first byte of `data` picks the crash mode
/// (its value mod 3) and the punch-heavy workload (bit 3); every later byte
/// is a choice of the scheduler, the workload, the faults and the crash
/// images. Crash images keep each file's writes in call order and a
/// `Corrupt` does not fail the run, so that the open findings in the
/// journal entry (`docs/journal/2026-12-09-deterministic-io-simulation.md`,
/// findings 1, 3, 4 and 6) do not stop the fuzzer.
pub fn run_fuzz(data: &[u8]) -> Result<Report, Failure> {
    let Some((&head, rest)) = data.split_first() else {
        return Ok(Report::default());
    };
    let mode = match head % 3 {
        0 => CrashMode::Adversarial,
        1 => CrashMode::Ext4Ordered,
        _ => CrashMode::Xfs,
    };
    let mut cfg = Config::random(mode);
    if head & 0x08 != 0 {
        cfg.mix = Mix::Punch;
    }
    cfg.in_order = true;
    cfg.strict = false;
    cfg.writer_ops = 24;
    cfg.reader_ops = 30;
    cfg.max_segment = 1 << 20;
    // Rates a two-byte draw can reach; past the input every draw is false.
    cfg.rates = Rates {
        switch: 0.3,
        crash: 0.01,
        kill: 0.01,
        eio: 0.01,
        read_eio: 0.001,
        short: 0.01,
        split: 0.1,
        max_crashes: 2,
        max_preemptions: None,
    };
    run(&cfg, Box::new(Bytes::new(rest.to_vec())), 0)
}

/// Run one simulation.
pub fn run(cfg: &Config, chooser: Box<dyn Chooser>, rng_seed: u64) -> Result<Report, Failure> {
    let fs = SimFs::new(cfg.mode, cfg.full);
    fs.set_torn(cfg.torn);
    fs.set_in_order(cfg.in_order);
    let sched = Sched::new(fs.clone(), chooser, rng_seed, cfg.rates.clone(), cfg.budget);
    let env = Arc::new(Env {
        cfg: cfg.clone(),
        fs: fs.clone(),
        path: fs.path("a.dendro"),
        sched: sched.clone(),
        oracle: Mutex::new(Oracle::new()),
    });
    let mut tasks: Vec<(bool, Box<dyn FnOnce() + Send>)> = Vec::new();
    {
        let env = env.clone();
        tasks.push((true, Box::new(move || writer_task(&env))));
    }
    for r in 0..cfg.readers {
        let env = env.clone();
        tasks.push((
            false,
            Box::new(move || {
                reader_task(&env, r + 1);
                check_not_behind(&env, "a reader's last op");
            }),
        ));
    }
    let ran = sched.run(tasks, Duration::from_secs(60));
    let mut o = env.oracle();
    if let Err(why) = ran {
        o.violation(format!("invariant 6: {why}"));
    }
    let mut report = std::mem::take(&mut o.report);
    report.trace = sched.trace();
    report.steps = sched.steps();
    report.parts = sched.parts();
    report.clean = sched.clean();
    report.fs = fs.stats();
    report.crashes = sched.crashes();
    if env.cfg.layout != Layout::Linear && report.fs.shrinks > 0 {
        o.violation(format!(
            "invariant 4: a region file was shrunk {} times",
            report.fs.shrinks
        ));
    }
    if o.violations.is_empty() {
        Ok(report)
    } else {
        Err(Failure {
            violations: o.violations.clone(),
            report,
        })
    }
}

/// The exhaustive search: every choice sequence of `cfg` (which should fix
/// its workload and bound its preemptions), depth first, up to `max_runs`
/// runs. Returns the number of runs and whether the tree was finished.
pub fn exhaustive(cfg: &Config, max_runs: u64) -> Result<(u64, bool), (Vec<usize>, Failure)> {
    let mut prefix: Vec<usize> = Vec::new();
    let mut runs = 0;
    loop {
        let taken = Arc::new(Mutex::new(Vec::new()));
        let chooser = SharedReplay {
            prefix: prefix.clone(),
            taken: taken.clone(),
        };
        let r = run(cfg, Box::new(chooser), 0);
        runs += 1;
        let taken = taken.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Err(f) = r {
            return Err((taken.iter().map(|&(c, _)| c).collect(), f));
        }
        // The next sequence: the last choice point with an untried
        // alternative, one further along.
        let Some(i) = taken.iter().rposition(|&(c, n)| c + 1 < n) else {
            return Ok((runs, true));
        };
        prefix = taken[..i].iter().map(|&(c, _)| c).collect();
        prefix.push(taken[i].0 + 1);
        if runs >= max_runs {
            return Ok((runs, false));
        }
    }
}

/// Replay a choice sequence from the exhaustive search, as a failure
/// reports it.
pub fn replay(cfg: &Config, choices: &[usize]) -> Result<Report, Failure> {
    let chooser = SharedReplay {
        prefix: choices.to_vec(),
        taken: Arc::new(Mutex::new(Vec::new())),
    };
    run(cfg, Box::new(chooser), 0)
}

struct SharedReplay {
    prefix: Vec<usize>,
    taken: Arc<Mutex<Vec<(usize, usize)>>>,
}

impl Chooser for SharedReplay {
    fn choose(&mut self, n: usize) -> usize {
        let mut taken = self.taken.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = Replay {
            prefix: std::mem::take(&mut self.prefix),
            taken: std::mem::take(&mut *taken),
        };
        let c = r.choose(n);
        self.prefix = r.prefix;
        *taken = r.taken;
        c
    }
    fn chance(&mut self, p: f64) -> bool {
        if p <= 0.0 {
            return false;
        }
        if p >= 1.0 {
            return true;
        }
        self.choose(2) == 1
    }
}

// ---------------------------------------------------------------------------
// The writer.

struct WriterState {
    w: Option<ArchiveMut>,
    /// Source ids by label, as the writer's view has them.
    ids: BTreeMap<String, i64>,
    next_ts: i64,
    next_seq: u64,
    next_source: u32,
    next_caller: i64,
    full: bool,
}

fn rand_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    if !sched::random_fill(&mut v) {
        v.iter_mut().enumerate().for_each(|(i, b)| *b = i as u8);
    }
    // No all-zero block: zeros are what a hole reads as.
    for chunk in v.chunks_mut(512) {
        chunk[0] |= 1;
    }
    v
}

/// T, the most entry bytes in one part, and the most bytes in one cold
/// region, for a simulated region writer: small, so that runs write,
/// rewrite and free parts (FORMAT-v6-regions §R3.1).
pub(crate) const SIM_PARTS: (u64, u64, u64) = (400, 200, 4 << 10);

fn writer_task(env: &Env) {
    if env.cfg.layout != Layout::Linear {
        crate::archive::v6::writer::regions::set_part_limits(Some((SIM_PARTS.0, SIM_PARTS.1)));
        crate::archive::v6::writer::regions::set_cold_cap(Some(SIM_PARTS.2));
    }
    let mut st = WriterState {
        w: None,
        ids: BTreeMap::new(),
        next_ts: 1,
        next_seq: 1,
        next_source: 0,
        next_caller: 0,
        full: false,
    };
    create(env, &mut st);
    let me = sched::task().expect("a task");
    for i in 0..env.cfg.writer_ops {
        sched::boundary();
        if env.sched.aborted().is_some() {
            break;
        }
        if i == 0 && env.sched.crashes() + env.sched.kills() > 0 {
            env.oracle().report.create_interrupted = true;
        }
        if st.w.is_none() || env.pid_dead() {
            recover(env, &mut st, me);
            if st.w.is_none() {
                continue;
            }
        }
        let op = match &env.cfg.writer_script {
            Some(s) => s[i % s.len()],
            None => pick_op(env, &st),
        };
        writer_op(env, &mut st, op);
    }
    // The end: close cleanly and check what it left.
    if env.sched.aborted().is_none() {
        if st.w.is_none() || env.pid_dead() {
            recover(env, &mut st, me);
        }
        if st.full {
            env.fs.set_free_blocks(None);
        }
        close_and_check(env, &mut st, "the final close");
    }
    env.oracle().writer_done = true;
}

fn pick_op(env: &Env, st: &WriterState) -> WOp {
    if st.ids.is_empty() {
        return WOp::AddSource;
    }
    let c = env.sched.choose(100);
    if env.cfg.mix == Mix::Punch {
        return match c {
            0..=2 if st.ids.len() < 2 => WOp::AddSource,
            0..=19 => WOp::Tick,
            20..=54 => WOp::Segment,
            55..=84 => WOp::Evict,
            85..=89 => WOp::Reopen,
            _ if env.cfg.full_volume => WOp::ToggleFull,
            _ => WOp::Segment,
        };
    }
    if env.cfg.layout != Layout::Linear {
        match c {
            30..=33 => return WOp::MoveBlobs,
            34 => return WOp::CallerRows,
            35 => return WOp::CarryCallerRows,
            36..=37 => return WOp::Document,
            38..=39 => return WOp::CarryDocument,
            _ => {}
        }
    }
    match c {
        0..=4 if st.ids.len() < 3 => WOp::AddSource,
        0..=39 => WOp::Tick,
        40..=64 => WOp::Segment,
        65..=76 => WOp::Evict,
        77..=82 if env.cfg.layout != Layout::Linear => WOp::DeleteSegment,
        77..=82 => WOp::Rebase,
        83..=87 => WOp::Sync,
        88..=94 => WOp::Reopen,
        _ if env.cfg.full_volume => WOp::ToggleFull,
        _ => WOp::Tick,
    }
}

fn create(env: &Env, st: &mut WriterState) {
    for _ in 0..50 {
        sched::boundary();
        if env.sched.aborted().is_some() {
            return;
        }
        if env.pid_dead() {
            let me = sched::task().expect("a task");
            env.sched.respawn(me);
        }
        match ArchiveMut::create_with_layout(&env.path, env.cfg.layout) {
            Ok(w) => {
                let mut o = env.oracle();
                o.created = true;
                o.create_sure = true;
                drop(o);
                st.w = Some(w);
                settle(env, st);
                return;
            }
            Err(Error::AlreadyExists(_)) => {
                // A create whose directory sync failed left the archive.
                env.oracle().created = true;
                return;
            }
            Err(_) => {}
        }
    }
    env.oracle()
        .violation("could not create the archive in 50 tries".into());
}

/// Mark the writer's description settled for the length statistics.
fn settle(env: &Env, st: &WriterState) {
    if let Some(w) = &st.w {
        if let Some(f) = w.sim_file() {
            env.fs.settle_writer(&f);
        }
    }
}

/// The writer's own view, read without faults or scheduling points.
fn writer_view(env: &Env, st: &WriterState) -> Option<crate::error::Result<Model>> {
    let w = st.w.as_ref()?;
    let extras = env.cfg.layout != Layout::Linear;
    Some(sched::quiet(|| observe(w, extras)))
}

fn refresh_ids(env: &Env, st: &mut WriterState) {
    let Some(w) = &st.w else { return };
    let rows = sched::quiet(|| w.read_sources());
    if let Ok(rows) = rows {
        st.ids = rows
            .into_iter()
            .map(|s| (s.meta.labels.get("n").cloned().unwrap_or_default(), s.id))
            .collect();
    }
    let _ = env;
}

/// After an acknowledged or failed operation: the writer's view must be the
/// oracle's current state.
fn check_writer_view(env: &Env, st: &WriterState, what: &str) {
    // A kill can land on a best-effort call after the commit's sync (a
    // punch, a marker): the handle is dead and the next step recovers.
    if env.pid_dead() {
        return;
    }
    let Some(view) = writer_view(env, st) else {
        return;
    };
    let mut o = env.oracle();
    match view {
        Ok(m) => {
            if m != o.nodes[o.cur].model {
                let want = summary(&o.nodes[o.cur].model);
                o.violation(format!(
                    "the writer's view after {what} is {}, not the acknowledged {want}",
                    summary(&m)
                ));
            }
        }
        Err(e) => o.violation(format!("the writer's own read after {what} failed: {e}")),
    }
}

/// Run a commit `f` whose meaning is `apply` on the model.
fn commit<T>(
    env: &Env,
    st: &mut WriterState,
    what: &str,
    apply: impl FnOnce(&mut Model),
    f: impl FnOnce(&mut ArchiveMut) -> crate::error::Result<T>,
) -> Option<T> {
    let id = {
        let mut o = env.oracle();
        let mut m = o.nodes[o.cur].model.clone();
        apply(&mut m);
        let cur = o.cur;
        o.push(cur, m)
    };
    let w = st.w.as_mut().expect("a writer");
    let r = f(w);
    match r {
        Ok(v) => {
            sched::trace(|| format!("ACKED state {id} ({what})"));
            {
                let mut o = env.oracle();
                o.cur = id;
                o.create_sure = true;
                o.report.commits_acked += 1;
            }
            check_writer_view(env, st, what);
            Some(v)
        }
        Err(_) => {
            env.oracle().report.commits_failed += 1;
            if !env.pid_dead() {
                check_writer_view(env, st, &format!("a failed {what}"));
            }
            None
        }
    }
}

fn writer_op(env: &Env, st: &mut WriterState, op: WOp) {
    sched::trace(|| format!("WRITER OP {op:?}"));
    match op {
        WOp::AddSource => {
            let label = format!("src{}", st.next_source);
            st.next_source += 1;
            let meta = SourceMeta {
                labels: [("n".to_string(), label.clone())].into_iter().collect(),
                metadata: BTreeMap::new(),
                clock_anchor_wall_ns: 0,
            };
            let l = label.clone();
            commit(
                env,
                st,
                "an added source",
                |m| {
                    m.sources.insert(l, Src::default());
                },
                |w| w.insert_source(&meta),
            );
            refresh_ids(env, st);
        }
        WOp::Tick => {
            let Some((label, id)) = pick_source(env, st) else {
                return;
            };
            let ts = st.next_ts;
            st.next_ts += 1;
            let n = 16 + shape(env, 2000);
            let row = rand_bytes(n);
            let mut rows = vec![WalRow {
                stream: ROWS.into(),
                ts,
                wall_offset: 0,
                row: row.clone(),
            }];
            // On a region file, every fourth tick writes two rows in one
            // commit, so that a record holds two pins (invariant 7). A
            // linear file's tick writes one row.
            if env.cfg.layout != Layout::Linear && ts % 4 == 0 {
                st.next_ts += 1;
                rows.push(WalRow {
                    stream: ROWS.into(),
                    ts: ts + 1,
                    wall_offset: 0,
                    row: rand_bytes(n),
                });
            }
            let model_rows: Vec<(i64, Vec<u8>)> =
                rows.iter().map(|r| (r.ts, r.row.clone())).collect();
            commit(
                env,
                st,
                "a tick",
                |m| {
                    if let Some(s) = m.sources.get_mut(&label) {
                        s.rows.extend(model_rows);
                    }
                },
                |w| w.insert_wal_rows(id, &rows),
            );
        }
        WOp::Segment => {
            let Some((label, id)) = pick_source(env, st) else {
                return;
            };
            let seq = st.next_seq;
            st.next_seq += 1;
            let max = env.cfg.max_segment.max(1024);
            let n = 512 + shape(env, max);
            let bytes = rand_bytes(n);
            let meta = SegmentMeta {
                rows: 10,
                first_ts: seq as i64 * 1000,
                last_ts: seq as i64 * 1000 + 999,
            };
            let seg = Seg {
                first_ts: meta.first_ts,
                last_ts: meta.last_ts,
                rows: meta.rows,
                digest: digest_bytes(&bytes),
            };
            // On a region file, half the segments have a caller index, for
            // `MoveBlobs` to move.
            let index = (env.cfg.layout != Layout::Linear && env.sched.choose(2) == 0)
                .then(|| rand_bytes(16 + shape(env, 200)));
            commit(
                env,
                st,
                "a segment",
                |m| {
                    if let Some(s) = m.sources.get_mut(&label) {
                        s.segs.insert(seq, seg);
                    }
                },
                |w| w.insert_segment_with_index(id, SEGS, seq, &meta, &bytes, index.as_deref()),
            );
        }
        WOp::MoveBlobs => {
            let Some((label, id)) = pick_source(env, st) else {
                return;
            };
            let seqs: Vec<u64> = {
                let o = env.oracle();
                o.nodes[o.cur]
                    .model
                    .sources
                    .get(&label)
                    .map(|s| s.segs.keys().copied().collect())
                    .unwrap_or_default()
            };
            let stream = sched::quiet(|| {
                st.w.as_ref().and_then(|w| {
                    w.with_log_writer(|lw| {
                        let s = lw.catalog().sources.get(&(id as u32))?;
                        let stream = s.stream_id(SEGS)?;
                        let segments = &s.streams[&stream].segments;
                        let indexed: BTreeSet<u64> = segments
                            .iter()
                            .filter(|e| e.1.index.is_some())
                            .map(|e| *e.0)
                            .collect();
                        // The blobs that fit the simulation's cold regions.
                        let fits = |r: &crate::archive::v6::codec::Ref| {
                            u64::from(r.len) + 64 <= SIM_PARTS.2
                        };
                        let fit: Vec<(u64, u8)> = segments
                            .iter()
                            .flat_map(|(q, e)| {
                                let data = fits(&e.data).then_some((*q, 0));
                                let index = e.index.as_ref().filter(|r| fits(r)).map(|_| (*q, 1));
                                data.into_iter().chain(index)
                            })
                            .collect();
                        Some((stream, indexed, fit))
                    })
                })
            });
            let Some((stream, indexed, fit)) = stream else {
                return;
            };
            // Up to three blobs of segments held, data or caller index,
            // that fit a cold region (or, when none does, any: the writer
            // refuses a blob that does not fit with nothing written); one
            // move in eight also names a segment that is not held or a
            // caller index a segment does not have, which it refuses too.
            let n = 1 + env.sched.choose(3);
            let bad = seqs.is_empty() || env.sched.choose(8) == 0;
            let mut blobs: Vec<(u32, u32, u64, u8)> = (0..n)
                .filter(|_| !seqs.is_empty())
                .map(|_| {
                    let (seq, which) = if fit.is_empty() {
                        (seqs[env.sched.choose(seqs.len())], 0)
                    } else {
                        fit[env.sched.choose(fit.len())]
                    };
                    (id as u32, stream, seq, which)
                })
                .collect();
            if bad {
                let unindexed = seqs.iter().find(|q| !indexed.contains(q));
                let blob = match unindexed {
                    Some(&q) if env.sched.choose(2) == 0 => (id as u32, stream, q, 1),
                    _ => (id as u32, stream, st.next_seq + 1000, 0),
                };
                blobs.push(blob);
            }
            let done = commit(
                env,
                st,
                "a MoveBlobs",
                |_| {},
                |w| w.with_log_writer(|lw| lw.move_blobs(&blobs)),
            );
            if done.is_some() {
                env.oracle().report.cleaning[0] += 1;
            }
        }
        WOp::CallerRows => {
            let Some((label, id)) = pick_source(env, st) else {
                return;
            };
            let rows: Vec<crate::archive::CallerRow> = (0..1 + env.sched.choose(3))
                .map(|_| {
                    st.next_caller += 1;
                    crate::archive::CallerRow {
                        ts: 1_000_000_000 + st.next_caller,
                        blob: rand_bytes(8 + shape(env, 300)),
                    }
                })
                .collect();
            let model: Vec<(i64, u64)> =
                rows.iter().map(|r| (r.ts, digest_bytes(&r.blob))).collect();
            commit(
                env,
                st,
                "caller rows",
                |m| {
                    if let Some(s) = m.sources.get_mut(&label) {
                        s.caller.extend(model);
                    }
                },
                |w| w.insert_caller_rows(id, CALLER, &rows),
            );
        }
        WOp::CarryCallerRows => {
            let Some((_, id)) = pick_source(env, st) else {
                return;
            };
            let through = 1_000_000_000 + env.sched.choose(st.next_caller as usize + 2) as i64;
            let done = commit(
                env,
                st,
                "a CarryCallerRows",
                |_| {},
                |w| w.with_log_writer(|lw| lw.carry_caller_rows(id as u32, CALLER, through)),
            );
            if done.is_some() {
                env.oracle().report.cleaning[1] += 1;
            }
        }
        WOp::Document => {
            let name = format!("d{}", env.sched.choose(3));
            let body = format!("\"{}\"", digest_bytes(&rand_bytes(8)));
            let digest = digest_bytes(body.as_bytes());
            let n = name.clone();
            commit(
                env,
                st,
                "a document",
                |m| {
                    m.docs.insert(n, digest);
                },
                |w| w.put_document(DOC_KIND, &name, "s", &body),
            );
        }
        WOp::CarryDocument => {
            let uuids: Vec<String> = sched::quiet(|| {
                st.w.as_ref().map_or_else(Vec::new, |w| {
                    w.with_log_writer(|lw| {
                        lw.catalog()
                            .documents
                            .iter()
                            .map(|d| d.uuid.clone())
                            .collect()
                    })
                })
            });
            let uuid = if uuids.is_empty() || env.sched.choose(8) == 0 {
                "no such revision".to_string()
            } else {
                uuids[env.sched.choose(uuids.len())].clone()
            };
            let done = commit(
                env,
                st,
                "a CarryDocument",
                |_| {},
                |w| w.with_log_writer(|lw| lw.carry_document(&uuid)),
            );
            if done.is_some() {
                env.oracle().report.cleaning[2] += 1;
            }
        }
        WOp::DeleteSegment => {
            let Some((label, id)) = pick_source(env, st) else {
                return;
            };
            let seqs: Vec<u64> = {
                let o = env.oracle();
                o.nodes[o.cur]
                    .model
                    .sources
                    .get(&label)
                    .map(|s| s.segs.keys().copied().collect())
                    .unwrap_or_default()
            };
            // Not the newest: deleting it would lower the stream's floor.
            let Some((_, older)) = seqs.split_last() else {
                return;
            };
            if older.is_empty() {
                return;
            }
            let seq = older[env.sched.choose(older.len())];
            commit(
                env,
                st,
                "a segment's deletion",
                |m| {
                    if let Some(s) = m.sources.get_mut(&label) {
                        s.segs.remove(&seq);
                    }
                },
                |w| w.transaction(|tx| tx.delete_segment(id, SEGS, seq)),
            );
        }
        WOp::Evict => {
            let Some((label, id)) = pick_source(env, st) else {
                return;
            };
            // Up to some segment's end, so that segments die.
            let cutoff = (st.next_seq.saturating_sub(shape(env, 4) as u64)) as i64 * 1000;
            commit(
                env,
                st,
                "an eviction",
                |m| {
                    if let Some(s) = m.sources.get_mut(&label) {
                        s.segs.retain(|_, g| g.last_ts >= cutoff);
                    }
                },
                |w| w.evict_before(id, cutoff),
            );
        }
        WOp::Rebase if env.cfg.layout != Layout::Linear => {}
        WOp::Rebase => {
            let w = st.w.as_mut().expect("a writer");
            let _ = w.rebase();
            if !env.pid_dead() {
                check_writer_view(env, st, "a rebase");
            }
        }
        WOp::Sync => {
            let w = st.w.as_mut().expect("a writer");
            let _ = w.sync_if_due();
        }
        WOp::Reopen => {
            close_and_check(env, st, "a close");
            if env.sched.aborted().is_none() {
                let me = sched::task().expect("a task");
                recover(env, st, me);
            }
        }
        WOp::ToggleFull => {
            st.full = !st.full;
            if st.full {
                let free = shape(env, 64) as u64;
                env.fs.set_free_blocks(Some(free));
            } else {
                env.fs.set_free_blocks(None);
            }
        }
    }
}

/// A number below `n` that shapes the workload (a size, a cutoff, a
/// source). From the chooser in a chosen workload, so a fuzzer steers it;
/// from the run's random source in a fixed one, so the exhaustive search
/// branches only on scheduling, faults and crash images.
fn shape(env: &Env, n: usize) -> usize {
    if env.cfg.writer_script.is_some() {
        sched::random_below(n)
    } else {
        env.sched.choose(n)
    }
}

fn pick_source(env: &Env, st: &WriterState) -> Option<(String, i64)> {
    if st.ids.is_empty() {
        return None;
    }
    let i = shape(env, st.ids.len());
    st.ids.iter().nth(i).map(|(k, &v)| (k.clone(), v))
}

/// Drop the writer handle, a clean close, and check invariants 4 and 5 when
/// no fault reached it.
fn close_and_check(env: &Env, st: &mut WriterState, what: &str) {
    let Some(w) = st.w.take() else { return };
    check_region_state(env, &w, &format!("before {what}"));
    sched::take_hit();
    drop(w);
    let hit = sched::take_hit() || env.pid_dead();
    if hit {
        return;
    }
    let name = "a.dendro";
    sched::quiet(|| {
        let len = env.fs.len_of(name);
        let opened =
            crate::archive::v6::sys::open(&env.path, crate::archive::v6::sys::OpenHow::Read)
                .map_err(|e| e.to_string())
                .and_then(|h| super::super::log::open(&h, "sim").map_err(|e| e.to_string()));
        let linear = env.cfg.layout == Layout::Linear;
        match (len, opened) {
            (Some(len), Ok(o)) if linear && o.end != len => env.oracle().violation(format!(
                "invariant 4: after {what} the file is {len} bytes and its log ends at {}",
                o.end
            )),
            (_, Err(e)) => env
                .oracle()
                .violation(format!("after {what} the file does not open: {e}")),
            _ => {}
        }
    });
    verify_image(env, what);
}

/// Invariant 7, on a region file: the live counters the writer kept equal
/// a rebuild from its catalog; the newest `Index` records each left head
/// region's end as its successor's `prev_end`, and each one the catalog
/// names as the `end` an earlier `Index` gave it, which also covers a left
/// region whose successor has been freed (§R7.1, §R3). The
/// reads are quiet, so the check takes no scheduling point and draws no
/// fault: a run's schedule is the same with the check as without it.
fn check_region_state(env: &Env, w: &ArchiveMut, what: &str) {
    // A dead process's handle fails every call.
    if env.cfg.layout == Layout::Linear || env.pid_dead() {
        return;
    }
    let checked = sched::quiet(|| w.region_check_for_sim());
    let crashes = env.sched.crashes();
    let mut o = env.oracle();
    o.report.region_checks += 1;
    let ends = match checked {
        Ok(ends) => ends,
        Err(e) => {
            o.violation(format!("invariant 7: the region writer {what}: {e}"));
            return;
        }
    };
    // A power loss can take back a change whose `Index` gave a region its
    // `end`; the region may then be left again at another end.
    if o.region_ends_crashes != crashes {
        o.region_ends.clear();
        o.region_ends_crashes = crashes;
    }
    for (seq, end) in ends {
        match o.region_ends.get(&seq).copied() {
            Some(was) if was != end => o.violation(format!(
                "invariant 7: the region writer {what}: the newest Index gives left head \
                 region seq {seq} the end {end:#x}; an earlier one gave {was:#x}"
            )),
            None if end != 0 => {
                o.region_ends.insert(seq, end);
            }
            _ => {}
        }
    }
}

/// Invariant 5: `verify` of the file at the path, without faults, finds
/// no problem other than `LostSyncMarker` at an offset where a sync marker
/// was written. A crash image can lose a sync marker and keep the record
/// after it (FORMAT-v6.md §2.4, "A lost sync marker"), and `verify` reports
/// that by design. A `LostSyncMarker` where no marker's write was issued
/// is a span the rule should not have read past.
fn verify_image(env: &Env, what: &str) {
    let r = sched::quiet(|| {
        let db = Archive::open(&env.path)?;
        db.verify(Depth::Full)
    });
    let markers = env.fs.markers_written("a.dendro");
    match r {
        Ok(rep)
            if rep.problems.iter().all(
                |p| matches!(p, Problem::LostSyncMarker { offset } if markers.contains(offset)),
            ) => {}
        Ok(rep) => env.oracle().violation(format!(
            "invariant 5: verify after {what} found {:?}",
            rep.problems
        )),
        Err(e) => env
            .oracle()
            .violation(format!("invariant 5: verify after {what} failed: {e}")),
    }
}

/// The writer's process died, or the writer closed: check the files and
/// open the path again.
fn recover(env: &Env, st: &mut WriterState, me: usize) {
    // A kill or power loss ended the writer's process, not a clean close.
    let killed = env.pid_dead();
    // The dead handle's calls fail at once.
    drop(st.w.take());
    env.sched.respawn(me);
    {
        // A create never made durable, lost to a power loss: create again.
        let mut o = env.oracle();
        if o.created && !o.create_sure && !crate::archive::v6::sys::exists(&env.path) {
            o.created = false;
        }
    }
    if !env.oracle().created {
        if crate::archive::v6::sys::exists(&env.path) {
            env.oracle().created = true;
        } else {
            create(env, st);
            return;
        }
    }
    // What a reader finds in the files the process left.
    if killed {
        env.oracle().report.dead_writer_opens += 1;
    }
    let extras = env.cfg.layout != Layout::Linear;
    let found = sched::quiet(|| Archive::open(&env.path).and_then(|db| observe(&db, extras)));
    match found {
        Ok(m) => {
            let mut o = env.oracle();
            o.check_recovered(&m, "the file a dead writer left, opened by a reader");
        }
        Err(e) => env
            .oracle()
            .violation(format!("the file a dead writer left does not open: {e}")),
    }
    verify_image(env, "a writer's death");
    let mut last = None;
    for _ in 0..30 {
        sched::boundary();
        if env.sched.aborted().is_some() {
            return;
        }
        if env.pid_dead() {
            env.sched.respawn(me);
        }
        match ArchiveMut::open_with_layout(&env.path, env.cfg.layout) {
            Ok(w) if env.pid_dead() => {
                // Killed in a best-effort call at the end of the open.
                drop(w);
                env.sched.respawn(me);
            }
            Ok(w) => {
                check_region_state(env, &w, "after a writer open");
                st.w = Some(w);
                env.oracle().report.writer_opens += 1;
                settle(env, st);
                let view = writer_view(env, st).expect("a writer");
                let mut o = env.oracle();
                match view {
                    Ok(m) => {
                        if let Some(id) = o.check_recovered(&m, "the writer's open") {
                            o.cur = id;
                            o.synced_seen.clear();
                        }
                    }
                    Err(e) => o.violation(format!("the opened writer's own read failed: {e}")),
                }
                drop(o);
                refresh_ids(env, st);
                return;
            }
            Err(e) => {
                let gone = {
                    let mut o = env.oracle();
                    let gone = !o.create_sure && !crate::archive::v6::sys::exists(&env.path);
                    if gone {
                        o.created = false;
                    }
                    gone
                };
                if gone {
                    // A power loss during the open removed a create that
                    // was never made durable.
                    create(env, st);
                    return;
                }
                last = Some(e.to_string())
            }
        }
    }
    env.oracle().violation(format!(
        "the writer could not open the archive in 30 tries: {}",
        last.unwrap_or_default()
    ));
}

// ---------------------------------------------------------------------------
// The readers.

fn reader_task(env: &Env, me: usize) {
    let mut db: Option<Archive> = None;
    let mut opened_returns = 0;
    // Nothing to read before the create.
    while !env.oracle().created && !env.oracle().writer_done {
        sched::wait();
        if env.sched.aborted().is_some() {
            return;
        }
    }
    // A count left by an earlier run on this thread is not this run's.
    crate::archive::store::take_not_behind_fired();
    for i in 0..env.cfg.reader_ops {
        check_not_behind(env, "a reader op");
        sched::boundary();
        if env.sched.aborted().is_some() {
            return;
        }
        // A chosen workload stops with the writer; a fixed one runs to its
        // end, reading the file the writer left.
        if env.oracle().writer_done && env.cfg.reader_script.is_none() {
            return;
        }
        if env.pid_dead() {
            db = None;
            env.sched.respawn(me);
        }
        let op = match &env.cfg.reader_script {
            Some(s) => s[i % s.len()],
            None => match env.sched.choose(10) {
                _ if db.is_none() => ROp::Open,
                0 => ROp::Close,
                1 | 2 => ROp::Hold(env.sched.choose(20) as u8),
                3 | 4 => ROp::ReadSynced,
                _ => ROp::Read,
            },
        };
        sched::trace(|| format!("READER OP {op:?}"));
        match op {
            ROp::Open => {
                sched::take_hit();
                match Archive::open(&env.path) {
                    Ok(d) => {
                        db = Some(d);
                        opened_returns = env.sched.len_returns();
                    }
                    Err(e) => {
                        let hit = sched::take_hit();
                        classify_error(env, &e, hit, None, "an open");
                    }
                }
            }
            ROp::Close => db = None,
            ROp::Hold(n) => {
                for _ in 0..n {
                    sched::boundary();
                }
            }
            ROp::Read | ROp::ReadSynced => {
                let Some(d) = &db else { continue };
                let synced = op == ROp::ReadSynced;
                let (floor, returns) = {
                    let o = env.oracle();
                    (o.cur, env.sched.len_returns())
                };
                sched::take_hit();
                let extras = env.cfg.layout != Layout::Linear;
                let r = if synced {
                    d.read_synced(|db| observe(db, extras))
                } else {
                    d.read_snapshot(|db| observe(db, extras))
                };
                let hit = sched::take_hit();
                // A length return since this handle opened: the case the
                // review of the zeros-after-the-log change left open.
                let _ = returns;
                let after_return = env.sched.len_returns() > opened_returns;
                let slot = match r {
                    Ok(m) => {
                        let slot = check_read(env, &m, floor, synced);
                        if slot == 1 && !synced && env.cfg.strict_stale && !after_return {
                            sched::trace(|| "STALE READ".to_string());
                            env.oracle().violation(format!(
                                "strict: a plain read that began after state {floor} was \
                                 acknowledged returned an older state: {}",
                                summary(&m)
                            ));
                        }
                        slot
                    }
                    Err(e) => classify_error(
                        env,
                        &e,
                        hit,
                        Some(d),
                        if synced {
                            "a synced read"
                        } else {
                            "a plain read"
                        },
                    ),
                };
                if after_return {
                    env.oracle().report.reads.after_len_return[slot] += 1;
                }
            }
        }
    }
}

/// Invariant 1 for a read that returned `m`: it is a state of the tree.
/// Returns the outcome's slot in `after_len_return`.
fn check_read(env: &Env, m: &Model, floor: usize, synced: bool) -> usize {
    let mut o = env.oracle();
    let ids: Vec<usize> = o
        .by_digest
        .get(&m.digest())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|&id| o.nodes[id].model == *m)
        .collect();
    if ids.is_empty() {
        let want = summary(&o.nodes[o.cur].model);
        o.violation(format!(
            "invariant 1: a {} read returned a state no commit made: {} (the writer's is {want})",
            if synced { "synced" } else { "plain" },
            summary(m)
        ));
        return 0;
    }
    let current = ids.iter().any(|&id| o.is_ancestor(floor, id));
    if synced {
        o.synced_seen.push(ids.clone());
    }
    if current {
        o.report.reads.current += 1;
        0
    } else {
        o.report.reads.stale += 1;
        1
    }
}

/// A violation when a read on this thread found its file overwritten in
/// place by an earlier copy (FORMAT-v6-regions §R8.2): the simulator never
/// does that, so the check took a writer's state for a restore.
fn check_not_behind(env: &Env, what: &str) {
    let n = crate::archive::store::take_not_behind_fired();
    if n > 0 {
        env.oracle().violation(format!(
            "{what}: a held view was read as overwritten in place {n} times, with no overwrite"
        ));
    }
}

fn classify_error(env: &Env, e: &Error, hit: bool, _db: Option<&Archive>, what: &str) -> usize {
    sched::trace(|| format!("{what} returned an error: {e}"));
    check_not_behind(env, what);
    let mut o = env.oracle();
    match e {
        Error::Evicted { .. } => {
            o.report.reads.evicted += 1;
            2
        }
        Error::Corrupt { .. } => {
            o.report.reads.corrupt += 1;
            if env.cfg.strict {
                o.violation(format!("strict: {what} returned Corrupt: {e}"));
            }
            if o.report.reads.corrupt_details.len() < 10 {
                o.report.reads.corrupt_details.push(e.to_string());
            }
            3
        }
        _ if hit
            || !o.created
            || env.pid_dead()
            || (!o.create_sure && e.to_string().contains("No such file")) =>
        {
            o.report.reads.io += 1;
            if o.report.notes.len() < 40 {
                let n = format!("{what}: {e} (hit={hit} created={})", o.created);
                o.report.notes.push(n);
            }
            4
        }
        _ => {
            o.violation(format!(
                "invariant 1: {what} failed with no fault reaching it: {e}"
            ));
            4
        }
    }
}
