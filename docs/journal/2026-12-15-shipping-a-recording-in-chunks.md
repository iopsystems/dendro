---
status: open
opened: 2026-12-15
updated: 2026-12-15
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
(not a format change) to prevent that. Nothing in the writer or the format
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
  "Synced records"). For the last record in the range, the uploader reads
  the 4 bytes after it again, after framing it, as §2.4 requires of a
  reader;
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

**At close, the finished file goes up as one object, and then the chunks
are deleted.** The close may rebase (§10.6, "At close"), which makes a new
file with a new `file_uuid` and `generation`. So the uploader reads the
finished file from the path, not from the descriptor it shipped chunks
from. It uploads the file as `recording.dendro`, with a multipart upload
when the file is large, and deletes the chunk prefixes only after the
upload completes. If the host dies before that, the chunks are the
recording: a reader downloads and concatenates them.

**Rebase while writing.** §10.6 rebases a file while writing when its
apparent size exceeds max(1 GiB, 16 × live bytes), or, where punching is
unavailable, when the bytes that are not live exceed max(64 MiB, live
bytes). Both triggers apply only while live bytes are at most 256 MiB. A
linear recording's apparent size stays near its live size, so the first
trigger is not expected to fire. The second can fire on a filesystem that
refuses punches, early in a recording, because dead tick rows grow faster
than the segments that replace them. When the path names a new
`file_uuid`, the uploader starts a new prefix at offset 0 for the new
file, which costs one upload of at most 256 MiB of live bytes. It deletes
the old prefix once the new prefix has caught up.

**Restarting the uploader.** The uploader LISTs
`<lineage>/files/`, takes the newest prefix, and sets `shipped` to the
last key's `to`. Before shipping past it, it compares the last 16 bytes of
the last object (the last record's tail) with the local file at
`shipped - 16`. That is the 12-byte tail check of §12.1, with the
`end_sync` word added. A writer that reopens the file after a kill
truncates only after the end of its log (§2.4), and every shipped record
was whole and synced, so the shipped prefix stays a prefix of the file.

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

**Requirement W1 (writer change, not a format change): the writer must not
punch bytes the uploader has not shipped.** There are two ways to meet it:

- **A punch floor.** The uploader tells the writer how far it has shipped,
  and the writer punches only dead runs that end at or below that offset.
  Dead records past the floor wait for a later punch. This keeps space
  reclaim, which lags the uploader by one period. **Recommended.**
- **No punching while shipping.** The local file then keeps every dead tick
  row until the close, which rebases it when at least 25% is punched
  (§10.6). This is simpler, but the local file grows by the dead tick rows.

Either way, holding a punch back must not count as a refused punch. A
refused punch turns on §10.6's "punching is unavailable" rebase while
writing (§10.3), which would start a new file and re-upload it. With W1 in
place, the stall stays as the uploader's defence against damage and
against a writer without the floor.

**Requirement W2 (reader-side API, not a format change): dendro should
expose the uploader's file-reading half.** The probe frames records itself
and checks `meta_crc`, but not the blob CRCs, because it cannot decode the
meta's blob table without dendro's internals. A punch that zeroes only
whole blocks inside a large record's body leaves the head, the tail and
the meta intact, so framing alone passes it, and only the blob CRCs catch
it. An API that returns the next shippable range, having checked the
framing, `meta_crc`, every blob CRC, consecutive numbers, the synced test
and the first-`Index` rule, keeps the record layout inside dendro. The S3
half (PUT, retry, LIST, delete) belongs in rezolus.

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
included, so the S3 copy is larger than the finished file until the close
upload replaces it. §2.4 measured a `Writer`'s file growth per tick before
markers: 127 bytes for one 8-byte row, up to 16,449 bytes for 100 streams
of 128-byte rows. The marker adds 64 bytes. At one tick a second, which is
an assumption about rezolus's rate and not a measurement, a 5 s object is
about 1 KiB to 80 KiB. The request count, not the bytes, sets the cost of
the chunks.

**The trade.** Halving N halves the loss window and doubles the PUTs. A
loss bound of "seconds", which is the owner's, fits N from 1 s to 10 s:
86,400 to 8,640 PUTs a day. The close upload adds about
ceil(size / part size) + 2 requests, once per recording.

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
   `Index`, then the records after the `Index` (at most 16 MiB or 4,096
   records by §4.3) and the metas of the `LiveRecords` entries. The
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
  verify sound at `Depth::Full`, and hold rows `1..=ts` in every stream:
  every acknowledged row, at every boundary. At close, the finished file
  is uploaded as `recording.dendro`, the chunks are deleted, and the
  object is checked the same way.
- `every_chunk_boundary_opens_across_a_kill`: the `append-until-killed`
  fixture writes 3,000 rows in its own process while the uploader ships
  in a loop, checking each boundary as above and that the row count never
  goes down. The fixture is SIGKILLed after its final sync. The uploader
  then ships the rest. The copy holds all 3,000 rows, and the last pass
  ships nothing and does not stall.
- `an_uploader_behind_a_punch_stalls_instead_of_shipping_zeros` and
  `a_seal_can_punch_ticks_the_uploader_has_not_shipped`: the race above.

The probe shows correctness only, on one local filesystem, with no timings.
It does not show:

- a power loss: only a SIGKILL;
- blob CRC checks (W2);
- a rebase while writing, or a close that rebased. The first test's close
  is not checked for having rebased;
- a real object store: PUT failures, retries, partial LIST pages;
- an uploader restart, or a writer reopening a shipped file.

## Left to do

- W1 and W2 above, then an uploader in rezolus over W2.
- An `Archive::generation()` accessor.
- Check the unchecked prices against AWS's pricing page, including S3
  Express One Zone's storage and request prices.
- Whether rezolus can dump a hindsight ring on demand without stopping it.
