# v6 as fixed regions inside one file (draft)

Status: a draft for the owner, not adopted and not implemented. It states
the sections of [FORMAT-v6.md](FORMAT-v6.md) that change when every v6 file
is divided into fixed regions, and points to FORMAT-v6 for the rest. On
adoption its text replaces the sections named in §R1, and this file is
removed. The measurements and the reasoning are in [the regions journal
entry](journal/2026-12-17-regions-in-one-file.md), whose "Owner's choices"
table this draft follows; a block marked **Choice N** names the choice of
that table it depends on, with the recommendation taken here. A second
review changed it; the entry's "Changes since round 1" lists each change
by section.

Section numbers `§R` are this file's. "§N" alone is FORMAT-v6's.

This draft borrows from a ring-mode draft of 2026-12-11 (not merged): the
region header in a block of its own, the seeded record check, `prev_seq`
and `prev_end`, the open's search of a change in progress, and the
refresh's check of the writer's next region. It differs from that draft
in that retention is by catalog operations as today (`evict_before`), not
by reuse of the oldest slot; free regions are punched; mostly dead regions
are cleaned; and there is no byte cap, so no seal is ever forced by one.

## R1. What changes

| FORMAT-v6 | under regions |
|---|---|
| §1, §3, §5, §6 | unchanged, except that every record offset becomes `(seq, offset)` (§R3) and the operations of §R7.8 are added |
| §2.1 `ref` | gains the region's `seq` (§R3) |
| §2.2 framing | unchanged except the seed of `meta_crc` (§R2.3) |
| §2.3 kinds, `Header` | kinds 6 `Region` and 7 `Blobs` added; `Header` gains `region_bytes`; `Superseded` (5) is no longer written; `rebased_from` and `generation` stay in the layout, always absent and 0 |
| §2.4 | replaced by §R2.4 to §R2.6 |
| §4.1 | `Regions` section added, `Archive.index_offset` becomes `(seq, offset)` (§R3) |
| §4.2 open | replaced by §R5 |
| §4.3 cadence | replaced by §R4 |
| §4.4 `Closed` | unchanged |
| §7 durability | per-commit sync unchanged; "A failed sync" inside a handle replaced by §R6.4 |
| §8.1 writer lock | unchanged except that open never truncates (§R6.4) |
| §9 create | §R6.1 |
| §10 space | replaced by §R7 |
| §11 copies | §R9 |
| §12.1 views, §12.3 `Evicted` | replaced by §R8 |
| §12.4 `open_bytes`, §12.5 `verify` | §R9 |
| §13 replication | unchanged; it reads through §R8's synced view |
| §14.6 | amended (§R11) |

## R2. Layout

```
file    := magic header-record zeros-to-4096 region*
region  := region-header zeros-to-4096 contents
head    := Index record* (bytes of an earlier use, or zeros, after the log)
cold    := Blobs* (bytes of an earlier use, or zeros, after them)
```

Region `p` occupies file bytes `[4096 + p × S, 4096 + (p + 1) × S)`,
where `S` is `region_bytes`. The file's length is always a whole number of
regions plus 4096, except while a region is being added (§R7.3), and it
never shrinks.

### R2.1 The header

The `Header` record (§2.3) is unchanged except:

- bit 0 of the meta's `reserved` field (file bytes 50 and 51, §14.6) is
  set: "regions". Every file this draft describes sets it.
- one field is added after `created_by`: `u64 region_bytes`, a multiple
  of 1 MiB from 4 MiB to 1 GiB.

The header and the zeros after it fill the first 4,096 bytes. It is
written once, at create.

**Choice 2.** `region_bytes` is chosen per file at create, stored here,
and never changed; the default is 8 MiB. A file's regions are all one
size.

**Records larger than a region.** No record spans two regions. A record
must fit an empty region after its header (and, in a head region, after
its `Index`). So:

- a writer that creates a file for unknown content (`Writer::create`,
  `ArchiveMut::create`) uses the default or the caller's size;
- a writer that knows its content first (`snapshot_into`, `serialize`,
  conversion from v4 or v5, `copy_sources_into` into a new file) chooses
  `region_bytes` as the larger of 16 MiB and the smallest power of two
  that holds four times its largest record (blob or `Index`), up to 1 GiB;
- a commit, document, segment or `Index` that does not fit is refused
  with `Error::RecordTooLarge`, and the handle is unchanged. The `Writer`
  splits a seal batch and a too-large segment (§R6.2). An `AddSource`
  whose metadata would make the `Index` larger than half a region is
  refused the same way. At about 0.72 MB of metadata per source (the
  hindsight recording's) and 5,376 segments, an 8 MiB region holds an
  `Index` for about 5 such sources, and a 16 MiB region about 11; a
  caller with more creates the file with larger regions. The `Index` a
  head region starts with costs a larger share of each region as sources
  are added, and the cleaning target that suits one source is too low for
  several (the journal entry's sweep, files of 2, 4 and 8 sources).

Records spanning regions are left for a later 6.x bit if a caller needs a
blob above 1 GiB less a header.

**Choice 11 (round 3, open): the `Index` limit.** The `Index` grows 72
bytes per live segment, and a head region must hold it. A file that keeps
its segments can therefore no longer be written once its `Index` fills a
region. For one source like the journal entry's recording, that is
about 3.3 days at 8 MiB and 7 days at 16 MiB, and with five sources it
is hours. Past half a region the `Index` is about half of every byte
written. The entry recommends `Index` parts: immutable `Blobs` bodies in
cold regions holding older `Segments` entries and source metadata, named
from a new `Index` section. Until the owner decides, this draft has no
parts, and the limit stands as `RecordTooLarge`.

### R2.2 Regions and the region header

A region starts with a region header: a record framed as §2.2, kind
`Region` (6), `number` 0, `index_offset` 0, no body, unseeded `meta_crc`
(as §2.2 computes it), followed by zeros to the region's first 4,096
bytes. Meta:

```
u64    seq             this use's sequence number, at least 1; one counter for the whole file
u64    nonce           random, chosen afresh at every write of a region header, a retry included
u32    position        p; must equal (offset - 4096) / region_bytes
fileid file_uuid       must equal the header's
u8     role            0 head, 1 cold
-- head regions only --
u64    prev_seq        the seq of the base head region (§R6.3): the last head region whose Index sync returned; 0 for the first
u64    prev_end        offset within the file where the base region's log ends (§R2.4); 0 for the first
u8     prev_abandoned  1 when the writer left the base region after a failed write or sync, or after an unclean end (§R6.4)
u64    first_number    the number of the Index that follows this header
```

A region header that does not check, names another `file_uuid` or
position, or is all zeros makes the region *free*: no reader takes
anything from it. A region's header has a block of its own, so a torn
record write cannot damage it, and the region's records start
block-aligned.

### R2.3 The seeded check

Every record inside a region (kinds 2, 3, 4 and 7) is framed as §2.2,
with one change: `meta_crc` is CRC32C over the 8 bytes of its region's
`seq` and the 8 bytes of its `nonce` (little-endian), then head and meta.
The tail's copy holds the same value. Blob CRCs are not seeded, so a
blob is copied verbatim between files and regions. "Checks under the
region" means checks under this seed.

A record written under an earlier header of the same position does not
check under the current one. Two seeds that differ only in a `seq` below
2^32 differ within 32 consecutive bits, and CRC32C's generator, of degree
32, divides no non-zero polynomial of lower degree, so the two CRCs always
differ; with differing nonces a stale record checks with probability
2^-32 per frame examined, and must also carry the next `number` to be
taken. The nonce covers a `seq` used twice at one position, which a torn
header write on a retry can cause (§R12).

Records `number` across regions: the `Index` that opens a head region is
numbered one more than the last record of the base's log, the one that
ends at `prev_end` (§R6.3). A marker written after that record lies
outside the log, and its number is issued again to the `Index`. `index_offset`
names the newest `Index` in the same region.

### R2.4 A head region's log and its end

A head region's log is its first `Index` and the records after it, read
forward, each checking under the region with consecutive numbers, with
§2.4's lost-marker rule at a 64-byte span that does not check.

- A head region that is not the newest ends at the `prev_end` of the head
  region whose `prev_seq` names it. `prev_end` is the end of the last
  commit (or `Index`) in that region whose sync returned, never of a
  marker (§R6.3), so the record that ends at `prev_end` is a whole record
  that checks. The forward read stops there
  exactly. A record that would cross `prev_end`, a span before it that
  does not check, or a log that ends short of it, is damage (`Corrupt`).
  The lost-marker rule needs a record after the span, so it never applies
  at `prev_end`.
- The newest head region ends at the first span that does not check, or
  at the region's end. Its final record's blobs are checked before the
  record is used, as §2.4 requires of a final record.
- An `Index` after the region's first is part of the log: the forward read
  takes it and goes on (§R4). This differs from §2.4's forward read, which
  starts at the newest index and treats a later one as a second index.

The archive's state is the newest head region's log applied in order. Older
head regions and cold regions are read only through references (§R3).

### R2.5 Synced records

A commit with operations is synced when either:

- the next record after it checks under its region and is numbered one
  more (a marker, or the next commit), read after the commit was framed;
  or
- its region is not the newest head region and the commit ends at or
  before the `prev_end` that the next head region's header names.

§2.4's test (the 4 bytes after the commit are not zero) does not apply:
after a log in a reused region lie bytes of an earlier use, or zeros
where the region was punched, and neither may be read as a marker. The
rest of §2.4's "Synced records" holds inside a head region: the writer
writes a marker after each commit's sync returns, and writes nothing but
the owed marker directly after a commit with operations. The one
exception is a region change. A marker in the region the writer leaves
has had no sync of its own (the next commit's sync would have covered
it), so `prev_end` ends before it, at the end of the commit, and the next
header stands in for the marker (the second test above). The writer does
not write a marker that is still owed when it changes region.

### R2.6 Cold regions and `Blobs`

A cold region holds copies of segment blobs that cleaning moved (§R7.4),
in records of kind `Blobs` (7), seeded as §R2.3, `number` 0 and
`index_offset` 0 (they are not part of the log). Meta: `u32 count`, then
`count` blobs (§2.1). A `Blobs` record has no operations; the blobs in it
are named by a `MoveBlobs` operation in the head (§R7.8) as
`(seq, offset, len, crc)`. A cold region is never the newest head and has
no `Index`.

## R3. References and the `Regions` section

A `ref` (§2.1) becomes `u64 seq, u64 file_offset, u32 len, u32 crc`: the
`seq` of the region that holds the range, then the range. Every record
offset in an `Index` (`LiveRecords`, `CallerRuns.record_offset`,
`Streams.rows_from`, `Streams.carry`, `Archive.index_offset`) is preceded
by the `seq` the same way. Wherever FORMAT-v6 orders records by offset
(`LiveRecords` ascending, `CallerRuns` in file order, a row's record
against `rows_from`), a region file orders by log order, which is
`(seq, offset)` over head regions.

An item whose region now holds another `seq`, or a header that does not
check, is gone.

An `Index` has one more section, `Regions` (code `0x8a`, high bit set),
listing every region in use in `seq` order:

```
u32 count, count × (u32 position, u64 seq, u8 role, u64 end), u64 high_seq
```

`end` is the offset where a head region's log ends (its successor's
`prev_end`) for a head region that is not the newest, the end of the last
`Blobs` record for a cold region, and 0 for the newest head region.
`high_seq`, after the list, is the highest `seq` the writer had written
in any region header when it wrote the `Index` (§R8.3).
The section is as of its `Index`: it gives each region's role and `end`
to `verify` and to tools, and a region it lists may since have been freed
and reused. Which regions are in use is decided from the catalog (§R5
step 5, §R7.2), not from this section. The growth position is one past
the highest position the file's length holds.

## R4. Cadence

A head region starts with an `Index` (written at the region change,
§R6.3). The writer also writes one inside the region:

- before a cleaning frees a region whose state operations no later `Index`
  covers (§R7.4);
- before `Closed` at a clean close (§4.4).

It writes none on §4.3's cadence and none after a retention pass. Open
reads a head region's log from its first `Index` (§R5), so the forward
read is bounded by the region, not by an `Index` cadence: up to 8 MiB at
the default size, and up to `region_bytes` in general, which is a cost of
choosing large regions. (The model behind the journal entry also wrote an
`Index` every 16 MiB inside a region; that changes only its 64 MiB runs.)

## R5. Open

1. Read the magic and the header (§4.2 step 1). A `format_version` 6 file
   with bit 0 of the feature field clear was written by a 0.9.0
   prerelease; refuse it with `UnsupportedFeature` naming that layout
   (§R11, **Choice 7**). Read `region_bytes`.
2. Read the region header at every position the file's length holds whole.
   This is the *header vector*: per position, `(seq, nonce, role)` or
   "free".
3. Take the head region with the highest `seq`. If its `Index` checks, it
   is the base. If not, a region change was in progress (a power loss or a
   kill between the header's sync and the `Index`'s, or a failed `Index`
   sync), or the `Index` is damaged. The writer writes nothing after the
   `Index` before its sync returns, so search the rest of the region for
   an 8-aligned record that checks under it and whose `number` is above
   the header's `first_number` and at most `first_number + region_bytes /
   64`. If one is found, read the `Index` again: the writer may have
   finished it meanwhile. If it now checks, restart at step 2; if not,
   `Corrupt`. If none is found, the region is a change in progress, and
   the base is the head region its `prev_seq` names, read to its
   `prev_end`; that region's `Index` must check, otherwise `Corrupt`.

   The `number` bound keeps the search from taking an earlier use's
   record when the region was not punched (a failed punch, or §R7.6):
   records are numbered upward across the whole file, so every record of
   an earlier use of the position is numbered at or below `first_number`.
   Without the bound, each of the region's 8-aligned offsets (about 2
   million at 16 MiB) is a frame that checks by chance with probability
   2^-32, about one search in 2,000. With it, a frame must also carry one
   of at most `region_bytes / 64` numbers out of 2^64, and a search
   reports a spurious `Corrupt` with probability below 2^-45 at any
   region size up to 1 GiB.
4. Read the base's `Index` and its log (§R2.4), applying the log, then
   the metas of the records `LiveRecords` names, in any region. When a
   live record's meta does not check, read its region's header again: if
   it changed, restart at step 2; if not, the record is damaged
   (`Corrupt`).
5. Every `(seq, offset)` the resulting catalog names must lie in a region
   whose header holds that `seq`. A mismatch means the writer freed or
   reused a region during the open: a reader restarts at step 2; a writer,
   which holds the lock and so sees no movement, reports `Corrupt`. The
   equal-vector rule below applies here too: a reader whose two
   consecutive attempts read the same header vector and meet the same
   mismatch reports `Corrupt`, since nothing moved (a damaged header, or
   a plain copy of a live file). Items
   are never dropped for a mismatch: retention is by operations in the log
   (`DropSegments`, `RetireRows`), and the writer frees a region only after
   the commits that removed its items are durable (§R7.2), so a log read
   to its end names no item in a freed region. The `Regions` section is not
   compared with the vector: it is as of its `Index`, and a region it lists
   may since have been freed and reused.
6. Read every region header again. If the vector changed, restart at
   step 2. After eight restarts, fail with `Evicted`.

   **The restart limit** is eight, where FORMAT-v6 §4.2 has three, because
   the writer changes the vector in bursts: within one tick of commits a
   cleaning pass may open a cold region, free one or more victims (each a
   punch) and change the head region. An open that overlaps a burst of
   k changes can restart k times. In the journal entry's sweep, at the
   default 8 MiB and F = 1.2, the largest burst is 5 changes in one tick
   of commits, at 4 hours and in the 24-hour recording, and about 10
   ticks an hour carry 4 or more, each enough to exhaust three restarts
   for an open that overlaps it. Eight is more than every burst of a
   one-source file at 6 MiB or more in the sweep. Larger bursts come with
   a cleaner that thrashes, below the knee in F: 9 at 4 MiB and F = 1.4,
   and 12 to 16 for an 8-source file at 16 MiB below F = 1.3, which also
   fails the size rule there; at F = 1.3 that file's largest burst is 3.
   An open that still fails returns `Evicted`, which a caller retries.

**Errors and the header vector.** This replaces §4.2's "Errors and the
length" and step 6. Two consecutive attempts that read the same header
vector and fail at the same step on the same record or item report that
error, never `Evicted`: a
damaged header or a damaged live record in a file whose regions did not
change is damage, not a writer moving. The file's length is not
evidence: a region's bytes change without it, and a region added at the
end changes the vector too.

Cost: one 4 KiB read per region, one `Index`, the base region's records,
the live records' metas, and the vector again. No backward search.

## R6. The writer

### R6.1 Create

§9, writing the magic, the header, zeros to 4096, region 0's header
(`seq` 1, head) and its `Index`, then syncing, under a temporary name, and
renaming.

### R6.2 Filling a head region

Each commit is written and synced as §7 says, followed by its marker. The
writer keeps zeros ahead of its log inside the head region (§R7.5). Before
a commit that would not fit in the rest of the region, the writer changes
region (§R6.3) without writing the owed marker; the commit goes into the
new one. A commit larger than an empty region less its header and `Index`
is refused (`Error::RecordTooLarge`); the `Writer` splits a seal batch into
several commits, and a segment larger than that into two segments of half
the rows each, as the ring draft's Choice 4 D does.

### R6.3 Region change

The base is the last head region whose `Index` sync returned. A change is
in progress from its header write until its `Index` sync returns.

1. Take the new position: the free region with the lowest position, or,
   if none, the growth position (§R7.3).
2. Write the region header with `seq` one more than the highest in the
   file, a fresh `nonce`, and `prev_*` describing the base: `prev_end` is
   the end of the last commit (or `Index`) in the base whose sync
   returned, so every byte before it is durable before the header is
   written. A marker after that commit is outside the log (§R2.3, §R2.4).
   Sync.
3. Write the `Index`, then sync. The new region is the base.

4. Punch the left region from the block after its `prev_end` to its end:
   the zeros ahead of its log (§R7.5) and any unused tail.

If step 2 or 3 fails, the change is retried at the next commit at the same
position, from step 2, with the same `prev_*`, `seq` one more again, and a
fresh `nonce`. The one exception is `ENOSPC` (§R7.6): the retry may move
to an unpunched free region, with the same `prev_*`. A header left at the
first position then names the base as `prev_seq` without being the newest
head; it is a free region (no catalog item names it), and `verify`
accepts any number of such headers. No commit is written until the change
completes.

A cold region is opened the same way with `role` 1 and no `Index`; its
header is synced before any `Blobs` record is written into it.

### R6.4 A failed write or sync; writer open

After a write or sync of a record in the head region fails, the writer
does not truncate, write again or sync again in that region. It leaves it:
the failed commit is reported failed (§7, dropped ticks); the next commit
changes region first, with `prev_end` at the end of the last commit whose
sync returned and `prev_abandoned` 1. A failed change is retried at the
same position, so repeated failures do not consume regions. If the writer
leaves more than max(2, a quarter of the regions in use) regions after
failures within one hour of commits, it stops with the last error. This
replaces, inside a handle, §2.4's truncate of a failed append and §7's
rewrite of unsynced bytes.

A writer opening a file reads it as §R5 does, under the lock, then:

1. If a change is in progress, it completes the change at the same
   position, from step 2 of §R6.3, with the in-progress header's `prev_*`.
   Nothing in the base is written again: every byte before `prev_end` was
   synced before the header was written, and no marker is owed at
   `prev_end` (§R6.3 step 2). A live writer's retried header (§R6.3)
   relies on the same rule.
2. Otherwise it writes again the base region's unsynced tail, from the
   bytes it read and checked (meta and every blob CRC): every record after
   the last commit with operations that a record follows, through the end
   of the log, and, when no record follows that commit, the commit too;
   or the `Index`, when no record follows it. Then it syncs. This keeps
   §7's open-time rewrite (the simulation's finding 7 (a)).
3. If the base's last record is `Closed`, it continues after it in the
   same region. Otherwise the previous writer ended uncleanly, and it
   changes region with `prev_end` at the end of the log's last commit or
   `Index` and `prev_abandoned` 1, so no record is ever written after
   bytes this handle did not write. A marker after that record, if the
   log ends in one, is outside the log, as at any region change (§R2.4,
   §R6.3 step 2).

It then runs §7's full sync and punches every region that is neither
named by the catalog, nor the base, nor a change in progress, and whose
header still checks: a writer killed between freeing a region and
punching it leaves such regions. The catalog here is the one the open
read, which includes any failed commit whose bytes persisted and which
step 2 made durable; a cold region such a `MoveBlobs` names is named, and
kept. The writer open never truncates (§8.1's truncation does not
apply).

### R6.5 Close

A clean close writes the owed marker, an `Index` and `Closed` in the head
region (changing region first if they do not fit), and runs §7's full
sync. It punches the zeros ahead of the log in the head region (§R7.5)
after the sync. It never rebases and never truncates.

## R7. Space

### R7.1 What is live

An item is live while the catalog names it: a live row's record, a
segment's data and caller index, a caller run's record, a document
revision's body, `rows_from` and `carry` records, as §10.2 lists. The
writer keeps a live-byte count per region in use, updated by each commit:
a record adds its bytes to its region; an operation that removes an item
(`RetireRows`, `DropSegments`, a seal, `DropCallerRows`, a carry or a
move) subtracts the item's record bytes once its record holds nothing
live. Per-record detail is computed only for a region being cleaned, by
walking the catalog's references into it.

### R7.2 Free regions

A region is free when all of these hold:

- it is not the base head region, nor the region of a change in progress,
  nor the open cold region (the one `Blobs` records are being written to);
- its live-byte count is 0;
- the commits that removed its last live items are durable;
- for a head region, a later head region's `Index` (or a later `Index`
  of the current head) is durable, so that no state operation in it is
  needed to rebuild the catalog;
- "durable" here is §7's full sync (`F_FULLFSYNC` on macOS), not the
  per-commit sync: a punch is a metadata change, and on a platform whose
  per-commit sync is a barrier it could otherwise reach the disk before
  the commit that freed the region;
- when an uploader is attached (§R10), it has shipped the commit that
  freed the region and every commit before it;
- it is not the cold region that a failed `MoveBlobs` names, until the
  region change that excludes that `MoveBlobs` has completed (the new
  head's `Index` sync has returned, §R6.3). A commit whose sync failed
  can still be on disk, and a writer open adopts it (§R8.2). Without the
  hold, the cold region is freed and punched at once, and a writer open
  that adopts the `MoveBlobs` finds the catalog naming blobs in a punched
  region, which is `Corrupt`. The header alone is not enough: if the new
  head's `Index` sync fails and the retried header at the same position
  is torn, the left region is again the newest head, its log runs to its
  first span that does not check, and the `MoveBlobs` is back in it. Only
  a `MoveBlobs` needs the hold: any other failed commit names only items
  in the head region it was written to, which is not free.

### R7.3 Punching and reuse

When a region becomes free, the writer punches it whole, header included
(§10.3's call, over `[4096 + p × S, 4096 + (p + 1) × S)`), so it holds no
allocated bytes while it waits; its header then reads as zeros and does
not check. **Choice 4:** punched at once. A punch that fails is not an
error: the region stays allocated, its header is overwritten by the next
use's, and its old records fail the seeded check.

Every punch follows §7's full sync of what was written before it (§R7.2,
§R6.3 step 4, §R6.5), never precedes it. On a full APFS volume, a write
into the block just before a hole has made the next sync fail with
`ENOSPC` (FORMAT-v6 §10.1, measured on the open). Under regions the block
before a hole is common: the last block of a region next to a punched
one, which the head's zeros ahead (§R7.5) write. So on a nearly full APFS
volume a commit can fail with `ENOSPC` that way; it is handled as any
`ENOSPC` (§R7.6), and nothing here depends on a punch reaching the disk
before or after a given sync, only on the catalog that freed the region
being durable first.

The next head or cold region is the free region with the lowest position;
if none is free, the growth position, extending the file by one region.
Lowest-first keeps the file's high-water mark at the most regions ever
in use at once.

### R7.4 Cleaning

**Choice 3: F = 1.2,** a writer constant, not a format field.

While the bytes of regions in use (each counted from its start to the end
of what is written in it) exceed F times the live bytes, the writer
cleans one closed region (head or cold, not the base and not the open cold
region): the one with the fewest live bytes, the lowest `seq` on a tie,
and only if at most half its bytes are live. If none qualifies, it waits.
Victims are cleaned after a commit's sync, one after another, until the
target holds or no closed region qualifies.

To clean a victim:

1. If it is a head region and no `Index` after it is durable, write one.
2. Restate its live WAL rows in the head with `CarryRows` (§3.2, one
   operation per stream, `through_ts` at the stream's newest row in the
   victim). §3.2 is unchanged: a carry supersedes every row of the stream
   at or below `through_ts` in an earlier record, wherever that record
   is, so the operation restates every live row of the stream at or below
   `through_ts`, in the victim or in any other region, as the carry does
   in FORMAT-v6 §10.4. Restating only the victim's rows would drop the
   stream's older live rows held in other regions, and a later carry with
   a lower `through_ts` would be refused. Operations are grouped into
   commits of at most 4 MiB or half a region where streams allow. One
   stream's carry cannot be split, since a second carry of it would
   supersede the first's rows, so one stream's operation is a commit of
   its own when it is larger, up to an empty region's room. A victim
   holding rows of a stream whose carry does not fit even that is not
   cleaned: the `Writer` seals the stream instead (as choice 6 does), and
   `ArchiveMut`, which cannot seal, leaves the region until retention
   frees it. Such regions are outside the bound of §R7.5.
3. Copy its live segment blobs (data and caller index), verbatim, into the
   open cold region, in order of `last_ts`, in `Blobs` records of at most
   4 MiB or half a region, whichever is less (one blob alone when larger).
   Sync. Then commit `MoveBlobs` in the head naming each blob's new place.
4. Restate its live caller rows with `CarryCallerRows` and its current
   document revisions with `CarryDocument` (§R7.8).
5. When those commits are synced, the victim's live count is 0; it is
   freed by §R7.2 and punched by §R7.3.

If a `Blobs` write, its sync, or the `MoveBlobs` commit fails, the cleaning
stops: the victim keeps its live items, the open cold region is closed,
and the next cleaning opens a new one. When the `Blobs` write or sync
failed, nothing names the closed cold region, and §R7.2 frees it. When
the `MoveBlobs` commit's write or sync failed, the commit may still be on
disk: the writer leaves the head region (§R6.4), and §R7.2 holds the cold
region until that region change has completed, its new `Index` synced,
with a `prev_end` that excludes the `MoveBlobs`. Only then is the cold
region free. A writer killed
before that leaves the cold region in place, and the next writer open
either adopts the `MoveBlobs` (its catalog names the cold region) or does
not (nothing names it, and it is punched).

**Choice 6.** A `Writer` that is about to carry a stream's live rows for
the third time seals the stream instead (as `maybe_seal` would at its
`max_age`), so no row is rewritten more than twice. `ArchiveMut` has no
encoder and carries without bound.

### R7.5 The zeros ahead, and the bound

The writer keeps zeros ahead of its log inside the head region, as §10.1
does for the file: a commit that ends within 8 MiB of the zeros written so
far writes the next 8 MiB (or the rest of the region) of zeros after its
record and before its sync. The reason is §10.1's: a sync that allocates
costs about twice an overwrite. A reused region was punched, so its zeros
are written afresh. The seeded check, not the zeros, ends the log.

The zeros ahead are punched when the writer leaves the region (§R6.3 step
4), whether it left it full, after a failure or after an unclean end, and
at a clean close (§R6.5). So only the head region holds them, up to 8 MiB.
At 16 MiB or less the head region is zeroed to its end within two commits
of its start, so the head region is allocated whole: the floor on
allocated bytes is about one region, whatever is live.

Bound on allocated bytes, whatever F: every closed region in use that the
cleaner leaves is more than half live, so the regions in use hold at most
2 times the live bytes, plus the head and the open cold region (the head's
zeros ahead included), plus a header block per region in use. F sets
where below that bound the file settles: in the model, at the default
8 MiB and F = 1.2, 1.18 times the live bytes at 4 hours with the zeros
counted.

### R7.6 A full volume

Allocation can fail with `ENOSPC` when the writer extends the file, writes
zeros into a punched region, or reuses one. Then:

- the commit fails as any failed write does (§R6.4), and is counted as a
  dropped tick;
- the writer stops punching regions it frees from then on, for the life of
  the handle, so that their reuse needs no allocation, and prefers an
  unpunched free region at its next change (§R6.3). On a copy-on-write
  filesystem (APFS, xfs with reflink) an overwrite allocates too, as §7
  notes, so this only lowers the chance of a failure there. On APFS a
  write into the block before a hole can fail the next sync with `ENOSPC`
  (§R7.3); not punching also stops making such blocks;
- a failed zeros write does not fail the commit; it is retried by the next
  commit that needs it;
- if the volume stays full, the writer stops with the error at whichever
  limit it reaches first: the regions left after failures (§R6.4, more
  than max(2, a quarter of the regions in use) within an hour), or the
  dropped-tick limit (`MAX_CONSECUTIVE_DROPPED_TICKS`). On APFS, where a
  region change can succeed and the next commit's sync then fail, the
  first is usually the one reached.

### R7.7 `space_stats`

§10.7's report changes: `punched_bytes`, `punchable_bytes`, `rebases` and
the carry fields go; added are `region_bytes`, `regions_in_file`,
`regions_in_use`, `live_bytes`, `in_use_bytes`, `cleanings`,
`bytes_cleaned`, `regions_abandoned`, `punch_failed`. A reader handle
reports the same from its view (rezolus's tests and status read a reader).

### R7.8 New operations

| code | operation | fields | effect |
|---|---|---|---|
| 0x90 | `MoveBlobs` | `u32 count, count × (u32 source_id, u32 stream_id, u64 seq, u8 which, ref to)` | moves a segment's data (`which` 0) or caller index (1) to `to`; the old copy stops counting |
| 0x91 | `CarryCallerRows` | `u32 source_id, str name, i64 through_ts, u32 count, count × (i64 ts, blob row)` | restates the name's live caller rows at or below `through_ts`; copies in earlier records stop counting |
| 0x92 | `CarryDocument` | `str uuid, blob body` | restates a revision's body; the revision keeps its id and fields |

High-bit codes, so a build without them refuses the archive (§3.2's rule);
under bit 0 every older build has already refused it at the header.

## R8. Reading

### R8.1 Views

A view is §12.1's: a catalog as of one record. In a region file it also
holds the header vector its open or last rebuild read.

### R8.2 Refresh

1. Read the view's head region header. If its `seq` or `nonce` changed, or
   it does not check, the region was freed or reused under the view: open
   again (§R5).
2. Read forward from the view's last record, comparing its tail as §12.1
   does.
3. Read every region header, whatever step 2 found.
4. If a header that checks has a `seq` above the view's region's and names
   it as `prev_seq`, the writer has left the view's region, whose log ends
   at that header's `prev_end`. If the view, with what step 2 found and
   what earlier refreshes presented, holds a commit past `prev_end`, open
   again (§R5): such a commit is one the writer did not count as durable.
   A marker past `prev_end` is normal at every region change (§R2.5); it
   carries nothing, and the view drops it without opening again.
5. Present the records that remain. Then, if a head region with a higher
   `seq` has an `Index` that checks, open again. A higher head whose
   `Index` does not check yet is a change in progress: keep the view.

**Choice 5:** step 3 reads every header on every refresh, at one 4 KiB
read per region. Because those reads follow the forward read, once the
writer has synced the header that excludes a commit, no later refresh
presents it. A refresh that skipped them when step 2 found a record would
not hold: a commit whose sync failed can stay readable in the page cache;
the writer leaves the region with `prev_end` before it and syncs the new
header; a refresh then finds the commit in step 2, and without step 3 it
would present a commit the writer has excluded. A refresh can still
present such a commit when it reads the headers before the writer has
synced the excluding header, as a plain view presents a commit whose sync
has not returned (§12.1); the next refresh then finds the header and
opens again.

A plain view can present a commit whose sync has not returned, as in a
linear file (§12.1); the synced view uses §R2.5's test. As in a linear
file (§2.4), a commit reported failed can still become durable and reach
a publisher: a writer killed after its failed sync and before it left the
region leaves the commit as the base's last record, and the next writer
open writes it again (§R6.4 step 2) and continues after it.

What §12.1 does that a region file does not: the length rule, the punch
checks, `Superseded` and `generation` following. A region file is never
renamed over; the device and inode check of §12.1 still reports a file
replaced by another.

### R8.3 Reading a blob, and `Evicted`

A read of a blob reads the range, checks its CRC, then reads its region's
header:

- the header holds the view's `seq` and `nonce`: the bytes are the item's,
  or, if the CRC failed, the region is damaged (`Corrupt`) unless the
  header vector moved (§12.3's re-check);
- otherwise (another `seq`, or a header that does not check): `Evicted`,
  whatever the CRC said.

A view's header vector is extended as it reads: when a reference the view
holds names a `seq` the vector does not have (a cold region or head region
created after the view's open, met in a `MoveBlobs` or a later `Index`
that refresh read), the refresh that read the reference reads that
region's header and adds its `(seq, nonce)` to the vector; if the header
does not hold that `seq`, the region was already freed or reused, and the
refresh opens again (§R5). So every blob read compares `seq` and `nonce`.

A `seq` can be issued twice, and the nonce is what makes that safe, here
and in §R2.3. The next `seq` is one more than the larger of the highest
in the header vector and the `Regions` section's `high_seq` (after its
list) in the newest `Index`. That avoids most reuse, but not all: a
retried header whose write was torn reads as free, so the next writer
issues its `seq` again (§R12); and a cold region opened after the newest
`Index` and punched at a writer open leaves no trace of its `seq`. In
both, the earlier header and this one differ in their nonces, so a
record or a vector entry of one never matches the other except with
probability 2^-64 for the vector and 2^-32 per frame for a record.

The header is read after the blob because the writer makes a region's new
use visible only after the header that announces it: it frees (punches) a
region only after the commits that free it are durable, and syncs a new
header before any record of the new use. So a blob read that returned new
bytes is followed by a header read that shows the new `seq`. A call that
reads several blobs of one region reads the header once, after the last.

A capped (synced) open that fails on a record whose region's header
changed reports `Evicted`, not `Corrupt`.

## R9. Copies, verify and `open_bytes`

- **A plain copy** of a closed file is a valid file. A copy of a live file
  can mix regions from different moments; each record checks only under
  its own region's header, so items of a region caught mid-reuse read as
  `Evicted`. Use `snapshot_into`.
- **`snapshot_into`, `serialize`, `copy_sources_into*`, conversion from
  v4 and v5** write a region file densely: head regions filled in order,
  segments in `last_ts` order as §10.6's copy orders them, documents last,
  one `Index` at each region start and one before `Closed`. Copies read
  regions oldest `seq` first and restart on `Evicted`, at most three times.
- **`verify`**: §12.5's checks on the newest head region's log; every
  blob a read can return, with §R8.3's header check; the `Regions` section
  against the header vector; at `Depth::Full`, every head region's log to
  its `end`, every cold region's `Blobs` records, the `prev_seq` chain,
  and each header's position and `file_uuid`. Bytes after a region's end
  are an earlier use's and are not checked.
- **`open_bytes`** runs §R5 over the byte slice; the browser reader reads
  region images.

## R10. Replication and shipping

The replication stream (§13) is unchanged; the publisher reads through
§R8's synced view.

Shipping a recording to object storage while it records (the 2026-12-15
journal entry's design) becomes per region: a closed head region and a
closed cold region are shipped once, whole; the newest head region in
ranges that §R2.5 shows synced, each range an object of its own keyed by
`(seq, nonce, offset range)`; a head region is never uploaded a second
time whole, its ranges are its objects. Objects are keyed by the region
header's `(seq, nonce)`, with the position in their metadata, not by file
offset. The `seq` alone is not enough, since a `seq` can be issued twice
(§R8.3): a closed cold region that nothing names yet can be shipped,
punched at a writer open, and its `seq` given to the next region, which
is shipped too. The uploader deletes the objects of a region punched at a
writer open, as it does those of a freed region. The writer may not
free a region until the uploader has shipped the commit that frees it and
every commit before it (the punch floor, applied to freeing), and the
uploader deletes a region's objects once that commit has shipped. §R7.2
lists that floor among its conditions. A writer open with an uploader
attached punches nothing at open (§R6.4) until the uploader has caught up
with the log it found. Restoring
the file is placing each object at its position.

## R11. Compatibility, and §14.6

**Choice 8.** §14.6's "Reserved header fields" gains, after its second
paragraph:

> Bit 0 of the meta's `reserved` field is "regions" (FORMAT-v6-regions,
> adopted for 0.9.0). Every file a 0.9.0 build writes sets it. A file
> with `format_version` 6 and bit 0 clear was written by a 0.9.0
> prerelease (alpha.1 to alpha.3); a 0.9.0 build refuses it at open step
> 1 with `UnsupportedFeature`, naming that layout, and does not convert
> it.

and its sentence "A layout under a bit is therefore 6.x, not version 7,
and needs no copy-forward: a reader that implements it reads 6.0 files as
well" gains: "except bit 0: the layout without it was never released as
current, and a 0.9.0 reader does not read it." Everything else in §14.6
stands, with "6.0 reader" meaning the 0.9.0-alpha readers that shipped
the refusal: the refusal at open step 1 is what makes a region file safe
from them. Under bit 0, a later 6.x revision may use bits 1 to 15 as
§14.6 says.

The rule against a new 64-byte record after a commit (§14.6) holds inside
a head region, since the lost-marker rule does.

**Choice 7: alpha files are refused,** not converted. The alternative
keeps today's C open path (§4.2 with its residual cases) as a copy-forward
source, as §14.3 keeps v4 and v5 readers.

## R12. Crash cases

What open recovers. "Acknowledged": the commit's sync returned success.

| when | on disk after a power loss or kill | open recovers |
|---|---|---|
| a commit's write or sync in progress | the commit whole, torn, or absent | the log to the last record that checks (§R2.4); every acknowledged commit is before it |
| a marker lost before the next commit | commit, a 64-byte span that does not check, commit | the lost-marker rule reads past the span; bytes of an earlier use or zeros cannot satisfy it, since they do not check under the region |
| growth: the file extended, header not yet written | a longer file whose last region's header does not check | the region is free; the next change takes it |
| region change: header write torn | the new position's header does not check | the base is still the newest head; nothing acknowledged is lost; the next writer takes the same position (it is the lowest free) |
| region change: header synced, `Index` not | a header that checks, old or torn bytes after it | a change in progress (§R5 step 3); the base is read to `prev_end`; the next writer completes the change at that position |
| a retried change's header torn, after the first attempt's `Index` sync failed | the position's header does not check; the first attempt's `Index` in its bytes | the next writer issues that `seq` again, with a new `nonce`; the old `Index` checks under the new header only with probability 2^-32, and its `number` is at or below the new header's `first_number`, so the open's search does not take it (§R5 step 3) |
| a region change after a commit, its marker written or not | the base's last commit, possibly its marker after it; the new header's `prev_end` at the commit's end | the commit is synced by §R2.5's second test; the base's log ends at the commit (§R2.4); a marker after it, whole, torn or lost, is outside the log; no rewrite is needed |
| freeing: punch in progress | the region partly punched, its header zeros or still the old one | the durable catalog does not name it (§R7.2), so its items are dropped either way |
| cleaning: `Blobs` written and synced, `MoveBlobs` not durable | a cold region no catalog names | the cold region is free; the blobs' old copies are still live in the victim, which was not freed |
| cleaning: `MoveBlobs` durable, victim not yet punched | both copies present | the catalog names the new copies; the victim is free and is punched by the next writer's open when it rebuilds the free set |
| cleaning: the `MoveBlobs` sync fails, its bytes persist; the writer's change of region writes and syncs its header, the `Index` sync fails, and the retried header at the same position is torn by a power loss | the position's header does not check; the left region is the newest head again, the `MoveBlobs` in its log; the cold region still in place, since §R7.2 holds it until the change completes | the open adopts the `MoveBlobs`, as in the next row |
| cleaning: the `MoveBlobs` sync fails, its bytes persist, the writer is killed before it leaves the region | the `MoveBlobs` as the base's last record; the cold region still in place, since §R7.2 held it | the open adopts the `MoveBlobs`; the catalog names the cold region, whose header holds that `seq` |
| a sync fails, then a power loss before the next header is synced | the left region, possibly missing bytes after its last synced commit | it is still the newest head; its log ends at the first record that does not check; every acknowledged commit precedes the failed one |
| a sync fails, the writer changes region | the new header, `prev_end` before the failed record | the left region is read to `prev_end`; the failed record and later bytes are outside the log |
| killed after a commit's write, before its sync returned, the sync having failed | the commit's pages possibly clean and not on disk | the next writer's open writes the checked bytes again and syncs before changing region (§R6.4 step 2); if the pages were evicted, they do not check and the log ends before the commit, which was never acknowledged |
| `ENOSPC` while extending or reusing | the change or the commit not written | §R7.6; the file is as after a failed commit |
