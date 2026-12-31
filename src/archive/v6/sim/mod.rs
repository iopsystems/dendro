//! A deterministic simulation of the v6 log's file I/O, behind
//! `test-support`: a simulated filesystem ([`fs`]) the `sys` layer sends
//! the calls on its paths to, a scheduler that runs one writer and several
//! readers one file call at a time ([`sched`]), and a workload with an
//! oracle that checks the invariants after every step ([`harness`]).

// The public items here are reached through `crate::sim`, which is
// `doc(hidden)` and documented in the journal entry, not in rustdoc.
#![allow(missing_docs)]
// A `Failure` carries the run's report; boxing it would only move the
// allocation.
#![allow(clippy::result_large_err)]
// Without `write` only the filesystem and the scheduler are built, for
// the `sys` layer's dispatch; the harness that drives them is not.
#![cfg_attr(not(feature = "write"), allow(dead_code))]

#[cfg(all(test, feature = "write"))]
mod directed;
#[cfg(all(test, feature = "write"))]
mod directed_clean;
#[cfg(all(test, feature = "write"))]
mod directed_cleaner;
#[cfg(all(test, feature = "write"))]
mod directed_parts;
pub(crate) mod fs;
#[cfg(feature = "write")]
pub(crate) mod harness;
pub(crate) mod sched;
#[cfg(all(test, feature = "write"))]
mod tests;
