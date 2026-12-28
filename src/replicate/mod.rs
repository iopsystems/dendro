//! Replication: an archive's contents as a stream of frames, and the applier
//! that turns them back into an archive.
//!
//! **Transport is not here.** A publisher yields frames and a subscriber
//! accepts them; HTTP, a Unix socket, or a file is the caller's problem. That
//! is what keeps this storage-shaped, and it is why the module has no network
//! code in it.
//!
//! # Why this lives in dendro
//!
//! [`rewrite`](crate::rewrite) already copies an archive into another one, and
//! the fixed set of per-source tables it carries — `sources`, `segments`,
//! `wal`, `clock_offsets`, `caller_rows` — is this crate's own statement of
//! what a source is. Replication is that same copy with the clock running, so
//! the frame set has a completeness check rather than a guess: every one of
//! those five has a [`Frame`](crate::replicate::Frame) variant, or the copy is
//! lossy.
//!
//! `segment_indexes` holds one row per segment and travels inside that
//! segment's frame, as `Segment::caller_index`, so it needs no frame of its
//! own.
//!
//! The `documents` table (FORMAT.md §3.6) belongs to the archive
//! rather than to a source, and a [`Handshake`](crate::replicate::Frame::Handshake)
//! names a source. No frame carries it, so a subscriber's archive holds the
//! sources it was sent and none of the publisher's documents.
//!
//! Two consequences follow from it being here rather than in a caller. The
//! format cannot drift, because producer and consumer share these types. And
//! round-trip losslessness is testable with no caller involved — publish an
//! archive, subscribe into a fresh one, compare what reads back — which is the
//! strongest available test of a replication format.
//!
//! # What dendro does not own
//!
//! The **shape of an index entry**. [`Frame::Index`](crate::replicate::Frame::Index) carries an opaque blob
//! bound for `caller_rows`, which FORMAT.md §3.5 says is never decoded, plus
//! an [`IndexState`](crate::replicate::IndexState) hash outside the blob. What identifies a slot differs per
//! caller — a CPU, a cgroup path, a device id — and dendro does not care;
//! comparing two hashes is all it needs in order to order rows against
//! entries.
//!
//! Any **publisher that is not an archive**. [`ArchivePublisher`](crate::replicate::ArchivePublisher) tails an
//! archive. A producer with no archive to tail synthesizes frames itself, and
//! that is the one piece that cannot live here.
//!
//! # The protocol
//!
//! One connection carries both kinds of frame. Two streams would make ordering
//! a distributed-systems problem; one makes it a question about a single FIFO,
//! and the logical split survives as frame variants that demultiplex to
//! `caller_rows` and `wal`.
//!
//! 1. A [`Handshake`](crate::replicate::Frame::Handshake) identifies a source — uuid, metadata,
//!    labels — and assigns the ordinal its later frames carry. A handshake may
//!    arrive at any point in the stream, for a source the publisher has just
//!    seen; a later change to the source's labels or metadata is a
//!    [`SourceUpdate`](crate::replicate::Frame::SourceUpdate). An ordinal names
//!    one source for the life of a connection, and a subscriber refuses a
//!    second handshake for it.
//! 2. The first [`Index`](crate::replicate::Frame::Index) frame carries complete current state,
//!    including streams that exist but have never been observed.
//! 3. The first [`Rows`](crate::replicate::Frame::Rows) frame carries the latest observation of
//!    every stream. **Not a consistent cut**: the observations are at
//!    different times, each with its own window.
//! 4. Within an interval, `Index` precedes `Rows`, so a row can never
//!    reference identity the subscriber has not received.
//! 5. A row is interpreted against index entries at or before its timestamp.
//!    Time is the ordering axis; both already carry timestamps and
//!    `caller_rows` is already time-keyed.
//! 6. Every interval the publisher **serves** produces a `Rows` frame, empty
//!    when nothing was observed; the empty frame is also the keepalive. An
//!    interval whose rows exceed one frame produces several, with one `seq`.
//!    [`seq`](crate::replicate::Frame::Rows) counts intervals rather than
//!    frames — the producer advances it once per interval it was meant to
//!    serve — so an interval it could **not** serve, because it would have had
//!    to buffer for a stalled consumer, leaves a gap. A gap therefore means
//!    intervals the subscriber did not receive, whether lost in transit or
//!    never sent; an interval that was served and observed nothing is the empty
//!    frame, not a gap. `seq` need not start at zero.
//! 7. `Index` is re-emitted [`Full`](crate::replicate::IndexKind::Full) periodically, so
//!    retention cannot orphan it: `caller_rows` is evicted on the same cutoff
//!    as segments by default, and state written once at the start would be
//!    deleted while later rows still referenced it. Re-emission alone does not
//!    make retention on the receiving side safe, since a cutoff can fall
//!    between a `Full` and its deltas; an archive writer that knows which rows
//!    are `Full` keeps them with a
//!    [`CallerRowFloor`](crate::archive::CallerRowFloor). [`Subscriber`](crate::replicate::Subscriber)
//!    records no entry kinds and has no retention of its own.
//! 8. A reconnect is a new handshake and full state, on protocol version 1.
//!    On version 2 a copy resumes instead: [`Subscriber::resume`](crate::replicate::Subscriber::resume)
//!    builds the [`ResumeRequest`](crate::replicate::ResumeRequest) the
//!    publisher answers.
//! 9. A row carries the [`IndexState`](crate::replicate::IndexState) it was built against, and a subscriber
//!    that cannot match it **skips the row**. Misattribution is worse than a
//!    gap.
//!
//! # Live tail and catch-up
//!
//! Both travel the same connection as different frame types. A live tail ships
//! [`Rows`](crate::replicate::Frame::Rows) and the subscriber seals its own segments; a catch-up
//! ships [`Segment`](crate::replicate::Frame::Segment) frames, already sealed, which costs far
//! less than replaying the rows that built them. "Give me the last hour"
//! therefore needs no second mechanism.
//!
//! # Features
//!
//! `Frame` and `wire` need no feature. They are built from `WalRow`,
//! `SegmentMeta` and `Error`, which compile without SQLite, so a producer that
//! serves frames depends on dendro with `default-features = false`.
//! `ArchivePublisher` reads an archive and needs `archive`.
//! [`Subscriber`](crate::replicate::Subscriber) needs `write`: it drives a
//! [`Writer`](crate::writer::Writer), which spawns a thread.
//!
//! # The wire
//!
//! `WIRE.md` specifies the bytes; [`wire`](crate::replicate::wire) implements it. Frames are
//! length-prefixed, so a reader bounds an allocation before making it
//! ([`MAX_FRAME_BYTES`](crate::replicate::wire::MAX_FRAME_BYTES)) and a future frame kind can be
//! skipped rather than misread, unless its kind sets
//! [`KIND_MUST_UNDERSTAND`](crate::replicate::wire::KIND_MUST_UNDERSTAND).
//!
//! Protocol version 2 numbers every frame, so a reader refuses a stream that
//! lost one, and carries a frame larger than `MAX_FRAME_BYTES` in parts. It
//! adds [`Sync`](crate::replicate::Frame::Sync),
//! [`SegmentAfter`](crate::replicate::Frame::SegmentAfter),
//! [`Unavailable`](crate::replicate::Frame::Unavailable) and
//! [`SegmentGroup`](crate::replicate::Frame::SegmentGroup), which act on a
//! copy resumed with a [`ResumeRequest`](crate::replicate::ResumeRequest).
//! [`FrameWriter`](crate::replicate::wire::FrameWriter) writes either
//! version, and [`FrameReader`](crate::replicate::wire::FrameReader) reads
//! both.

mod frame;
mod resume;
/// Frames as bytes: the codec, its limits, and a reader and a writer over a
/// byte stream.
pub mod wire;

pub use frame::{Frame, IndexKind, IndexState, NO_INDEX_STATE};
pub use resume::{CallerRowPosition, ResumeRequest, SourcePosition, StreamPosition};

#[cfg(feature = "archive")]
mod publisher;
#[cfg(feature = "archive")]
pub use publisher::ArchivePublisher;

#[cfg(feature = "write")]
mod subscriber;
#[cfg(feature = "write")]
pub use subscriber::{Applied, Subscriber, MAX_STAGED_GROUP_BYTES};
