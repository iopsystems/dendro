//! A fault hook for tests of code that writes archives: [`Faults`] fails or
//! crashes one of an archive's writes, syncs, truncates or renames, so a
//! test can check what a failed commit leaves behind. Built only with the
//! `test-support` feature.

use super::super::v6::fault::{self, Fault};

/// Fails or crashes one of the calls an archive's writer makes to the
/// filesystem, for tests.
///
/// The writer counts its writes, syncs, truncates, renames and directory
/// syncs from 1, in the order it makes them. A commit is one write then one
/// sync. Clones share one counter, so a test keeps a clone after handing one
/// to [`ArchiveMut::create_with_faults`](super::ArchiveMut::create_with_faults)
/// or [`Writer::create_with_faults`](crate::writer::Writer::create_with_faults)
/// and arms it when the archive is in the state the test wants.
///
/// A failed call is reported as an I/O error, and the writer carries on as
/// after `EIO`. A crash fails its call, and every later call fails too, so
/// nothing the process would have done after being killed reaches the disk;
/// reopen the file without the hook to see what a restart would find.
#[derive(Debug, Clone, Default)]
pub struct Faults(pub(crate) fault::Faults);

impl Faults {
    /// A hook that interrupts nothing until armed.
    pub fn new() -> Self {
        Faults(fault::Faults::none())
    }

    /// How many calls the writer has made so far.
    pub fn calls(&self) -> u64 {
        self.0.count()
    }

    /// Whether the fault armed last has fired. Clearing the hook keeps the
    /// answer; arming a new fault resets it.
    pub fn fired(&self) -> bool {
        self.0.fired()
    }

    /// Fail the next call, then let later calls through.
    pub fn fail_next(&self) {
        self.0.set(Some(Fault::Fail {
            at: self.0.count() + 1,
        }));
    }

    /// Fail the `n`th call from now (1 is the next call), then let later
    /// calls through.
    pub fn fail_in(&self, n: u64) {
        assert!(n >= 1, "fail_in counts from 1");
        self.0.set(Some(Fault::Fail {
            at: self.0.count() + n,
        }));
    }

    /// Fail every call from the next one until [`clear`](Self::clear), as on
    /// media that has become read-only.
    pub fn fail_from_next(&self) {
        self.fail_from_in(1);
    }

    /// Fail every call from the `n`th from now (1 is the next call) until
    /// [`clear`](Self::clear).
    pub fn fail_from_in(&self, n: u64) {
        assert!(n >= 1, "fail_from_in counts from 1");
        self.0.set(Some(Fault::FailFrom {
            at: self.0.count() + n,
        }));
    }

    /// Crash at the `n`th call from now (1 is the next call). When that call
    /// is a write, its first `short` bytes land (none when `None`).
    pub fn crash_in(&self, n: u64, short: Option<usize>) {
        assert!(n >= 1, "crash_in counts from 1");
        self.0.set(Some(Fault::Crash {
            at: self.0.count() + n,
            short,
        }));
    }

    /// Make a rebase stamp `ns`, nanoseconds since the Unix epoch, as the
    /// new header's `created_wall_ns` instead of reading the system clock
    /// (FORMAT-v6.md §10.6), as after the clock is stepped. `None` goes back
    /// to the system clock.
    pub fn set_wall_clock_ns(&self, ns: Option<i64>) {
        self.0.set_wall_ns(ns);
    }

    /// Fail the `n`th call of the next rebase (FORMAT-v6.md §10.6), counted
    /// from that rebase's start (1 is its first call, the write of the new
    /// file's header), then let later calls through. The fault is armed on
    /// the thread that runs the rebase when it starts, so calls the writer
    /// makes before then (a heartbeat, a due full sync) do not take it.
    /// Arming it replaces any fault set before. The count runs through the
    /// rebase's last step, `Superseded` on the old file. If the rebase
    /// stops before its `n`th call, the fault is disarmed, and no later
    /// call fails.
    pub fn fail_in_next_rebase(&self, n: u64) {
        assert!(n >= 1, "fail_in_next_rebase counts from 1");
        self.0.fail_in_next_rebase(n);
    }

    /// Report every hole punch (FORMAT-v6.md §10.3) from now on as refused,
    /// as on a filesystem that does not support punching; `false` goes back
    /// to the filesystem's answer. The writer counts the refusal in
    /// `space_stats().punches_refused` and stops punching. Not undone by
    /// [`clear`](Self::clear).
    pub fn refuse_punches(&self, refuse: bool) {
        self.0.set_refuse_punches(refuse);
    }

    /// Keep no zeros ahead of the log from now on (FORMAT-v6.md §10.1), so
    /// the file ends where its log does, as on a file whose writer could
    /// not extend it or that an older 0.9 build wrote; `false` goes back to
    /// extending. Not undone by [`clear`](Self::clear).
    pub fn end_at_log(&self, on: bool) {
        self.0.set_no_extend(on);
    }

    /// Disarm the hook. A crash that has fired stays in force, and
    /// [`fired`](Self::fired) keeps its answer. A fault set by
    /// [`fail_in_next_rebase`](Self::fail_in_next_rebase) that no rebase
    /// has armed yet is dropped too.
    pub fn clear(&self) {
        self.0.set(None);
    }
}
