//! A deterministic simulation of the v6 log's file I/O, behind
//! `test-support`: a simulated filesystem ([`fs`]) the `sys` layer sends
//! the calls on its paths to, a scheduler that runs one writer and several
//! readers one file call at a time ([`sched`]), and a workload with an
//! oracle that checks the invariants after every step ([`harness`]).

pub(crate) mod fs;
pub(crate) mod harness;
pub(crate) mod sched;
