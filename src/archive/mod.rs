//! The container: one append-only file of checksummed records
//! (docs/FORMAT-v6.md). Segments stay parquet blobs the container never
//! looks inside.
//!
//! This is the only module that knows the file's layout. Everything above
//! it speaks in sources, segments, and WAL rows.
//!
//! [`Archive`](crate::archive::Archive) reads. [`ArchiveMut`](crate::archive::ArchiveMut) writes: a new
//! archive, or an existing one it holds exclusively.
//!
//! [`SegmentMeta`](crate::archive::SegmentMeta) and [`WalRow`](crate::archive::WalRow) are plain values the replication wire carries
//! too, so they compile without the `archive` feature; everything else here
//! needs it.

/// The catalog facts about one sealed segment. The segment's own bytes are an
/// opaque parquet blob the archive never looks inside; this is everything the
/// catalog records about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentMeta {
    /// How many WAL rows the segment covers. An encoder that writes several
    /// parquet rows per WAL row writes more parquet rows than this.
    pub rows: u64,
    /// The timestamp of its first row.
    pub first_ts: i64,
    /// The timestamp of its last row. What the WAL prune and the read
    /// watermark are computed from.
    pub last_ts: i64,
}

/// A live row: one timestamped payload on one stream, keyed by
/// `(source_id, stream, ts)`, held until a segment covers it
/// (FORMAT-v6.md §5.1).
///
/// `row` is opaque. dendro stores and returns it; only the caller's
/// [`SegmentEncoder`](crate::segment::SegmentEncoder) decodes it. A row is
/// therefore as small as the caller can make it — the usual shape is values
/// only, with anything that repeats unchanged re-anchored once per segment
/// rather than carried every time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalRow {
    /// The stream the row belongs to.
    pub stream: String,
    /// The row's timestamp, and with `stream` its key within a source.
    pub ts: i64,
    /// Wall time minus `ts` at the moment the row was taken, so
    /// `ts + wall_offset` is the wall clock a monotonic timestamp maps to.
    pub wall_offset: i64,
    /// The payload. Opaque to dendro; only the caller's
    /// [`SegmentEncoder`](crate::segment::SegmentEncoder) decodes it.
    pub row: Vec<u8>,
}

// The `-lock` file of a v5 writer, which an in-place conversion takes
// (FORMAT-v6.md §14.3 step 2).
#[cfg(feature = "read-v5")]
mod lock;
// The copy-forward of v4 and v5 files to v6 (FORMAT-v6.md §14.2, §14.3).
#[cfg(feature = "read-v5")]
mod convert;
// The v4 and v5 container, read by the copy-forward. Its writing half is
// kept for the tests that build v5 files in this process.
#[cfg(feature = "archive")]
mod registry;
#[cfg(feature = "read-v5")]
#[allow(dead_code, unused_imports)]
pub(crate) mod sqlite;
#[cfg(feature = "archive")]
mod store;
#[cfg(feature = "archive")]
mod types;
// The v6 log layer (docs/FORMAT-v6.md), which `store` builds the public
// types on.
#[cfg(feature = "archive")]
mod v5_header;
#[cfg(feature = "archive")]
pub(crate) mod v6;
#[cfg(feature = "read-v5")]
pub use convert::clear_conversion_cache;
#[cfg(all(feature = "read-v5", feature = "test-support"))]
pub use convert::test_hooks;
#[cfg(feature = "read-v5")]
pub(crate) use convert::to_path as copy_forward_path;
#[cfg(feature = "archive")]
pub use store::*;
#[cfg(feature = "test-support")]
pub use v6::region::testing::RegionFixture;
#[cfg(feature = "archive")]
pub use types::*;
#[cfg(feature = "archive")]
pub use v5_header::APPLICATION_ID;
