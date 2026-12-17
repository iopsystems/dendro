---
status: open
opened: 2026-12-15
updated: 2026-12-16
---

# Shipping a linear v6 recording to S3 while it records

A recording made on a host that dies is lost with the host's disk. The
owner wants linear recordings in S3 as they are written. Losing a few
seconds of data when a host dies is acceptable. A hindsight ring stays
local; when it is captured, it is written to a finished linear file, and
that file is uploaded.

Nothing has to read a recording from S3 while it is still being written.
Readers see only finished objects, and dendro's readers work on a
downloaded copy. The owner expects to want live remote reads later, so the
object layout must not rule them out. The last section says what such a
reader would need.

This entry proposes the uploader. It costs the uploader against the loss
bound, looks at S3 Express One Zone appends, and reports a local probe,
[`tests/ship_chunks.rs`](../../tests/ship_chunks.rs). The probe found one
mechanism that breaks the plan as proposed: the writer can punch records
before the uploader has shipped them. The design needs one writer change
(not a format change) to prevent that: a punch floor, W1 below. Nothing in the writer or the format
changes in this entry.

## The design

**The writer keeps its local v6 file exactly as now.** The uploader reads
the file, not the writer's state, so it could run as a thread beside the
writer or as a separate process.

**Every N seconds (5 s, for example) the uploader ships the synced bytes it
has not shipped yet.** It keeps `shipped`, the length of the file's prefix
that is already in the bucket. On each pass it reads the file from
`shipped` to its current length. It walks the records forward from
`shipped` and frames each one (FORMAT-v6 §2.2). It stops at the first
record that does not frame or whose `number` is not one more than the
record before it. It ships a range `[shipped, end)` as one immutable
object, where `end` is the end of the last record it knows is synced:

- a record followed by a nonzero `sync` word is synced. The writer writes
  nothing after a record until that record's sync has returned (§2.4,
  "Synced records"). For the last record in the range, the uploader makes
  §2.4's test after framing it: it reads the 4 bytes after the record
  again, and then reads the record at the same offset again and checks
  that it is still the one framed, by `record_len` and `meta_crc`. The
  second half matters. Suppose the uploader frames a long commit C whose
  sync then fails. The writer truncates C and writes a shorter C′ at the
  same offset; C′ syncs, and later records reach C's old end. The word
  after C is now nonzero, and without the second check the uploader would
  ship C's stale bytes, a commit the writer reported as failed. The probe
  makes both checks, and `a_replaced_last_record_is_not_shipped` stages
  this case by hand;
- a trailing sync marker (a `Commit` with no operations, 64 bytes) is also
  shipped. The writer writes it only after its commit's sync returns. It
  changes no state, and if its write fails the writer writes it again with
  the same bytes;
- any other last record is held back until something follows it. A commit
  whose sync has not returned can still fail, and the writer then
  truncates the commit and writes different bytes at that offset.

Every shipped range therefore starts and ends on a record boundary. Each
record in the range is whole and synced, and was never rewritten. The
concatenation of the objects, at any boundary, is the local file as it
stood just after the last shipped record's sync. It has no punches and no
zeros after the log, and that is a valid v6 file: punching is optional
(§10.3), and a file with every dead record still in place is the file a
writer that could not punch would have left.

**The first object must include an `Index`.** A file is created with its
header and an `Index` (§9). Until the first commit, the `Index` is the last
record, followed only by zeros, so the rule above holds it back. A first
object holding only the header gives a copy that open refuses:
`Corrupt: no record after the header leads back to an index`. The probe hit
this on its first run. The uploader therefore ships nothing until the
range it would ship holds an `Index`.

**Object names.** The probe uses this scheme:

```
<lineage_uuid>/files/<generation, 20 digits>-<file_uuid>/<from, 20 digits>-<to, 20 digits>
<lineage_uuid>/recording.dendro
```

- `lineage_uuid` is kept by a rebase (§2.3). It groups every physical file
  of one recording. `file_uuid` is new at every rebase, so a rebase starts
  a new prefix instead of a new offset sequence inside the old one.
  `generation` goes up by one at each rebase. Zero-padded, it sorts the
  newest file last in a LIST.
- `from` and `to` are file offsets. Zero-padded, their byte order is offset
  order. With both in the key, a reader learns every object's range from a
  LIST alone.
- `recording.dendro` is the finished file.

No public call returns `generation`. The probe reads it from the header
bytes (`generation` in `tests/ship_chunks.rs`). An `Archive::generation()`
accessor would replace that.

**At close, the finished recording goes up as one object, and then the
chunks are deleted.** The close may rebase (§10.6, "At close"), which makes
a new file with a new `file_uuid` and `generation`. So the uploader reads
the finished file from the path, not from the descriptor it shipped chunks
from. It uploads `recording.dendro`, with a multipart upload when it is
large, and deletes the chunk prefixes only after the upload completes. If
the host dies before that, the chunks are the recording: a reader
downloads and concatenates them.

**The finished file is not always dense.** The close rebases only while
live bytes are at most 256 MiB (`REBASE_AT_CLOSE_MAX_LIVE`,
`src/archive/store/space.rs`). [The container
entry](2026-11-18-single-file-log-container.md) ("S1 on I2") measured
about 41 MB of live bytes an hour on its I2 run, which passes 256 MiB after
about 6.5 hours, and an apparent size of about 12 times live after 4
hours. Past that limit the finished file keeps its holes, and a plain
read returns them as zeros (§10.5). By that entry's linear extrapolation,
not a measurement, a 24-hour recording finishes at about 12 GB apparent
for about 1 GB live, so uploading the file as read would send and store
about 12 GB. **Recommended: upload a dense copy.** `snapshot_into` (§11.2)
writes the content as its log alone, with no holes and no zeros after it,
beside the writer or after it closes. The copy has a new `file_uuid` and
`lineage_uuid` (§2.3), so the object's key keeps the recording's lineage
and the object's own header names the copy's. The cost is one more local
write of the live bytes before the upload. A sparse-aware upload (reading
only the data extents, with `SEEK_DATA`) would save reading the holes
from disk, but S3 has no sparse objects: the zeros still have to be sent,
or built server-side with `UploadPartCopy` from a zero-filled object, and
they are stored and downloaded either way. It saves less than the dense
copy and is not recommended.

**Rebase while writing.** §10.6 rebases a file while writing when its
apparent size exceeds max(1 GiB, 16 × live bytes), or, where punching is
unavailable, when the bytes that are not live exceed max(64 MiB, live
bytes). Both triggers apply only while live bytes are at most 256 MiB.
A linear recording's apparent size does not stay near its live size: the
container entry measured about 12 times live after 4 hours on I2. But
that is under 16 times, and on I2 the first trigger never held, and at
I2's rate live bytes pass 256 MiB, where the trigger stops applying,
after about 6.5 hours (both from that entry; the second by linear
extrapolation). So the first trigger is not expected to fire, though a
recording with a different ratio of dead to live bytes could reach it.
The second can fire on a filesystem that
refuses punches, early in a recording, because dead tick rows grow faster
than the segments that replace them. When the path names a new
`file_uuid`, the uploader starts a new prefix at offset 0 for the new
file, which costs one upload of at most 256 MiB of live bytes. It deletes
the old prefix once the new prefix has caught up.

**Restarting the uploader.** The uploader keeps no state of its own; it
recovers it from the bucket. It LISTs `<lineage>/files/`, takes the
newest prefix (and checks that the prefix's `file_uuid` is the one in the
local file's header), and recovers:

- `shipped`: the last key's `to`;
- `last_number`: the `number` of the last record shipped. Every object
  ends on a record boundary and holds whole records, so the last 16 bytes
  of the last object are that record's tail; its `record_len` gives the
  head's offset in the same object, and the head gives `number`. Two
  ranged GETs;
- `index_shipped`: true if any object exists, since the first object
  always holds an `Index` (above).

It then checks that the local file continues the shipped prefix. It
cannot simply compare the last record's tail with the local file at
`shipped - 16`: under the punch floor (W1 below) the writer may have
punched the record just below `shipped` after the uploader died, and if that record
ends on a block boundary its tail is zeros locally, so the comparison
fails although nothing is wrong. Instead the uploader frames the record
at `shipped` in the local file and requires its `number` to be
`last_number + 1`. A writer that reopens the file after a kill truncates
only after the end of its log (§2.4), and every shipped record other than
a trailing sync marker was whole and synced, so the shipped prefix stays a
prefix of the file and the next record follows it. A trailing marker is
shipped before its own sync (above), so after a power loss the bucket can
hold a marker the local file lost. The check still holds: the writer
writes the same marker again (`write_marker` in
`src/archive/v6/writer.rs` takes the same next number and newest index),
and §2.4's lost-marker case numbers the next record on. Where the local bytes below `shipped` are not zeros,
the uploader may also compare the tail, as §12.1's 12-byte tail check
plus the `end_sync` word. A mismatch, or a record at `shipped` that does
not frame while nonzero bytes follow (a stall), stops the uploader.

**Ring capture.** Hindsight writes its buffer to a finished file with
`snapshot_into` (§11.2). That file has a new lineage, and it uploads as one
`recording.dendro` with no chunks. Whether rezolus can dump the ring on
demand without stopping it is a rezolus question, and it is not answered
here.

## What the probe found: punches reach unshipped records

The proposal assumed that a linear file's records die only about 300 s
after they are written, so an uploader 5 s behind never meets a punch.
The probe shows that this is not guaranteed. The writer punches a record
once it is dead behind a durable `Index` (§10.2, §10.3). It writes that
`Index` as soon as 4 MiB is punchable (§4.3), and then punches every dead
run of at least one whole block, however recently the records in it were
written. When a punch reaches records the uploader has not read, the
uploader finds zeros where a record should start, or inside it:

- **Shipping the zeros would be wrong.** The newest `Index` in the copy
  still lists those records, or is one of them, and the copy fails to
  open. A plain `cp` of a live file has the same problem (§11.1). The
  uploader cannot skip the zeros either, because the copy would then not
  be the file.
- **The uploader stops instead** (`Shipped::Stalled` in the probe). It
  reports a stall when nothing frames at `shipped` and nonzero bytes lie
  past where that record would end. A record that is still being written
  is followed only by the zeros the writer keeps after its log (§10.1). A
  stall seen once is read again before it is reported, in case the first
  read raced the writer. What was shipped before the stall stays a valid,
  shorter copy.
- **When the race happens.** A tick record dies when the slowest of its
  streams seals past it (§10.2). rezolus's streams seal at staggered
  times, within `max_age` (300 s), so its ticks die about that old, and
  there the race needs an uploader that lags by about that much: an S3
  outage, or a stalled uploader thread. A recording whose streams all seal
  in one batch kills its newest ticks at once. There one 4 MiB batch of
  dead records can be punched within one upload period.

The probe reproduces the race three ways:

1. `an_uploader_behind_a_punch_stalls_instead_of_shipping_zeros`:
   `ArchiveMut` writes eight 256 KiB segments, evicts seven, and
   `reclaim`s. The uploader, which shipped only the create, stalls at
   once.
2. `a_seal_can_punch_ticks_the_uploader_has_not_shipped`: the streaming
   `Writer` writes 6,000 ticks of 1 KiB to one stream with no upload in
   between, seals the stream, and syncs. That is over 4 MiB of dead tick
   records. The uploader ships the records that survive in the partial
   block at the start of the punched run, then stalls. The copy opens and
   verifies, and holds fewer than 6,000 rows.
3. By accident: the kill test's first version wrote 30,000 one-byte rows
   and checked the whole copy after every chunk. The copy after the kill
   held 29,939 of 30,000 rows, and the last pass stopped short of the
   file's end. The mechanism is inferred, not traced: the checks put the
   uploader behind the writer, and the fixture's seal after the last row
   made the records dead and punchable.
   The test now writes 3,000 rows, which stays under the 4 MiB trigger.

**Requirement W1 (writer change, not a format change): a punch floor.
Recommended, and the owner's choice (2026-12-16).** The uploader tells the
writer how far it has shipped, and the writer punches only below that
offset:

- **Punching.** Of each dead run §10.3 would punch, the writer punches only
  the whole blocks that end at or below the floor. Dead records past the
  floor wait for a later punch, after the floor has moved past them. Space
  reclaim then lags the uploader by about one period, or by the length of
  an outage.
- **§4.3's index trigger.** `index_due` (`src/archive/v6/writer.rs`)
  appends an `Index` once `punchable()` reaches 4 MiB, and `punchable()`
  is `gone.whole()` (`src/archive/v6/space.rs`), which drops only when a
  punch happens (`punched`). With a floor and 4 MiB or more of dead whole
  blocks above it, nothing punches them, so the trigger stays true and the
  writer would append a full-catalog `Index` after every commit until the
  uploader catches up: during an S3 outage, for the whole outage. So only
  whole blocks below the floor count toward §4.3's `punchable_bytes`
  trigger. Bytes above it are dead but not yet punchable.
- **The post-retention trigger.** `reclaim_if_fragmented`
  (`src/writer.rs`) runs after every retention pass and asks for an `Index`
  once `punchable_bytes` reaches `PUNCH_RUN` (1 MiB). With a floor and
  1 MiB of dead blocks above it, each retention pass during an outage
  would append an `Index` that punches nothing. This is per pass, not per
  commit, and matters only where retention runs on a shipped recording,
  but the same rule applies: only whole blocks below the floor count. The
  simplest form keeps one count for both triggers. Whether §10.7's
  reported `punchable_bytes` also excludes the blocks above the floor, or
  the triggers get a count of their own, is left to the implementation.
- **Not a refusal.** A held-back punch must not count as a refused punch.
  A refused punch sets `can_punch` false and counts `punches_refused`,
  which turns off §4.3's trigger and turns on §10.6's "punching is
  unavailable" rebase while writing (§10.3). That rebase would start a new
  file and re-upload it. The writer already holds punches back without
  counting them: `punch_held` (`src/archive/v6/writer.rs`, the field and
  the early return at the top of `punch`) skips punching while an `Index`
  has been appended and the file's length has not moved, and counts
  nothing. The floor is a second reason of the same kind.
- **The floor's start.** A writer that opens a file to be shipped starts
  with its floor at 0, so it punches nothing until the uploader reports.
  A writer with no uploader has no floor.

With W1 in place, the uploader's stall stays as its defence against damage
and against a writer without the floor.

**Prior art.** Litestream copies SQLite's WAL to a replica, such as S3,
and solves the same problem. It holds a long-running read transaction so
that no other process can checkpoint and restart the WAL over pages it
has not copied, and it runs the checkpoints itself once it has copied
them (litestream.io, "How it works"). The punch floor is the same idea,
with the uploader's shipped offset in place of the read transaction.

**Rejected: no punching while shipping.** The writer would punch nothing
until close. This is simpler: no floor to pass, and §4.3's punchable
trigger simply never fires. But the local file's allocated size then
equals its apparent size, which reached about 12 times live after 4
hours on the container entry's I2 run, where punching freed the dead
blocks as it went. On I2 that is about 2 GB on disk for about 165 MB of
data at 4 hours (by extrapolation, about 12 GB at 24 hours), held until
the close, which rebases only while live bytes are at most 256 MiB.

**Requirement W2 (reader-side API, not a format change): dendro should
expose the uploader's file-reading half.** The probe frames records itself
and checks `meta_crc`, but not the blob CRCs, because it cannot decode the
meta's blob table without dendro's internals. A punch that zeroes only
whole blocks inside a large record's body leaves the head, the tail and
the meta intact, so framing alone passes it, and only the blob CRCs catch
it. An API that returns the next shippable range, having checked the
framing, `meta_crc`, every blob CRC, consecutive numbers, the synced test
(the word after the last record, then that record re-read and matched by
`record_len` and `meta_crc`, §2.4) and the first-`Index` rule, keeps the
record layout inside dendro. The S3 half (PUT, retry, LIST, delete)
belongs in rezolus.

## Cost against the loss bound

**The loss bound.** When the host dies, the bytes lost are those written
after the last shipped object. That covers up to N seconds since the last
pass, the time the last PUT takes, and at most one record held back by the
synced rule. A file writer writes a marker after each commit's sync, and
the marker ships, so the record held back is a commit only in the moment
between its write and its marker. Otherwise it is a record that no commit
follows yet, such as an `Index`. A stall (above) removes the bound until
the close upload, which is why W1 is a requirement and not an
optimisation. Data written before the stall is still shipped.

**Requests.** One PUT per pass when anything is new: 86,400 / N a day per
recording, or 17,280 a day at N = 5 s. A retried PUT, after a lost
response, writes the same bytes to the same key, so retries are safe.
LIST runs only when the uploader restarts. DELETEs at close are free.

| item | value | source |
|---|---|---|
| S3 Standard PUT, COPY, POST, LIST, US East (N. Virginia) | **unchecked**: $0.005 per 1,000 as remembered, so 17,280 PUTs a day cost about $0.086 a day, about $2.6 a month per recording | the price tables on [S3 pricing](https://aws.amazon.com/s3/pricing/) did not load when fetched |
| LIST pricing | "LIST requests for any storage class are charged at the same rate as S3 Standard PUT, COPY, and POST requests" | [S3 pricing](https://aws.amazon.com/s3/pricing/) |
| GET, S3 Standard, US East (N. Virginia) | "$0.0004 per 1,000 requests" (stated in the S3 Object Lambda example) | [S3 pricing](https://aws.amazon.com/s3/pricing/) |
| DELETE | "DELETE and CANCEL requests are free" | [S3 pricing](https://aws.amazon.com/s3/pricing/) |
| S3 Standard storage per GB-month | **unchecked** | price table did not load |
| Minimum billable size or duration, S3 Standard | none stated; the page states minimums (128 KB, 30 days and more) only for other classes, so small chunks are not rounded up, as far as that page shows | [S3 pricing](https://aws.amazon.com/s3/pricing/) |
| Multipart upload | parts of 5 MiB to 5 GiB, "no minimum size limit on the last part", at most 10,000 parts, objects up to 48.8 TiB | [S3 quick facts](https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html) |
| Consistency | "Any read (GET or LIST request) that is initiated following the receipt of a successful PUT response will return the data written by the PUT request" | [S3 consistency model](https://docs.aws.amazon.com/AmazonS3/latest/userguide/Welcome.html#ConsistencyModel) |
| DeleteObjects keys per request | **unchecked** (1,000 as remembered) | not on the pages fetched |

**Bytes.** The chunks hold every byte appended, dead tick rows and markers
included: the file's apparent size less the zeros after the log. That is
about 12 times live after 4 hours on the container entry's I2 run, about
2 GB of chunks for about 165 MB of data, and by that entry's linear
extrapolation about 12 GB for about 1 GB at 24 hours. The chunks are
stored until the close upload replaces them, so a recording pays for
about 12 times its live bytes in storage for its own length (S3 Standard
storage price unchecked, below). The close upload should be a dense copy
(above), or it stores the same 12 times again for as long as it is kept.
§2.4 measured a `Writer`'s file growth per tick before
markers: 127 bytes for one 8-byte row, up to 16,449 bytes for 100 streams
of 128-byte rows. The marker adds 64 bytes. At one tick a second, which is
an assumption about rezolus's rate and not a measurement, a 5 s object is
about 1 KiB to 80 KiB. For the requests, the count, not the bytes, sets
the cost.

**The trade.** Halving N halves the loss window and doubles the PUTs. A
loss bound of "seconds", which is the owner's, fits N from 1 s to 10 s:
86,400 to 8,640 PUTs a day. The close upload adds about
ceil(size / part size) + 2 requests, once per recording, where size is
the dense copy's, about live, not the apparent size.

## S3 Express One Zone appends

S3 Express One Zone can append to an object. AWS's page
([appending to objects](https://docs.aws.amazon.com/AmazonS3/latest/userguide/directory-buckets-objects-append.html))
says:

- an append is a `PutObject` with `x-amz-write-offset-bytes` set to the
  object's current size, and "Each successful append operation is billed
  as a `PutObject` request";
- there is no minimum append size, and the maximum in one request is 5 GB;
- "each object can have up to 10,000 parts. This means you can append data
  to an object up to 10,000 times", and "You can use the `CopyObject` API
  to reset the count";
- appends are "only supported for objects in directory buckets that are
  stored in the S3 Express One Zone storage class";
- the page does not say directly that appended data is readable at once.
  It recommends appending "if you need to read the object while you are
  writing to the object". **Unchecked.**

The S3 Express One Zone page
([overview](https://docs.aws.amazon.com/AmazonS3/latest/userguide/s3-express-one-zone.html))
says it is "designed for 99.95 percent availability within a single
Availability Zone", and that data "doesn't store data redundantly across
Availability Zones". It states no durability figure. Its storage and
request prices did not load. **Unchecked.**

**How it fits.** Appending the same ranges the chunk design ships would
keep one object per physical file, and that object would always be the
valid copy. A live reader would read one object with ranged GETs and need
no LIST at all. Appending does not save requests: each append is billed
as a PUT. Against it:

- 10,000 appends at N = 5 s last 13.9 hours. A longer recording needs a
  `CopyObject` to reset the count (its price is unchecked), or a new
  object per 10,000 appends, which brings back the chunk layout;
- the bucket is in one Availability Zone, which weakens the reason for
  shipping off the host;
- finished recordings would move to a Standard bucket anyway.

**Not chosen now.** The chunk layout works in a Standard bucket and does
not limit a recording's length. It leaves Express as an option for a live
reader that wants one object per file and recordings shorter than 10,000
periods.

## What a later live remote reader needs from the layout

Nothing builds this now. These are the properties the layout above keeps
so that a ranged-read, object-store reader (the async VFS that
[the TSDB entry](2026-09-12-what-a-tsdb-has-that-we-do-not.md) names as
the wall for reading from object storage) can find and read a recording
in progress:

1. **Find it.** LIST `<lineage>/`. If `recording.dendro` exists, the
   recording is finished: read that. Otherwise take the prefix under
   `files/` with the largest `generation`. Strong read-after-write for
   LIST (table above) means a reader that sees no chunks after the close
   also sees `recording.dendro`, because the uploader deletes the chunks
   only after the final object's upload completes. A reader that gets a
   404 on a chunk it listed LISTs again.
2. **Map offsets to objects.** `from` and `to` in each key give a sorted
   table from file offsets to `(key, offset in object)`. Every `ref` and
   `index_offset` in the format is a file offset (§2.1), so the table is
   the only translation the reader needs. Keys sort by offset, and the
   reader checks that each `from` equals the previous `to`.
3. **Open without §4.2's search.** Every object ends on a record boundary,
   and the bucket holds no zeros after the log and no torn record. The
   last 16 bytes of the last object are the newest record's tail. Its head
   gives `index_offset`, and the `Index` there gives the catalog. An open
   is a LIST, a ranged GET of the tail, one of the head and one of the
   `Index`, then the records after the `Index` and the metas of the
   `LiveRecords` entries. §4.3 bounds the records after the `Index`: a
   writer appends an `Index` once those records total max(16 MiB, 4 × the
   last index's size), or number 4,096. Sync markers count toward the
   bytes and not toward the 4,096 records (FORMAT-v6 §2.4, after "Synced
   records"). The
   backward search over zeros and the restart rules for a punch during an
   open (§4.2 steps 2 and 6) never run.
4. **Everything in the bucket is synced.** The uploader ships only synced
   records, so the reader needs no synced-commit test (§2.4). Objects are
   immutable and never punched, so §12.1's refresh hazards (a rewritten
   last record, records punched after the view) do not arise. A refresh
   is a LIST with `start-after` set to the last key read, followed by
   reading the new records forward.
5. **Rollups stay possible.** Small objects make LISTs long: 17,280 keys
   a day at N = 5 s. A later uploader could upload one object covering
   `[from, to)` of many chunks and delete them. Because both offsets are in
   the key, a reader that meets overlapping keys can choose a
   non-overlapping cover. S3's server-side multipart copy cannot build
   such an object from small chunks, since every part but the last must be
   at least 5 MiB (quick facts above), so a rollup means downloading the
   chunks and uploading them again.
6. **dendro's side.** The readers go through a `ReadAt`-shaped interface
   (`src/archive/store/verify.rs` takes `R: ReadAt`). A remote reader needs
   that interface to be async, or a blocking adapter over ranged GETs, and
   it needs an open path that trusts the bucket's properties (3, 4) and
   skips the zero scan. Neither changes the format.

## The probe

`tests/ship_chunks.rs`, behind `test-support` (for `Writer::single` and the
`append-until-killed` fixture binary). A directory stands in for the
bucket. A PUT writes under a temporary name and renames, and a LIST reads
the directory sorted. There is no network.

```
cargo test --features test-support --test ship_chunks
```

- `every_chunk_boundary_of_a_live_recording_opens_and_verifies`: the
  streaming `Writer` writes 400 ticks of three 96-byte streams and seals
  each stream every 40 ticks, staggered. Every seventh tick it syncs, and
  the uploader ships. After each object, the concatenation is written to a
  file. It must open with `Archive::open`, give a sound report from
  `verify` at `Depth::Quick` and `Depth::Full`, open with `open_bytes`,
  verify sound at `Depth::Full`, and give `ts` rows in every stream: the
  sealed row count (`total_rows`) plus the live rows, whose timestamps
  must run on from the sealed count to `ts`. It does not read the sealed
  segments' contents. At every boundary, then, the copy counts every
  acknowledged row. At close, the finished file is uploaded as read (a
  small recording, rebased at close or not; not a dense copy) as
  `recording.dendro`, the chunks are deleted, and the object is checked
  the same way.
- `every_chunk_boundary_opens_across_a_kill`: the `append-until-killed`
  fixture writes 3,000 rows in its own process while the uploader ships
  in a loop, checking each boundary as above and that the row count never
  goes down. The fixture is SIGKILLed after its final sync. The uploader
  then ships the rest, in as many passes as it takes, and the copy is
  checked once, after the last of them: the chunks shipped after the kill
  are checked only as a whole, not at each of their boundaries. The copy
  holds all 3,000 rows, and the last pass ships nothing and does not
  stall. If the fixture exits or hangs before it reports ready, the test
  fails with a message (a 120 s deadline) rather than spinning.
- `an_uploader_behind_a_punch_stalls_instead_of_shipping_zeros` and
  `a_seal_can_punch_ticks_the_uploader_has_not_shipped`: the race above.
  Both need a filesystem that allows punching. Where a punch is refused
  they print why and return without checking anything.
- `a_replaced_last_record_is_not_shipped`: §2.4's re-check. The test
  takes a real long commit and its marker from a recording, stages a file
  ending in the long commit, and, through a hook between framing and the
  re-check, rewrites it with the marker at the commit's offset and
  nonzero bytes past the commit's old end. The uploader ships nothing.
  With the re-check removed, it ships the stale commit. The writer's sync
  never fails in this test; the file is staged by hand.

The probe shows correctness only, on one local filesystem, with no timings.
It does not show:

- a power loss: only a SIGKILL;
- blob CRC checks (W2);
- a rebase while writing, or a close that rebased. The first test's close
  is not checked for having rebased;
- a real object store: PUT failures, retries, partial LIST pages;
- an uploader restart, or a writer reopening a shipped file;
- the punch floor (W1), which does not exist yet;
- a dense close upload, or a recording large enough to keep holes at
  close.

## Left to do

- W1 (the punch floor, with its §4.3 trigger change) and W2 above, then
  an uploader in rezolus over W2, uploading a dense copy at close.
- An `Archive::generation()` accessor.
- Check the unchecked prices against AWS's pricing page, including S3
  Express One Zone's storage and request prices.
- Whether rezolus can dump a hindsight ring on demand without stopping it.
