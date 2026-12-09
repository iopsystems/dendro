# Design

Why dendro is shaped the way it is. Unless a section says otherwise, the
measurements cited here were taken in
[rezolus](https://github.com/iopsystems/rezolus), the telemetry agent this
format was extracted from, on a production fleet. The page-size and
write-amplification figures are from that repository's journal entry
`docs/journal/2026-08-12-rez-sqlite-container.md`.

This build writes and opens archive format version 6, one append-only file
of checksummed records ([docs/FORMAT-v6.md](docs/FORMAT-v6.md)), and copies
version 4 and 5 archives (SQLite files) forward to version 6 when it opens
them (FORMAT-v6.md §14.3). Much of
this document was written for version 5. Every section that describes
version 5 opens with a paragraph saying what version 6 does instead; the
rest of such a section is the version 5 reasoning and measurement, kept
because the conversion reads version 5 files and because v6's design
answers it.

## Where dendro sits

On version 6 the memtable is the archive's live rows: `WalRows` operations
in commit records of the one file (FORMAT-v6.md §5.1). Any process on the
host reads them by reading the file, and the writer is not involved. A
reader sees one view per call, not a snapshot held by a database
(FORMAT-v6.md §12.1). The paragraphs below describe version 5, where the
memtable was the `wal` table.

dendro is a two-level log-structured merge tree. The `wal` table is the
memtable and the write-ahead log at once: rows are inserted there, and a
committed row is both durable and queryable. Sealing is the flush that turns
accumulated rows into an immutable file, here a Parquet segment.
`rewrite::compact` merges small segments into large ones. RocksDB, Prometheus
TSDB, InfluxDB's TSM engine, ClickHouse's MergeTree, TimescaleDB's compressed
chunks, and Apache Hudi's merge-on-read tables all have this shape. What
differs is where each level lives and who can read it.

**What is different here.** In RocksDB, Prometheus and InfluxDB the memtable
is private to the writing process. A second process cannot read rows that
have not been flushed; RocksDB's secondary-instance mode gets there by
replaying the primary's log into a memtable of its own. dendro's memtable is
a SQLite table, so any process on the host reads it with snapshot isolation
and the writer is not involved. Hudi's readers merge log records into base
files by key; dendro's rows are append-only, so the merge is concatenation,
which is why the seal seam needs one watermark rule and no de-duplication.
The archive is one file, the same property Fossil gets from using SQLite as
its repository format.

**What it gives up.** Four costs follow from the version 5 design; on
version 6 they change as follows.

- Cost 1: one writer, enforced by a `flock` on the archive. Readers need no
  shared memory, but this build reads a live archive only on a local
  filesystem: the reopen that FORMAT-v6.md §4.2 describes for a network
  filesystem is not implemented.
- Cost 2 is unchanged: live rows are opaque bytes until an encoder seals
  them.
- Cost 3: a row is written once in its commit record and once more in the
  segment that seals it. There is no sidecar and no checkpoint copy. Not
  measured on version 6.
- Cost 4: a blob is one contiguous byte range in the file, with no overflow
  pages. Not measured on version 6.

The list below is the version 5 text.

1. **One host, one writer, a local filesystem.** SQLite's WAL mode needs
   shared memory, so the writer and every reader of a live archive must be on
   one machine, and WAL mode does not work over a network filesystem. Iceberg,
   Delta Lake and Hudi pay for manifest files and optimistic concurrency to
   get many writers, object storage, and readers in any language. dendro has
   none of those and needs none of the protocol.
2. **The live tail is readable only through the caller's encoder.** A sealed
   segment is Parquet, and any Parquet reader opens it. The tail is rows in
   the `wal` table, and only a `SegmentEncoder` turns them into a segment. A
   reader in another language sees sealed segments only.
3. **Write amplification.** Every row is written to SQLite's sidecar,
   checkpointed into the main file, encoded into a segment, written to the
   sidecar again, and checkpointed again. Measured at 3.14x per tick; see
   [What a row costs to write](#what-a-row-costs-to-write). Prometheus writes
   a sample to its log once and to a block once.
4. **Large BLOBs in SQLite pages.** SQLite's own measurements put a BLOB
   inside the database ahead of a separate file below roughly 250 KiB to
   1 MiB and behind it above that. An 8 MiB segment is a chain of about two
   thousand 4 KiB overflow pages. In the page-size sweep, 4 MiB segments read
   at 0.83 of the throughput of 1.4 MiB segments at 4096-byte pages, and at
   0.96 with 65536-byte pages; the page size was kept at 4096 for the reason
   in cost 3.

Three neighbors make trades in the other direction. VictoriaMetrics has no
write-ahead log and accepts losing recently written data on an unclean stop,
in exchange for fewer writes. QuestDB, and Prometheus since version 2.39,
accept late samples within a configured window; dendro drops them (see
[out-of-order appends](docs/journal/2026-09-11-out-of-order-appends.md)).
DuckDB is also a single-file columnar database, but one process writes and
other processes read only while no writer is open; dendro's readers run
beside the writer.

## Why timestamps are `i64`

Because SQLite has exactly one integer storage class and it is signed 64-bit.
There is no unsigned option, and a value above `i64::MAX` does not error on
the way in. It silently becomes a `REAL` and loses precision:

```
sqlite> INSERT INTO t VALUES(9223372036854775808); SELECT v, typeof(v) FROM t;
9.22337203685478e+18|real
```

So the API takes what the column takes. It used to take `u64` and refuse
anything above `i64::MAX`, which advertised a range the store could not hold
and refused one it could, since a negative timestamp is before 1970.

Taking `u64` also caused two bugs, both measured before the type changed. A
row at ts=0 was invisible for the life of a stream that had not sealed,
because the watermark for a stream with no segments was
`COALESCE(MAX(last_ts), 0)` against a `ts >` predicate. And
`evict_before(u64::MAX)`, the obvious spelling of "drop everything", evicted
nothing, because `u64::MAX as i64` is `-1`.

The watermark now asks whether any segment exists rather than comparing
against a sentinel, so there is no longer a timestamp it cannot distinguish.

For scale: epoch nanoseconds reach `i64::MAX` on **2262-04-11T23:47:16Z**, the
same ceiling `pandas.Timestamp` and Go's `UnixNano` have. Telemetry
timestamps do not reach it. Sentinels and non-epoch clock domains reach it
immediately.

## Why a WAL at all

The alternative is to seal often enough that losing an open batch does not
matter. That trade does not hold.

Under a segment-only container, a `kill -9` 120 seconds into a fleet source
left **16 of 26 streams with nothing at all**: not truncated, empty. They had
not reached their first seal. The streams that lost everything were the quiet
ones, because a quiet stream takes longest to fill a segment. The data most
likely to be missing was the data least likely to be replaceable.

Sealing more often moves the problem rather than fixing it: it shortens the
window while multiplying segments, and query time tracks segment *count*.

A WAL separates the two questions. Durability is per append; segment size is
a throughput decision. `SealPolicy` can then choose segment sizes for read
performance rather than for how much loss is tolerable.

The same property is what makes an archive readable *while it is being
written*, by a separate process, with no coordination: the rows are already
committed, and `read_archive` materializes them into an in-memory segment. A
stream still inside its first seal period is not invisible.

## Why SQLite

Version 6 does not use SQLite. It keeps the three properties below by other
means: a commit is one checksummed record, so it lands whole or not at all
(FORMAT-v6.md §2.4, §6); the catalog is built in memory from the log and an
index record (§4); and readers read the file beside the writer, with no lock
and no shared memory (§8, §12.1). This section is the version 5 reasoning.

The container needs three things that a directory or a tar does not give you:

1. **Transactions.** A seal inserts its segments, records a clock
   observation and deletes the WAL rows the segments cover in one
   transaction: either all of that lands or none does
   (see [the seal seam](#the-seal-seam)). In
   a tar-shaped container the same guarantee costs a `.partial` file, a rename, a
   rename-aside, checkpoint manifests, and a two-sync ordering protocol, and
   every one of those is a state that can be left half-written and must be
   recovered from.
2. **A queryable catalog.** Retention (`WHERE last_ts < cutoff`) and range
   reads become indexed lookups instead of scans over metadata you have to
   parse first.
3. **Concurrent readers, no coordination.** WAL-mode SQLite gives a reader a
   consistent snapshot while the writer keeps committing. The cost is that
   WAL mode uses shared memory, so every process must be on one host and the
   file must be on a local filesystem.

SQLite is used as a transactional allocator with a queryable catalog, **not as
a query engine**. It never looks inside a segment.

dendro itself decodes a segment in two places, named here because the
sentence above invites the opposite conclusion. `rewrite::project_segment_columns`
decodes a segment's Parquet to drop columns, and compaction (`rewrite::compact`,
`rewrite::compact_stream`) decodes the segments of a run to merge them. Both re-encode with the archive's writer
properties unless the caller passes its own. A copy without a projection moves
each sealed BLOB verbatim. That is also why a segment is Parquet rather than a format
of the caller's choosing; see
[the encoder boundary](docs/journal/2026-09-11-encoder-boundary.md).

### Why Parquet BLOBs inside a database

Because the two layers answer different questions. Parquet is a good columnar
encoding and a poor incremental container. SQLite is a good incremental
container and a poor columnar encoding. Storing segments as BLOBs takes the
half of each that works.

The alternative, decomposing rows into SQLite tables, would give up the column
encodings, the ecosystem that reads Parquet, and the ability to hand a caller
bytes it can open with any Parquet reader.

What it costs is stated under [Where dendro sits](#where-dendro-sits), cost
4: a large BLOB in SQLite is a chain of overflow pages, and reading one is
slower than reading a file of the same size.

## Why the encoder is the caller's

dendro stores a row as an opaque BLOB keyed by `(source, stream, ts)`. What
those bytes mean, and what columns they become, is a `SegmentEncoder`.

This is where the container stops being about any one domain: everything
above the encoder is schema, and everything below it is storage. A container
that knew about counters and histograms would be a metrics format with a
general name.

Two constraints follow from it, and both are required:

- **An encoder must work from the rows alone.** Both the writer thread (when
  it seals) and an unrelated reader process (materializing a tail from an
  archive someone else is appending to) call it. The reader has none of the
  writer's in-memory state, so anything an encode needs has to travel in the
  rows. In practice that means re-anchoring whatever repeats, such as
  schemas, names and metadata, once per segment rather than holding it in a
  cache the reader cannot see.
- **An encoder may drop a leading or a trailing run.** If your rows reference
  an anchor that is no longer in the WAL (for example, deleted by
  `ArchiveMut::prune_wal` past the watermark), the rows before the next
  anchor cannot be decoded; a record still incomplete at the end of the
  input cannot be encoded yet. So `Segment` reports its own row count and
  first and last timestamps rather than letting the catalog assume the
  input's; otherwise the catalog would claim a span the bytes do not contain. A trailing run the
  encoder drops stays live and is sealed by a later batch. An encoder may not
  drop rows from the middle (`segment::materialize` refuses it).

## The seal seam

A stream's rows come back as its sealed segments in `seq` order, then its live
WAL tail. Nothing de-duplicates that seam, and nothing needs to, because of one
rule: reads use `live_wal`, which selects `ts > MAX(last_ts)` over that
stream's *own* segments.

On version 6 a seal raises the stream's floor to the segment's `last_ts` in
the same commit record, which retires the live rows at or below it
(FORMAT-v6.md §5.1). On version 5 a seal deleted the WAL rows it covered in
its own transaction; an archive written before 0.8.0 can still hold such
rows, and the watermark keeps them out of reads.

## How many files an archive is

On version 6, one in every state: there is no sidecar and no lock file. The
writer holds a `flock` on the archive itself, and a reader takes no lock and
writes nothing (FORMAT-v6.md §8). The rest of this section is version 5.

One, once a finished archive is closed, plus the empty `-lock` file that any
write open leaves beside it. Three while anyone has it open, plus `-lock`. The
table lists SQLite's files; `-lock` is beside an archive in every row once a
writing handle has opened it.

| state | on disk |
|---|---|
| after a clean `finalize` + `join`, nothing else open | **just the archive** |
| while a writer has it open | archive, `-wal`, `-shm` |
| while a reader has it open | archive, `-wal`, `-shm` |
| after the last connection to a finished archive closes, when that connection is read-write (the writer's, or an `Archive::open` made after the finalize) and can write the file and the directory | **just the archive** |
| after a reader opened before the finalize closes last | archive, `-wal`, `-shm`, until the next `Archive::open` closes |
| after a reader of an unfinished archive closes | archive, `-wal`, `-shm` |
| after an unclean kill | all three, and see below |

The sidecars are SQLite's, not dendro's: `-wal` holds commits not yet folded
into the archive, and `-shm` is the cross-process index that lets readers find
them. They appear whenever the file is opened, a read-only open included. The
last read-write connection to close checkpoints and removes them; a read-only
connection never removes them.

`-lock` is dendro's. A writing handle holds an exclusive advisory lock on it
for its life (see [One writing connection](#one-writing-connection)). It holds
no data, so a copy of the archive alone is complete without it, and it is never
removed, even by a create that fails.

So `Archive::open` picks its connection by whether the archive is finished.
With at least one source and every source finalized, it reopens the file
read-write with `query_only` set, and its close removes the sidecars when no
other connection is open. That close also folds in any commits the writer's
close left in the sidecar, which happens when a reader (a viewer following
the recording to its end) had the file open as the writer closed. Those are
committed rows of finished sources, so the archive reads the same before and
after. The checkpoint on close is disabled at open and enabled when the handle
drops only if the archive is still finished, so a writer that resumes or adds
a source while the reader is open and is then killed leaves its sidecar for
`ArchiveMut::open`. The exception is a writer that commits a new source
between that check and the close and is killed before the close takes its
lock; the close then folds in its committed rows. With any source unfinished, `Archive::open` stays
read-only and leaves the files as they are.

**An unclean kill is the case to know about.** The sidecars survive it and
hold every commit since the last checkpoint. Creation checkpoints the catalog
into the archive, so the archive alone always opens; what it lacks is the
sidecar's contents. Measured with the kill fixture binary
(`append-until-killed <path> 400 1000`, which `tests/unclean_kill.rs` drives
with fewer rows), three runs with identical results on schema 5: 400 appends
of 1-byte rows with no seal, killed before any checkpoint, leave a 64 KiB
archive and a 3.3 MB sidecar. Opening the set recovers all 400 rows, and a
read-write open's close folds the sidecar in, after which the archive is
80 KiB. Copying only the archive before that open recovers none of the 400.

The sidecar is large because each commit writes whole pages: the run's 403
commits (the 400 appends and the archive's setup) wrote 3,341,352 bytes,
about 8 KiB per commit.

This is what the checkpoint bounds, and the bound is stated in rows rather
than bytes. A run killed with no checkpoint recovers **no rows** from the
archive alone; one that checkpointed recovers the rows its checkpoints moved.
At the shipped `CHECKPOINT_INTERVAL` of 10 s and a 1 s append cadence, a copy
of the archive alone misses about the last ten appends, provided no reader
held a snapshot across the checkpoints (a held snapshot stops a checkpoint
from moving anything; FORMAT.md §4, rule 2).

**dendro does not rewrite an unfinished archive on its own.** It does not
migrate an older schema in place, and it does not normalize a crashed archive
back to one file: an open is also how you read a rolling buffer another
process is still appending to, and a reader that rearranges its subject
cannot be pointed at production. The one write a reader makes is the
checkpoint on close of a finished archive, described above.

**SQLite does rewrite, and a reader must know when.** A read-write connection
that is the last one open checkpoints on close. So `ArchiveMut::open` on a
crashed archive folds the sidecar in and unlinks it, from nothing but an open
and a drop: 64 KiB to 80 KiB in the measurement above. That is the recovery
open, and it is intentional: `ArchiveMut::open` takes the file exclusively and is
refused while anything else holds it. `Archive::open`, the read handle, opens
an archive with an unfinished source `SQLITE_OPEN_READ_ONLY` with
`query_only` set and writes nothing to it. What it gives up there is
recovery: it reads the sidecar of a killed archive but does not fold it back
in.

Read-only media needs one more step, and `Archive::open` takes it. WAL mode must
create `-shm` beside the archive, which read-only media refuses. When that
happens and no `-wal` sidecar exists, `Archive::open` reopens the file with
SQLite's `immutable=1` parameter, which uses no sidecars and no locks. It does
not do so when a `-wal` sidecar exists, because `immutable=1` would ignore the
commits in it; that case is refused rather than read short. `ArchiveMut::open` is
refused on read-only media by name (`ReadOnly::Media`): a write handle that
cannot write is not handed out.

## Staleness of a copy

On version 6 there is no sidecar to miss: a copy of the file of a writer
that is not running is the log up to the last whole record, and
`Archive::snapshot_into` copies a live archive (FORMAT-v6.md §11). The rest
of this section is version 5.

SQLite commits into the `-wal` sidecar, so a plain `cp` of just the archive
silently ends early, sometimes very early. Two mechanisms bound this, and they
answer different questions:

- **The size-based autocheckpoint (4 MiB)** bounds the sidecar's disk
  footprint.
- **The time-based checkpoint (`CHECKPOINT_INTERVAL`, 10 s)** bounds how much
  of the source a copy can be missing.

Both are needed. A quiet source takes hours to accumulate 4 MiB, and that is
the case where a copy is silently useless. Before the time-based checkpoint
existed, a copy taken from a 2000-append source was measured missing **123
appends (about 2 minutes at a 1 s interval)**, with a sidecar larger than the
archive itself.

Both bounds lapse while any connection holds a read snapshot. A snapshot pins
the sidecar frames it can still see, so a checkpoint moves nothing until the
snapshot ends, and the sidecar grows for as long as a reader holds one. Hold a
snapshot for one answer, not for the life of a reader; `SegmentBytes::at_path`
reopens the archive per fetch for this reason.

For an exact copy rather than a bounded-stale one, `Archive::vacuum_into` reads
through the sidecar without pausing the writer.

## What a row costs to write

This section measures version 5. On version 6 a row is written once in a
commit record and once in its segment. Each commit is followed by a data
sync and, unless an index follows it, a 64-byte sync marker written without
a sync (FORMAT-v6.md §2.4). A
full sync runs at most once per `DURABLE_INTERVAL` (10 s), when a record was
appended since the last one; an idle writer checks for a due one every
`CHECKPOINT_INTERVAL`, so the worst case is about 20 s at the default
(FORMAT-v6.md §7). Version 6's cost per row has not been measured.

Measured in the page-size sweep, on the mixed workload the container was tuned
for: 26 streams, 1,925 bytes per row, one commit per tick, seals staggered,
each prune in a commit of its own after its seal, averaged over 2,500 ticks.

| page size | sidecar bytes written per tick | per byte of row payload |
|---|---|---|
| 4096 | 156,920 | 3.14x |
| 8192 | 200,142 | 4.00x |
| 16384 | 236,726 | 4.73x |
| 65536 | 410,570 | 8.20x |

At 4096 that is 3.4 MB/s written continuously to persist 50,050 bytes of rows
per tick. Checkpoints then copy each sidecar page into the main file once
more. This is why the page size is 4096 and cannot be revisited: it is the
one cost that runs on every tick, it is the only place the page size shows up
as a cost rather than a preference, and `page_size` is fixed at creation.
Larger pages bought 11% on the average segment insert and 26% on warm reads
once the reversible knobs (`cache_size`, `wal_autocheckpoint`) were raised,
and 73% to 80% of the apparent large-page gain came from those knobs alone.

## Retention

On version 6, eviction is a commit record that removes segments and rows
from the catalog. The records that held them die, and the writer punches
their whole blocks once an index follows them (FORMAT-v6.md §10.2, §10.3):
disk blocks come back, and the file's length keeps growing until a rebase
rewrites it densely (§10.6), which happens at close for a finished archive
with enough holes and at most 256 MiB of live bytes (any size when a rebase
while writing is in progress with at most 256 MiB left to copy), on `ArchiveMut::rebase`, after
`rewrite::compact`, and in the background `Writer` while writing, when the
length passes max(1 GiB, 2 × live bytes), or, where punching is refused,
when the bytes that are not live pass max(64 MiB, live bytes). The rebase
while writing copies in steps of at most 64 MiB between messages, so its
pauses do not grow with the archive, and rests three times each step's
pause after it, so steps take at most about a quarter of the writer's time.
There is no free list or `auto_vacuum`. The rest of this section is version
5.

`evict_before` drops the segments wholly older than a cutoff and the WAL rows
before it that a segment covers, and keeps live rows (FORMAT.md §3.3). A
stream that goes longer without sealing than the retention window (the span
from the cutoff to the stream's newest row) keeps rows older than the cutoff;
sealing each stream at least once per window, in row time, avoids that. Two
details make a rolling buffer of bounded size work:

- **`auto_vacuum = INCREMENTAL`**, set at creation and impossible to enable
  later without a full `VACUUM`. Eviction reuses freed pages, so the file's
  bound is its high-water mark; without incremental vacuum a burst would
  inflate the file permanently. Measured free in steady state (8.230 vs 8.807
  ms per cycle).
- **A capped reclaim** (`RECLAIM_PAGES_PER_PASS`), so pages return to the
  filesystem gradually instead of a full `VACUUM` stalling the source for
  seconds. It fires only when the free list has grown past a fraction of the
  file, that is, only when the working set shrank.

## One writing connection

On version 6 a second writer is refused at open with `Error::InUse`, since
the first holds a `flock` on the archive; nothing stalls. The reasoning
below for routing every mutation through the writer thread still holds.

Every mutation goes through the writer thread's channel, including ones a
caller could in principle perform itself. A second writing connection stalls
on SQLite's write lock for `busy_timeout` before failing, which against a
steady append cadence reads as a hang rather than an error. `ArchiveMut::open`
refuses such a file outright instead; see below.

The channel is bounded at 1. The hand-off blocking while the writer is busy is
the intended backpressure signal: a disk that cannot keep up must slow the
caller's append loop, not grow a buffer. One slot for the whole archive rather
than one per source, because the writer is a single thread against a single
write lock; a deeper queue would only move the wait.

The bound is also the loss bound. At any instant one tick can sit in the
channel while the writer commits another, so an unclean kill loses at most
those two ticks, plus whatever the caller has staged but not handed over.
Nothing committed is lost.

The rule is enforced by the types and by a lock. `Archive` is the read handle
and has no mutators. `ArchiveMut` is the write handle: `ArchiveMut::create`
for a new archive, `ArchiveMut::open` for an existing one, and the connection
a `Writer` thread opens. Every `ArchiveMut` holds an exclusive advisory lock
(`flock` on unix, `LockFileEx` on Windows) on `<path>-lock` for its life, and
a second one on the same archive, in the same process or another, is refused
as `Error::InUse`. The operating system releases the lock when its process
ends, so a killed writer leaves nothing to clear; a child process forked while
the lock is held shares it until the child execs or exits. The lock is on a
separate file rather than the archive because SQLite locks the archive with
POSIX locks: on macOS `flock` conflicts with them, and on unix closing a
descriptor on the archive releases every POSIX lock the process holds on it.
`ArchiveMut::open` also takes SQLite's exclusive locking mode, so it is
refused while a reader holds the file and holds the file against readers. The
writer thread caches each stream's next `seq`, its sealed watermark and its
newest row in memory and seeds them once at startup. It re-reads a source's
watermarks and newest rows after each successful retention pass it runs, since
eviction can remove a stream's last segment, and its newest rows after a
discard of live rows. A newest row it re-reads includes the bound the delete
recorded (FORMAT.md §3.7), so it never moves backwards. A second connection that could evict a stream's
segments, insert one, or insert WAL rows behind the writer's back would make
that cache disagree with the file, and the next seal would collide, the next
append would be dropped as out of order, or a tick would collide and be lost.
No dendro handle can be that connection: a second `Writer` or an `ArchiveMut`
is refused by the lock. The streaming writer opens its own connection without
SQLite's exclusive mode, because its readers must coexist with it. A raw
SQLite connection, or a process that ignores `-lock`, can still write behind
the writer's back; dendro cannot prevent that and does not claim to.

## Segment encoding choices

**LZ4_RAW, not zstd.** Segment columns are already RLE- and bit-packed by the
Parquet encoders, so an entropy coder has little left to find; LZ4 is where the
ratio curve flattens. zstd is rejected on *memory*, not ratio or CPU: its
compression contexts are per column writer, and a wide stream instantiates
thousands of those at once.

**Dictionary encoding off.** `ArrowWriter` instantiates a column writer per
column of a row group simultaneously, each with its own dictionary buffer and
interner. For the numeric columns this format is built for it gains nothing: a
monotonic counter makes every value distinct, so the dictionary grows as large
as the column it encodes, while dictionary state, not row data, sets peak RSS
during a seal. Callers putting string data in segments must know that is the
trade being made for them.

Neither choice affects read speed. Query time tracks segment *count*, which is
`SealPolicy`'s business.

## Schema versions

| version | written by | notes |
|---|---|---|
| 6 | dendro | Current. One append-only file of checksummed records; the version is in the header record (FORMAT-v6.md §2.3). |
| 5 | dendro | SQLite. Archive documents and the `segment_indexes` table. Copied forward to version 6 on open (FORMAT-v6.md §14.3). |
| 4 | dendro | SQLite. Copied forward to version 6 on open, as version 5. |
| 1 to 3 | rezolus `.rez` | Not read. rezolus upgrades a `.rez` recording to a dendro archive. |

A version 4 or 5 archive is stamped in its SQLite header at creation: `application_id` is
`0x6465_6e64` (`dend`) and `user_version` is the schema version, so
`archive::sniff` classifies a file from its first 100 bytes without opening
it, and every open refuses anything else as `Error::NotAnArchive`: a file
that is not SQLite, a SQLite database with another application's id, or one
with SQLite's default id of `0`, which is what a `.rez` recording carries.
The refusal comes before any pragma that writes, and a refused read-write
open does not fold a `-wal` that holds commits into the main file, so both
are left as they were. A refused `Writer::open` can leave a `-shm` sidecar
beside such a `-wal`. SQLite also rolls back a hot rollback journal (a
non-WAL database whose writer was killed) on the first read of any
read-write open. The stamp is the identity. Nothing is
inferred from the catalog, so there is no version table and no fallback.

dendro's numbering starts at 4 because 1 to 3 were rezolus's formats. They
stay rezolus's: it still reads them, and upgrading one is a copy into a new
dendro archive through `ArchiveMut::create` and a transaction, which is the
same operation as any other assembly. Keeping that path out of dendro is
what makes "is this file mine" a header comparison rather than a guess.

Every source carries a `uuid`, minted at insert (on version 6 from the OS
random source, FORMAT-v6.md §2.1; on version 5 from SQLite's
`randomblob`) and carried
verbatim by every copy. Labels are a source's *name*; the uuid is its
identity, and an archive holds at most one source per uuid: a copy of a
source the destination holds is refused, and `rewrite::shared_sources` is how
an assembly finds them first, to leave them out with `CopySpec::keep_sources`. `NULL` in archives
from before the column means unknown, never the same.

