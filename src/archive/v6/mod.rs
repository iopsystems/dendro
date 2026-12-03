//! Archive format version 6: one append-only file of checksummed records
//! (`docs/FORMAT-v6.md`).
//!
//! This module is the log layer: record framing and checksums ([`record`]),
//! commit operations ([`ops`]), index records ([`index`]), the in-memory
//! catalog ([`catalog`]), finding the end of the log and opening it
//! ([`log`]), and, with `write`, create, the writer lock, syncs and appends
//! ([`writer`], [`sys`]) with a fault hook for tests ([`fault`]).
//!
//! Nothing outside this module calls it yet: the public `Archive` types
//! still store through SQLite (`super::sqlite`).

pub(crate) mod catalog;
pub(crate) mod codec;
#[cfg(feature = "write")]
pub(crate) mod fault;
pub(crate) mod index;
pub(crate) mod io;
pub(crate) mod log;
pub(crate) mod ops;
pub(crate) mod record;
#[cfg(feature = "write")]
pub(crate) mod sys;
#[cfg(feature = "write")]
pub(crate) mod writer;

#[cfg(all(test, feature = "write"))]
mod tests;
