//! Space on a writing handle (FORMAT-v6.md §10): the rebase (§10.6), on
//! request and at close, and `space_stats` (§10.7).

use std::time::{Duration, Instant};

use std::path::PathBuf;

use super::super::types::SpaceStats;
use super::super::v6::codec::FileId;
use super::super::v6::sys;
use super::super::v6::writer::{rebase_path, LogWriter};
use super::{dense, ArchiveMut, State};
use crate::error::{Error, Result};

/// §10.6: the deadline of the rebase at close. The copy checks it before
/// each of its commits; past it, the rebase is abandoned and the archive
/// closed as it is. The index, sync, rename and directory sync after the
/// copy do not check it.
pub(crate) const REBASE_AT_CLOSE_BUDGET: Duration = Duration::from_secs(5);

/// §10.6: the most live bytes a rebase at close copies when no incremental
/// rebase is in progress, so a close does not start a copy that cannot
/// finish in [`REBASE_AT_CLOSE_BUDGET`] and then repeat it at every close.
/// A close with an incremental rebase in progress applies the limit to the
/// segment bytes the rebase has left to copy instead, and abandons the
/// rebase when more are left. Gate 2 measured
/// the rebase at close on EC2 c7i.xlarge (ext4 and xfs on gp3) at 172 to
/// 221 MB/s, so 256 MiB takes 1.2 to 1.6 s of the 5 s budget.
pub(crate) const REBASE_AT_CLOSE_MAX_LIVE: u64 = 256 << 20;

/// §10.6, trigger while writing: the apparent size past which a rebase
/// runs, when it is also more than [`REBASE_WHILE_WRITING_LIVE_FACTOR`]
/// times the live bytes.
pub(crate) const REBASE_WHILE_WRITING_MIN_APPARENT: u64 = 1 << 30;

/// §10.6, trigger while writing: the apparent size, as a multiple of the
/// live bytes, past which a rebase runs (with
/// [`REBASE_WHILE_WRITING_MIN_APPARENT`]). At 2, each rebase copies at most
/// as many bytes as it removes from the file, so the bytes rebases write
/// are at most the bytes appended, whatever the archive's size.
pub(crate) const REBASE_WHILE_WRITING_LIVE_FACTOR: u64 = 2;

/// §10.6, both triggers while writing: the most live bytes an archive may
/// have for a rebase while writing to start. None: the rebase copies in
/// steps of [`REBASE_STEP_BYTES`], so its pauses do not grow with the
/// archive.
pub(crate) const REBASE_WHILE_WRITING_MAX_LIVE: u64 = u64::MAX;

/// §10.6: the most segment bytes one step of an incremental rebase copies
/// (one segment larger than this is copied whole). At Gate 2's measured
/// 172 to 221 MB/s, about 0.3 to 0.4 s.
pub(crate) const REBASE_STEP_BYTES: u64 = 64 << 20;

/// §10.6: after a step of the rebase while writing whose pause took t, the
/// writer runs no step, and starts no rebase, for this many times t, so
/// steps take at most a quarter of its wall time. The final step always
/// rests; another step rests only when the backlog it left is the smallest
/// of its rebase so far: a recording that seals segments
/// faster than rested steps copy them gets back-to-back steps until the
/// backlog falls, so the cap never stops a rebase from finishing.
pub(crate) const REBASE_STEP_REST_FACTOR: u32 = 3;

/// §10.6, trigger where punching is unavailable: the bytes that are not
/// live must exceed this as well as the live bytes. Without it, an archive
/// with little live data rebases every time it appends that little again.
pub(crate) const REBASE_UNPUNCHED_MIN_DEAD: u64 = 64 << 20;

/// §10.6: the deadline of each step of a rebase while writing, and of its
/// final step, checked as at close.
pub(crate) const REBASE_WHILE_WRITING_BUDGET: Duration = REBASE_AT_CLOSE_BUDGET;

/// §10.6: after a rebase while writing is skipped (it failed before its
/// rename, or ran past its deadline), the writer does not try again for
/// this long, so a condition that still holds does not start a copy after
/// every message. Each further skip in a row doubles the wait, up to
/// [`REBASE_WHILE_WRITING_MAX_RETRY`]; a rebase that runs resets it.
pub(crate) const REBASE_WHILE_WRITING_RETRY: Duration = Duration::from_secs(60);

/// §10.6: the longest wait between tries of a rebase while writing that
/// keeps being skipped. A copy that never finishes in
/// [`REBASE_WHILE_WRITING_BUDGET`] then costs one pause of about that
/// budget, and up to [`REBASE_WHILE_WRITING_MAX_LIVE`] bytes written and
/// deleted, per hour.
pub(crate) const REBASE_WHILE_WRITING_MAX_RETRY: Duration = Duration::from_secs(3600);

/// The thresholds of the rebase while writing (FORMAT-v6.md §10.6), for
/// tests that need it to run on a small archive. [`Default`] gives the
/// values the writer uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebaseWhileWriting {
    /// Trigger 1 holds when the apparent size exceeds the larger of this
    /// and `live_factor` times the live bytes. 1 GiB.
    pub min_apparent: u64,
    /// See `min_apparent`. 2.
    pub live_factor: u64,
    /// Neither trigger holds when live bytes exceed this. No limit
    /// (`u64::MAX`).
    pub max_live: u64,
    /// Trigger 2, on a handle that has had a punch refused, holds when the
    /// bytes that are not live (apparent minus live) exceed the larger of
    /// this and the live bytes. 64 MiB.
    pub min_unpunched: u64,
    /// The deadline of each step's copy. 5 s.
    pub budget: Duration,
    /// The most segment bytes one step copies. 64 MiB. The final step
    /// runs once fewer than this are left to copy.
    pub step_bytes: u64,
    /// After a step (or final step) whose pause took t, no step for
    /// `rest_factor` × t. 3, so steps take at most a quarter of the
    /// writer's wall time. A step that did not lower its rebase's backlog
    /// below the smallest so far does not rest. 0 runs steps back to back.
    pub rest_factor: u32,
    /// The wait after a skipped rebase before the next try. 60 s. It
    /// doubles with each further skip in a row, up to `max_retry_after`,
    /// and a rebase that runs resets it.
    pub retry_after: Duration,
    /// The longest wait between tries. 1 h.
    pub max_retry_after: Duration,
}

impl Default for RebaseWhileWriting {
    fn default() -> Self {
        RebaseWhileWriting {
            min_apparent: REBASE_WHILE_WRITING_MIN_APPARENT,
            live_factor: REBASE_WHILE_WRITING_LIVE_FACTOR,
            max_live: REBASE_WHILE_WRITING_MAX_LIVE,
            min_unpunched: REBASE_UNPUNCHED_MIN_DEAD,
            budget: REBASE_WHILE_WRITING_BUDGET,
            step_bytes: REBASE_STEP_BYTES,
            rest_factor: REBASE_STEP_REST_FACTOR,
            retry_after: REBASE_WHILE_WRITING_RETRY,
            max_retry_after: REBASE_WHILE_WRITING_MAX_RETRY,
        }
    }
}

/// Which of §10.6's triggers while writing holds.
#[cfg_attr(not(feature = "write"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// The apparent size passed its bound.
    Apparent,
    /// Punching was refused, and the bytes that are not live passed theirs.
    Unpunched,
}

#[cfg_attr(not(feature = "write"), allow(dead_code))]
impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Trigger::Apparent => "apparent",
            Trigger::Unpunched => "unpunched",
        }
    }
}

#[cfg_attr(not(feature = "write"), allow(dead_code))]
impl RebaseWhileWriting {
    /// The trigger that holds for an archive of `apparent` bytes with
    /// `live` live bytes, on a handle that can still punch or not.
    pub(crate) fn trigger(&self, apparent: u64, live: u64, can_punch: bool) -> Option<Trigger> {
        if live > self.max_live {
            return None;
        }
        if apparent > self.min_apparent.max(self.live_factor.saturating_mul(live)) {
            return Some(Trigger::Apparent);
        }
        if !can_punch && apparent.saturating_sub(live) > self.min_unpunched.max(live) {
            return Some(Trigger::Unpunched);
        }
        None
    }
}

/// The rebase while writing's thresholds and when it may next run.
#[cfg_attr(not(feature = "write"), allow(dead_code))]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct WritingRebase {
    pub(super) limits: RebaseWhileWriting,
    /// After a skipped rebase: no try before this.
    pub(super) retry_at: Option<Instant>,
    /// Rebases skipped in a row since the last that ran.
    pub(super) skips: u32,
    /// After a step that rests ([`RebaseWhileWriting::rest_factor`]): no
    /// step before this.
    pub(super) rest_until: Option<Instant>,
}

#[cfg_attr(not(feature = "write"), allow(dead_code))]
impl WritingRebase {
    /// The wait after the `skips`th skipped rebase in a row (1 is the
    /// first): `retry_after` doubled `skips - 1` times, at most
    /// `max_retry_after`.
    fn wait_after(limits: &RebaseWhileWriting, skips: u32) -> Duration {
        let doublings = skips.saturating_sub(1).min(31);
        limits
            .retry_after
            .checked_mul(1 << doublings)
            .map_or(limits.max_retry_after, |w| w.min(limits.max_retry_after))
    }

    /// A rebase was skipped at `now`: wait longer before the next try.
    fn skipped(&mut self, now: Instant) {
        self.skips = self.skips.saturating_add(1);
        // A wait too long to add (`Duration::MAX`) means no retry this run.
        self.retry_at = Some(
            now.checked_add(Self::wait_after(&self.limits, self.skips))
                .unwrap_or_else(|| now + Duration::from_secs(100 * 365 * 24 * 3600)),
        );
    }

    /// A rebase ran: the next may run as soon as a trigger holds.
    fn ran(&mut self) {
        self.skips = 0;
        self.retry_at = None;
    }
}

/// The limits of the rebase at close: [`REBASE_AT_CLOSE_BUDGET`] and
/// [`REBASE_AT_CLOSE_MAX_LIVE`], except in tests.
#[derive(Debug, Clone, Copy)]
pub(super) struct CloseLimits {
    pub(super) budget: Duration,
    pub(super) max_live: u64,
}

impl Default for CloseLimits {
    fn default() -> Self {
        CloseLimits {
            budget: REBASE_AT_CLOSE_BUDGET,
            max_live: REBASE_AT_CLOSE_MAX_LIVE,
        }
    }
}

/// What a rebase did, for the lines of `DENDRO_SPACE_STATS`.
#[derive(Debug, Clone, Copy)]
pub(super) struct RebaseRun {
    /// The live bytes of the file it replaced.
    live_bytes: u64,
    /// The length of the file it wrote.
    copied_bytes: u64,
    /// The time of the call that finished it: the final step's pause.
    took: Duration,
    /// The steps before the final one.
    steps: u64,
    /// From the rebase's start to its end, steps and the time between
    /// them included.
    elapsed: Duration,
}

/// An incremental rebase in progress (FORMAT-v6.md §10.6): the new file
/// and what has been copied into it, held by the handle between steps.
pub(super) struct Build {
    /// The writer of `<path>.dendro-rebase`, holding its lock.
    nw: LogWriter,
    /// The archive's path with its symlinks resolved: the rename's target.
    path: PathBuf,
    /// A descriptor of the archive's file, to check before the rename that
    /// the path still names it.
    held: std::fs::File,
    /// The `file_uuid` of the file being rebased. A step finding another
    /// is abandoned.
    from: FileId,
    copy: dense::Incremental,
    /// What started it while writing; `None` on request or at close.
    trigger: Option<Trigger>,
    started: Instant,
    /// Steps run.
    steps: u64,
    /// Segment bytes left to copy after the last step.
    backlog: u64,
    /// The smallest `backlog` after any step so far.
    least_backlog: u64,
}

impl std::fmt::Debug for Build {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Build")
            .field("path", &self.path)
            .field("steps", &self.steps)
            .field("backlog", &self.backlog)
            .finish()
    }
}

/// What one call of the rebase while writing did.
enum Did {
    /// A step: segment bytes copied and left, and the pause.
    Step(dense::Progress, Duration),
    /// The final step: the rebase was renamed over the archive.
    Ran(RebaseRun),
}

impl ArchiveMut {
    /// Rewrite the archive densely (FORMAT-v6.md §10.6): its live content
    /// goes to `<path>.dendro-rebase`, under this handle's writer lock and
    /// the new file's own, which is synced and renamed over the archive.
    /// The old file then gets a `Superseded` record, so a reader still on
    /// it reopens by path. The new file keeps the archive's
    /// `lineage_uuid`, has a new `file_uuid`, names the old one in
    /// `rebased_from`, and has the old one's `generation` plus one, which a
    /// reader compares to decide whether to follow it (§12.1). Its apparent
    /// size is its live content: every punched hole and dead record is gone.
    ///
    /// A failure before the rename leaves the archive as it was and removes
    /// the temporary file. A `<path>.dendro-rebase` whose lock is held is
    /// another rebase's, and this one fails with [`Error::InUse`].
    ///
    /// One error comes after the rebase has taken effect: the directory
    /// sync after the rename. The handle then writes the new file at
    /// `<path>`, and its next append syncs the directory again and fails if
    /// that fails, so no later commit is reported durable until the rename
    /// is. Until then a power loss may bring back the old file at `<path>`,
    /// which holds the archive as it was when the rebase started. A later
    /// writer's open of the new file also syncs the directory first. Check
    /// [`file_uuid`](crate::archive::Archive::file_uuid) to tell this error
    /// from one before the rename. A failed `Superseded` append to the old
    /// file is not reported: readers of the old file opened by path move to
    /// the new one when they see the path name another file, except on
    /// Windows, where they stay on the old file.
    ///
    /// A symlinked path is resolved first, so the rename replaces the
    /// archive and the link keeps pointing at it. The rebase returns an
    /// error, and leaves the archive as it was, when the resolved path no
    /// longer names the file this handle writes (a link retargeted, or
    /// another file renamed over the path), or when the file has more than
    /// one hard link: the other names would stay on the replaced file. Both
    /// are checked before the copy and again just before the rename.
    ///
    /// An archive in memory has no file to rebase; this returns an error.
    pub fn rebase(&mut self) -> Result<()> {
        self.rebase_with(false, None).map(|_| ())
    }

    /// `space_stats().live_bytes` (§10.7): the bytes of records not dead
    /// and not awaiting an index, about what a rebase copies.
    fn live_bytes(&self) -> Result<u64> {
        let state = self.db.state.borrow();
        let State::Writer(w) = &*state else {
            unreachable!("an ArchiveMut holds a writer");
        };
        Ok(w.space_report()?.2.map_or(0, |s| s.live_bytes))
    }

    /// Whether the archive is a file (not in memory).
    pub(crate) fn on_file(&self) -> bool {
        matches!(&*self.db.state.borrow(), State::Writer(w) if w.on_file())
    }

    /// The rebase, writing `Closed` after the index when `closing`, and
    /// abandoned at the first commit after `deadline`. An incremental
    /// rebase in progress is finished; otherwise one is started and
    /// finished in this call.
    pub(super) fn rebase_with(
        &mut self,
        closing: bool,
        deadline: Option<Instant>,
    ) -> Result<RebaseRun> {
        if self.build.is_none() {
            self.build_start(None)?;
        }
        self.build_finish(closing, deadline)
    }

    /// §10.6 steps 1 and the start of 2: create `<path>.dendro-rebase`,
    /// write its header, and hold it as the handle's [`Build`].
    fn build_start(&mut self, trigger: Option<Trigger>) -> Result<()> {
        debug_assert!(self.build.is_none());
        let (path, header, faults) = {
            let state = self.db.state.borrow();
            let State::Writer(w) = &*state else {
                unreachable!("an ArchiveMut holds a writer");
            };
            if !w.on_file() {
                return Err(Error::Message(
                    "an archive in memory has no file to rebase".into(),
                ));
            }
            (
                w.path().to_path_buf(),
                w.header().clone(),
                w.faults().clone(),
            )
        };
        let held = {
            let state = self.db.state.borrow();
            let State::Writer(w) = &*state else {
                unreachable!("an ArchiveMut holds a writer");
            };
            w.file_clone()
        }
        .ok_or_else(|| Error::Message("failed to duplicate the archive's descriptor".into()))?;
        let path = rebase_target(&path, &held)?;
        // Read only on a file: `Instant::now` panics on wasm32-unknown-unknown.
        let started = Instant::now();
        let nw = LogWriter::create_rebase(&path, &header, faults.clone()).inspect_err(|_| {
            faults.rebase_ended();
        })?;
        self.build = Some(Box::new(Build {
            nw,
            path,
            held,
            from: header.file_uuid,
            copy: dense::Incremental::default(),
            trigger,
            started,
            steps: 0,
            backlog: u64::MAX,
            least_backlog: u64::MAX,
        }));
        Ok(())
    }

    /// Remove the new file of the rebase in progress and drop it. A crash
    /// fault refuses the removal, as a kill would leave the file. The name
    /// was resolved when the rebase started; if it no longer names this
    /// rebase's file (the directory was renamed since), nothing is removed,
    /// and the next writer's open of the archive removes the file (§8.1).
    fn build_abandon(&mut self) {
        if let Some(b) = self.build.take() {
            let faults = b.nw.faults().clone();
            let tmp = rebase_path(&b.path);
            let ours =
                b.nw.file_clone()
                    .is_some_and(|f| sys::is_file_at(&f, &tmp).unwrap_or(false));
            if ours {
                let _ = sys::remove(&tmp, &faults);
            }
            drop(b);
            faults.rebase_ended();
        }
    }

    /// The rebase in progress, if the archive is still the file it
    /// started from; otherwise it is abandoned and this is an error.
    fn build_current(&mut self) -> Result<Box<Build>> {
        let b = self
            .build
            .take()
            .ok_or_else(|| Error::Message("no rebase is in progress".into()))?;
        if b.from != self.file_uuid() {
            self.build = Some(b);
            self.build_abandon();
            return Err(Error::Message(
                "the archive's file changed under the rebase in progress".into(),
            ));
        }
        b.nw.faults().rebase_resumed();
        Ok(b)
    }

    /// One step of the rebase in progress: at most `limit` segment bytes,
    /// each commit checked against `deadline`. A failure abandons it.
    fn build_step(&mut self, limit: u64, deadline: Instant) -> Result<dense::Progress> {
        let mut b = self.build_current()?;
        b.nw.set_deadline(Some(deadline));
        let r = b.copy.step(&self.db, &mut b.nw, limit);
        b.nw.set_deadline(None);
        match r {
            Ok(p) => {
                b.steps += 1;
                b.backlog = p.backlog;
                b.least_backlog = b.least_backlog.min(p.backlog);
                b.nw.faults().rebase_paused();
                self.build = Some(b);
                Ok(p)
            }
            Err(e) => {
                self.build = Some(b);
                self.build_abandon();
                Err(e)
            }
        }
    }

    /// The final step of the rebase in progress (§10.6 steps 2 to 4): copy
    /// the segments not yet copied and restate what can change in place
    /// ([`dense::Incremental::finish`]), then the index (and `Closed` when
    /// `closing`), sync, rename, directory sync and `Superseded`. The copy's
    /// commits check `deadline`; the steps after it do not.
    fn build_finish(&mut self, closing: bool, deadline: Option<Instant>) -> Result<RebaseRun> {
        let live_bytes = self.live_bytes()?;
        let mut b = self.build_current()?;
        let call = Instant::now();
        let faults = b.nw.faults().clone();
        b.nw.set_deadline(deadline);
        let path = b.path.clone();
        let written = {
            let Build { nw, copy, held, .. } = &mut *b;
            copy.finish(&self.db, nw).and_then(|()| {
                nw.set_deadline(None);
                nw.finish_rebase(&path, closing, Some(held))
            })
        };
        let renamed = b.nw.path() == path;
        if !renamed {
            // Not yet renamed: the archive is as it was.
            self.build = Some(b);
            self.build_abandon();
            return Err(written.err().unwrap_or_else(|| {
                Error::Message(format!("{}: the rebase did not rename", path.display()))
            }));
        }
        let Build {
            mut nw,
            started,
            steps,
            ..
        } = *b;
        let copied_bytes = nw.end();
        let new_uuid = nw.header().file_uuid;
        nw.mark_synced_commits();
        let mut state = self.db.state.borrow_mut();
        let State::Writer(w) = &mut *state else {
            unreachable!("an ArchiveMut holds a writer");
        };
        nw.take_counts(w);
        if let Some(c) = nw.counts_mut() {
            c.rebases += 1;
        }
        let mut old = std::mem::replace(w, Box::new(nw));
        drop(state);
        match written {
            Ok(()) => {
                // Step 4. A failure leaves the old file complete and without
                // `Superseded`; its readers move when they see the path name
                // another file (§12.1).
                let _ = old.supersede(&new_uuid);
                faults.rebase_ended();
                Ok(RebaseRun {
                    live_bytes,
                    copied_bytes,
                    took: call.elapsed(),
                    steps,
                    elapsed: started.elapsed(),
                })
            }
            // The directory sync after the rename failed: the rename may
            // not survive a power loss, and an old file ending in
            // `Superseded` would then refuse every writer (§8.1). So the
            // old file gets nothing, and the error is reported. This
            // handle writes the new file, whose next append syncs the
            // directory again; readers of the old file move when they see
            // the path name another file (§12.1).
            Err(e) => {
                faults.rebase_ended();
                Err(e)
            }
        }
    }

    /// [`rebase`](Self::rebase), with a failure counted in
    /// `space_stats().rebases_skipped` and `last_rebase_skipped` rather
    /// than returned: for a caller whose own work has committed and does
    /// not depend on the rebase.
    /// An error after the rebase took effect (the directory sync after the
    /// rename) is not a skipped rebase: it is counted in `rebases` only.
    pub(crate) fn rebase_or_count(&mut self) {
        let before = self.file_uuid();
        if let Err(e) = self.rebase_with(false, None) {
            if self.file_uuid() == before {
                self.count_skipped_rebase(&e.to_string());
            }
        }
    }

    /// §10.6's rebase while writing, one step per call. With no rebase in
    /// progress, when one of its triggers holds, start one and run its
    /// first step. With one in progress, run its next step, or its final
    /// step once fewer than [`RebaseWhileWriting::step_bytes`] segment
    /// bytes are left to copy. Each step's copy has
    /// [`RebaseWhileWriting::budget`] as its deadline. For a writer that
    /// owns the handle between its own commits (the background
    /// [`Writer`](crate::writer::Writer)), called between messages. Returns
    /// the trigger and the step's result, or `None` when nothing ran.
    ///
    /// A failure before the rename abandons the rebase, removes its file,
    /// is counted in `rebases_skipped` and `last_rebase_skipped`, and
    /// starts the wait before the next try:
    /// [`RebaseWhileWriting::retry_after`], doubled for each further skip
    /// in a row, up to [`RebaseWhileWriting::max_retry_after`]. A failure
    /// after the rename (the directory sync) is counted in `rebases` only,
    /// as for any rebase. Neither is returned as an error: the archive's
    /// committed content is unchanged either way.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn rebase_while_writing_if_due(&mut self) -> Option<(&'static str, Result<()>)> {
        let limits = self.writing_rebase.limits;
        if self
            .writing_rebase
            .rest_until
            .is_some_and(|t| Instant::now() < t)
        {
            return None;
        }
        let trigger = match &self.build {
            Some(b) => b.trigger.unwrap_or(Trigger::Apparent),
            None => {
                if self
                    .writing_rebase
                    .retry_at
                    .is_some_and(|t| Instant::now() < t)
                {
                    return None;
                }
                let trigger = {
                    let state = self.db.state.borrow();
                    let State::Writer(w) = &*state else {
                        return None;
                    };
                    let (apparent, live, can_punch) = w.rebase_inputs()?;
                    limits.trigger(apparent, live, can_punch)?
                };
                trigger
            }
        };
        let before = self.file_uuid();
        let least_before = self.build.as_ref().map_or(u64::MAX, |b| b.least_backlog);
        let call = Instant::now();
        let run = (|| {
            if self.build.is_none() {
                self.build_start(Some(trigger))?;
            }
            let backlog = self.build.as_ref().map_or(0, |b| b.backlog);
            if backlog == 0 || backlog < limits.step_bytes {
                self.build_finish(false, Some(Instant::now() + limits.budget))
                    .map(Did::Ran)
            } else {
                self.build_step(limits.step_bytes, Instant::now() + limits.budget)
                    .map(|p| Did::Step(p, call.elapsed()))
            }
        })();
        // The cap on the writer's time spent on steps
        // (`RebaseWhileWriting::rest_factor`).
        let took = call.elapsed();
        let rests = match &run {
            Ok(Did::Step(p, _)) => p.backlog < least_before,
            Ok(Did::Ran(_)) => true,
            Err(_) => false,
        };
        let rest = if rests {
            took.saturating_mul(limits.rest_factor)
        } else {
            Duration::ZERO
        };
        self.writing_rebase.rest_until = (!rest.is_zero()).then(|| Instant::now() + rest);
        let outcome = match &run {
            Ok(Did::Step(p, took)) => format!(
                ",\"rebase\":\"step\",\"rebase_trigger\":\"{}\",\"rebase_step_bytes\":{},\
                 \"rebase_backlog_bytes\":{},\"rebase_ms\":{}",
                trigger.name(),
                p.copied,
                p.backlog,
                took.as_millis()
            ),
            Ok(Did::Ran(run)) => {
                self.writing_rebase.ran();
                format!(
                    ",\"rebase\":\"ran\",\"rebase_trigger\":\"{}\",\"rebase_live_bytes\":{},\
                     \"rebase_copied_bytes\":{},\"rebase_ms\":{},\"rebase_steps\":{},\
                     \"rebase_elapsed_ms\":{}",
                    trigger.name(),
                    run.live_bytes,
                    run.copied_bytes,
                    run.took.as_millis(),
                    run.steps,
                    run.elapsed.as_millis()
                )
            }
            Err(e) if self.file_uuid() != before => {
                self.writing_rebase.ran();
                format!(
                    ",\"rebase\":\"ran\",\"rebase_trigger\":\"{}\",\"rebase_reason\":{}",
                    trigger.name(),
                    json_string(&e.to_string())
                )
            }
            Err(e) => {
                let reason = format!("while writing ({}): {e}", trigger.name());
                self.count_skipped_rebase(&reason);
                self.writing_rebase.skipped(Instant::now());
                format!(
                    ",\"rebase\":\"skipped\",\"rebase_trigger\":\"{}\",\"rebase_reason\":{}",
                    trigger.name(),
                    json_string(&reason)
                )
            }
        };
        let outcome = if run.is_ok() {
            format!("{outcome},\"rebase_rest_ms\":{}", rest.as_millis())
        } else {
            outcome
        };
        if let State::Writer(w) = &mut *self.db.state.borrow_mut() {
            w.write_stats_line(&outcome);
        }
        Some((trigger.name(), run.map(|_| ())))
    }

    /// How long until the next step of the rebase in progress may run, when
    /// one is in progress and resting after a step
    /// ([`RebaseWhileWriting::rest_factor`]); `None` otherwise. The
    /// background [`Writer`](crate::writer::Writer) waits for a message no
    /// longer than this, so an idle writer still takes the next step.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn rebase_step_wait(&self) -> Option<Duration> {
        self.build.as_ref()?;
        let until = self.writing_rebase.rest_until?;
        Some(until.saturating_duration_since(Instant::now()))
    }

    /// One call of the rebase while writing (FORMAT-v6.md §10.6) with
    /// `limits`, as the background [`Writer`](crate::writer::Writer) makes
    /// between messages: start a rebase when a trigger holds, or run the
    /// next step or the final step of the one in progress. `None` when
    /// nothing ran; otherwise the step's result. For tests that drive the
    /// steps of an incremental rebase one at a time.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rebase_while_writing_step(&mut self, limits: RebaseWhileWriting) -> Option<Result<()>> {
        if self.writing_rebase.limits != limits {
            self.set_rebase_while_writing(limits);
        }
        self.rebase_while_writing_if_due().map(|(_, r)| r)
    }

    /// Set the thresholds of the rebase while writing (FORMAT-v6.md
    /// §10.6), in place of [`RebaseWhileWriting::default`].
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_rebase_while_writing(&mut self, limits: RebaseWhileWriting) {
        self.writing_rebase = WritingRebase {
            limits,
            retry_at: None,
            skips: 0,
            rest_until: None,
        };
    }

    fn count_skipped_rebase(&mut self, reason: &str) {
        if let State::Writer(w) = &mut *self.db.state.borrow_mut() {
            if let Some(c) = w.counts_mut() {
                c.rebases_skipped += 1;
                c.last_rebase_skipped = Some(reason.to_string());
            }
        }
    }

    /// Close: the rebase at close (§10.6), then an `Index`, `Closed` and a
    /// full sync (§4.4; only `Closed` when the log already ends with an
    /// `Index`, and no `Index` or `Closed` when the handle opened a file
    /// ending in `Closed` and added no record), then the close line of
    /// `DENDRO_SPACE_STATS`. An incremental rebase in progress is finished
    /// when the segment bytes it has left to copy are at most
    /// [`CloseLimits::max_live`], whatever the archive's live bytes, and
    /// abandoned otherwise; with none in progress a rebase runs when its
    /// conditions at close hold and live bytes are at most that limit.
    pub(super) fn close_with_rebase(&mut self) {
        let building = self.build.is_some();
        let due = building
            || matches!(&*self.db.state.borrow(), State::Writer(w) if w.rebase_due_at_close());
        let mut outcome = String::from(",\"close\":true,\"rebase\":\"not due\"");
        if due {
            let before = self.file_uuid();
            let limits = self.close_limits;
            let live = self.live_bytes();
            // A rebase in progress has `backlog` segment bytes left to copy
            // (unknown, `u64::MAX`, before its first step); the close copies
            // those as well as the restated state.
            let backlog = self.build.as_ref().map(|b| b.backlog);
            let run = match (live, backlog) {
                (Ok(n), None) if n > limits.max_live => Err(Error::Message(format!(
                    "{n} live bytes, more than the {} the rebase at close copies",
                    limits.max_live
                ))),
                (Ok(_), Some(left)) if left > limits.max_live => Err(Error::Message(format!(
                    "{} segment bytes left to copy, more than the {} the rebase at close \
                     copies",
                    if left == u64::MAX {
                        "unknown".to_string()
                    } else {
                        left.to_string()
                    },
                    limits.max_live
                ))),
                (Ok(_), _) => self.rebase_with(true, Some(Instant::now() + limits.budget)),
                (Err(e), _) => Err(e),
            };
            match run {
                Ok(run) => {
                    outcome = format!(
                        ",\"close\":true,\"rebase\":\"ran\",\"rebase_live_bytes\":{},\
                         \"rebase_copied_bytes\":{},\"rebase_ms\":{},\"rebase_steps\":{},\
                         \"rebase_elapsed_ms\":{}",
                        run.live_bytes,
                        run.copied_bytes,
                        run.took.as_millis(),
                        run.steps,
                        run.elapsed.as_millis()
                    );
                }
                Err(e) if self.file_uuid() != before => {
                    // The rebase took effect; the directory sync after its
                    // rename failed.
                    outcome = format!(
                        ",\"close\":true,\"rebase\":\"ran\",\"rebase_reason\":{}",
                        json_string(&e.to_string())
                    );
                }
                Err(e) => {
                    let reason = e.to_string();
                    self.count_skipped_rebase(&reason);
                    outcome = format!(
                        ",\"close\":true,\"rebase\":\"skipped\",\"rebase_reason\":{}",
                        json_string(&reason)
                    );
                }
            }
        }
        // A rebase that did not finish leaves nothing behind.
        self.build_abandon();
        if let State::Writer(w) = &mut *self.db.state.borrow_mut() {
            let _ = w.close_in_place();
            w.write_stats_line(&outcome);
        }
    }

    /// Write an `Index` now when dead or awaiting records hold whole blocks
    /// not yet punched, so the punch that follows every index (FORMAT-v6.md
    /// §10.3) frees them without waiting for §4.3's cadence. Returns the
    /// bytes punched. Does nothing, and returns 0, when nothing is
    /// punchable, on a handle that has had a punch refused, and for an
    /// archive in memory.
    pub fn reclaim(&mut self) -> Result<u64> {
        let mut state = self.db.state.borrow_mut();
        let State::Writer(w) = &mut *state else {
            unreachable!("an ArchiveMut holds a writer");
        };
        let Some(before) = w.space_report()?.2 else {
            return Ok(0);
        };
        if before.punchable_bytes == 0 || before.counts.punches_refused > 0 {
            return Ok(0);
        }
        w.write_index()?;
        let after = w.space_report()?.2.map_or(0, |s| s.punched_bytes);
        Ok(after.saturating_sub(before.punched_bytes))
    }

    /// The writer's space accounting (FORMAT-v6.md §10.7): apparent and
    /// allocated bytes, live, awaiting, dead, punched and punchable bytes,
    /// and the counts of refused calls and rebases. Reported between
    /// steps: after the punching that followed the last durable record.
    pub fn space_stats(&self) -> Result<SpaceStats> {
        let state = self.db.state.borrow();
        let State::Writer(w) = &*state else {
            unreachable!("an ArchiveMut holds a writer");
        };
        let (apparent, allocated, st) = w.space_report()?;
        let st = st.unwrap_or_else(|| super::super::v6::space::Stats {
            live_bytes: apparent,
            wal_record_bytes: 0,
            oldest_wal_record_ts: None,
            awaiting_index_bytes: 0,
            dead_bytes: 0,
            punched_bytes: 0,
            punchable_bytes: 0,
            last_commit_punchable_increase: 0,
            block: 0,
            counts: Default::default(),
        });
        Ok(SpaceStats {
            apparent_bytes: apparent,
            allocated_bytes: allocated,
            live_bytes: st.live_bytes,
            wal_record_bytes: st.wal_record_bytes,
            oldest_wal_record_ts: st.oldest_wal_record_ts,
            awaiting_index_bytes: st.awaiting_index_bytes,
            dead_bytes: st.dead_bytes,
            punched_bytes: st.punched_bytes,
            punchable_bytes: st.punchable_bytes,
            last_commit_punchable_increase: st.last_commit_punchable_increase,
            block_size: st.block,
            preallocations_refused: st.counts.preallocations_refused,
            punches_refused: st.counts.punches_refused,
            rebases: st.counts.rebases,
            rebases_skipped: st.counts.rebases_skipped,
            last_rebase_skipped: st.counts.last_rebase_skipped,
            rebase_copy_bytes: self.build.as_ref().map(|b| b.nw.end()),
        })
    }
}

/// The file a rebase replaces: `path` with its symlinks resolved, so the
/// rename lands on the archive and not on the link. Refused unless it is
/// `held`, the file the writer holds locked, with no other hard link
/// ([`sys::check_rebase_target`], run again just before the rename).
fn rebase_target(path: &std::path::Path, held: &std::fs::File) -> Result<std::path::PathBuf> {
    let real = std::fs::canonicalize(path).map_err(|e| {
        Error::Message(format!(
            "{}: failed to resolve the path: {e}",
            path.display()
        ))
    })?;
    sys::check_rebase_target(held, &real)?;
    Ok(real)
}

/// `s` as a JSON string.
fn json_string(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §10.6: each skip in a row doubles the wait, up to the cap, and a
    /// rebase that runs resets it.
    #[test]
    fn the_wait_after_skipped_rebases_doubles_to_its_cap() {
        let limits = RebaseWhileWriting {
            retry_after: Duration::from_secs(60),
            max_retry_after: Duration::from_secs(300),
            ..RebaseWhileWriting::default()
        };
        let mut r = WritingRebase {
            limits,
            ..WritingRebase::default()
        };
        let now = Instant::now();
        let mut waits = Vec::new();
        for _ in 0..5 {
            r.skipped(now);
            waits.push(r.retry_at.unwrap() - now);
        }
        let secs: Vec<u64> = waits.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [60, 120, 240, 300, 300]);
        r.ran();
        assert_eq!(r.retry_at, None);
        r.skipped(now);
        assert_eq!(r.retry_at.unwrap() - now, Duration::from_secs(60));
        // No overflow however many skips there have been.
        r.skips = u32::MAX - 1;
        r.skipped(now);
        assert_eq!(r.retry_at.unwrap() - now, Duration::from_secs(300));
        assert_eq!(
            WritingRebase::wait_after(&RebaseWhileWriting::default(), 1),
            REBASE_WHILE_WRITING_RETRY
        );
        assert_eq!(
            WritingRebase::wait_after(&RebaseWhileWriting::default(), 100),
            REBASE_WHILE_WRITING_MAX_RETRY
        );
    }
}
