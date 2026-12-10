//! A deterministic simulation of the v6 log's file I/O, behind
//! `test-support`: a simulated filesystem ([`fs`]) the `sys` layer sends
//! the calls on its paths to, a scheduler that runs one writer and several
//! readers one file call at a time ([`sched`]), and a workload with an
//! oracle that checks the invariants after every step ([`harness`]).

// The public items here are reached through `crate::sim`, which is
// `doc(hidden)` and documented in the journal entry, not in rustdoc.
#![allow(missing_docs)]

pub(crate) mod fs;
#[cfg(feature = "write")]
pub(crate) mod harness;
pub(crate) mod sched;
#[cfg(all(test, feature = "write"))]
mod tests;
