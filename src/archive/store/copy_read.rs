//! How a copy reads its source (FORMAT-v6-regions §R9): `snapshot_into`,
//! `serialize` and `copy_sources_into*` read the blobs of a region file
//! oldest region `seq` first, ahead of the writes that need them, and start
//! again on [`Error::Evicted`], [`ATTEMPTS`] runs in all.
//!
//! A writer frees a region once nothing live is left in it (§R7.2), and the
//! regions that empty first are the oldest, so reading them first narrows
//! the time in which a region the copy still needs can be freed and reused
//! under it. A copy writes in another order (§R9: segments by `last_ts`,
//! documents last), so the blobs are read into memory before the writes
//! that use them, up to [`PREFETCH_BYTES`]; the rest are read when written.

use std::collections::BTreeSet;

use super::super::v6::codec::Ref;
use super::super::v6::region::seq_of;
use super::{Archive, State};
use crate::error::{Error, Result};

/// The most blob bytes a copy reads ahead of its writes. A larger source's
/// remaining blobs are read as the copy writes them.
pub(super) const PREFETCH_BYTES: u64 = 256 << 20;

#[cfg(test)]
thread_local! {
    /// A test's read-ahead budget for copies on this thread, in place of
    /// [`PREFETCH_BYTES`].
    static PREFETCH_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Set the read-ahead budget of copies on this thread; `None` restores
/// [`PREFETCH_BYTES`].
#[cfg(test)]
pub(crate) fn set_prefetch_limit(limit: Option<u64>) {
    PREFETCH_LIMIT.with(|l| l.set(limit));
}

/// The read-ahead budget: [`PREFETCH_BYTES`], or a test's.
fn prefetch_bytes() -> u64 {
    #[cfg(test)]
    if let Some(l) = PREFETCH_LIMIT.with(std::cell::Cell::get) {
        return l;
    }
    PREFETCH_BYTES
}

/// How many times a copy runs before an [`Error::Evicted`] is returned
/// (FORMAT-v6.md §11.2, FORMAT-v6-regions §R9).
pub(super) const ATTEMPTS: usize = 3;

/// A test's hook after each blob a copy reads ahead: the attempt, the
/// count of blobs read in it, and the blob's region `seq`.
#[cfg(test)]
pub(crate) type AfterRead = Box<dyn FnMut(usize, usize, u64)>;

#[cfg(test)]
thread_local! {
    /// Called after each blob a copy reads ahead, with the attempt (from
    /// 0), the count of blobs read so far in it, and the blob's region
    /// `seq`: a test's writer frees and reuses regions there.
    static AFTER_READ: std::cell::RefCell<Option<AfterRead>> =
        const { std::cell::RefCell::new(None) };
    /// How many times a copy on this thread started again after `Evicted`.
    static RESTARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The attempt running on this thread, for [`AFTER_READ`].
    static ATTEMPT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Set the hook called after each blob a copy on this thread reads ahead;
/// `None` removes it.
#[cfg(test)]
pub(crate) fn set_after_read(hook: Option<AfterRead>) {
    AFTER_READ.with(|h| *h.borrow_mut() = hook);
}

/// Take the count of copies on this thread that started again after
/// `Evicted` since the last call.
#[cfg(test)]
pub(crate) fn take_restarts() -> usize {
    RESTARTS.with(|r| r.replace(0))
}

impl Archive {
    /// Whether this handle reads a region file that a writer can change
    /// under it: a reader, not a writing handle, of the regions layout.
    pub(crate) fn reads_regions(&self) -> bool {
        matches!(&*self.state.borrow(), State::Reader { view, .. } if view.regions.is_some())
    }

    /// The blobs a copy reads from the view: of each stream `keep` accepts
    /// (by source id and name), the data and caller index of each segment
    /// that overlaps `start..=end` and every live row; of each caller-row
    /// name `keep` accepts, the rows in `start..=end`; and every document's
    /// body.
    pub(crate) fn copy_refs(
        &self,
        keep: &dyn Fn(u32, &str) -> bool,
        start: i64,
        end: i64,
    ) -> Result<Vec<Ref>> {
        let mut refs = Vec::new();
        let mut callers = Vec::new();
        {
            let state = self.state.borrow();
            let c = state.catalog();
            for (&sid, s) in &c.sources {
                for st in s.streams.values() {
                    if !keep(sid, &st.name) {
                        continue;
                    }
                    for g in st.segments.values() {
                        if g.last_ts >= start && g.first_ts <= end {
                            refs.push(g.data);
                            refs.extend(g.index);
                        }
                    }
                    refs.extend(st.live.values().map(|r| r.row));
                }
                for name in s.caller.keys() {
                    if keep(sid, name) {
                        callers.push((sid, name.clone()));
                    }
                }
            }
            refs.extend(
                c.documents
                    .iter()
                    .filter_map(|d| d.content.as_ref().map(|x| x.1)),
            );
        }
        for (sid, name) in callers {
            refs.extend(
                self.caller_rows_of(i64::from(sid), &name, start, end)?
                    .into_iter()
                    .map(|(_, r)| r),
            );
        }
        Ok(refs)
    }

    /// Read `refs` into this handle's read-ahead, oldest region `seq` first
    /// and in log order within a region, until [`PREFETCH_BYTES`] are held
    /// (§R9). The read-ahead is released when the copy's
    /// [`restarting`](Self::restarting) returns, or when the outermost
    /// `read_snapshot` ends. Only on a reader of a region file, inside a `read_snapshot`;
    /// elsewhere it reads nothing. A blob gone from its region is
    /// [`Error::Evicted`]; one that fails its CRC is left for the copy's own
    /// read of it, which tells damage from eviction.
    pub(crate) fn prefetch(&self, mut refs: Vec<Ref>) -> Result<()> {
        if !self.reads_regions() || self.pinned.get() == 0 {
            return Ok(());
        }
        refs.sort_unstable_by_key(|r| (seq_of(r.offset), r.offset));
        let mut seen = BTreeSet::new();
        let mut held = 0u64;
        let budget = prefetch_bytes();
        #[cfg_attr(not(test), allow(unused_variables, unused_mut))]
        let mut n = 0usize;
        for r in refs {
            // An empty blob has the offset of the blob after it, and nothing
            // to hold: passing over it leaves the offset to that blob.
            if r.len == 0 || !seen.insert(r.offset) {
                continue;
            }
            if held + u64::from(r.len) > budget {
                break;
            }
            let state = self.state.borrow();
            let read = super::read_ref(&state.bytes(), r)
                .map_err(|e| super::read_failed(&self.what, e))?;
            drop(state);
            if let Ok(bytes) = read {
                held += bytes.len() as u64;
                self.prefetched.borrow_mut().insert(r.offset, (r, bytes));
            }
            #[cfg(test)]
            {
                n += 1;
                let attempt = ATTEMPT.with(std::cell::Cell::get);
                let hook = AFTER_READ.with(|h| h.borrow_mut().take());
                if let Some(mut hook) = hook {
                    hook(attempt, n, seq_of(r.offset));
                    AFTER_READ.with(|h| {
                        let mut h = h.borrow_mut();
                        if h.is_none() {
                            *h = Some(hook);
                        }
                    });
                }
            }
        }
        Ok(())
    }

    /// The bytes of `r` if a copy read them ahead, taken from the
    /// read-ahead.
    pub(super) fn take_prefetched(&self, r: Ref) -> Option<Vec<u8>> {
        let mut p = self.prefetched.borrow_mut();
        if p.is_empty() {
            return None;
        }
        match p.get(&r.offset) {
            Some((held, _)) if *held == r => p.remove(&r.offset).map(|(_, b)| b),
            _ => None,
        }
    }

    /// Run `f` in one view ([`read_snapshot`](Self::read_snapshot)); when
    /// it fails with [`Error::Evicted`], open the file again and run it
    /// again, [`ATTEMPTS`] runs in all, then return the last `Evicted`.
    /// Inside a caller's `read_snapshot` it runs once: opening again would
    /// move the caller's view. The read-ahead ([`prefetch`](Self::prefetch))
    /// is released when it returns, on an error too.
    pub(crate) fn restarting<T>(&self, mut f: impl FnMut(&Archive) -> Result<T>) -> Result<T> {
        struct Release<'a>(&'a Archive);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.prefetched.borrow_mut().clear();
            }
        }
        let _release = Release(self);
        let mut last = None;
        for attempt in 0..ATTEMPTS {
            #[cfg(test)]
            ATTEMPT.with(|a| a.set(attempt));
            let _ = attempt;
            match self.read_snapshot(&mut f) {
                Err(Error::Evicted { what }) if self.pinned.get() == 0 => {
                    last = Some(Error::Evicted { what });
                    if attempt + 1 < ATTEMPTS {
                        #[cfg(test)]
                        RESTARTS.with(|r| r.set(r.get() + 1));
                        self.reopen()?;
                    }
                }
                other => return other,
            }
        }
        Err(last.expect("at least one attempt"))
    }
}
