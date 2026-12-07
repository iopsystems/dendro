//! Space on a writing handle (FORMAT-v6.md §10): the rebase (§10.6), on
//! request and at close, and `space_stats` (§10.7).

use std::time::{Duration, Instant};

use super::super::types::SpaceStats;
use super::super::v6::sys;
use super::super::v6::writer::{rebase_path, LogWriter};
use super::{dense, ArchiveMut, State};
use crate::error::{Error, Result};

/// §10.6: the deadline of the rebase at close. The copy checks it before
/// each of its commits; past it, the rebase is abandoned and the archive
/// closed as it is. The index, sync, rename and directory sync after the
/// copy do not check it.
pub(crate) const REBASE_AT_CLOSE_BUDGET: Duration = Duration::from_secs(5);

/// §10.6: the most live bytes the rebase at close copies. A larger archive
/// is not rebased at close, so a close does not start a copy that cannot
/// finish in [`REBASE_AT_CLOSE_BUDGET`] and then repeat it at every close.
/// Measured on an Apple M4 Max (APFS, release build, page cache
/// warm), `rebase` of 1 GiB of live segments took 376 to 425 ms over four
/// runs, so 256 MiB takes about 0.1 s there; at the 125 MB/s of an AWS gp3
/// volume's baseline its writes would take about 2.1 s (computed, not
/// measured).
pub(crate) const REBASE_AT_CLOSE_MAX_LIVE: u64 = 256 << 20;

/// §10.6, trigger while writing: the apparent size past which a rebase
/// runs, when it is also more than [`REBASE_WHILE_WRITING_LIVE_FACTOR`]
/// times the live bytes.
pub(crate) const REBASE_WHILE_WRITING_MIN_APPARENT: u64 = 1 << 30;

/// §10.6, trigger while writing: the apparent size, as a multiple of the
/// live bytes, past which a rebase runs (with
/// [`REBASE_WHILE_WRITING_MIN_APPARENT`]).
pub(crate) const REBASE_WHILE_WRITING_LIVE_FACTOR: u64 = 16;

/// §10.6, both triggers while writing: the most live bytes a rebase while
/// writing copies. The same limit as the rebase at close.
pub(crate) const REBASE_WHILE_WRITING_MAX_LIVE: u64 = REBASE_AT_CLOSE_MAX_LIVE;

/// §10.6, trigger where punching is unavailable: the bytes that are not
/// live must exceed this as well as the live bytes. Without it, an archive
/// with little live data rebases every time it appends that little again.
pub(crate) const REBASE_UNPUNCHED_MIN_DEAD: u64 = 64 << 20;

/// §10.6: the deadline of a rebase while writing, checked as at close.
pub(crate) const REBASE_WHILE_WRITING_BUDGET: Duration = REBASE_AT_CLOSE_BUDGET;

/// §10.6: after a rebase while writing is skipped (it failed before its
/// rename, or ran past its deadline), the writer does not try again for
/// this long, so a condition that still holds does not start a copy after
/// every message.
pub(crate) const REBASE_WHILE_WRITING_RETRY: Duration = Duration::from_secs(60);

/// The thresholds of the rebase while writing (FORMAT-v6.md §10.6), for
/// tests that need it to run on a small archive. [`Default`] gives the
/// values the writer uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebaseWhileWriting {
    /// Trigger 1 holds when the apparent size exceeds the larger of this
    /// and `live_factor` times the live bytes. 1 GiB.
    pub min_apparent: u64,
    /// See `min_apparent`. 16.
    pub live_factor: u64,
    /// Neither trigger holds when live bytes exceed this. 256 MiB.
    pub max_live: u64,
    /// Trigger 2, on a handle that has had a punch refused, holds when the
    /// bytes that are not live (apparent minus live) exceed the larger of
    /// this and the live bytes. 64 MiB.
    pub min_unpunched: u64,
    /// The deadline of the copy. 5 s.
    pub budget: Duration,
    /// The wait after a skipped rebase before the next try. 60 s.
    pub retry_after: Duration,
}

impl Default for RebaseWhileWriting {
    fn default() -> Self {
        RebaseWhileWriting {
            min_apparent: REBASE_WHILE_WRITING_MIN_APPARENT,
            live_factor: REBASE_WHILE_WRITING_LIVE_FACTOR,
            max_live: REBASE_WHILE_WRITING_MAX_LIVE,
            min_unpunched: REBASE_UNPUNCHED_MIN_DEAD,
            budget: REBASE_WHILE_WRITING_BUDGET,
            retry_after: REBASE_WHILE_WRITING_RETRY,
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

/// What a rebase did, for the close line of `DENDRO_SPACE_STATS`.
#[derive(Debug, Clone, Copy)]
pub(super) struct RebaseRun {
    /// The live bytes of the file it replaced.
    live_bytes: u64,
    /// The length of the file it wrote.
    copied_bytes: u64,
    took: Duration,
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
    /// abandoned at the first commit after `deadline`.
    pub(super) fn rebase_with(
        &mut self,
        closing: bool,
        deadline: Option<Instant>,
    ) -> Result<RebaseRun> {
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
        let live_bytes = self.live_bytes()?;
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
        let mut nw = LogWriter::create_rebase(&path, &header, faults.clone())?;
        nw.set_deadline(deadline);
        let written = dense::copy(&self.db, &mut nw).and_then(|()| {
            nw.set_deadline(None);
            nw.finish_rebase(&path, closing, Some(&held))
        });
        let renamed = nw.path() == path;
        if !renamed {
            // Not yet renamed: the archive is as it was. A crash fault
            // refuses the removal, as a kill would leave the file.
            let _ = sys::remove(&rebase_path(&path), &faults);
            return Err(written.err().unwrap_or_else(|| {
                Error::Message(format!("{}: the rebase did not rename", path.display()))
            }));
        }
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
                Ok(RebaseRun {
                    live_bytes,
                    copied_bytes,
                    took: started.elapsed(),
                })
            }
            // The directory sync after the rename failed: the rename may
            // not survive a power loss, and an old file ending in
            // `Superseded` would then refuse every writer (§8.1). So the
            // old file gets nothing, and the error is reported. This
            // handle writes the new file, whose next append syncs the
            // directory again; readers of the old file move when they see
            // the path name another file (§12.1).
            Err(e) => Err(e),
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

    /// §10.6's rebase while writing: when one of its triggers holds, rebase
    /// with [`RebaseWhileWriting::budget`] as the deadline of the copy.
    /// For a writer that owns the handle between its own commits (the
    /// background [`Writer`](crate::writer::Writer)), called between
    /// messages. Returns the trigger and what the rebase did, or `None` when
    /// no trigger holds or a skipped rebase's wait has not passed.
    ///
    /// A failure before the rename is counted in `rebases_skipped` and
    /// `last_rebase_skipped` and starts the wait of
    /// [`RebaseWhileWriting::retry_after`]; one after it (the directory
    /// sync) is counted in `rebases` only, as for any rebase. Neither is
    /// returned as an error: the archive's committed content is unchanged
    /// either way.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn rebase_while_writing_if_due(&mut self) -> Option<(&'static str, Result<()>)> {
        if self
            .writing_rebase
            .retry_at
            .is_some_and(|t| Instant::now() < t)
        {
            return None;
        }
        let limits = self.writing_rebase.limits;
        let trigger = {
            let state = self.db.state.borrow();
            let State::Writer(w) = &*state else {
                return None;
            };
            let (apparent, live, can_punch) = w.rebase_inputs()?;
            limits.trigger(apparent, live, can_punch)?
        };
        let before = self.file_uuid();
        let run = self.rebase_with(false, Some(Instant::now() + limits.budget));
        let outcome = match &run {
            Ok(run) => {
                self.writing_rebase.retry_at = None;
                format!(
                    ",\"rebase\":\"ran\",\"rebase_trigger\":\"{}\",\"rebase_live_bytes\":{},\
                     \"rebase_copied_bytes\":{},\"rebase_ms\":{}",
                    trigger.name(),
                    run.live_bytes,
                    run.copied_bytes,
                    run.took.as_millis()
                )
            }
            Err(e) if self.file_uuid() != before => {
                self.writing_rebase.retry_at = None;
                format!(
                    ",\"rebase\":\"ran\",\"rebase_trigger\":\"{}\",\"rebase_reason\":{}",
                    trigger.name(),
                    json_string(&e.to_string())
                )
            }
            Err(e) => {
                let reason = format!("while writing ({}): {e}", trigger.name());
                self.count_skipped_rebase(&reason);
                self.writing_rebase.retry_at = Some(Instant::now() + limits.retry_after);
                format!(
                    ",\"rebase\":\"skipped\",\"rebase_trigger\":\"{}\",\"rebase_reason\":{}",
                    trigger.name(),
                    json_string(&reason)
                )
            }
        };
        if let State::Writer(w) = &mut *self.db.state.borrow_mut() {
            w.write_stats_line(&outcome);
        }
        Some((trigger.name(), run.map(|_| ())))
    }

    /// Set the thresholds of the rebase while writing (FORMAT-v6.md
    /// §10.6), in place of [`RebaseWhileWriting::default`].
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_rebase_while_writing(&mut self, limits: RebaseWhileWriting) {
        self.writing_rebase = WritingRebase {
            limits,
            retry_at: None,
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

    /// Close: the rebase at close when its conditions hold (§10.6), then
    /// an `Index`, `Closed` and a full sync (§4.4), then the close line of
    /// `DENDRO_SPACE_STATS`.
    pub(super) fn close_with_rebase(&mut self) {
        let due = matches!(&*self.db.state.borrow(), State::Writer(w) if w.rebase_due_at_close());
        let mut outcome = String::from(",\"close\":true,\"rebase\":\"not due\"");
        if due {
            let before = self.file_uuid();
            let limits = self.close_limits;
            let live = self.live_bytes();
            let run = match live {
                Ok(n) if n > limits.max_live => Err(Error::Message(format!(
                    "{n} live bytes, more than the {} the rebase at close copies",
                    limits.max_live
                ))),
                Ok(_) => self.rebase_with(true, Some(Instant::now() + limits.budget)),
                Err(e) => Err(e),
            };
            match run {
                Ok(run) => {
                    outcome = format!(
                        ",\"close\":true,\"rebase\":\"ran\",\"rebase_live_bytes\":{},\
                         \"rebase_copied_bytes\":{},\"rebase_ms\":{}",
                        run.live_bytes,
                        run.copied_bytes,
                        run.took.as_millis()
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
