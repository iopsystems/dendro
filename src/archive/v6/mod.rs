//! Archive format version 6: one append-only file of checksummed records
//! (`docs/FORMAT-v6.md`).
//!
//! This module is the log layer: record framing and checksums ([`record`]),
//! commit operations ([`ops`]), index records ([`index`]), the in-memory
//! catalog ([`catalog`]), finding the end of the log and opening it
//! ([`log`]), and create, the writer lock, syncs and appends ([`writer`],
//! [`sys`]) with a fault hook for tests ([`fault`]). The public `Archive`
//! types store through it (`super::store`).

pub(crate) mod catalog;
pub(crate) mod codec;
pub(crate) mod fault;
pub(crate) mod index;
pub(crate) mod io;
pub(crate) mod log;
pub(crate) mod ops;
pub(crate) mod record;
pub(crate) mod region;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod sim;
pub(crate) mod space;
pub(crate) mod sys;
pub(crate) mod writer;

#[cfg(test)]
mod tests;
