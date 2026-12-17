//! A fault hook in the log layer's writes, syncs, truncates and renames, for
//! tests that interrupt the writer at every step.
//!
//! Each counted call asks [`Faults::check`] first. A [`Fault`] picks one call
//! by its 1-based position among the counted calls and either fails it with
//! an I/O error (the writer then carries on, as after `EIO`), or crashes
//! there: that call fails, a write first lands `short` bytes, and every later
//! call, counted or not, fails too, so nothing the process would do after a
//! kill reaches the disk.
//!
//! The hook is a value the writer holds, not process-global state, so tests
//! running in parallel cannot fire each other's faults. Without
//! `test-support` (or `cfg(test)`) it is a zero-sized type whose checks
//! compile to nothing.

use std::io;

use super::sys::Durability;

/// A call the hook can interrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaultPoint {
    Write,
    Sync,
    Truncate,
    Rename,
    SyncDir,
    /// Removing a temporary file. Not counted: it is cleanup, which a crash
    /// prevents but which is not itself a step of the protocol.
    Remove,
    /// Preallocating, or releasing what was preallocated (§10.1). Not
    /// counted: a failure costs space, not data, and the writer carries on.
    Allocate,
    /// Punching a hole (§10.3). Not counted, for the same reason.
    Punch,
    /// Growing the file's length without writing, when the zeros of §10.1
    /// could not be written. Not counted, for the same reason.
    Resize,
}

#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
impl FaultPoint {
    fn counted(self) -> bool {
        !matches!(
            self,
            FaultPoint::Remove | FaultPoint::Allocate | FaultPoint::Punch | FaultPoint::Resize
        )
    }
}

/// Which counted call to interrupt, and how.
#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Fail the `at`th counted call with an I/O error; later calls succeed.
    Fail { at: u64 },
    /// Crash at the `at`th counted call: it fails, a write lands only its
    /// first `short` bytes (none when `None`), and every call after it
    /// fails.
    Crash { at: u64, short: Option<usize> },
    /// Fail the `at`th counted call; a write lands only its first `short`
    /// bytes. Later calls succeed, as after a write that ran out of space
    /// part way.
    #[cfg_attr(not(test), allow(dead_code))]
    Short { at: u64, short: usize },
    /// Fail the `at`th counted call and every counted call after it, as on
    /// media that has become read-only. Nothing is torn.
    FailFrom { at: u64 },
}

/// What a checked call may do.
#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Allow {
    /// The whole call.
    All,
    /// Only the first `n` bytes of a write, then fail.
    Short(usize),
}

#[cfg(any(test, feature = "test-support"))]
mod imp {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A callback run once, the next time the writer has taken its lock.
    struct OnLock(Option<Box<dyn FnOnce() + Send>>);

    impl std::fmt::Debug for OnLock {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(if self.0.is_some() {
                "OnLock(set)"
            } else {
                "OnLock(none)"
            })
        }
    }

    #[derive(Debug)]
    struct State {
        fault: Option<Fault>,
        calls: Vec<FaultPoint>,
        /// The path given to each directory sync, in order.
        dirs: Vec<std::path::PathBuf>,
        fired: bool,
        crashed: bool,
        on_lock: OnLock,
        /// The wall clock a rebase stamps in its header, in place of the
        /// system's (§10.6), so a test can step the clock back.
        wall_ns: Option<i64>,
        /// Report every punch as refused, as on a filesystem without hole
        /// punching (§10.3).
        refuse_punches: bool,
        /// Report every preallocation as refused, as on a filesystem
        /// without `fallocate` or off Linux and macOS (§10.1).
        refuse_preallocation: bool,
        /// Keep no zeros ahead of the log (§10.1), so the file ends at the
        /// log's end, as a writer whose extension failed leaves it.
        no_extend: bool,
        /// Clean the tail after a failed commit and at a close by
        /// truncating, as writers did before the length was kept within a
        /// handle's life (§10.1), and as an open still does.
        truncate_tail: bool,
        /// The offset a writer adds to the lengths it extends to (§10.1),
        /// in place of a random one.
        len_salt: Option<u64>,
        /// Fail every preallocation, zero write and release of
        /// preallocated blocks (`FaultPoint::Allocate`).
        fail_allocate: bool,
        /// Fail every growth of the length without writing
        /// (`FaultPoint::Resize`).
        fail_resize: bool,
        /// Fail every `FaultPoint::Allocate`, `FaultPoint::Resize` and
        /// `FaultPoint::Truncate` call, and every write over a hole or past
        /// the end of file, until a punch of a range that held data, as
        /// measured on a full APFS volume.
        volume_full: bool,
        /// Fail this counted call of the next rebase, counted from its start
        /// (1 is its first).
        rebase_fault: Option<u64>,
        /// The fault armed by the rebase running now, if it has not fired.
        rebase_armed: Option<Fault>,
        /// The OS error every directory sync gets in place of its own
        /// result, as on a filesystem that refuses to sync a directory.
        dir_sync_errno: Option<i32>,
        /// The strength of each file sync that passed its check, in order.
        syncs: Vec<Durability>,
        /// How long each file sync that passes its check sleeps first, as
        /// on a slow device.
        sync_delay: Option<std::time::Duration>,
    }

    /// The hook. Clones share one counter.
    #[derive(Debug, Clone)]
    pub(crate) struct Faults(Arc<Mutex<State>>);

    impl Default for Faults {
        fn default() -> Self {
            Faults::none()
        }
    }

    pub(crate) fn injected(point: FaultPoint) -> io::Error {
        io::Error::other(format!("injected fault at {point:?}"))
    }

    impl Faults {
        /// A hook that interrupts nothing and counts the calls.
        pub(crate) fn none() -> Self {
            Faults(Arc::new(Mutex::new(State {
                fault: None,
                calls: Vec::new(),
                dirs: Vec::new(),
                fired: false,
                crashed: false,
                on_lock: OnLock(None),
                wall_ns: None,
                refuse_punches: false,
                refuse_preallocation: false,
                no_extend: false,
                truncate_tail: false,
                len_salt: None,
                fail_allocate: false,
                fail_resize: false,
                volume_full: false,
                rebase_fault: None,
                rebase_armed: None,
                dir_sync_errno: None,
                syncs: Vec::new(),
                sync_delay: None,
            })))
        }

        #[cfg(test)]
        pub(crate) fn new(fault: Fault) -> Self {
            let f = Faults::none();
            f.0.lock().expect("fault state").fault = Some(fault);
            f
        }

        /// Replace the fault; `None` clears it. Arming a fault resets
        /// [`fired`](Self::fired); clearing one does not. A crash that has
        /// already fired stays in force.
        pub(crate) fn set(&self, fault: Option<Fault>) {
            let mut s = self.0.lock().expect("fault state");
            if fault.is_some() {
                s.fired = false;
            } else {
                s.rebase_fault = None;
            }
            s.rebase_armed = None;
            s.fault = fault;
        }

        /// How many counted calls there have been.
        pub(crate) fn count(&self) -> u64 {
            self.0.lock().expect("fault state").calls.len() as u64
        }

        /// The counted calls so far, in order.
        #[cfg(test)]
        pub(crate) fn calls(&self) -> Vec<FaultPoint> {
            self.0.lock().expect("fault state").calls.clone()
        }

        /// Record the path a directory sync was given.
        pub(crate) fn synced_dir(&self, path: &std::path::Path) {
            self.0
                .lock()
                .expect("fault state")
                .dirs
                .push(path.to_path_buf());
        }

        /// The paths given to directory syncs so far, in order.
        #[cfg(test)]
        pub(crate) fn synced_dirs(&self) -> Vec<std::path::PathBuf> {
            self.0.lock().expect("fault state").dirs.clone()
        }

        /// Make every directory sync fail with the OS error `code` after its
        /// counted call, as the filesystem would; `None` clears it.
        #[cfg(test)]
        pub(crate) fn set_dir_sync_errno(&self, code: Option<i32>) {
            self.0.lock().expect("fault state").dir_sync_errno = code;
        }

        /// The OS error set by [`set_dir_sync_errno`](Self::set_dir_sync_errno).
        pub(crate) fn dir_sync_errno(&self) -> Option<i32> {
            self.0.lock().expect("fault state").dir_sync_errno
        }

        /// Record a file sync of strength `how` that passed its check, and
        /// sleep for the delay set by [`set_sync_delay`](Self::set_sync_delay).
        pub(crate) fn synced(&self, how: Durability) {
            let delay = {
                let mut s = self.0.lock().expect("fault state");
                s.syncs.push(how);
                s.sync_delay
            };
            if let Some(d) = delay {
                std::thread::sleep(d);
            }
        }

        /// The strength of each file sync so far, in order.
        #[cfg(test)]
        pub(crate) fn syncs(&self) -> Vec<Durability> {
            self.0.lock().expect("fault state").syncs.clone()
        }

        /// Make each file sync sleep for `delay` before it runs; `None`
        /// clears it.
        #[cfg(test)]
        pub(crate) fn set_sync_delay(&self, delay: Option<std::time::Duration>) {
            self.0.lock().expect("fault state").sync_delay = delay;
        }

        /// Whether the fault has fired.
        pub(crate) fn fired(&self) -> bool {
            self.0.lock().expect("fault state").fired
        }

        /// Run `f` once, the next time a writer holding this hook has taken
        /// its lock and before it checks the file is the one at its path
        /// (§8.1): a test replaces the file there.
        #[cfg(test)]
        pub(crate) fn on_lock(&self, f: impl FnOnce() + Send + 'static) {
            self.0.lock().expect("fault state").on_lock = OnLock(Some(Box::new(f)));
        }

        /// Make a rebase stamp `ns` as its header's `created_wall_ns`;
        /// `None` goes back to the system clock.
        pub(crate) fn set_wall_ns(&self, ns: Option<i64>) {
            self.0.lock().expect("fault state").wall_ns = ns;
        }

        /// The wall clock set by [`set_wall_ns`](Self::set_wall_ns).
        pub(crate) fn wall_ns(&self) -> Option<i64> {
            self.0.lock().expect("fault state").wall_ns
        }

        /// Report every punch from now on as refused (`false` goes back to
        /// the filesystem's answer).
        pub(crate) fn set_refuse_punches(&self, refuse: bool) {
            self.0.lock().expect("fault state").refuse_punches = refuse;
        }

        /// Whether punches are to be reported as refused.
        pub(crate) fn refuses_punches(&self) -> bool {
            self.0.lock().expect("fault state").refuse_punches
        }

        /// Report every preallocation from now on as refused (`false` goes
        /// back to the filesystem's answer).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_refuse_preallocation(&self, refuse: bool) {
            self.0.lock().expect("fault state").refuse_preallocation = refuse;
        }

        /// Whether preallocations are to be reported as refused.
        pub(crate) fn refuses_preallocation(&self) -> bool {
            self.0.lock().expect("fault state").refuse_preallocation
        }

        /// Keep no zeros ahead of the log from now on (`false` goes back to
        /// extending).
        pub(crate) fn set_no_extend(&self, off: bool) {
            self.0.lock().expect("fault state").no_extend = off;
        }

        /// Whether a writer is to keep no zeros ahead of the log.
        pub(crate) fn no_extend(&self) -> bool {
            self.0.lock().expect("fault state").no_extend
        }

        /// Clean the tail by truncating from now on (`false` goes back to
        /// keeping the length).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_truncate_tail(&self, on: bool) {
            self.0.lock().expect("fault state").truncate_tail = on;
        }

        /// Whether a writer is to clean its tail by truncating.
        pub(crate) fn truncate_tail(&self) -> bool {
            self.0.lock().expect("fault state").truncate_tail
        }

        /// Fix the offset a writer adds to the lengths it extends to.
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_len_salt(&self, salt: Option<u64>) {
            self.0.lock().expect("fault state").len_salt = salt;
        }

        /// The fixed offset, if one was set.
        pub(crate) fn len_salt(&self) -> Option<u64> {
            self.0.lock().expect("fault state").len_salt
        }

        /// Fail every `FaultPoint::Allocate` call from now on (`false` lets
        /// them through again).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_fail_allocate(&self, fail: bool) {
            self.0.lock().expect("fault state").fail_allocate = fail;
        }

        /// Fail every `FaultPoint::Resize` call from now on (`false` lets
        /// them through again).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_fail_resize(&self, fail: bool) {
            self.0.lock().expect("fault state").fail_resize = fail;
        }

        /// Fail every `FaultPoint::Allocate` and `FaultPoint::Resize` call
        /// until the next punch (`false` ends it at once).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_volume_full(&self, full: bool) {
            self.0.lock().expect("fault state").volume_full = full;
        }

        /// Whether the volume is modelled as full (`volume_full`).
        pub(crate) fn volume_full(&self) -> bool {
            self.0.lock().expect("fault state").volume_full
        }

        /// Called after a punch freed a block, which ends a full volume.
        /// A punch of a range that was already a hole frees nothing and
        /// does not call this.
        pub(crate) fn freed_block(&self) {
            self.0.lock().expect("fault state").volume_full = false;
        }

        /// Fail the `n`th counted call of the next rebase (1 is its first).
        pub(crate) fn fail_in_next_rebase(&self, n: u64) {
            self.0.lock().expect("fault state").rebase_fault = Some(n);
        }

        /// Called by a rebase before its first counted call: arms the fault
        /// set by [`fail_in_next_rebase`](Self::fail_in_next_rebase), in
        /// place of any fault armed before.
        pub(crate) fn rebase_started(&self) {
            let mut s = self.0.lock().expect("fault state");
            if let Some(n) = s.rebase_fault.take() {
                let fault = Fault::Fail {
                    at: s.calls.len() as u64 + n,
                };
                s.fault = Some(fault);
                s.fired = false;
                s.rebase_armed = Some(fault);
            }
        }

        /// Called when a rebase stops, before its rename or after it:
        /// disarms the fault [`rebase_started`](Self::rebase_started) armed
        /// if the rebase made fewer calls than it counted, so no call after
        /// the rebase takes it.
        pub(crate) fn rebase_ended(&self) {
            let mut s = self.0.lock().expect("fault state");
            let armed = s.rebase_armed.take();
            if armed.is_some() && !s.fired && s.fault == armed {
                s.fault = None;
            }
        }

        /// Called by the writer once it holds the lock.
        pub(crate) fn locked(&self) {
            let f = self.0.lock().expect("fault state").on_lock.0.take();
            if let Some(f) = f {
                f();
            }
        }

        /// Ask before a call. `Err` means the call must not happen.
        pub(crate) fn check(&self, point: FaultPoint) -> io::Result<Allow> {
            let mut s = self.0.lock().expect("fault state");
            if s.crashed
                || (point == FaultPoint::Allocate && s.fail_allocate)
                || (point == FaultPoint::Resize && s.fail_resize)
                || (s.volume_full
                    && matches!(
                        point,
                        FaultPoint::Allocate | FaultPoint::Resize | FaultPoint::Truncate
                    ))
            {
                return Err(injected(point));
            }
            if !point.counted() {
                return Ok(Allow::All);
            }
            s.calls.push(point);
            let n = s.calls.len() as u64;
            match s.fault {
                Some(Fault::FailFrom { at }) if n >= at => {
                    s.fired = true;
                    Err(injected(point))
                }
                Some(Fault::Fail { at }) if at == n => {
                    s.fired = true;
                    Err(injected(point))
                }
                Some(Fault::Short { at, short }) if at == n => {
                    s.fired = true;
                    match point {
                        FaultPoint::Write => Ok(Allow::Short(short)),
                        _ => Err(injected(point)),
                    }
                }
                Some(Fault::Crash { at, short }) if at == n => {
                    s.fired = true;
                    s.crashed = true;
                    match (point, short) {
                        (FaultPoint::Write, Some(k)) => Ok(Allow::Short(k)),
                        _ => Err(injected(point)),
                    }
                }
                _ => Ok(Allow::All),
            }
        }
    }
}

#[cfg(not(any(test, feature = "test-support")))]
mod imp {
    use super::*;

    /// The hook, compiled out: every call is allowed.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct Faults;

    pub(crate) fn injected(point: FaultPoint) -> io::Error {
        io::Error::other(format!("injected fault at {point:?}"))
    }

    impl Faults {
        pub(crate) fn none() -> Self {
            Faults
        }

        #[inline(always)]
        pub(crate) fn check(&self, _point: FaultPoint) -> io::Result<Allow> {
            Ok(Allow::All)
        }

        #[inline(always)]
        pub(crate) fn locked(&self) {}

        #[inline(always)]
        pub(crate) fn volume_full(&self) -> bool {
            false
        }

        #[inline(always)]
        pub(crate) fn freed_block(&self) {}

        #[inline(always)]
        pub(crate) fn rebase_started(&self) {}

        #[inline(always)]
        pub(crate) fn rebase_ended(&self) {}

        #[inline(always)]
        pub(crate) fn synced_dir(&self, _path: &std::path::Path) {}

        #[inline(always)]
        pub(crate) fn synced(&self, _how: Durability) {}

        #[inline(always)]
        pub(crate) fn dir_sync_errno(&self) -> Option<i32> {
            None
        }

        #[inline(always)]
        pub(crate) fn wall_ns(&self) -> Option<i64> {
            None
        }

        #[inline(always)]
        pub(crate) fn refuses_punches(&self) -> bool {
            false
        }

        #[inline(always)]
        pub(crate) fn refuses_preallocation(&self) -> bool {
            false
        }

        #[inline(always)]
        pub(crate) fn no_extend(&self) -> bool {
            false
        }

        #[inline(always)]
        pub(crate) fn truncate_tail(&self) -> bool {
            false
        }

        #[inline(always)]
        pub(crate) fn len_salt(&self) -> Option<u64> {
            None
        }
    }
}

pub(crate) use imp::{injected, Faults};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_fails_its_call_and_every_call_after_it() {
        let f = Faults::new(Fault::Crash {
            at: 2,
            short: Some(3),
        });
        assert_eq!(f.check(FaultPoint::Write).unwrap(), Allow::All);
        assert_eq!(f.check(FaultPoint::Write).unwrap(), Allow::Short(3));
        assert!(f.check(FaultPoint::Sync).is_err());
        assert!(f.check(FaultPoint::Remove).is_err());
        assert!(f.fired());
    }

    #[test]
    fn a_fail_from_fails_every_call_until_cleared() {
        let f = Faults::new(Fault::FailFrom { at: 2 });
        assert_eq!(f.check(FaultPoint::Write).unwrap(), Allow::All);
        assert!(f.check(FaultPoint::Write).is_err());
        assert!(f.check(FaultPoint::Sync).is_err());
        f.set(None);
        assert_eq!(f.check(FaultPoint::Sync).unwrap(), Allow::All);
        assert_eq!(f.count(), 4);
    }

    #[test]
    fn a_fail_fails_only_its_call() {
        let f = Faults::new(Fault::Fail { at: 1 });
        assert!(f.check(FaultPoint::Sync).is_err());
        assert_eq!(f.check(FaultPoint::Sync).unwrap(), Allow::All);
        assert_eq!(f.calls(), vec![FaultPoint::Sync, FaultPoint::Sync]);
    }
}
