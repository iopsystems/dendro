//! A deterministic scheduler: tasks on their own threads, of which exactly
//! one runs at a time. Each simulated file call is a scheduling point
//! ([`point`]): the running task asks the chooser whether to crash, kill
//! itself or fail this call, and which task runs next, then hands over and
//! waits for its turn. Since every choice comes from the chooser and only
//! one thread runs, the same chooser input gives the same run.

use std::cell::{Cell, RefCell};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::fs::SimFs;

/// A simulated file call, for the trace and the fault draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Open,
    Stat,
    Read,
    Write,
    Sync,
    SetLen,
    Punch,
    Allocate,
    Seek,
    Lock,
    Rename,
    Remove,
    SyncDir,
    /// A step of the workload between operations, which does no I/O.
    Boundary,
}

impl Call {
    /// Whether the call changes a file or the directory. A power loss or
    /// a kill is drawn only at these: one at a read is the same as one at
    /// the next call that changes something.
    fn mutates(self) -> bool {
        !matches!(
            self,
            Call::Stat | Call::Read | Call::Seek | Call::Lock | Call::Boundary
        )
    }
}

/// What a call does after its scheduling point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    None,
    /// Fails with `EIO`, changing nothing.
    Eio,
    /// A write lands only its first `n / 256` of its bytes (whole sectors),
    /// then fails with `ENOSPC`.
    Short(u8),
    /// The process is dead or the run is ending: fail at once.
    Dead,
}

impl Fault {
    pub(crate) fn fails(self) -> bool {
        matches!(self, Fault::Eio | Fault::Dead)
    }
    pub(crate) fn check(self) -> io::Result<()> {
        match self {
            Fault::Eio | Fault::Dead => Err(super::fs::errno(5)),
            _ => Ok(()),
        }
    }
}

/// The source of every choice in a run.
pub trait Chooser: Send {
    /// A number below `n` (`n` at least 1).
    fn choose(&mut self, n: usize) -> usize;
    /// `true` with probability `p`.
    fn chance(&mut self, p: f64) -> bool;
}

/// Choices from a seed (splitmix64).
pub struct Seeded(u64);

impl Seeded {
    pub fn new(seed: u64) -> Seeded {
        Seeded(seed ^ 0x9e37_79b9_7f4a_7c15)
    }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl Chooser for Seeded {
    fn choose(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, p: f64) -> bool {
        if p <= 0.0 {
            return false;
        }
        (self.next() >> 11) as f64 / (1u64 << 53) as f64 <= p
    }
}

/// Choices read from bytes, as a fuzzer supplies them. Past the end every
/// choice is 0 and every chance `false`.
pub struct Bytes {
    data: Vec<u8>,
    at: usize,
}

impl Bytes {
    pub fn new(data: Vec<u8>) -> Bytes {
        Bytes { data, at: 0 }
    }
    fn byte(&mut self) -> Option<u8> {
        let b = self.data.get(self.at).copied();
        self.at += 1;
        b
    }
}

impl Chooser for Bytes {
    fn choose(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        let mut v = 0usize;
        let mut span = 1usize;
        while span < n {
            match self.byte() {
                Some(b) => v = (v << 8) | b as usize,
                None => return 0,
            }
            span = span.saturating_mul(256);
        }
        v % n
    }
    fn chance(&mut self, p: f64) -> bool {
        if p <= 0.0 {
            return false;
        }
        // Two bytes, so that a rate below 1/256 is not rounded up.
        match (self.byte(), self.byte()) {
            (Some(a), Some(b)) => (f64::from(u16::from_le_bytes([a, b])) + 0.5) / 65536.0 <= p,
            _ => false,
        }
    }
}

/// Choices replayed from a prefix, then the first alternative, recording
/// every choice point's arity: the exhaustive search walks the tree this
/// records.
pub struct Replay {
    pub prefix: Vec<usize>,
    pub taken: Vec<(usize, usize)>,
}

impl Chooser for Replay {
    fn choose(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        let i = self.taken.len();
        let c = self.prefix.get(i).copied().unwrap_or(0).min(n - 1);
        self.taken.push((c, n));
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

/// How often each kind of event happens, per scheduling point.
#[derive(Clone, Debug)]
pub struct Rates {
    /// Switch to another task (else keep running this one).
    pub switch: f64,
    /// A power loss.
    pub crash: f64,
    /// Kill the writer's process (only at the writer's points).
    pub kill: f64,
    /// Fail a call that changes something with `EIO`.
    pub eio: f64,
    /// Fail a call that reads (a read, a stat, a seek) with `EIO`.
    pub read_eio: f64,
    /// Make a write short.
    pub short: f64,
    /// Split a write into two calls a reader can see between.
    pub split: f64,
    /// At most this many power losses per run.
    pub max_crashes: u32,
    /// At most this many switches at a point where the running task could
    /// have gone on (the exhaustive search's bound); `None` is unbounded.
    pub max_preemptions: Option<u32>,
}

impl Rates {
    pub fn none() -> Rates {
        Rates {
            switch: 0.0,
            crash: 0.0,
            kill: 0.0,
            eio: 0.0,
            read_eio: 0.0,
            short: 0.0,
            split: 0.0,
            max_crashes: 0,
            max_preemptions: None,
        }
    }
}

struct Task {
    done: bool,
    pid: u64,
    /// Whether this task's process may be killed (the writer's).
    killable: bool,
}

struct S {
    running: usize,
    tasks: Vec<Task>,
    chooser: Box<dyn Chooser>,
    rates: Rates,
    steps: u64,
    budget: u64,
    trace: u64,
    preemptions: u32,
    crashes: u32,
    /// Kills of the writer's process, power losses apart.
    kills: u32,
    next_pid: u64,
    abort: Option<String>,
    len_returns: u64,
    last_progress: Instant,
    /// The source of `random_bytes` and the wall clock in a run, apart
    /// from the chooser so that a fuzzer's bytes drive only choices.
    rng: Seeded,
    wall_ns: i64,
    /// What a region writer did with `Index` parts, by [`PartEvent`].
    parts: [u64; 4],
    /// What a region writer's cleaner did, by [`CleanEvent`].
    clean: [u64; 4],
}

/// What a region writer did with an `Index` part, counted per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartEvent {
    /// A part's write and sync returned.
    Written = 0,
    /// The rewrite rule stopped naming a part with a live entry.
    Rewritten = 1,
    /// A part whose every entry is dead is not named again.
    Died = 2,
    /// A cold region was freed.
    ColdFreed = 3,
}

/// Count `e` in the calling task's run; nothing outside a run.
pub(crate) fn note_part(e: PartEvent) {
    if let Some((s, _)) = ctx() {
        s.lock().parts[e as usize] += 1;
    }
}

/// What a region writer's cleaner did (FORMAT-v6-regions §R7.4), counted
/// per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanEvent {
    /// A victim's cleaning completed.
    Cleaned = 0,
    /// A left head region was freed while the writer ran.
    HeadFreed = 1,
    /// A cleaning pass ended on a failed write or sync.
    PassFailed = 2,
    /// A victim's cleaning was refused.
    Refused = 3,
}

/// Count `e` in the calling task's run; nothing outside a run.
pub(crate) fn note_clean(e: CleanEvent) {
    if let Some((s, _)) = ctx() {
        s.lock().clean[e as usize] += 1;
    }
}

/// The scheduler of one run.
pub struct Sched {
    m: Mutex<S>,
    cv: Condvar,
    pub(crate) fs: Arc<SimFs>,
}

thread_local! {
    static CTX: RefCell<Option<(Arc<Sched>, usize)>> = const { RefCell::new(None) };
    static QUIET: Cell<u32> = const { Cell::new(0) };
    static KILL_AFTER: Cell<bool> = const { Cell::new(false) };
    /// The task cannot go on until another runs: switch, without counting
    /// a preemption.
    static WAITING: Cell<bool> = const { Cell::new(false) };
    static HIT: Cell<bool> = const { Cell::new(false) };
}

fn ctx() -> Option<(Arc<Sched>, usize)> {
    CTX.with(|c| c.borrow().clone())
}

/// Run `f` with no scheduling point and no fault: the oracle's own reads.
pub(crate) fn quiet<T>(f: impl FnOnce() -> T) -> T {
    struct Undo;
    impl Drop for Undo {
        fn drop(&mut self) {
            QUIET.with(|q| q.set(q.get() - 1));
        }
    }
    QUIET.with(|q| q.set(q.get() + 1));
    let _undo = Undo;
    f()
}

fn mix(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x0000_0100_0000_01b3)
}

/// The process id of the calling task; 0 outside a run and in quiet code.
pub(crate) fn pid() -> u64 {
    if QUIET.with(Cell::get) > 0 {
        return 0;
    }
    match ctx() {
        Some((s, t)) => s.lock().tasks[t].pid,
        None => 0,
    }
}

/// Whether `SIM_TRACE` is set: print every simulated call and event.
pub(crate) fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SIM_TRACE").is_some())
}

/// Print one trace line from inside the scheduler's lock.
fn trace_locked(f: impl FnOnce() -> String) {
    if tracing() {
        eprintln!("[t{}] {}", task().map_or(-1, |t| t as i64), f());
    }
}

/// Print one trace line, with the task and process, when tracing.
pub(crate) fn trace(f: impl FnOnce() -> String) {
    if tracing() {
        let quiet = QUIET.with(Cell::get) > 0;
        eprintln!(
            "[t{} p{}{}] {}",
            task().map_or(-1, |t| t as i64),
            pid(),
            if quiet { " q" } else { "" },
            f()
        );
    }
}

/// Record that a fault or a death reached the calling task.
pub(crate) fn mark_hit() {
    HIT.with(|h| h.set(true));
}

/// Whether a fault or a death reached the calling task since the last
/// call, and clear it.
pub(crate) fn take_hit() -> bool {
    HIT.with(|h| h.replace(false))
}

/// A number below `n` (at least 1) from the run's random source; 0 outside
/// a run.
pub(crate) fn random_below(n: usize) -> usize {
    let Some((s, _)) = ctx() else {
        return 0;
    };
    let mut st = s.lock();
    (st.rng.next() % n.max(1) as u64) as usize
}

/// Fill `b` from the run's random source; `false` outside a run.
pub(crate) fn random_fill(b: &mut [u8]) -> bool {
    let Some((s, _)) = ctx() else {
        return false;
    };
    let mut st = s.lock();
    for chunk in b.chunks_mut(8) {
        let v = st.rng.next().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    true
}

/// The run's wall clock, which moves 1 ms per reading; `None` outside a
/// run.
pub(crate) fn wall_ns() -> Option<i64> {
    let (s, _) = ctx()?;
    let mut st = s.lock();
    st.wall_ns += 1_000_000;
    Some(st.wall_ns)
}

/// Count a return of a file's length to one a reader read before a punch.
pub(crate) fn note_len_return() {
    if let Some((s, _)) = ctx() {
        s.lock().len_returns += 1;
    }
}

/// Whether to split a write of `sectors` sectors, and where.
pub(crate) fn split(sectors: usize) -> Option<usize> {
    if QUIET.with(Cell::get) > 0 || std::thread::panicking() {
        return None;
    }
    let (s, _) = ctx()?;
    let mut st = s.lock();
    if st.abort.is_some() {
        return None;
    }
    let p = st.rates.split;
    if !st.chooser.chance(p) {
        return None;
    }
    Some(1 + st.chooser.choose(sectors - 1))
}

/// The scheduling point of one simulated call.
pub(crate) fn point(call: Call) -> Fault {
    if QUIET.with(Cell::get) > 0 {
        return Fault::None;
    }
    let Some((s, me)) = ctx() else {
        return Fault::None;
    };
    if std::thread::panicking() {
        mark_hit();
        return Fault::Dead;
    }
    let f = s.point(me, call);
    if f != Fault::None {
        mark_hit();
    }
    f
}

impl Sched {
    pub(crate) fn new(
        fs: Arc<SimFs>,
        chooser: Box<dyn Chooser>,
        rng_seed: u64,
        rates: Rates,
        budget: u64,
    ) -> Arc<Sched> {
        Arc::new(Sched {
            m: Mutex::new(S {
                running: 0,
                tasks: Vec::new(),
                chooser,
                rates,
                steps: 0,
                budget,
                trace: 0xcbf2_9ce4_8422_2325,
                preemptions: 0,
                crashes: 0,
                kills: 0,
                next_pid: 1,
                abort: None,
                len_returns: 0,
                last_progress: Instant::now(),
                rng: Seeded::new(rng_seed),
                wall_ns: 1_700_000_000_000_000_000,
                parts: [0; 4],
                clean: [0; 4],
            }),
            cv: Condvar::new(),
            fs,
        })
    }

    fn lock(&self) -> MutexGuard<'_, S> {
        self.m.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A choice for the workload, outside any scheduling point.
    pub(crate) fn choose(&self, n: usize) -> usize {
        let mut st = self.lock();
        let c = st.chooser.choose(n);
        st.trace = mix(st.trace, c as u64);
        c
    }

    pub(crate) fn trace(&self) -> u64 {
        self.lock().trace
    }

    pub(crate) fn steps(&self) -> u64 {
        self.lock().steps
    }

    /// The cleaner's events, by [`CleanEvent`].
    pub(crate) fn clean(&self) -> [u64; 4] {
        self.lock().clean
    }

    /// The parts written, rewritten, died and cold regions freed.
    pub(crate) fn parts(&self) -> [u64; 4] {
        self.lock().parts
    }

    pub(crate) fn len_returns(&self) -> u64 {
        self.lock().len_returns
    }

    pub(crate) fn aborted(&self) -> Option<String> {
        self.lock().abort.clone()
    }

    /// End the run with a failure: every later call fails at once.
    pub(crate) fn fail(&self, why: String) {
        let mut st = self.lock();
        if st.abort.is_none() {
            st.abort = Some(why);
        }
    }

    /// Give task `t` a new process (after its old one died).
    pub(crate) fn respawn(&self, t: usize) {
        let mut st = self.lock();
        let pid = st.next_pid;
        st.next_pid += 1;
        st.tasks[t].pid = pid;
    }

    pub(crate) fn crashes(&self) -> u32 {
        self.lock().crashes
    }

    pub(crate) fn kills(&self) -> u32 {
        self.lock().kills
    }

    fn point(self: &Arc<Self>, me: usize, call: Call) -> Fault {
        if KILL_AFTER.with(|k| k.replace(false)) {
            let pid = self.lock().tasks[me].pid;
            self.fs.kill(pid);
        }
        let mut st = self.lock();
        if st.abort.is_some() {
            return Fault::Dead;
        }
        st.steps += 1;
        st.last_progress = Instant::now();
        st.trace = mix(st.trace, (me as u64) << 8 | call as u64);
        if st.steps > st.budget {
            st.abort = Some(format!(
                "step budget of {} scheduling points exhausted (a hang?)",
                st.budget
            ));
            return Fault::Dead;
        }
        // A power loss.
        if call.mutates() && st.crashes < st.rates.max_crashes {
            let p = st.rates.crash;
            if st.chooser.chance(p) {
                st.crashes += 1;
                trace_locked(|| format!("POWER LOSS at {call:?}"));
                st.trace = mix(st.trace, 0xc0a5);
                let pids: Vec<u64> = st.tasks.iter().map(|t| t.pid).collect();
                {
                    let chooser = &mut st.chooser;
                    let mut pick = |n: usize| chooser.choose(n);
                    self.fs.crash(&mut pick);
                }
                for pid in pids {
                    self.fs.kill(pid);
                }
            }
        }
        // A kill of the writer's process.
        let mut fault = Fault::None;
        if call.mutates() && st.tasks[me].killable {
            let p = st.rates.kill;
            if st.chooser.chance(p) {
                st.trace = mix(st.trace, 0x4b11);
                st.kills += 1;
                trace_locked(|| format!("KILL at {call:?}"));
                if call == Call::Write && st.chooser.chance(0.5) {
                    let frac = st.chooser.choose(256) as u8;
                    KILL_AFTER.with(|k| k.set(true));
                    fault = Fault::Short(frac);
                } else {
                    let pid = st.tasks[me].pid;
                    drop(st);
                    self.fs.kill(pid);
                    st = self.lock();
                    fault = Fault::Dead;
                }
            }
        }
        // Who runs next.
        let runnable: Vec<usize> = (0..st.tasks.len()).filter(|&t| !st.tasks[t].done).collect();
        let bounded = st
            .rates
            .max_preemptions
            .is_some_and(|m| st.preemptions >= m);
        let p = st.rates.switch;
        let waiting = WAITING.with(|w| w.replace(false));
        let next = if runnable.len() > 1 && waiting {
            let others: Vec<usize> = runnable.iter().copied().filter(|&t| t != me).collect();
            others[st.chooser.choose(others.len())]
        } else if runnable.len() > 1 && !bounded && st.chooser.chance(p) {
            let others: Vec<usize> = runnable.iter().copied().filter(|&t| t != me).collect();
            let i = st.chooser.choose(others.len());
            st.preemptions += 1;
            others[i]
        } else {
            me
        };
        st.trace = mix(st.trace, next as u64);
        if next != me {
            st.running = next;
            self.cv.notify_all();
            while st.running != me && st.abort.is_none() {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.abort.is_some() {
                return Fault::Dead;
            }
        }
        if fault != Fault::None {
            return fault;
        }
        // A fault in this call.
        if call != Call::Boundary {
            let p = if call.mutates() {
                st.rates.eio
            } else {
                st.rates.read_eio
            };
            if st.chooser.chance(p) {
                st.trace = mix(st.trace, 0xe10);
                trace_locked(|| format!("EIO at {call:?}"));
                return Fault::Eio;
            }
            if call == Call::Write {
                let p = st.rates.short;
                if st.chooser.chance(p) {
                    let frac = st.chooser.choose(256) as u8;
                    st.trace = mix(st.trace, 0x5407 ^ u64::from(frac));
                    return Fault::Short(frac);
                }
            }
        }
        Fault::None
    }

    /// Hand the baton on from `me`, which has finished.
    fn finish(&self, me: usize) {
        let mut st = self.lock();
        st.tasks[me].done = true;
        let runnable: Vec<usize> = (0..st.tasks.len()).filter(|&t| !st.tasks[t].done).collect();
        if !runnable.is_empty() {
            let i = st.chooser.choose(runnable.len());
            st.running = runnable[i];
        }
        st.last_progress = Instant::now();
        self.cv.notify_all();
    }

    /// Run `tasks` to the end, one at a time; task `i` is killable when
    /// `killable[i]`. A panic in a task ends the run with its message. A run
    /// with no scheduling point for `hang` ends as a hang, leaving its
    /// threads behind.
    pub(crate) fn run(
        self: &Arc<Self>,
        tasks: Vec<(bool, Box<dyn FnOnce() + Send>)>,
        hang: Duration,
    ) -> Result<(), String> {
        {
            let mut st = self.lock();
            for (killable, _) in &tasks {
                let pid = st.next_pid;
                st.next_pid += 1;
                st.tasks.push(Task {
                    done: false,
                    pid,
                    killable: *killable,
                });
            }
            st.running = 0;
            st.last_progress = Instant::now();
        }
        let mut handles = Vec::new();
        for (i, (_, f)) in tasks.into_iter().enumerate() {
            let s = self.clone();
            let h = std::thread::Builder::new()
                .name(format!("sim-task-{i}"))
                .stack_size(8 << 20)
                .spawn(move || {
                    CTX.with(|c| *c.borrow_mut() = Some((s.clone(), i)));
                    {
                        let mut st = s.lock();
                        while st.running != i && st.abort.is_none() {
                            st = s.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
                    if let Err(e) = r {
                        let msg = e
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_else(|| "a panic".into());
                        s.fail(format!("task {i} panicked: {msg}"));
                        s.cv.notify_all();
                    }
                    s.finish(i);
                    CTX.with(|c| *c.borrow_mut() = None);
                })
                .expect("spawn a task thread");
            handles.push(h);
        }
        let mut st = self.lock();
        loop {
            if st.tasks.iter().all(|t| t.done) {
                break;
            }
            let (g, _) = self
                .cv
                .wait_timeout(st, Duration::from_millis(200))
                .unwrap_or_else(|e| e.into_inner());
            st = g;
            if st.last_progress.elapsed() > hang {
                let why = format!(
                    "no scheduling point for {hang:?} at step {}: a hang outside the file calls",
                    st.steps
                );
                st.abort = Some(why.clone());
                self.cv.notify_all();
                return Err(why);
            }
        }
        drop(st);
        for h in handles {
            let _ = h.join();
        }
        match self.aborted() {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }
}

/// The task index of the calling thread in its run.
pub(crate) fn task() -> Option<usize> {
    ctx().map(|(_, t)| t)
}

/// A scheduling point between workload operations.
pub(crate) fn boundary() {
    let _ = point(Call::Boundary);
}

/// A scheduling point at which the task waits for another: another task
/// runs next if one can.
pub(crate) fn wait() {
    WAITING.with(|w| w.set(true));
    let _ = point(Call::Boundary);
    WAITING.with(|w| w.set(false));
}
