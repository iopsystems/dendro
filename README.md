# dendro

A segmented Parquet archive with a write-ahead log in a single file.

## The problem

Parquet is a batch format. A file is readable only after its footer is
written. A process that appends rows continuously therefore has nothing
readable for the batch it is currently filling, and loses that batch if it
dies.

The two usual workarounds each have a cost:

- **Shorten the batch.** More files, each too small for the column encodings
  to compress well, and read cost grows with file count. On one measured body
  of data, 400 segments instead of one read 18.2x slower and took 2.38x the
  space.
- **Accept the loss.** A process killed 120 seconds into a run loses every
  batch that had not sealed. The quietest streams have the longest open
  batches, so they lose the most.

## What dendro does

Rows land first in a write-ahead log inside the archive. A committed
row is durable and readable at once. Periodically a stream's accumulated rows
are *sealed* into one Parquet segment. A reader sees the sealed segments plus
the live WAL tail, materialized into one more segment.

So:

- the archive reads correctly while it is being written, by another
  process, which takes no lock and writes nothing;
- an unclean kill loses at most the two ticks in flight, never a committed
  row, and never the whole open batch;
- segments can be as large as you want, because durability no longer depends
  on sealing often.

An archive is one file of checksummed records, written only by appending
([docs/FORMAT-v6.md](docs/FORMAT-v6.md)). Its catalog describes sources,
streams and segments, and its segments are Parquet blobs the container never
opens. A commit is one record and one sync: a seal, with the rows it
retires, is one commit. A directory-shaped container needs staging files,
renames and a manifest protocol to get the same guarantee.

The archive's WAL is the set of live rows inside that file: rows committed
and not yet sealed. Readers read them.

## What dendro does not do

**It does not know what a row means.** A row is a timestamp, a wall-clock
offset, and opaque bytes. Turning a batch of rows into a Parquet segment is
your job, expressed as a `SegmentEncoder`:

```rust
pub trait SegmentEncoder {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult;
    fn version(&self) -> Option<&str> { None }
}
```

That is the whole schema boundary. dendro owns storage, cataloging,
retention, durability and segment mechanics. You own the columns. It has
no opinion about your query engine: reads hand back Parquet bytes.

**It does not span hosts.** An archive has one writer, which holds a
`flock` on the file. A reader takes no lock and validates every record by
its checksums. Readers of a live archive must be on a local filesystem: the
reopen-and-recheck that a network filesystem needs (FORMAT-v6.md §4.2, §8.3)
is not implemented in this build. An archive at rest is one file and can be
copied anywhere.
Replication moves an archive's *contents* to a second archive on another host,
which is a copy with the clock running; each side still has one writer and one
file, and there is no cluster, no consensus and no second writer.

**It does not make the live tail readable without your encoder.** Sealed
segments are Parquet, and any Parquet reader opens them. The unsealed tail is
live rows in the archive's WAL, and only a `SegmentEncoder` can turn them
into a segment. A reader in another language sees sealed segments only.

[DESIGN.md](DESIGN.md#where-dendro-sits) places dendro against
log-structured stores, time-series databases, lakehouse table formats and
other single-file databases, and lists what the single-file design costs.

## Known gaps

Read these before you build on it. The first two are behaviors that can
surprise a caller; the rest are boundaries.

- **Out-of-order appends are dropped, not stored.** A row whose timestamp is
  at or below its stream's newest row, sealed or live, or at or below a
  newer row retention or a discard removed, is dropped, counted in
  `SourceWriter::dropped_out_of_order`, and logged once per stream. Below the
  newest sealed row it cannot be read, because the watermark that keeps the
  seal seam free of duplicates shadows it; below the newest live row a
  tailing replication publisher would never ship it. Within one tick a
  stream's rows may arrive in any order, and a second row at one timestamp
  is dropped. A resumed source refuses such a row at the call.
  dendro is for producers that append monotonically **per stream**. The
  restriction is per `(source, stream)`: a sibling stream or another source
  accepts the same timestamp, and backfilling either is not out of order.
  Late samples *within* one stream are not supported.
  [Journal](docs/journal/2026-09-11-out-of-order-appends.md).

- **An encoder panic ends the recording for every source.** A failed
  write, such as a full disk, is retried and then the tick is dropped,
  counted in `SourceWriter::dropped_ticks` and reported by the next
  `SourceWriter::sync` as `Error::DroppedTicks`; 30 failed writes in a row
  (commits, or caller-row floor reads) stop the writer. A tick commits for every source in it or for none. An encoder
  that returns `Err` for a stream defers that stream's seal, counted in
  `SourceWriter::deferred_seals`, and its rows stay live. An encoder that
  panics, or returns a segment that breaks the encoder contract, exits the
  writer thread for the whole archive. The archive can be reopened and the
  source resumed afterwards with `Writer::open` and `resume_source`.
  [Journal](docs/journal/2026-09-11-writer-failure-blast-radius.md).
- **A counter reset and a counter wrap are indistinguishable.** Both are a
  value that went down, and they need different arithmetic. Every consumer
  here assumes a reset, which undercounts a wrap by up to the counter's width
  every time one happens. Telling them apart needs a generation per counter,
  carried in the row by the producer. dendro reserves the source-wide
  `producer_epoch` key for restarts and carries the rest opaquely; it cannot
  see a counter.
  [Journal](docs/journal/2026-09-12-generations-reset-versus-wrap.md).
- **A column whose metadata changes blocks compaction.** Segments merge only
  where the columns they share are identical, metadata included. A caller
  that re-describes a column in place gets no merging: measured at zero
  merges out of twenty segments. Union merging handles a column *set* that
  comes and goes. It does not handle this, because a name whose metadata
  changed may be a different series, and fusing two series into one column
  cannot be detected afterwards. The fix is to keep identity out of the
  column.
  [Journal](docs/journal/2026-09-13-schema-churn-and-column-identity.md).
- **dendro builds no index over what is inside a row.** It cannot, because
  it does not know what a row means. It stores one: a segment carries an
  opaque `index` the archive never reads, so a caller that knows how to find
  its own series has somewhere to keep that knowledge and the archive stays
  one file. Build it in your encoder. Read it back with
  `Archive::read_segment_indexes` for sealed segments, or `read::stream_indexes`
  to include the live tail.

Retention is not on that list. It is per stream, by time, with the size
accounting a cap needs: see `evict_streams_before`, `segment_sizes` and
`archive_bytes`.

## Vocabulary

Four things nest, and they are the whole model:

**archive → stream → segment → row**

| term | meaning |
|---|---|
| **archive** | The file: one append-only log of checksummed records. |
| **stream** | A named sequence of rows inside a source. Streams are independent: each accumulates, seals and expires on its own schedule. They are also **transient**: one can start late, stop early, have gaps, and stop existing once its rows are evicted. |
| **segment** | An immutable Parquet blob holding one sealed run of a stream's rows. A stream is many segments end to end. |
| **row** | One payload with a timestamp and a wall-clock offset. The payload is opaque to dendro. |

Plus five that are not containers:

| term | meaning |
|---|---|
| **source** | The namespace a stream belongs to: one producer, one clock domain, one label set. `cpu` from `host=web-01` and `cpu` from `host=web-02` are two streams in two sources. Most archives have one; several when you record two hosts or two arms into one file. |
| **WAL** | The live rows: committed and not yet sealed. Durable and readable immediately. |
| **seal** | Turning a stream's accumulated WAL rows into a segment. |
| **tail** | The live WAL rows past a stream's newest segment, materialized on read. |
| **catalog** | The description of sources, streams and segments, built in memory from the file's index and commit records. |
| **encoder** | Your `SegmentEncoder`. The only thing that knows what a row means. |
| **document** | Named JSON belonging to the archive rather than to a source: a saved view, a report's selection. Revisions are appended, never overwritten. |

A source is a namespace, not a container. It makes a stream name unambiguous
and gives its rows a shared wall-clock anchor: timestamps are
`anchor + monotonic elapsed`, so one source is one clock. Nothing is stored
in a source that is not in one of its streams, which is why it is not a level
of the nesting above.

A stream is thinner still. There is no `streams` table. A stream is a name
that rows in `segments` and `wal` carry, and the set of streams is the union
of those two columns. So a stream needs no declaration, has no lifetime of
its own, and stops existing once its segments and WAL rows are gone:
retention removes its segments and the rows they cover, and
`discard_live_rows` removes its live rows. It then disappears from
`all_streams`, and the archive keeps no record that it was there. Reusing
the name later starts a new stream.

## Quick start

```rust
use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::read;
use dendro::writer::Writer;

// Writing.
let mut writer = Writer::create(path, Box::new(MyEncoder))?;
let mut source = writer.add_source(seed)?;
source.wal(rows)?;                        // durable, and readable now
source.seal(vec!["temps".to_string()])?;  // -> one parquet segment
source.finalize((last_ts, 0))?;
writer.join()?;

// Reading, including while another process is still writing.
let db = Archive::open(path)?;
for src in read::read_archive(&db, &MyEncoder)? {
    for (stream, segments) in src.streams {
        // `segments` is parquet bytes, oldest first, live tail last.
    }
}
```

`tests/roundtrip.rs` is a complete worked example, built on a row shape (an
integer and a string) unrelated to the telemetry dendro was extracted from.

## Also here

- **Retention, as policy you write.** `SourceWriter::evict_before` drops
  the segments wholly older than a cutoff and the WAL rows before it that a
  segment covers, keeps rows no segment holds yet, and reports what it
  removed and kept; `evict_streams_before` restricts that to the streams a
  predicate accepts, so different streams can have different retention
  periods. `segment_sizes` and `archive_bytes` are what a size cap
  consults. On version 6 the writer punches the blocks of evicted records,
  so allocated bytes come back while `archive_bytes`, the file's length,
  keeps growing until a rebase: `ArchiveMut::rebase`; at close for a
  finished archive with enough holes and at most 256 MiB live, or any size
  when a rebase while writing is in progress with at most 256 MiB of
  segments left to copy; and, in the background
  `Writer`, while writing once the length passes
  max(1 GiB, 2 × live bytes), or, where the filesystem refuses punching,
  once the bytes that are not live pass max(64 MiB, live bytes). That
  rebase copies in steps of at most 64 MiB between messages, with a rest
  of three times each step's pause after it (FORMAT-v6.md §10.6). A stream that
  goes longer without sealing than the retention window (the span from the
  cutoff to the stream's newest row) keeps rows older than the cutoff;
  sealing each stream at least once per window, in row time, avoids that.
  dendro supplies the mechanism and applies no policy of its own.
  `discard_live_rows` deletes only a stream's live rows, the rows after its
  newest segment or every row of a stream with no segment, for a stream
  whose rows cannot be sealed. Rows written to the stream afterwards must
  still be newer than the discarded ones.
- **A lazy read.** `read::catalog` answers what sources and streams exist and
  what each spans, in one snapshot, without touching a segment;
  `read::probe` fetches the one segment a schema needs; `read::stream_range`
  reads a time window; and `SegmentBytes` fetches a stream's payload only
  when it is read. `read::read_archive` is still the simple whole answer.
- **Somewhere for your index.** The catalog knows a segment's stream and its
  time span. Anything finer, such as which series or which labels, is yours,
  and a segment has an opaque slot to keep it in, so "which segments could
  hold X" need not mean opening Parquet footers.
- **Somewhere for what you keep against time.** A per-segment index is
  dropped by a merge, since an index over one input cannot describe two. The
  caller store holds opaque rows against `(stream, ts)` instead: read by
  range, evicted by the same cutoff as segments (or from a floor the caller
  computes per name, for a log of deltas), carried by every copy, and
  untouched by compaction. Column-slot transitions live here; see
  `CallerRow`.
- **Somewhere for what belongs to the whole archive.** Everything above is
  per source. A document is the archive's: a saved view, a report's
  selection, an event that spans every source, stored as named JSON with a
  caller-chosen `schema` string versioning its shape. Revisions are
  appended, never overwritten, so a document keeps its history; a delete is
  a revision too. `ArchiveMut::put_document` writes one, `Writer::put_document`
  writes one during a recording, and `put_document_if_current` refuses to
  replace a revision it did not read. The copies this crate makes carry
  them; replication does not. Documents need a schema 5 archive: a v4 one,
  created by 0.5.1 or earlier, reads as holding none and is copied forward
  to take them. See FORMAT.md §3.6 and §8.
- **Compaction.** Read cost is linear in segment count. Measured between 400
  segments and one, the fine archive read 18.2x slower and was 2.38x larger;
  compacting it with `rewrite::compact` recovered 18.6x and 2.37x, landing
  on the same artifact as writing it coarse. Compaction merges a stream's
  small segments in place and reclaims the space. A run stops where a
  stream's schema changes; `CompactSpec::unioning_fields` opts into merging
  across a column *set* that grew or shrank, null-filling the rows that
  predate a column. A merged segment carries its inputs' parquet file
  key-value metadata, so a run also stops where that metadata changes;
  `rewrite::compact_with` takes a `rewrite::MetadataMerge`, a fold that
  combines the segments' metadata instead, for a caller whose metadata can
  be combined (a list of what the rows refer to, say, which merges as a
  union).
- **Replication, as frames you move yourself.** `ArchivePublisher` turns an
  archive's changes into frames and `Subscriber` applies them to another
  archive; `WIRE.md` specifies the bytes. There is one frame kind per table
  that a copy carries, so the set has a completeness check rather than a
  guess. `SourceUpdate` carries a later change to a source's labels or
  metadata. A round trip is tested here rather than asserted. **Transport is
  not included** — HTTP, a Unix socket or a file is yours, which is what keeps
  this storage-shaped. Frames are per source, so the archive's documents are
  not replicated. A live tail ships rows and the subscriber seals its
  own; a catch-up ships sealed segments, so "give me the last hour" needs no
  second mechanism. `Frame` and `wire` need no feature and no dependency.
  `ArchivePublisher` reads an archive, so it needs `archive`; `Subscriber`
  needs `write`, because it drives the writer.
- **Rewriting.** Combine, trim and time-bound archives without decoding a
  segment: sealed Parquet blobs pass through byte-identical. A stream's live
  tail is encoded into one segment, and the live rows the encoder leaves out
  of it are carried as WAL rows. Column projection, which decodes and
  re-encodes segments, is the one other exception, and it is opt-in.
- **One call to describe an archive.** `read::describe` answers what is in
  it, what it spans, and what it occupies, per source and per stream, without
  reading a segment.
- **A soundness check.** `Archive::verify` reports everything wrong with an
  archive rather than failing on the first problem: records that do not
  check, blobs that do not match their CRC (`Depth::Full`),
  self-contradicting segments, and WAL rows no read path can reach. It does
  not decode a segment; the bytes are your encoder's.
- **Exact copies of a live archive.** `Archive::snapshot_into` writes the
  archive as of the reader's view to a new file, without pausing the
  writer.

## One file

An archive is one file in every state: while written, while read, after a
clean finish and after a kill. There is no sidecar and no lock file. The
writer takes a `flock` on the archive itself, so a second writer is refused
with `Error::InUse`; a reader takes no lock and writes nothing, so a writer
can open an archive someone is reading, and a reader can open one being
written.

A commit is one appended record and one sync. Closing a write handle
appends an `Index` and a `Closed` record. It appends only `Closed` when
the log already ends with an `Index` (after a rebase, for example), and
nothing when it opened a file ending in `Closed` and added no record. Opening
and closing a finished file for writing then leaves its log as it was (an
open still truncates bytes past the last record), unless the rebase at
close (FORMAT-v6.md §10.6) replaces the file. An unclean kill can leave a
torn last record; the next open reads the log to the last record that checks, so
every commit whose sync returned is there. Copying the file of a writer that
is not running gives a valid archive. To copy a live one, use
`Archive::snapshot_into`. See
[docs/FORMAT-v6.md](docs/FORMAT-v6.md) §7, §8 and §11.

A version 4 or 5 archive (a SQLite file, written by dendro 0.8.3 and
earlier) is copied forward to version 6 when it is opened
([docs/FORMAT-v6.md](docs/FORMAT-v6.md) §14.3). `Archive::open` reads a
private copy in an unlinked temporary file and adds no byte to the file;
SQLite may leave `-wal` and `-shm` beside it, and on a writable filesystem
the reader must be able to create them. `ArchiveMut::open` and
`Writer::open` convert the file in place, after which dendro 0.8.3 and
earlier cannot open it, and refuse a read-only or hard-linked file.
`rewrite::copy_forward` writes a version 6 copy to a new path and leaves
the original as it was. `Archive::open_bytes` converts a version 4 or 5
image in memory.

## Features

| feature | default | what it gates |
|---|---|---|
| `archive` | on | The archive container and everything that reads or writes it: `archive::{Archive, ArchiveMut, ...}`, `read`, `rewrite`, `segment`, `replicate::ArchivePublisher`. Off, the crate is the replication wire (`replicate::{Frame, wire}`, `keys`, `seal`, `archive::{WalRow, SegmentMeta}`) and has no dependencies. |
| `write` | on | The writer thread. Implies `archive`. Off with `archive` on, the crate is a reader, which is the configuration that compiles for `wasm32-unknown-unknown`: `std::thread::spawn` builds for wasm32 and then panics at runtime. |
| `read-v5` | on | Reading version 4 and 5 archives, which are SQLite files, to copy them forward to version 6 on open. Implies `archive`, links SQLite, and builds for `wasm32-unknown-unknown`, where `Archive::open_bytes` converts an uploaded image. Off, a version 4 or 5 file is `Error::ReadV5Disabled`; a crate that depends on dendro with `default-features = false` must enable `read-v5` to open v4 or v5 files. |
| `wasm-js` | off | For a `wasm32-unknown-unknown` build that writes archives in a browser or Node.js. File and source uuids come from `crypto.getRandomValues` and wall-clock times from `Date.now()`, through wasm-bindgen; no `RUSTFLAGS` are needed. Implies `archive`. Without it on that target, uuids repeat between runs and wall-clock times are 0. No effect on other targets. |
| `test-support` | off | Test-only accessors that downstream crates' tests need. |

To check the reader and wire builds against wasm32, run `./scripts/check-wasm.sh`. It is
what CI runs, and it exists because the C dependencies need a clang with the
WebAssembly backend: Ubuntu's has it, Apple's does not, and without the script
a macOS checkout fails several hundred lines into a build of zstd and SQLite
with a bare exit status that reads like a broken dependency. On macOS,
`brew install llvm` is the whole fix; the script finds it.

## Status

Extracted from [rezolus](https://github.com/iopsystems/rezolus), where it was
the internal `.rez` v3 format. dendro does not read `.rez` recordings;
rezolus upgrades them to dendro archives.

The format itself, meaning the container, the catalog, the meaning of every
column, the reserved metadata keys, writer sessions, and what bumps the schema
version, is specified in [FORMAT.md](FORMAT.md), and the version 6 container
in [docs/FORMAT-v6.md](docs/FORMAT-v6.md); the replication wire format is
specified separately in [WIRE.md](WIRE.md), because it is the same contents in
flight rather than the file. The design reasoning,
including what was measured to arrive at it, is in [DESIGN.md](DESIGN.md).
Known gaps and the reasons they remain open are in
[docs/journal/](docs/journal/README.md).

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE)
or the [MIT license](LICENSE-MIT), at your option. Unless you state
otherwise, any contribution you submit for inclusion in this crate is
dual-licensed the same way, without additional terms.
